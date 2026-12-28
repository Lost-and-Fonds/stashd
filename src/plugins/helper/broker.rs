//! Private adapter for offline helpers. No listener, DNS, CONNECT, raw sockets,
//! credential handles or paths. The invocation's HTTP grant remains authoritative.
use std::io;
use std::os::unix::net::UnixStream;

use serde::Deserialize;
use stashd_protocol::input_world::http_host::{HttpError, HttpHeader, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::super::http::{Request, SessionStamp, SharedHttp};
use super::super::staging::Disk;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    length: u32,
}

pub(super) struct Broker {
    socket: tokio::net::UnixStream,
    http: SharedHttp,
    disk: Disk,
    session: Option<SessionStamp>,
}

impl Broker {
    pub(super) fn pair(
        http: SharedHttp,
        disk: Disk,
        session: Option<SessionStamp>,
    ) -> io::Result<(Self, UnixStream)> {
        let (host, peer) = UnixStream::pair()?;
        host.set_nonblocking(true)?;
        let socket = tokio::net::UnixStream::from_std(host)?;
        Ok((
            Self {
                socket,
                http,
                disk,
                session,
            },
            peer,
        ))
    }

    async fn reply(&mut self, value: serde_json::Value) -> io::Result<()> {
        let data = serde_json::to_vec(&value)?;
        let size = u32::try_from(data.len()).map_err(io::Error::other)?;
        self.socket.write_u32(size).await?;
        self.socket.write_all(&data).await
    }

    async fn request(&mut self, size: usize) -> io::Result<()> {
        let invalid = || io::Error::other("Invalid helper HTTP request");
        if !(1..=65536).contains(&size) {
            return Err(invalid());
        }
        let mut data = vec![0; size];
        self.socket.read_exact(&mut data).await?;
        let Envelope {
            method,
            url,
            headers,
            length,
        } = serde_json::from_slice(&data)?;
        if length > 1024 * 1024
            || !matches!(method.as_str(), "GET" | "POST")
            || (method == "GET" && length != 0)
            || headers.len() > 64
        {
            return Err(invalid());
        }
        let request = Request::from_helper(
            HttpRequest {
                method,
                url,
                credential: None,
                body: None,
                headers: headers
                    .into_iter()
                    .map(|(name, value)| HttpHeader { name, value })
                    .collect(),
            },
            self.session,
        )
        .map_err(|_| invalid())?;
        let body = if length > 0 {
            let mut body = vec![0; length as usize];
            self.socket.read_exact(&mut body).await?;
            Some(body)
        } else {
            None
        };
        // Serialize spend with guest HTTP and sibling helpers. Do not hold the
        // grant lock while a slow consumer reads the charged response file.
        let result = {
            let mut http = self.http.lock().await;
            if !http.charge(u64::from(length)) {
                return Err(invalid());
            }
            http.request(request, body, Some(self.disk.clone())).await
        };
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let kind = match error {
                    HttpError::RateLimited => "rate-limited",
                    HttpError::Denied if self.session.is_some() => "credential-denied",
                    HttpError::CredentialUnavailable => "credential-unavailable",
                    HttpError::Denied => "denied",
                    _ => "unavailable",
                };
                return self.reply(serde_json::json!({"error":kind})).await;
            }
        };
        let headers: Vec<_> = response
            .headers
            .into_iter()
            .filter(|h| !h.name.eq_ignore_ascii_case("set-cookie"))
            .map(|h| (h.name, h.value))
            .collect();
        self.reply(
            serde_json::json!({"status":response.status,"headers":headers,"length":response.size}),
        )
        .await?;
        let mut file = tokio::fs::File::from_std(response.file).take(response.size);
        if tokio::io::copy(&mut file, &mut self.socket).await? != response.size {
            return Err(io::Error::other("Incomplete HTTP spool"));
        }
        Ok(())
    }
}

// Polled inside the helper select, never detached. Closing the channel alone
// does not mean that the process has exited or completed its output.
pub(super) async fn serve(broker: Option<Broker>) -> io::Result<()> {
    if let Some(mut broker) = broker {
        for _ in 0..128 {
            let mut prefix = [0; 4];
            if broker.socket.read(&mut prefix[..1]).await? == 0 {
                break;
            }
            broker.socket.read_exact(&mut prefix[1..]).await?;
            broker.request(u32::from_be_bytes(prefix) as usize).await?;
        }
    }
    std::future::pending().await
}
