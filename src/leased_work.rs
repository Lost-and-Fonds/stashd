use std::future::Future;
use std::time::Duration;

use laravel::{Result, task};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

pub(crate) async fn run<T: Send + 'static, F: Future<Output = Result<()>>>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
    renew_after: Duration,
    mut renew: impl FnMut() -> F,
) -> Result<T> {
    let mut work = BlockingWork {
        task: Some(task::spawn_blocking(work)),
        runtime: Handle::current(),
    };
    loop {
        tokio::select! {
            result = work.join() => return result,
            _ = tokio::time::sleep(renew_after) => {
                if let Err(error) = renew().await {
                    let _ = work.join().await;
                    return Err(error);
                }
            }
        }
    }
}

struct BlockingWork<T: Send + 'static> {
    task: Option<JoinHandle<Result<T>>>,
    runtime: Handle,
}

impl<T: Send + 'static> BlockingWork<T> {
    async fn join(&mut self) -> Result<T> {
        let result = self.task.as_mut().expect("work is only joined once").await;
        self.task.take();
        result?
    }
}

impl<T: Send + 'static> Drop for BlockingWork<T> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            // Once I/O has started, cancelling its caller stops renewal but cannot abort the I/O.
            drop(self.runtime.spawn(async move {
                let _ = task.await;
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::time::Duration;

    use laravel::{Application, Error, Result};
    use tokio::sync::oneshot;
    use tokio::task::JoinError;

    use super::run;

    #[tokio::test]
    async fn returns_the_work_result_or_join_error() {
        Application::configure()
            .create()
            .scope(async || {
                let delay = Duration::from_secs(60);
                let renew = || async { panic!("renewal must wait for the first delay") };
                assert_eq!(run(|| Ok(42), delay, renew).await.unwrap(), 42);
                let error = run(|| Err::<(), _>(Error::msg("work failed")), delay, renew)
                    .await
                    .unwrap_err();
                assert_eq!(error.to_string(), "work failed");
                let error = run::<(), _>(|| panic!("blocking task panicked"), delay, renew)
                    .await
                    .unwrap_err();
                assert!(
                    error
                        .downcast_ref::<JoinError>()
                        .is_some_and(JoinError::is_panic)
                );
            })
            .await;
    }

    #[tokio::test]
    async fn renewal_failure_waits_for_outstanding_work_and_takes_precedence() {
        Application::configure()
            .create()
            .scope(async || {
                let (release, blocked) = oneshot::channel();
                let (announce, failed) = oneshot::channel();
                let mut announce = Some(announce);
                let supervised = run(
                    move || {
                        blocked.blocking_recv().unwrap();
                        Err::<(), _>(Error::msg("work failed"))
                    },
                    Duration::ZERO,
                    || {
                        announce.take().unwrap().send(()).unwrap();
                        ready(Err(Error::msg("renewal failed")))
                    },
                );
                tokio::pin!(supervised);
                tokio::select! {
                    biased;
                    result = &mut supervised => panic!("returned before joining I/O: {result:?}"),
                    result = tokio::time::timeout(Duration::from_secs(5), failed) => result.unwrap().unwrap(),
                }
                release.send(()).unwrap();
                assert_eq!(supervised.await.unwrap_err().to_string(), "renewal failed");
            })
            .await;
    }

    #[tokio::test]
    async fn cancelling_the_waiter_leaves_started_io_to_finish() {
        Application::configure()
            .create()
            .scope(async || {
                let (started, running) = oneshot::channel();
                let (release, blocked) = oneshot::channel();
                let (finished, done) = oneshot::channel();
                {
                    let supervised = run(
                        move || {
                            started.send(()).unwrap();
                            blocked.blocking_recv().unwrap();
                            finished.send(()).unwrap();
                            Ok(())
                        },
                        Duration::ZERO,
                        pending::<Result<()>>,
                    );
                    tokio::pin!(supervised);
                    tokio::select! {
                        result = &mut supervised => panic!("I/O should still be blocked: {result:?}"),
                        result = tokio::time::timeout(Duration::from_secs(5), running) => result.unwrap().unwrap(),
                    }
                }
                release.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(5), done).await.unwrap().unwrap();
            })
            .await;
    }
}
