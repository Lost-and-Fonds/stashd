//! Browser boundary. The web group supplies encrypted cookies, sessions and CSRF.
mod reads;
mod work;
pub(crate) mod worker;

use laravel::auth::{Auth, Authenticatable, Authenticate, RememberToken};
use laravel::console::{Console, command};
use laravel::hash::{self, Password, PasswordHash};
use laravel::http::middleware::{LimitBody, Throttle};
use laravel::http::{Json, Next, Request, Response, middleware};
use laravel::model::model;
use laravel::routing::Router;
use laravel::{Error, Result};
use serde::Deserialize;
use serde_json::json;

#[model(table = "browser_owners")]
#[derive(Authenticatable)]
pub(crate) struct Owner {
    pub id: i64,
    #[auth(username)]
    pub username: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

/// Provision the sole browser owner once. Supply a password on stdin, never argv.
#[command("browser:create-owner")]
async fn create_owner(username: String, console: &mut Console) -> Result<()> {
    use std::io::{IsTerminal, Read};
    if std::io::stdin().is_terminal()
        || !(1..=64).contains(&username.len())
        || !username
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err(Error::msg(
            "Use a simple owner name and pipe a password on stdin",
        ));
    }
    let mut input = String::new();
    std::io::stdin().take(75).read_to_string(&mut input)?;
    let password = input.strip_suffix('\n').unwrap_or(&input);
    if !(16..=72).contains(&password.len())
        || password.trim() != password
        || password.chars().any(char::is_control)
    {
        return Err(Error::msg("Expected a single password of 16–72 bytes"));
    }
    let digest = hash::make(password).await?;
    Owner::create().username(username).password(digest).await?;
    console.line("Browser owner created");
    Ok(())
}

#[derive(Deserialize, laravel::validation::Validate)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: Password,
}

async fn login(auth: Auth<Owner>, Json(form): Json<Login>) -> Result<Response> {
    let Some(user) = auth.validate(&form.username, &form.password).await? else {
        return Ok(error(401));
    };
    auth.login(&user).await?;
    Ok(Response::new(Json(json!({"username":user.username}))))
}

async fn logout(auth: Auth<Owner>) -> Result<laravel::http::NoContent> {
    auth.logout().await?;
    work::disconnect();
    Ok(laravel::http::NoContent)
}

fn error(status: u16) -> Response {
    let message = match status {
        400 | 415 | 422 => "Invalid request.",
        401 => "Sign in with your owner credentials.",
        403 | 419 => "Request refused. Reload and try again.",
        404 => "Record not found.",
        409 => "Action not available in the current state. Check Status.",
        503 => "Worker unavailable or reply lost. Check Status before retrying.",
        429 => "Too many attempts. Try again later.",
        _ => "Request unavailable.",
    };
    Response::new(Json(json!({"error":{"status":status,"message":message}}))).with_status(status)
}

#[middleware]
pub(crate) async fn boundary(request: Request, next: Next) -> Response {
    let api = request.path().trim_start_matches('/').starts_with("api/");
    let expected = laravel::config().app.url.trim_end_matches('/').to_owned();
    if api
        && (request.header("origin").is_some_and(|o| o != expected)
            || request
                .header("sec-fetch-site")
                .is_some_and(|v| !matches!(v, "same-origin" | "none")))
    {
        return error(403).with_header("Cache-Control", "private, no-store");
    }
    let mut reply = next.run(request).await;
    let code = reply.status().as_u16();
    if api && code >= 400 {
        let mut redacted = error(code);
        if let Some(delay) = reply.headers().get("retry-after") {
            redacted.headers_mut().insert("retry-after", delay.clone());
        }
        reply = redacted;
    }
    reply.with_header("Cache-Control", "private, no-store")
        .with_header("X-Content-Type-Options", "nosniff")
        .with_header("Referrer-Policy", "no-referrer")
        .with_header("Content-Security-Policy", "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")
}

async fn shell() -> Result<Response> {
    let html = tokio::fs::read_to_string(laravel::config().app.public_path("index.html")).await?;
    Ok(Response::new(html).with_header("Content-Type", "text/html; charset=utf-8"))
}

pub(crate) fn routes(route: &mut Router) {
    for path in [
        "/",
        "/login",
        "/status",
        "/status/{id}",
        "/stashes",
        "/stashes/{id}",
        "/vault",
        "/vault/{id}",
    ] {
        route.get(path, shell);
    }
    route
        .post("/api/v1/auth/login", login)
        .middleware(LimitBody::bytes(1024))
        .middleware(Throttle::per_minute(10));
    route.middleware(Authenticate).group(|route| {
        route.get(
            "/api/v1/auth/me",
            |owner: laravel::auth::Authenticated<Owner>| async move {
                Json(json!({"username":owner.username}))
            },
        );
        route.post("/api/v1/auth/logout", logout);
        reads::routes(route);
        work::routes(route);
    });
}
