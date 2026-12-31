//! 项目与能力缓存的发布边界；锁只保护短状态更新，不跨 await。
use std::sync::Arc;

use parking_lot::RwLock;

#[derive(Clone, Default)]
pub(crate) struct ProjectionVersion(Arc<RwLock<State>>);

struct State {
    revision: u64,
    in_flight: u64,
    poisoned: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            revision: 1,
            in_flight: 0,
            poisoned: false,
        }
    }
}

impl State {
    fn advance(&mut self) {
        match self
            .revision
            .checked_add(1)
            .filter(|next| *next != u64::MAX)
        {
            Some(next) => self.revision = next,
            None => self.poisoned = true,
        }
    }
}

pub(crate) struct ProjectionPublication {
    version: ProjectionVersion,
    unfinished: bool,
}

#[derive(Clone)]
pub(crate) struct ProjectionTicket {
    version: ProjectionVersion,
    revision: u64,
}

impl ProjectionVersion {
    pub(crate) fn begin(&self) -> ProjectionPublication {
        let mut state = self.0.write();
        state.advance();
        match state.in_flight.checked_add(1) {
            Some(count) => state.in_flight = count,
            None => state.poisoned = true,
        }
        ProjectionPublication {
            version: self.clone(),
            unfinished: false,
        }
    }

    /// actor 中已发送的命令不随 future 取消；未完成 Drop 必须永久关票。
    pub(crate) fn begin_async(&self) -> ProjectionPublication {
        let mut publication = self.begin();
        publication.unfinished = true;
        publication
    }

    pub(crate) fn capture(&self) -> Option<ProjectionTicket> {
        let state = self.0.try_read()?;
        (!state.poisoned && state.in_flight == 0).then(|| ProjectionTicket {
            version: self.clone(),
            revision: state.revision,
        })
    }
}

impl ProjectionPublication {
    pub(crate) fn finish(mut self) {
        self.unfinished = false;
    }
}

impl ProjectionTicket {
    /// 最终 OS 写尾部不得等待发布锁，争用也按本次许可失效处理。
    pub(crate) fn is_current(&self) -> bool {
        self.with_current(|| ()).is_some()
    }

    pub(crate) fn with_current<T>(&self, publish: impl FnOnce() -> T) -> Option<T> {
        let state = self.version.0.try_read()?;
        if state.poisoned || state.in_flight != 0 || state.revision != self.revision {
            return None;
        }
        Some(publish())
    }

    /// 按去重与指针序原子持有多张项目票对应 `ProjectionVersion` 读锁并复核全票未过期。
    /// 同一个 `ProjectRegistry` 的多张票（如跨项目移域 `Project(A) -> Project(B)`）仅取一次读锁，
    /// 避免重复 `try_read` 在写者排队时误失败，同时跨多个版本对象也保持无环锁序。
    pub(crate) fn with_all_current<T>(tickets: &[&Self], publish: impl FnOnce() -> T) -> Option<T> {
        if tickets.is_empty() {
            return Some(publish());
        }
        let mut unique_indices: Vec<usize> = Vec::with_capacity(tickets.len());
        for (idx, ticket) in tickets.iter().enumerate() {
            let ptr = Arc::as_ptr(&ticket.version.0) as usize;
            if let Some(&first_idx) = unique_indices
                .iter()
                .find(|&&i| Arc::as_ptr(&tickets[i].version.0) as usize == ptr)
            {
                if tickets[first_idx].revision != ticket.revision {
                    return None;
                }
                continue;
            }
            unique_indices.push(idx);
        }
        unique_indices.sort_unstable_by_key(|&i| Arc::as_ptr(&tickets[i].version.0) as usize);
        let mut guards = Vec::with_capacity(unique_indices.len());
        for (_pos, idx) in unique_indices.into_iter().enumerate() {
            let ticket = tickets[idx];
            let state = ticket.version.0.try_read()?;
            if state.poisoned || state.in_flight != 0 || state.revision != ticket.revision {
                return None;
            }
            guards.push(state);
            #[cfg(test)]
            if _pos == 0 {
                invoke_after_first_guard_hook();
            }
        }
        let out = publish();
        drop(guards);
        Some(out)
    }
}

#[cfg(test)]
std::thread_local! {
    static AFTER_FIRST_GUARD_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn invoke_after_first_guard_hook() {
    let hook = AFTER_FIRST_GUARD_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook();
    }
}

