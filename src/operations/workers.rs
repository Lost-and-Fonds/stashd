use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;

use laravel::db::query;
use laravel::{Error, Result, task};
use serde_json::{Value, json};

pub(crate) async fn register_worker() -> Result<String> {
    let pid = i32::try_from(std::process::id())?;
    let (pid_namespace, start_ticks) = task::spawn_blocking(move || {
        let start_ticks =
            process_start(pid)?.ok_or_else(|| Error::msg("Worker process is not visible"))?;
        Ok::<_, Error>((pid_namespace()?, start_ticks))
    })
    .await??;
    query!(
        "INSERT INTO workers (pid_namespace,pid,start_ticks)
         VALUES ({pid_namespace},{pid},{start_ticks}) RETURNING id::text"
    )
    .scalar::<String>()
    .await?
    .ok_or_else(|| Error::msg("Worker registration failed"))
}

pub(crate) async fn stop_worker(worker: &str) -> Result<()> {
    query!("UPDATE workers SET stopped_at=clock_timestamp() WHERE id={worker}::text::uuid")
        .update()
        .await?;
    Ok(())
}

pub(crate) async fn observe_workers() -> Result<Value> {
    let workers = query!(
        "SELECT id::text,pid_namespace,pid,start_ticks FROM workers WHERE stopped_at IS NULL ORDER BY id"
    ).select_as::<(String, String, i32, i64)>().await?;
    task::spawn_blocking(move || {
        let local = pid_namespace()?;
        let mut observed = Vec::new();
        let mut gone = 0;
        let mut unknown = 0;
        for (id, namespace, pid, expected) in workers {
            if namespace != local {
                unknown += 1;
                continue;
            }
            match process_start(pid) {
                Ok(Some(actual)) if actual == expected => observed.push(json!({"id":id,"pid":pid})),
                Ok(_) => gone += 1,
                Err(_) => unknown += 1,
            }
        }
        Ok(json!({"observed":observed.len(),"workers":observed,"gone":gone,"unknown":unknown}))
    })
    .await?
}

fn pid_namespace() -> Result<String> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let namespace = fs::metadata("/proc/self/ns/pid")?.ino();
    let numeric = fs::metadata(format!("/proc/{}/ns/pid", std::process::id()))?.ino();
    if namespace != numeric {
        return Err(Error::msg("/proc does not match the current PID namespace"));
    }
    Ok(format!("{}/{namespace}", boot.trim()))
}

fn process_start(pid: i32) -> io::Result<Option<i64>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The process name may itself contain spaces or parentheses.
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid /proc process stat");
    let (_, fields) = stat.rsplit_once(") ").ok_or_else(invalid)?;
    let mut fields = fields.split_whitespace();
    let state = fields.next().ok_or_else(invalid)?;
    if matches!(state, "Z" | "X") {
        return Ok(None);
    }
    let ticks = fields
        .nth(18)
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    Ok(Some(ticks))
}
