//! 按需构建并发布 KMP failure 块；任何资源不足均交由调用方精确回退。
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};

pub(super) const FAILURE_BLOCK_SIZE: usize = 256;
const BLOCK_SIZE: usize = FAILURE_BLOCK_SIZE;

struct BudgetInner {
    used: AtomicUsize,
    limit: usize,
}

pub(super) struct FailureBudget(Arc<BudgetInner>);

impl FailureBudget {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self(Arc::new(BudgetInner {
            used: AtomicUsize::new(0),
            limit: max_bytes,
        }))
    }

    fn reserve(&self, bytes: usize) -> Option<()> {
        self.0
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.0.limit)
            })
            .ok()?;
        Some(())
    }

    fn release(&self, bytes: usize) {
        self.0.used.fetch_sub(bytes, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(super) fn used(&self) -> usize {
        self.0.used.load(Ordering::Acquire)
    }
}

enum FailureBlock {
    Constant(u32),
    Period(u32),
    Dense(Box<[u32; BLOCK_SIZE]>),
}

struct Cursor {
    next: usize,
    published: usize,
    matched: usize,
    // 一次位置计算可因工作预算中断，恢复时继续其失败链。
    pending: bool,
    scratch: [u32; BLOCK_SIZE],
}

pub(super) struct FailureTable {
    blocks: Vec<OnceLock<FailureBlock>>,
    stem_len: usize,
    cursor: Mutex<Cursor>,
    budget: Arc<BudgetInner>,
    charged: AtomicUsize,
}

impl FailureTable {
    pub(super) fn new(stem_len: usize, budget: &FailureBudget) -> Option<Self> {
        if stem_len == 0 || stem_len > u32::MAX as usize {
            return None;
        }
        let count = stem_len.checked_add(BLOCK_SIZE - 1)? / BLOCK_SIZE;
        let slot_size = std::mem::size_of::<OnceLock<FailureBlock>>();
        let requested = count
            .checked_mul(slot_size)?
            .checked_add(std::mem::size_of::<Self>())?;
        budget.reserve(requested)?;
        let mut blocks = Vec::new();
        if blocks.try_reserve_exact(count).is_err() {
            budget.release(requested);
            return None;
        }
        let Some(bytes) = blocks
            .capacity()
            .checked_mul(slot_size)
            .and_then(|size| size.checked_add(std::mem::size_of::<Self>()))
        else {
            budget.release(requested);
            return None;
        };
        let Some(extra) = bytes.checked_sub(requested) else {
            budget.release(requested);
            return None;
        };
        if budget.reserve(extra).is_none() {
            budget.release(requested);
            return None;
        }
        blocks.resize_with(count, OnceLock::new);
        Some(Self {
            blocks,
            stem_len,
            cursor: Mutex::new(Cursor {
                next: 0,
                published: 0,
                matched: 0,
                pending: false,
                scratch: [0; BLOCK_SIZE],
            }),
            budget: Arc::clone(&budget.0),
            charged: AtomicUsize::new(bytes),
        })
    }

    /// 仅构建小于 depth 的位置；每一步均从 work 扣费，锁忙时直接失败。
    pub(super) fn ensure(
        &self,
        stem: &[u8],
        depth: usize,
        budget: &FailureBudget,
        work: &mut usize,
    ) -> Option<()> {
        if stem.len() != self.stem_len
            || depth > self.stem_len
            || !Arc::ptr_eq(&self.budget, &budget.0)
        {
            return None;
        }
        if depth == 0 || self.blocks[(depth - 1) / BLOCK_SIZE].get().is_some() {
            return Some(());
        }
        let mut cursor = self.cursor.try_lock().ok()?;
        if cursor.next >= depth {
            return Some(());
        }
        loop {
            let block_start = cursor.published * BLOCK_SIZE;
            let block_end = block_start.saturating_add(BLOCK_SIZE).min(self.stem_len);
            while cursor.next < block_end && cursor.next < depth {
                if !cursor.pending {
                    *work = work.checked_sub(1)?;
                    cursor.pending = true;
                }
                let pos = cursor.next;
                if pos > 0 {
                    while cursor.matched > 0 && stem[cursor.matched] != stem[pos] {
                        *work = work.checked_sub(1)?;
                        let index = cursor.matched - 1;
                        cursor.matched = if index >= block_start {
                            cursor.scratch[index - block_start]
                        } else {
                            self.get_published(index)?
                        } as usize;
                    }
                    if stem[cursor.matched] == stem[pos] {
                        cursor.matched += 1;
                    }
                }
                cursor.scratch[pos - block_start] = cursor.matched as u32;
                cursor.next += 1;
                cursor.pending = false;
            }
            if cursor.next < block_end {
                return Some(());
            }
            // 块分类也受工作预算限制；失败时保留 scratch 以便续建。
            let length = block_end - block_start;
            *work = work.checked_sub(length)?;
            let values = &cursor.scratch[..length];
            let period = block_start + 1 - values[0] as usize;
            let mut constant = true;
            let mut periodic = true;
            for (i, &value) in values.iter().enumerate() {
                constant &= value == values[0];
                periodic &= block_start + i + 1 - value as usize == period;
            }
            let block = if constant {
                FailureBlock::Constant(values[0])
            } else if periodic {
                FailureBlock::Period(period as u32)
            } else {
                let requested = BLOCK_SIZE.checked_mul(std::mem::size_of::<u32>())?;
                budget.reserve(requested)?;
                let mut dense = Vec::new();
                if dense.try_reserve_exact(BLOCK_SIZE).is_err() {
                    budget.release(requested);
                    return None;
                }
                let actual = match dense.capacity().checked_mul(std::mem::size_of::<u32>()) {
                    Some(actual) => actual,
                    None => {
                        budget.release(requested);
                        return None;
                    }
                };
                let extra = actual.checked_sub(requested)?;
                if budget.reserve(extra).is_none() {
                    budget.release(requested);
                    return None;
                }
                dense.extend_from_slice(&cursor.scratch);
                let Ok(array): Result<Box<[u32; BLOCK_SIZE]>, _> =
                    dense.into_boxed_slice().try_into()
                else {
                    budget.release(actual);
                    return None;
                };
                self.charged.fetch_add(actual, Ordering::AcqRel);
                FailureBlock::Dense(array)
            };
            // 唯一写者持 cursor 锁；已经发布的块永不修改。
            self.blocks[cursor.published].set(block).ok()?;
            cursor.published += 1;
            if cursor.next >= depth {
                return Some(());
            }
        }
    }

    fn get_published(&self, index: usize) -> Option<u32> {
        if index >= self.stem_len {
            return None;
        }
        Some(match self.blocks.get(index / BLOCK_SIZE)?.get()? {
            FailureBlock::Constant(value) => *value,
            FailureBlock::Period(period) => (index + 1 - *period as usize) as u32,
            FailureBlock::Dense(values) => values[index % BLOCK_SIZE],
        })
    }

    pub(super) fn get(&self, index: usize) -> Option<u32> {
        if let Some(value) = self.get_published(index) {
            return Some(value);
        }
        if index >= self.stem_len {
            return None;
        }
        let cursor = self.cursor.try_lock().ok()?;
        // 锁获取前可能已有其他流发布了该块。
        if let Some(value) = self.get_published(index) {
            return Some(value);
        }
        let start = cursor.published * BLOCK_SIZE;
        (start <= index && index < cursor.next).then(|| cursor.scratch[index - start])
    }

    #[cfg(test)]
    pub(super) fn published_blocks(&self) -> usize {
        self.blocks
            .iter()
            .take_while(|block| block.get().is_some())
            .count()
    }
}

impl Drop for FailureTable {
    fn drop(&mut self) {
        self.budget
            .used
            .fetch_sub(self.charged.load(Ordering::Acquire), Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn progressive_blocks_match_reference_without_rebuilding() {
        let stem = format!("{}{}", "abcdabce".repeat(150), "a".repeat(600));
        let b = stem.as_bytes();
        let budget = FailureBudget::new(1024 * 1024);
        let table = FailureTable::new(b.len(), &budget).unwrap();
        let mut reference = vec![0usize; b.len()];
        for i in 1..b.len() {
            let mut j = reference[i - 1];
            while j > 0 && b[i] != b[j] {
                j = reference[j - 1];
            }
            if b[i] == b[j] {
                j += 1;
            }
            reference[i] = j;
        }
        let mut work = 20_000;
        for end in (1..b.len()).step_by(137).chain(std::iter::once(b.len())) {
            table.ensure(b, end, &budget, &mut work).unwrap();
            for (i, &expected) in reference[..end].iter().enumerate() {
                assert_eq!(table.get(i), Some(expected as u32), "index {i}");
            }
            let before = work;
            table.ensure(b, end, &budget, &mut work).unwrap();
            assert_eq!(work, before, "published blocks must not be rebuilt");
        }
    }

    #[test]
    fn resumes_partial_work_and_publishes_only_complete_blocks() {
        let stem = format!("{}{}", "abcdabce".repeat(80), "a".repeat(100));
        let bytes = stem.as_bytes();
        let budget = FailureBudget::new(1024 * 1024);
        let table = FailureTable::new(bytes.len(), &budget).unwrap();
        for _ in 0..1000 {
            if table
                .ensure(bytes, bytes.len(), &budget, &mut 300)
                .is_some()
            {
                break;
            }
        }
        assert_eq!(table.published_blocks(), bytes.len().div_ceil(BLOCK_SIZE));
        let mut reference = vec![0usize; bytes.len()];
        for i in 1..bytes.len() {
            let mut j = reference[i - 1];
            while j > 0 && bytes[i] != bytes[j] {
                j = reference[j - 1];
            }
            if bytes[i] == bytes[j] {
                j += 1;
            }
            reference[i] = j;
        }
        for (i, &value) in reference.iter().enumerate() {
            assert_eq!(table.get(i), Some(value as u32));
        }
    }

    #[test]
    fn memory_exhaustion_keeps_budget_and_published_state_intact() {
        let stem = "abcdabce".repeat(64);
        let count = stem.len().div_ceil(BLOCK_SIZE);
        let metadata = std::mem::size_of::<FailureTable>()
            + count * std::mem::size_of::<OnceLock<FailureBlock>>();
        let budget = FailureBudget::new(metadata);
        let table = FailureTable::new(stem.len(), &budget).unwrap();
        assert_eq!(budget.used(), metadata);
        table
            .ensure(stem.as_bytes(), 1, &budget, &mut 10_000)
            .unwrap();
        assert_eq!(table.get(0), Some(0));
        assert_eq!(
            table.ensure(stem.as_bytes(), BLOCK_SIZE, &budget, &mut 10_000),
            None
        );
        assert_eq!(table.published_blocks(), 0);
        assert_eq!(budget.used(), metadata);
        drop(table);
        assert_eq!(budget.used(), 0);
        let too_small = FailureBudget::new(metadata - 1);
        assert!(FailureTable::new(stem.len(), &too_small).is_none());
        assert_eq!(too_small.used(), 0);
    }

    #[test]
    fn busy_lock_fails_closed_but_published_reads_are_available() {
        let stem = "a".repeat(600);
        let budget = FailureBudget::new(1024 * 1024);
        let table = FailureTable::new(stem.len(), &budget).unwrap();
        table
            .ensure(stem.as_bytes(), BLOCK_SIZE + 1, &budget, &mut 10_000)
            .unwrap();
        let guard = table.cursor.lock().unwrap();
        assert!(table.ensure(stem.as_bytes(), 1, &budget, &mut 0).is_some());
        assert_eq!(table.get(255), Some(255));
        assert_eq!(table.get(256), None);
        assert_eq!(
            table.ensure(stem.as_bytes(), 258, &budget, &mut 10_000),
            None
        );
        drop(guard);
        table
            .ensure(stem.as_bytes(), 258, &budget, &mut 10_000)
            .unwrap();
        assert_eq!(table.get(256), Some(256));
    }

    #[test]
    fn unobserved_long_failure_chain_does_not_exhaust_current_depth() {
        let stem = format!("{}a", "_".repeat(262_145));
        let budget = FailureBudget::new(1024 * 1024);
        let table = FailureTable::new(stem.len(), &budget).unwrap();
        let mut work = 600_000;
        assert!(table
            .ensure(stem.as_bytes(), stem.len() - 1, &budget, &mut work)
            .is_some());
        assert!(work > 0);
        assert_eq!(table.get(stem.len() - 2), Some((stem.len() - 2) as u32));
        assert_eq!(table.get(stem.len() - 1), None);
        assert_eq!(table.published_blocks(), (stem.len() - 1) / BLOCK_SIZE);
        assert_eq!(
            table.ensure(stem.as_bytes(), stem.len(), &budget, &mut 500),
            None
        );
        assert_eq!(table.get(stem.len() - 2), Some((stem.len() - 2) as u32));
    }
}