impl Drop for ProjectionPublication {
    fn drop(&mut self) {
        let mut state = self.version.0.write();
        state.advance();
        match state.in_flight.checked_sub(1) {
            Some(count) => state.in_flight = count,
            None => state.poisoned = true,
        }
        state.poisoned |= self.unfinished || std::thread::panicking();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_publications_reject_old_and_intermediate_tickets() {
        let version = ProjectionVersion::default();
        let old = version.capture().unwrap();
        let first = version.begin();
        let second = version.begin();
        assert!(!old.is_current());
        assert!(version.capture().is_none());
        drop(first);
        assert!(version.capture().is_none());
        drop(second);
        assert!(version.capture().unwrap().is_current());
        assert!(!old.is_current());
    }

    #[test]
    fn failed_publication_and_aba_never_revive_an_old_ticket() {
        let version = ProjectionVersion::default();
        let old = version.capture().unwrap();
        let failed = || -> Result<(), ()> {
            let _publication = version.begin();
            Err(())
        };
        assert!(failed().is_err());
        assert!(!old.is_current());
        let before_aba = version.capture().unwrap();
        let mut value = "allowed";
        for next in ["revoked", "allowed"] {
            let _publication = version.begin();
            value = next;
        }
        assert_eq!(value, "allowed");
        assert!(!before_aba.is_current());
        assert!(version.capture().unwrap().is_current());
    }

    #[test]
    fn final_ticket_check_does_not_wait_for_publication_lock() {
        let version = ProjectionVersion::default();
        let ticket = version.capture().unwrap();
        let _lock = version.0.write();
        assert!(!ticket.is_current());
        assert!(version.capture().is_none());
    }

    #[test]
    fn revision_and_in_flight_overflow_permanently_fail_closed() {
        let version = ProjectionVersion::default();
        version.0.write().revision = u64::MAX - 1;
        let old = version.capture().unwrap();
        drop(version.begin());
        assert!(!old.is_current());
        assert!(version.capture().is_none());
        drop(version.begin());
        assert!(version.capture().is_none());
        let other = ProjectionVersion::default();
        other.0.write().in_flight = u64::MAX;
        drop(other.begin());
        assert!(other.0.read().poisoned);
        assert!(other.capture().is_none());
    }

    #[test]
    fn panicked_cache_publication_cannot_issue_fresh_tickets() {
        let version = ProjectionVersion::default();
        let old = version.capture().unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _publication = version.begin();
            panic!("unfinished cache publication");
        }));
        assert!(panic.is_err());
        assert!(!old.is_current());
        assert!(version.capture().is_none());
    }

    #[test]
    fn unfinished_async_publication_cannot_expose_late_actor_writes() {
        let version = ProjectionVersion::default();
        let old = version.capture().unwrap();
        drop(version.begin_async());
        assert!(!old.is_current());
        assert!(version.capture().is_none());
        let completed = ProjectionVersion::default();
        completed.begin_async().finish();
        assert!(completed.capture().unwrap().is_current());
    }

    #[test]
    fn with_all_current_rejects_conflicting_revisions_for_same_version() {
        let version = ProjectionVersion::default();
        let old = version.capture().unwrap();
        drop(version.begin());
        let current = version.capture().unwrap();
        let mut called = false;
        assert!(ProjectionTicket::with_all_current(&[&old, &current], || {
            called = true;
        })
        .is_none());
        assert!(ProjectionTicket::with_all_current(&[&current, &old], || {
            called = true;
        })
        .is_none());
        assert!(!called);
        assert!(version.0.try_write().is_some());
    }

    #[test]
    fn with_all_current_reverse_pointer_order_mid_loop_failure_releases_earlier_locks() {
        let a = ProjectionVersion::default();
        let b = ProjectionVersion::default();
        let (low, high) = if (Arc::as_ptr(&a.0) as usize) < (Arc::as_ptr(&b.0) as usize) {
            (a, b)
        } else {
            (b, a)
        };
        let t_low = low.capture().unwrap();
        let t_high = high.capture().unwrap();

        // 1) 高地址版本过期：反向传参 `[&t_high, &t_low]` 按指针序先锁 `low`，在 `high` 失败后必须释放 `low` 读锁。
        drop(high.begin());
        let mut called = false;
        assert!(ProjectionTicket::with_all_current(&[&t_high, &t_low], || {
            called = true;
        })
        .is_none());
        assert!(!called);
        assert!(
            low.0.try_write().is_some(),
            "low read lock must be released on stale high"
        );
        assert!(high.0.try_write().is_some());

        // 2) 高地址版本被写锁占用：`try_read()` 失败时同样必须释放先取得的 `low` 读锁。
        let t_high_fresh = high.capture().unwrap();
        let _high_write = high.0.write();
        assert!(
            ProjectionTicket::with_all_current(&[&t_high_fresh, &t_low], || {
                called = true;
            })
            .is_none()
        );
        assert!(!called);
        assert!(
            low.0.try_write().is_some(),
            "low read lock must be released when high try_read fails"
        );
    }

    #[test]
    fn with_all_current_deduplicates_tickets_with_queued_writer() {
        struct HookReset;
        impl Drop for HookReset {
            fn drop(&mut self) {
                AFTER_FIRST_GUARD_HOOK.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            }
        }

        let v_a = ProjectionVersion::default();
        let v_b = ProjectionVersion::default();
        // 按实际 Arc 指针序确定 `version` 为首锁、`other` 为次锁，确保 hook 在持有 `version` 读锁后、
        // 迭代 `other` 前触发（若未去重，后续再次 try_read(version) 会因排队写者失败）。
        let (version, other) = if (Arc::as_ptr(&v_a.0) as usize) < (Arc::as_ptr(&v_b.0) as usize) {
            (v_a, v_b)
        } else {
            (v_b, v_a)
        };
        let t1 = version.capture().unwrap();
        let t2 = version.capture().unwrap();
        let t_other = other.capture().unwrap();

        let (queued_tx, queued_rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let writer_version = version.clone();
        let hook_version = version.clone();
        let writer_handle = Arc::new(parking_lot::Mutex::new(None));
        let hook_handle = Arc::clone(&writer_handle);
        let hook_entered_tx = entered_tx;
        let hook_queued_tx = queued_tx;
        let hook_queued_rx = Arc::new(parking_lot::Mutex::new(Some(queued_rx)));
        let hook_queued_rx_c = Arc::clone(&hook_queued_rx);

        let _reset = HookReset;
        AFTER_FIRST_GUARD_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let entered_tx = hook_entered_tx.clone();
                let queued_tx = hook_queued_tx.clone();
                let writer_version = writer_version.clone();
                let handle = std::thread::spawn(move || {
                    entered_tx.send(()).unwrap();
                    let _w = writer_version.0.write();
                    queued_tx.send(()).unwrap();
                });
                entered_rx.recv().unwrap();
                // 等待写者进入 parking_lot 排队态（try_read 被写者排队门控返回 None）。
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while hook_version.0.try_read().is_some() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "writer must enter queued state while first read guard is held"
                    );
                    std::thread::yield_now();
                }
                assert!(
                    hook_queued_rx_c
                        .lock()
                        .as_ref()
                        .unwrap()
                        .try_recv()
                        .is_err(),
                    "queued writer must wait for single read lock release"
                );
                *hook_handle.lock() = Some(handle);
            }));
        });

        let res = ProjectionTicket::with_all_current(&[&t1, &t_other, &t2], || 42);

        assert_eq!(res, Some(42));
        let queued_rx = hook_queued_rx.lock().take().unwrap();
        queued_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("queued writer must acquire write lock once read guard drops");
        writer_handle.lock().take().unwrap().join().unwrap();
        assert!(version.0.try_write().is_some());
        assert!(other.0.try_write().is_some());
    }

    #[test]
    fn with_all_current_handles_empty_slice_and_releases_locks_on_panic_unwind() {
        assert_eq!(ProjectionTicket::with_all_current(&[], || 77), Some(77));

        let v1 = ProjectionVersion::default();
        let v2 = ProjectionVersion::default();
        let t1 = v1.capture().unwrap();
        let t2 = v2.capture().unwrap();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ProjectionTicket::with_all_current(&[&t1, &t2], || {
                panic!("simulated panic while holding projection locks");
            })
        }));
        assert!(res.is_err());
        assert!(v1.0.try_write().is_some(), "v1 read lock leaked on unwind");
        assert!(v2.0.try_write().is_some(), "v2 read lock leaked on unwind");
    }
}
