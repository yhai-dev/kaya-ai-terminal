//! 资格资源的独立清理任务与分场景回执。主 Future 取消只改变停机信号。

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use super::ProbeError;

const RECEIPT_WINDOW: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Running,
    Graceful,
    Forced,
}

pub(super) struct CleanupSignal(watch::Receiver<Mode>);

impl CleanupSignal {
    pub(super) async fn forced(&mut self) {
        let _ = self.0.wait_for(|mode| *mode == Mode::Forced).await;
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum CleanupOutcome {
    Clean,
    ReclaimedAfterFailure(ProbeError),
    Unconfirmed(ProbeError),
}

impl CleanupOutcome {
    fn result(self) -> Result<(), ProbeError> {
        match self {
            Self::Clean => Ok(()),
            Self::ReclaimedAfterFailure(error) | Self::Unconfirmed(error) => Err(error),
        }
    }

    fn confirmed(self) -> Result<(), ProbeError> {
        match self {
            Self::Clean | Self::ReclaimedAfterFailure(_) => Ok(()),
            Self::Unconfirmed(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CleanupReceipt {
    mode: watch::Receiver<Mode>,
    result: watch::Receiver<Option<CleanupOutcome>>,
}

impl CleanupReceipt {
    pub(super) async fn wait(&mut self) -> Result<(), ProbeError> {
        self.outcome().await?.result()
    }

    pub(super) async fn outcome(&mut self) -> Result<CleanupOutcome, ProbeError> {
        let receipt = self
            .result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| ProbeError::ReclaimUnconfirmed)?;
        Ok((*receipt).expect("final cleanup receipt"))
    }
}

tokio::task_local! {
    static CASE_CLEANUPS: Arc<Mutex<Vec<CleanupReceipt>>>;
}

// 外层 runner 被取消或未能回收时，下一次 runner 仍须核对上一轮回执。
#[derive(Default)]
struct AbandonedScopes {
    next_id: AtomicU64,
    entries: Mutex<HashMap<u64, Vec<CleanupReceipt>>>,
}

static ABANDONED: LazyLock<AbandonedScopes> = LazyLock::new(AbandonedScopes::default);

// 子进程必须能够在发起的 runtime 已退出时继续按真实 Child 回收。
static PROCESS_CLEANUP_RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("kaya-qualification-reaper")
        .enable_all()
        .build()
        .expect("qualification cleanup runtime")
});

struct CaseScope<'a> {
    receipts: Arc<Mutex<Vec<CleanupReceipt>>>,
    abandoned: &'a AbandonedScopes,
    finished: bool,
}

impl Drop for CaseScope<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let receipts = std::mem::take(&mut *self.receipts.lock().unwrap());
            if !receipts.is_empty() {
                let mut abandoned = self.abandoned.entries.lock().unwrap();
                let id = self.abandoned.next_id.fetch_add(1, Ordering::Relaxed);
                abandoned.insert(id, receipts);
            }
        }
    }
}

async fn await_abandoned(abandoned: &AbandonedScopes) -> Result<(), ProbeError> {
    let scopes = abandoned.entries.lock().unwrap().clone();
    let mut result = Ok(());
    let deadline = tokio::time::Instant::now() + RECEIPT_WINDOW;
    for (id, receipts) in scopes {
        match wait_receipts(receipts, deadline, CleanupOutcome::confirmed).await {
            Ok(()) => {
                abandoned.entries.lock().unwrap().remove(&id);
            }
            Err(error) => result = Err(error),
        }
    }
    result
}

/// 等待已经发出停机指令的资源，活跃的共享 fixture/进程可服务同一批的后续场景。
pub(super) async fn fence() -> Result<(), ProbeError> {
    finish(false).await
}

async fn finish(all: bool) -> Result<(), ProbeError> {
    let receipts = CASE_CLEANUPS
        .try_with(|scope| {
            scope
                .lock()
                .unwrap()
                .iter()
                .filter(|receipt| all || *receipt.mode.borrow() != Mode::Running)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let result = wait_receipts(
        receipts,
        tokio::time::Instant::now() + RECEIPT_WINDOW,
        CleanupOutcome::result,
    )
    .await;
    let _ = CASE_CLEANUPS.try_with(|scope| {
        scope.lock().unwrap().retain(|receipt| {
            *receipt.mode.borrow() == Mode::Running
                || !matches!(*receipt.result.borrow(), Some(CleanupOutcome::Clean))
        });
    });
    result
}

async fn wait_receipts(
    receipts: Vec<CleanupReceipt>,
    deadline: tokio::time::Instant,
    verdict: fn(CleanupOutcome) -> Result<(), ProbeError>,
) -> Result<(), ProbeError> {
    let mut result = Ok(());
    for mut receipt in receipts {
        let finished = tokio::time::timeout_at(deadline, receipt.outcome())
            .await
            .unwrap_or(Err(ProbeError::ReclaimUnconfirmed))
            .and_then(verdict);
        if result.is_ok() {
            result = finished;
        }
    }
    result
}

/// 即使场景主体返回错误，证据出口也必须等待真实清理结果。
pub(super) async fn checked<T>(
    case: impl Future<Output = Result<T, ProbeError>>,
) -> Result<T, ProbeError> {
    checked_in(&ABANDONED, case).await
}

async fn checked_in<T>(
    abandoned: &AbandonedScopes,
    case: impl Future<Output = Result<T, ProbeError>>,
) -> Result<T, ProbeError> {
    if CASE_CLEANUPS.try_with(|_| ()).is_ok() {
        let result = case.await;
        fence().await?;
        return result;
    }
    await_abandoned(abandoned).await?;
    let mut scope = CaseScope {
        receipts: Arc::default(),
        abandoned,
        finished: false,
    };
    let result = CASE_CLEANUPS
        .scope(scope.receipts.clone(), async {
            let result = case.await;
            finish(true).await?;
            result
        })
        .await;
    scope.finished = scope.receipts.lock().unwrap().iter().all(|receipt| {
        receipt
            .result
            .borrow()
            .is_some_and(|outcome| outcome.confirmed().is_ok())
    });
    result
}

/// 清理任务从资源创建起持有真实子进程或 serve 任务。前台只可在发出停机
/// 指令前登记身份或取交互端；取消/Drop 留下同一个清理任务独占全部句柄。
pub(super) struct CleanupHandle<T> {
    resources: Arc<Mutex<Option<T>>>,
    mode: watch::Sender<Mode>,
    receipt: CleanupReceipt,
}

struct ForceOnCancel<'a> {
    mode: &'a watch::Sender<Mode>,
    finished: bool,
}

impl Drop for ForceOnCancel<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.mode.send_replace(Mode::Forced);
        }
    }
}

