//! 项目维度 Git 身份探测、worktree 枚举与 URL 归一化的 Tauri 命令壳。
//! 进程内维护有界只读缓存（256 条、TTL 30s）与按路径单飞去重，避免重复起 `git` 子进程。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use kaya_core::git_project::{
    list_git_worktrees, normalize_git_repo_url, resolve_git_identity, GitDirIdentity,
    GitWorktreeEntry, NormalizedGitRepo,
};
use parking_lot::Mutex;
use tokio::sync::watch;

const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_TTL: Duration = Duration::from_secs(30);
pub const RESOLVE_BATCH_MAX: usize = 64;
const RESOLVE_CONCURRENCY: usize = 4;

#[derive(Clone)]
struct CachedIdentity {
    identity: GitDirIdentity,
    fetched_at: Instant,
}

struct InFlightEntry {
    /// 该在途探测获取槽位时的单调序号，用于保证 `force=true` 绝不复用早先发起的旧探测结果。
    started_seq: u64,
    rx: Arc<watch::Receiver<Option<GitDirIdentity>>>,
}

#[derive(Default)]
struct CacheInner {
    next_seq: u64,
    entries: HashMap<String, CachedIdentity>,
    /// 单飞状态采用 `watch::Receiver<Option<GitDirIdentity>>`：等待者在持锁期间克隆 receiver，
    /// 即使 owner 在等待者调用 `wait_for` 之前已完成并退出，共享状态仍保留结果，彻底消除丢失唤醒窗口。
    in_flight: HashMap<String, InFlightEntry>,
}

struct InFlightGuard {
    inner: Arc<Mutex<CacheInner>>,
    key: String,
    entry: Arc<watch::Receiver<Option<GitDirIdentity>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.lock();
        if guard
            .in_flight
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(&existing.rx, &self.entry))
        {
            guard.in_flight.remove(&self.key);
        }
    }
}

/// 跨命令与 watcher 后台异步解析共享的只读 Git 身份缓存。
#[derive(Clone, Default)]
pub struct GitProjectCacheState {
    inner: Arc<Mutex<CacheInner>>,
}

impl GitProjectCacheState {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn resolve_cached(&self, path: &str) -> GitDirIdentity {
        self.resolve_cached_force(path, false).await
    }

    pub async fn resolve_cached_force(&self, path: &str, force: bool) -> GitDirIdentity {
        self.resolve_cached_with(
            path,
            force,
            |p| async move { resolve_git_identity(&p).await },
        )
        .await
    }

    async fn resolve_cached_with<F, Fut>(
        &self,
        path: &str,
        force: bool,
        fetcher: F,
    ) -> GitDirIdentity
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = GitDirIdentity>,
    {
        self.resolve_cached_with_hook(path, force, fetcher, || async {})
            .await
    }

