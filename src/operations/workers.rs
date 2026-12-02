use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;

use laravel::db::{self, values};
use laravel::{Error, Result, task};
use laravel_postgres::{self as pg, Insert, ProjectExt};
use serde::Serialize;

use super::models::{Worker, WorkerId};

pub(super) async fn worker_gone(worker: Worker) -> Result<bool> {
    task::spawn_blocking(move || {
        if worker.pid_namespace != pid_namespace()? {
            return Ok(false);
        }
        Ok(process_start(worker.pid)?.is_none_or(|start| start != worker.start_ticks))
    })
    .await?
}

struct ProcessIdentity {
    namespace: String,
    start_ticks: i64,
}

pub(crate) async fn register_worker() -> Result<WorkerId> {
    let pid = i32::try_from(std::process::id())?;
    let process = task::spawn_blocking(move || {
        let start_ticks =
            process_start(pid)?.ok_or_else(|| Error::msg("Worker process is not visible"))?;
        Ok::<_, Error>(ProcessIdentity {
            namespace: pid_namespace()?,
            start_ticks,
        })
    })
    .await??;
    Insert::new()
        .value(Worker::pid_namespace, process.namespace)
        .value(Worker::pid, pid)
        .value(Worker::start_ticks, process.start_ticks)
        .returning([Worker::id])?
        .query()?
        .scalar()
        .await?
        .ok_or_else(|| Error::msg("Worker registration failed"))
}

pub(crate) async fn stop_worker(worker: WorkerId) -> Result<()> {
    Worker::query()
        .filter(Worker::id.eq(worker))
        .update_values(values! { stopped_at: pg::clock() })
        .await?;
    Ok(())
}

#[derive(Serialize)]
pub(super) struct ProcessSummary {
    observed: usize,
    workers: Vec<ObservedWorker>,
    gone: usize,
    unknown: usize,
}

#[derive(Serialize)]
struct ObservedWorker {
    id: WorkerId,
    pid: i32,
}

pub(super) async fn observe_workers() -> Result<ProcessSummary> {
    #[derive(db::FromRow)]
    struct RunningWorker {
        id: WorkerId,
        pid_namespace: String,
        pid: i32,
        start_ticks: i64,
    }

    let workers = Worker::query()
        .filter(Worker::stopped_at.is_null())
        .order_by(Worker::id.asc())
        .project((
            Worker::id,
            Worker::pid_namespace,
            Worker::pid,
            Worker::start_ticks,
        ))
        .into_query()
        .select_as::<RunningWorker>()
        .await?;
    task::spawn_blocking(move || {
        let local = pid_namespace()?;
        let mut observed = Vec::new();
        let mut gone = 0;
        let mut unknown = 0;
        for worker in workers {
            if worker.pid_namespace != local {
                unknown += 1;
                continue;
            }
            match process_start(worker.pid) {
                Ok(Some(actual)) if actual == worker.start_ticks => observed.push(ObservedWorker {
                    id: worker.id,
                    pid: worker.pid,
                }),
                Ok(_) => gone += 1,
                Err(_) => unknown += 1,
            }
        }
        Ok(ProcessSummary {
            observed: observed.len(),
            workers: observed,
            gone,
            unknown,
        })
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