impl<T: Send + 'static> CleanupHandle<T> {
    pub(super) fn spawn<F>(
        resources: T,
        cleanup: impl FnOnce(T, CleanupSignal) -> F + Send + 'static,
    ) -> Self
    where
        F: Future<Output = CleanupOutcome> + Send + 'static,
    {
        Self::spawn_on(resources, cleanup, &tokio::runtime::Handle::current())
    }

    pub(super) fn spawn_process<F>(
        resources: T,
        cleanup: impl FnOnce(T, CleanupSignal) -> F + Send + 'static,
    ) -> Self
    where
        F: Future<Output = CleanupOutcome> + Send + 'static,
    {
        Self::spawn_on(resources, cleanup, PROCESS_CLEANUP_RUNTIME.handle())
    }

    fn spawn_on<F>(
        resources: T,
        cleanup: impl FnOnce(T, CleanupSignal) -> F + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> Self
    where
        F: Future<Output = CleanupOutcome> + Send + 'static,
    {
        let resources = Arc::new(Mutex::new(Some(resources)));
        let (mode, mut mode_rx) = watch::channel(Mode::Running);
        let (result_tx, result) = watch::channel(None);
        let receipt = CleanupReceipt {
            mode: mode_rx.clone(),
            result,
        };
        let owner = Arc::clone(&resources);
        runtime.spawn(async move {
            let _ = mode_rx.wait_for(|state| *state != Mode::Running).await;
            let resources = owner
                .lock()
                .unwrap()
                .take()
                .expect("cleanup owns resources");
            let result = cleanup(resources, CleanupSignal(mode_rx)).await;
            result_tx.send_replace(Some(result));
        });
        let _ = CASE_CLEANUPS.try_with(|scope| scope.lock().unwrap().push(receipt.clone()));
        Self {
            resources,
            mode,
            receipt,
        }
    }

    pub(super) fn with_resources<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(self
            .resources
            .lock()
            .unwrap()
            .as_mut()
            .expect("resource is still running"))
    }

    pub(super) async fn finish(self, force: bool) -> Result<(), ProbeError> {
        self.stop(force).await
    }

    /// 共享前台所有者可等待同一回执；取消停机等待会请求强制收尾。
    pub(super) async fn stop(&self, force: bool) -> Result<(), ProbeError> {
        self.mode.send_if_modified(|mode| {
            let requested = if force { Mode::Forced } else { Mode::Graceful };
            if *mode == Mode::Forced || *mode == requested {
                return false;
            }
            *mode = requested;
            true
        });
        let mut guard = ForceOnCancel {
            mode: &self.mode,
            finished: false,
        };
        let mut receipt = self.receipt.clone();
        let result = tokio::time::timeout(RECEIPT_WINDOW, receipt.wait())
            .await
            .map_err(|_| ProbeError::ReclaimUnconfirmed)?;
        guard.finished = true;
        result
    }

    #[cfg(test)]
    pub(super) fn confirmation(&self) -> CleanupReceipt {
        self.receipt.clone()
    }
}

impl<T> Drop for CleanupHandle<T> {
    fn drop(&mut self) {
        self.mode.send_replace(Mode::Forced);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test(flavor = "current_thread")]
    async fn canceling_entire_scope_holds_next_case_until_receipt() {
        let (resource_started, started) = oneshot::channel();
        let (release_owner, release) = oneshot::channel();
        let run = tokio::spawn(checked(async move {
            let owner = CleanupHandle::spawn(release, |release, _| async move {
                release.await.unwrap();
                CleanupOutcome::Clean
            });
            resource_started.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(owner);
            Ok(())
        }));
        started.await.unwrap();
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        let mut next_case = Box::pin(checked(async { Ok("PASS") }));
        assert!(futures_util::poll!(next_case.as_mut()).is_pending());
        release_owner.send(()).unwrap();
        assert_eq!(next_case.await, Ok("PASS"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unconfirmed_reaper_blocks_later_scope_without_starting_it() {
        let isolated_abandoned = AbandonedScopes::default();
        let first = checked_in(&isolated_abandoned, async {
            let owner = CleanupHandle::spawn((), |_, _| async {
                CleanupOutcome::Unconfirmed(ProbeError::ReclaimUnconfirmed)
            });
            drop(owner);
            Ok("PASS")
        });
        assert_eq!(first.await, Err(ProbeError::ReclaimUnconfirmed));
        for _ in 0..2 {
            let next = checked_in::<()>(&isolated_abandoned, async {
                panic!("unconfirmed prior scope must block new qualification work");
            });
            assert_eq!(next.await, Err(ProbeError::ReclaimUnconfirmed));
        }
    }
}