    async fn resolve_cached_with_hook<F, Fut, H, HFut>(
        &self,
        path: &str,
        force: bool,
        fetcher: F,
        before_wait: H,
    ) -> GitDirIdentity
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = GitDirIdentity>,
        H: Fn() -> HFut,
        HFut: Future<Output = ()>,
    {
        let key = path.trim().to_string();
        if key.is_empty() {
            return GitDirIdentity::Unavailable;
        }
        let mut min_started_seq: Option<u64> = None;
        loop {
            enum Slot {
                Cached(GitDirIdentity),
                Wait(watch::Receiver<Option<GitDirIdentity>>),
                /// 当前在途探测启动于本次 `force=true` 请求之前：等待其结束并放弃旧结果，
                /// 随后发起一次开始于本次请求之后的全新探测。
                WaitAndRetry(watch::Receiver<Option<GitDirIdentity>>),
                Owner(
                    watch::Sender<Option<GitDirIdentity>>,
                    Arc<watch::Receiver<Option<GitDirIdentity>>>,
                ),
            }

            let slot = {
                let mut guard = self.inner.lock();
                let req_seq = if force {
                    *min_started_seq.get_or_insert_with(|| {
                        guard.next_seq = guard.next_seq.saturating_add(1);
                        guard.next_seq
                    })
                } else {
                    0
                };
                let fresh = if !force {
                    guard.entries.get(&key).and_then(|cached| {
                        (cached.fetched_at.elapsed() < CACHE_TTL).then(|| cached.identity.clone())
                    })
                } else {
                    None
                };
                if let Some(identity) = fresh {
                    Slot::Cached(identity)
                } else if let Some(existing) = guard.in_flight.get(&key) {
                    if !force || existing.started_seq >= req_seq {
                        Slot::Wait((*existing.rx).clone())
                    } else {
                        Slot::WaitAndRetry((*existing.rx).clone())
                    }
                } else {
                    if force {
                        guard.entries.remove(&key);
                    }
                    guard.next_seq = guard.next_seq.saturating_add(1);
                    let started_seq = guard.next_seq;
                    let (tx, rx) = watch::channel(None);
                    let entry = Arc::new(rx);
                    guard.in_flight.insert(
                        key.clone(),
                        InFlightEntry {
                            started_seq,
                            rx: entry.clone(),
                        },
                    );
                    Slot::Owner(tx, entry)
                }
            };

            match slot {
                Slot::Cached(identity) => return identity,
                Slot::Wait(mut rx) => {
                    before_wait().await;
                    if let Ok(val) = rx.wait_for(|v| v.is_some()).await {
                        if let Some(identity) = val.clone() {
                            return identity;
                        }
                    }
                    // Owner 在发布结果前被取消或 panic：保留原 force / min_started_seq 并重试接管。
                    continue;
                }
                Slot::WaitAndRetry(mut rx) => {
                    before_wait().await;
                    let _ = rx.wait_for(|v| v.is_some()).await;
                    // 绝不采用开始于本次 force 请求之前的在途结果，等其释放槽位后发起新鲜探测。
                    continue;
                }
                Slot::Owner(tx, entry) => {
                    let _drop_guard = InFlightGuard {
                        inner: self.inner.clone(),
                        key: key.clone(),
                        entry: entry.clone(),
                    };
                    let identity = fetcher(key.clone()).await;
                    {
                        let mut guard = self.inner.lock();
                        if guard.entries.len() >= CACHE_MAX_ENTRIES
                            && !guard.entries.contains_key(&key)
                        {
                            if let Some(oldest_key) = guard
                                .entries
                                .iter()
                                .min_by_key(|(_, v)| v.fetched_at)
                                .map(|(k, _)| k.clone())
                            {
                                guard.entries.remove(&oldest_key);
                            }
                        }
                        guard.entries.insert(
                            key.clone(),
                            CachedIdentity {
                                identity: identity.clone(),
                                fetched_at: Instant::now(),
                            },
                        );
                        if guard
                            .in_flight
                            .get(&key)
                            .is_some_and(|existing| Arc::ptr_eq(&existing.rx, &entry))
                        {
                            guard.in_flight.remove(&key);
                        }
                    }
                    let _ = tx.send(Some(identity.clone()));
                    return identity;
                }
            }
        }
    }
}

pub(crate) async fn resolve_batch(
    paths: Vec<String>,
    force_refresh: bool,
    cache: &GitProjectCacheState,
) -> Result<HashMap<String, GitDirIdentity>, String> {
    resolve_batch_with(paths, force_refresh, cache, |p| async move {
        resolve_git_identity(&p).await
    })
    .await
}

async fn resolve_batch_with<F, Fut>(
    paths: Vec<String>,
    force_refresh: bool,
    cache: &GitProjectCacheState,
    fetcher: F,
) -> Result<HashMap<String, GitDirIdentity>, String>
where
    F: Fn(String) -> Fut + Clone,
    Fut: Future<Output = GitDirIdentity>,
{
    let mut by_trimmed: HashMap<String, Vec<String>> = HashMap::new();
    let mut unique_trimmed: Vec<String> = Vec::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let aliases = by_trimmed.entry(trimmed.to_string()).or_insert_with(|| {
            unique_trimmed.push(trimmed.to_string());
            Vec::new()
        });
        if !aliases.contains(&raw) {
            aliases.push(raw);
        }
    }
    if unique_trimmed.len() > RESOLVE_BATCH_MAX {
        return Err("git_project_batch_too_large".to_string());
    }
    let cache_handle = cache.clone();
    let results: Vec<(String, GitDirIdentity)> = stream::iter(unique_trimmed)
        .map(|trimmed| {
            let cache_handle = cache_handle.clone();
            let fetcher = fetcher.clone();
            async move {
                let identity = cache_handle
                    .resolve_cached_with(&trimmed, force_refresh, fetcher)
                    .await;
                (trimmed, identity)
            }
        })
        .buffer_unordered(RESOLVE_CONCURRENCY)
        .collect()
        .await;
    let mut out = HashMap::new();
    for (trimmed, identity) in results {
        if let Some(aliases) = by_trimmed.remove(&trimmed) {
            for raw in aliases {
                out.insert(raw, identity.clone());
            }
        }
    }
    Ok(out)
}

#[tauri::command]
pub async fn git_project_resolve(
    paths: Vec<String>,
    force: Option<bool>,
    cache: tauri::State<'_, GitProjectCacheState>,
) -> Result<HashMap<String, GitDirIdentity>, String> {
    resolve_batch(paths, force.unwrap_or(false), cache.inner()).await
}

#[tauri::command]
pub async fn git_project_worktrees(path: String) -> Result<Vec<GitWorktreeEntry>, String> {
    if path.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(list_git_worktrees(&path).await)
}

#[tauri::command]
pub async fn git_project_normalize_url(raw: String) -> Result<NormalizedGitRepo, String> {
    normalize_git_repo_url(&raw, true).ok_or_else(|| "invalid_git_repo_url".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn cache_deduplicates_concurrent_single_flight_and_reuses_within_ttl() {
        let cache = GitProjectCacheState::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Notify::new());

        let c1 = cache.clone();
        let calls1 = calls.clone();
        let b1 = barrier.clone();
        let t1 = tokio::spawn(async move {
            c1.resolve_cached_with("/work/kaya", false, move |_p| {
                let calls1 = calls1.clone();
                let b1 = b1.clone();
                async move {
                    calls1.fetch_add(1, Ordering::SeqCst);
                    b1.notified().await;
                    GitDirIdentity::Directory {
                        canonical_dir: "/work/kaya".into(),
                    }
                }
            })
            .await
        });

        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(15)).await;

        let c2 = cache.clone();
        let calls2 = calls.clone();
        let t2 = tokio::spawn(async move {
            c2.resolve_cached_with("/work/kaya", false, move |_p| {
                let calls2 = calls2.clone();
                async move {
                    calls2.fetch_add(1, Ordering::SeqCst);
                    GitDirIdentity::Unavailable
                }
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        barrier.notify_waiters();

        let (r1, r2) = tokio::join!(t1, t2);
        assert_eq!(
            r1.unwrap(),
            GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            }
        );
        assert_eq!(
            r2.unwrap(),
            GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "单飞必须合并并发探测");

        // TTL 内再次查询直接命中缓存
        let r3 = cache
            .resolve_cached_with("/work/kaya", false, |_| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    GitDirIdentity::Unavailable
                }
            })
            .await;
        assert_eq!(
            r3,
            GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // force=true 必须穿透 30s TTL 刷新缓存（用于切分支后窗口聚焦/重开侧栏）
        let r4 = cache
            .resolve_cached_with("/work/kaya", true, |_| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    GitDirIdentity::LocalGit {
                        top_level: "/work/kaya".into(),
                        canonical_dir: Some("/work/kaya".into()),
                        branch: Some("feat/next".into()),
                    }
                }
            })
            .await;
        assert_eq!(
            r4,
            GitDirIdentity::LocalGit {
                top_level: "/work/kaya".into(),
                canonical_dir: Some("/work/kaya".into()),
                branch: Some("feat/next".into()),
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn single_flight_waiter_never_loses_wakeup_when_owner_finishes_before_wait_poll() {
        let cache = GitProjectCacheState::new();
        let owner_entered = Arc::new(Notify::new());
        let allow_owner_finish = Arc::new(Notify::new());
        let owner_finished = Arc::new(Notify::new());

        let c1 = cache.clone();
        let oe = owner_entered.clone();
        let aof = allow_owner_finish.clone();
        let of = owner_finished.clone();
        let owner = tokio::spawn(async move {
            let res = c1
                .resolve_cached_with("/work/race", false, move |_p| {
                    let oe = oe.clone();
                    let aof = aof.clone();
                    async move {
                        oe.notify_one();
                        aof.notified().await;
                        GitDirIdentity::Directory {
                            canonical_dir: "/work/race".into(),
                        }
                    }
                })
                .await;
            of.notify_one();
            res
        });

        owner_entered.notified().await;

        // 确定性复现原丢失唤醒窗口：waiter 释放缓存锁拿到 receiver 后、调用 wait_for 前，
        // 放行 owner 完整跑完并 drop Sender；waiter 必须立即拿到结果，不得挂起。
        let c2 = cache.clone();
        let aof2 = allow_owner_finish.clone();
        let of2 = owner_finished.clone();
        let waiter_res = tokio::time::timeout(
            Duration::from_millis(500),
            c2.resolve_cached_with_hook(
                "/work/race",
                false,
                |_| async { GitDirIdentity::Unavailable },
                move || {
                    let aof2 = aof2.clone();
                    let of2 = of2.clone();
                    async move {
                        aof2.notify_one();
                        of2.notified().await;
                    }
                },
            ),
        )
        .await
        .expect("waiter must not hang when owner completes before wait_for");

        assert_eq!(
            waiter_res,
            GitDirIdentity::Directory {
                canonical_dir: "/work/race".into()
            }
        );
        assert_eq!(
            owner.await.unwrap(),
            GitDirIdentity::Directory {
                canonical_dir: "/work/race".into()
            }
        );
    }

    #[tokio::test]
    async fn single_flight_cancelled_owner_releases_waiter_to_take_over() {
        let cache = GitProjectCacheState::new();
        let owner_entered = Arc::new(Notify::new());
        let never = Arc::new(Notify::new());

        let c1 = cache.clone();
        let oe = owner_entered.clone();
        let n1 = never.clone();
        let owner = tokio::spawn(async move {
            c1.resolve_cached_with("/work/cancel", false, move |_p| {
                let oe = oe.clone();
                let n1 = n1.clone();
                async move {
                    oe.notify_one();
                    n1.notified().await;
                    GitDirIdentity::Unavailable
                }
            })
            .await
        });

        owner_entered.notified().await;

        let c2 = cache.clone();
        let waiter = tokio::spawn(async move {
            c2.resolve_cached_with("/work/cancel", false, |_p| async {
                GitDirIdentity::Directory {
                    canonical_dir: "/work/cancel".into(),
                }
            })
            .await
        });

        tokio::time::sleep(Duration::from_millis(15)).await;
        owner.abort();
        let _ = owner.await;

        let res = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("waiter must wake after owner abort")
            .unwrap();
        assert_eq!(
            res,
            GitDirIdentity::Directory {
                canonical_dir: "/work/cancel".into()
            }
        );
    }

    #[tokio::test]
    async fn resolve_batch_rejects_over_64_unique_paths() {
        let cache = GitProjectCacheState::new();
        let over: Vec<String> = (0..65).map(|i| format!("/nonexistent/p-{i}")).collect();
        let err = resolve_batch(over, false, &cache).await.unwrap_err();
        assert_eq!(err, "git_project_batch_too_large");

        // 含重复项但去重后不超过 64 条应正常受理
        let mut deduped: Vec<String> = (0..4).map(|i| format!("/nonexistent/ok-{i}")).collect();
        for _ in 0..70 {
            deduped.push("/nonexistent/ok-0".into());
        }
        let ok = resolve_batch(deduped, false, &cache).await.unwrap();
        assert_eq!(ok.len(), 4);
    }

    #[tokio::test]
    async fn normalize_url_command_accepts_valid_and_rejects_invalid() {
        let ok = git_project_normalize_url("git@github.com:Yunhou/Kaya.git".into())
            .await
            .unwrap();
        assert_eq!(ok.repo_key, "github.com/yunhou/kaya");
        assert_eq!(ok.repo_name, "kaya");
        assert_eq!(ok.display_url, "https://github.com/yunhou/kaya");

        let shorthand = git_project_normalize_url("yunhou/kaya".into())
            .await
            .unwrap();
        assert_eq!(shorthand.repo_key, "github.com/yunhou/kaya");

        let err = git_project_normalize_url("/local/path".into())
            .await
            .unwrap_err();
        assert_eq!(err, "invalid_git_repo_url");
    }

    #[tokio::test]
    async fn force_resolve_waits_for_older_in_flight_and_reprobes_after_remote_change() {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("switch-remote");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/org/old-repo.git",
        ]);

        let repo_path = repo.to_str().unwrap().to_string();
        let cache = GitProjectCacheState::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let old_probed = Arc::new(Notify::new());
        let release_old = Arc::new(Notify::new());
        let force_waiting = Arc::new(Notify::new());

        // 1) 后台非强制探测开始并已读到旧 remote（old-repo），但在返回/入缓存前停在屏障处。
        let c1 = cache.clone();
        let p1 = repo_path.clone();
        let calls1 = calls.clone();
        let old_probed1 = old_probed.clone();
        let release_old1 = release_old.clone();
        let old_task = tokio::spawn(async move {
            c1.resolve_cached_with(&p1, false, move |p| {
                let calls1 = calls1.clone();
                let old_probed1 = old_probed1.clone();
                let release_old1 = release_old1.clone();
                async move {
                    calls1.fetch_add(1, Ordering::SeqCst);
                    let id = resolve_git_identity(&p).await;
                    old_probed1.notify_one();
                    release_old1.notified().await;
                    id
                }
            })
            .await
        });

        old_probed.notified().await;

        // 2) 在旧探测仍处于 in-flight 时，真实仓库的 remote 被改成了 new-repo。
        run_git(&[
            "remote",
            "set-url",
            "origin",
            "https://github.com/org/new-repo.git",
        ]);

        // 3) 发起 force=true 校验：必须等待旧在途结束后重新探测，绝不能采用 old-repo。
        let c2 = cache.clone();
        let p2 = repo_path.clone();
        let calls2 = calls.clone();
        let force_waiting2 = force_waiting.clone();
        let force_task = tokio::spawn(async move {
            c2.resolve_cached_with_hook(
                &p2,
                true,
                move |p| {
                    let calls2 = calls2.clone();
                    async move {
                        calls2.fetch_add(1, Ordering::SeqCst);
                        resolve_git_identity(&p).await
                    }
                },
                move || {
                    let force_waiting2 = force_waiting2.clone();
                    async move {
                        force_waiting2.notify_one();
                    }
                },
            )
            .await
        });

        force_waiting.notified().await;
        release_old.notify_one();

        let (old_id, force_id) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(old_task, force_task)
        })
        .await
        .expect("both tasks must finish without hanging");
        let old_id = old_id.unwrap();
        let force_id = force_id.unwrap();

        match old_id {
            GitDirIdentity::GitRepo { repo_key, .. } => {
                assert_eq!(repo_key, "github.com/org/old-repo");
            }
            other => panic!("expected old GitRepo, got {other:?}"),
        }
        match force_id {
            GitDirIdentity::GitRepo { repo_key, .. } => {
                assert_eq!(
                    repo_key, "github.com/org/new-repo",
                    "force=true 必须返回变更后的新 remote，不得复用早先在途旧结果"
                );
            }
            other => panic!("expected fresh GitRepo, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 后续普通缓存读取也应看到最新写入的 new-repo，且不再额外探测。
        let cached = cache
            .resolve_cached_with(&repo_path, false, |_| async {
                panic!("cached fresh result should not trigger a 3rd probe");
            })
            .await;
        match cached {
            GitDirIdentity::GitRepo { repo_key, .. } => {
                assert_eq!(repo_key, "github.com/org/new-repo");
            }
            other => panic!("expected cached new GitRepo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrent_force_waiters_coalesce_only_onto_probe_started_after_arrival() {
        let cache = GitProjectCacheState::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_entered = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let force_a_waiting = Arc::new(Notify::new());
        let force_b_waiting = Arc::new(Notify::new());
        let second_entered = Arc::new(Notify::new());
        let release_second = Arc::new(Notify::new());

        let c0 = cache.clone();
        let calls0 = calls.clone();
        let fe = first_entered.clone();
        let rf = release_first.clone();
        let old_owner = tokio::spawn(async move {
            c0.resolve_cached_with("/work/coalesce", false, move |_| {
                let calls0 = calls0.clone();
                let fe = fe.clone();
                let rf = rf.clone();
                async move {
                    calls0.fetch_add(1, Ordering::SeqCst);
                    fe.notify_one();
                    rf.notified().await;
                    GitDirIdentity::Directory {
                        canonical_dir: "/work/v1".into(),
                    }
                }
            })
            .await
        });

        first_entered.notified().await;

        let make_fresh_fetcher =
            |calls: Arc<AtomicUsize>, second_entered: Arc<Notify>, release_second: Arc<Notify>| {
                move |_: String| {
                    let calls = calls.clone();
                    let second_entered = second_entered.clone();
                    let release_second = release_second.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 2 {
                            second_entered.notify_one();
                            release_second.notified().await;
                        }
                        GitDirIdentity::Directory {
                            canonical_dir: format!("/work/v{n}"),
                        }
                    }
                }
            };

        // force_a 与 force_b 均在旧探测在途期间到达：旧探测结束后两者应合并共享第 2 次新鲜探测。
        let ab_wait_calls = Arc::new(AtomicUsize::new(0));
        let ab_coalesced_waiting = Arc::new(Notify::new());
        let c1 = cache.clone();
        let fa_wait = force_a_waiting.clone();
        let ab_cnt1 = ab_wait_calls.clone();
        let ab_coal1 = ab_coalesced_waiting.clone();
        let f1 = make_fresh_fetcher(
            calls.clone(),
            second_entered.clone(),
            release_second.clone(),
        );
        let force_a = tokio::spawn(async move {
            c1.resolve_cached_with_hook("/work/coalesce", true, f1, move || {
                let fa_wait = fa_wait.clone();
                let ab_cnt1 = ab_cnt1.clone();
                let ab_coal1 = ab_coal1.clone();
                async move {
                    let prev = ab_cnt1.fetch_add(1, Ordering::SeqCst);
                    fa_wait.notify_one();
                    if prev == 2 {
                        ab_coal1.notify_one();
                    }
                }
            })
            .await
        });

        let c2 = cache.clone();
        let fb_wait = force_b_waiting.clone();
        let ab_cnt2 = ab_wait_calls.clone();
        let ab_coal2 = ab_coalesced_waiting.clone();
        let f2 = make_fresh_fetcher(
            calls.clone(),
            second_entered.clone(),
            release_second.clone(),
        );
        let force_b = tokio::spawn(async move {
            c2.resolve_cached_with_hook("/work/coalesce", true, f2, move || {
                let fb_wait = fb_wait.clone();
                let ab_cnt2 = ab_cnt2.clone();
                let ab_coal2 = ab_coal2.clone();
                async move {
                    let prev = ab_cnt2.fetch_add(1, Ordering::SeqCst);
                    fb_wait.notify_one();
                    if prev == 2 {
                        ab_coal2.notify_one();
                    }
                }
            })
            .await
        });

        force_a_waiting.notified().await;
        force_b_waiting.notified().await;
        release_first.notify_one();
        let _ = old_owner.await.unwrap();

        // 等第 2 次新鲜探测真正启动且另一个先到 force 等待者也已挂入其 Slot::Wait 后，
        // 再到达 force_c：其 min_started_seq > 第 2 次探测序号，必须独立发起第 3 次探测。
        second_entered.notified().await;
        ab_coalesced_waiting.notified().await;
        let force_c_waiting = Arc::new(Notify::new());
        let c3 = cache.clone();
        let fc_wait = force_c_waiting.clone();
        let f3 = make_fresh_fetcher(
            calls.clone(),
            second_entered.clone(),
            release_second.clone(),
        );
        let force_c = tokio::spawn(async move {
            c3.resolve_cached_with_hook("/work/coalesce", true, f3, move || {
                let fc_wait = fc_wait.clone();
                async move {
                    fc_wait.notify_one();
                }
            })
            .await
        });

        force_c_waiting.notified().await;
        release_second.notify_one();

        let (ra, rb, rc) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(force_a, force_b, force_c)
        })
        .await
        .expect("all force waiters must complete");

        let expected_v2 = GitDirIdentity::Directory {
            canonical_dir: "/work/v2".into(),
        };
        let expected_v3 = GitDirIdentity::Directory {
            canonical_dir: "/work/v3".into(),
        };
        assert_eq!(ra.unwrap(), expected_v2);
        assert_eq!(rb.unwrap(), expected_v2);
        assert_eq!(rc.unwrap(), expected_v3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn resolve_batch_deduplicates_by_trimmed_path_and_preserves_keys() {
        let cache = GitProjectCacheState::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut batch = vec![
            "/work/kaya".to_string(),
            " /work/kaya ".to_string(),
            "\t/work/kaya\n".to_string(),
            "   ".to_string(),
        ];
        for i in 1..RESOLVE_BATCH_MAX {
            batch.push(format!("/work/p-{i}"));
            batch.push(format!(" /work/p-{i} "));
        }
        let result = resolve_batch_with(batch, false, &cache, {
            let calls = calls.clone();
            move |trimmed| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    GitDirIdentity::Directory {
                        canonical_dir: trimmed,
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), RESOLVE_BATCH_MAX);
        assert_eq!(
            result.get("/work/kaya"),
            Some(&GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            })
        );
        assert_eq!(
            result.get(" /work/kaya "),
            Some(&GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            })
        );
        assert_eq!(
            result.get("\t/work/kaya\n"),
            Some(&GitDirIdentity::Directory {
                canonical_dir: "/work/kaya".into()
            })
        );
        assert!(!result.contains_key("   "));
    }
}
