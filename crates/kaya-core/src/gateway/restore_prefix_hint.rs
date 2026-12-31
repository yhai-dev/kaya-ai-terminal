//! 公共长前缀提示：仅在能精确排除长分支时免除完整回退检查。
use aho_corasick::AhoCorasick;
use std::sync::Arc;

const MAX_FAILURE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BUILD_WORK: usize = 64 * 1024 * 1024;
// 超额时放弃提示并由调用方完整回退；这些限制不是字典组数限制。
const MAX_STREAM_ENTRIES: usize = 4096;
const WORK_PER_BYTE: usize = 32;
const WORK_SLACK: usize = 8192;

#[path = "restore_prefix_failure.rs"]
mod failure;

use failure::{FailureBudget, FailureTable, FAILURE_BLOCK_SIZE};

struct Group {
    representative: usize,
    stem_len: usize,
    failure: FailureTable,
    end: usize,
}

pub(super) struct PrefixHint {
    tokens: Arc<Vec<String>>,
    groups: Vec<Group>,
    seed_matcher: AhoCorasick,
    failure_budget: FailureBudget,
    seed_len: usize,
    max_short_len: usize,
}

#[derive(Default)]
pub(super) struct PrefixHintState {
    // 只有匹配至少一个完整 seed 的组才在这里；短前缀由调用方精确查询。
    active: Vec<(usize, usize)>,
    // stem 完成后的候选可比活动 KMP 存活更久。
    tails: Vec<Tail>,
    next_offset: Option<u128>,
    invalid: bool,
    #[cfg(test)]
    force_exhaustion: bool,
}

struct Tail {
    depth: usize,
    lo: usize,
    hi: usize,
}

impl PrefixHint {
    pub(super) fn build(
        tokens: Arc<Vec<String>>,
        min_stem_bytes: usize,
        max_failure_bytes: usize,
    ) -> Option<Self> {
        if min_stem_bytes == 0 {
            return None;
        }
        let mut work = MAX_BUILD_WORK.checked_sub(tokens.len())?;
        let max_short_len = tokens
            .iter()
            .filter(|token| token.len() <= min_stem_bytes)
            .map(String::len)
            .max()
            .unwrap_or(0);
        // RestoreMatcher 已按字节排序，相同种子相邻。直接遍历原表，
        // 不复制长令牌或再次做整词排序。
        let mut long = tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| token.len() > min_stem_bytes)
            .peekable();
        let mut groups = Vec::new();
        let failure_budget = FailureBudget::new(max_failure_bytes.min(MAX_FAILURE_BYTES));
        while let Some((representative, first)) = long.next() {
            let first = first.as_bytes();
            let mut shortest = first.len();
            let mut end = representative + 1;
            let mut last = None;
            while let Some((index, next)) = long.peek() {
                let next = next.as_bytes();
                work = work.checked_sub(min_stem_bytes)?;
                if first[..min_stem_bytes] != next[..min_stem_bytes] {
                    break;
                }
                shortest = shortest.min(next.len());
                end = *index + 1;
                last = Some(next);
                long.next();
            }
            let stem_max = shortest - 1;
            let stem_len = if let Some(last) = last {
                // 按字节排序的同组令牌，其公共前缀由首尾决定。
                let mut common = min_stem_bytes;
                while common < stem_max {
                    work = work.checked_sub(1)?;
                    if first[common] != last[common] {
                        break;
                    }
                    common += 1;
                }
                common
            } else {
                stem_max
            };
            if stem_len == 0 || stem_len > u32::MAX as usize {
                return None;
            }
            // 构建阶段只预留索引槽；失败值随实际匹配深度分块发布。
            work = work.checked_sub(stem_len.div_ceil(FAILURE_BLOCK_SIZE))?;
            groups.push(Group {
                representative,
                stem_len,
                failure: FailureTable::new(stem_len, &failure_budget)?,
                end,
            });
        }
        if groups.is_empty() {
            return None;
        }

        let seeds: Vec<&[u8]> = groups
            .iter()
            .map(|group| &tokens[group.representative].as_bytes()[..min_stem_bytes])
            .collect();
        // 组按已排序的种子去重，pattern id 与 group id 一一对应。
        let seed_matcher = AhoCorasick::new(seeds).ok()?;
        if seed_matcher.memory_usage() > MAX_FAILURE_BYTES {
            return None;
        }
        Some(Self {
            tokens,
            groups,
            seed_matcher,
            failure_budget,
            seed_len: min_stem_bytes,
            max_short_len,
        })
    }

    pub(super) fn start_state(&self) -> PrefixHintState {
        PrefixHintState::default()
    }

    #[cfg(test)]
    pub(super) fn force_budget_exhaustion(state: &mut PrefixHintState) {
        state.force_exhaustion = true;
    }

    /// visible 是当前保留窗口；old_len 是窗口中之前处理过的字节数。
    /// None 表示工作或状态超预算；调用方必须丢弃状态并从整个窗口回退。
    pub(super) fn advance(
        &self,
        state: &mut PrefixHintState,
        visible: &[u8],
        old_len: usize,
        absolute_start: u128,
        allows_start: impl Fn(u128) -> bool,
    ) -> Option<bool> {
        #[cfg(test)]
        if state.force_exhaustion {
            return None;
        }
        if state.invalid || old_len > visible.len() {
            return None;
        }
        let old_end = absolute_start.checked_add(old_len as u128)?;
        if let Some(next) = state.next_offset {
            assert_eq!(next, old_end);
        }
        let overlap_start = old_len.saturating_sub(self.seed_len - 1);
        let mut hits = self
            .seed_matcher
            .find_overlapping_iter(&visible[overlap_start..])
            .peekable();
        let mut work = visible
            .len()
            .saturating_sub(old_len)
            .saturating_mul(WORK_PER_BYTE)
            .saturating_add(WORK_SLACK);
        let mut completed = false;
        for pos in old_len..visible.len() {
            let next = absolute_start.checked_add(pos as u128)?.checked_add(1)?;
            let byte = visible[pos];
            let mut exhausted = false;
            // 同一候选区间共享已匹配前缀，按下一字节二分收窄。
            // 每次比较扣费，短词在排序中先于任何继续字节。
            state.tails.retain_mut(|tail| {
                let bound = |lo: usize, hi: usize, inclusive: bool, work: &mut usize| {
                    let (mut lo, mut hi) = (lo, hi);
                    while lo < hi {
                        *work = work.checked_sub(1)?;
                        let mid = lo + (hi - lo) / 2;
                        let value = self.tokens[mid].as_bytes().get(tail.depth).copied();
                        if value < Some(byte) || (inclusive && value == Some(byte)) {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    Some(lo)
                };
                let Some(lo) = bound(tail.lo, tail.hi, false, &mut work) else {
                    exhausted = true;
                    return false;
                };
                let Some(hi) = bound(lo, tail.hi, true, &mut work) else {
                    exhausted = true;
                    return false;
                };
                tail.depth += 1;
                // 区间内刚结束的完整词排在严格扩展词之前。
                let mut first = lo;
                let mut end = hi;
                while first < end {
                    let Some(left) = work.checked_sub(1) else {
                        exhausted = true;
                        return false;
                    };
                    work = left;
                    let mid = first + (end - first) / 2;
                    if self.tokens[mid].len() <= tail.depth {
                        first = mid + 1;
                    } else {
                        end = mid;
                    }
                }
                tail.lo = first;
                tail.hi = hi;
                first < hi
            });
            if exhausted {
                return None;
            }
            state.active.retain_mut(|(i, matched)| {
                let i = *i;
                let group = &self.groups[i];
                let stem = &self.tokens[group.representative].as_bytes()[..group.stem_len];
                if let Some(left) = work.checked_sub(1) {
                    work = left;
                } else {
                    exhausted = true;
                    return false;
                }
                let mismatch = *matched == group.stem_len || stem[*matched] != byte;
                if mismatch
                    && *matched > 0
                    && group
                        .failure
                        .ensure(stem, *matched, &self.failure_budget, &mut work)
                        .is_none()
                {
                    exhausted = true;
                    return false;
                }
                while *matched > 0 && (*matched == group.stem_len || stem[*matched] != byte) {
                    if let Some(left) = work.checked_sub(1) {
                        work = left;
                    } else {
                        exhausted = true;
                        return false;
                    }
                    let Some(next) = group.failure.get(*matched - 1) else {
                        exhausted = true;
                        return false;
                    };
                    *matched = next as usize;
                }
                if stem[*matched] == byte {
                    *matched += 1;
                    if *matched % FAILURE_BLOCK_SIZE == 0
                        && group
                            .failure
                            .ensure(stem, *matched, &self.failure_budget, &mut work)
                            .is_none()
                    {
                        exhausted = true;
                        return false;
                    }
                }
                if *matched == group.stem_len {
                    let start = next - group.stem_len as u128;
                    if allows_start(start) {
                        if state.tails.len() >= MAX_STREAM_ENTRIES {
                            exhausted = true;
                            return false;
                        }
                        state.tails.push(Tail {
                            depth: group.stem_len,
                            lo: group.representative,
                            hi: group.end,
                        });
                        completed = true;
                    }
                }
                *matched >= self.seed_len
            });
            if exhausted {
                return None;
            }
            while hits
                .peek()
                .is_some_and(|m| overlap_start + m.end() <= pos + 1)
            {
                let hit = hits.next()?;
                if overlap_start + hit.end() != pos + 1 {
                    continue;
                }
                let i = hit.pattern().as_usize();
                work = work.checked_sub(state.active.len())?;
                if !state.active.iter().any(|&(active, _)| active == i) {
                    let group = &self.groups[i];
                    let stem = &self.tokens[group.representative].as_bytes()[..group.stem_len];
                    group
                        .failure
                        .ensure(stem, self.seed_len, &self.failure_budget, &mut work)?;
                    state.active.push((i, self.seed_len));
                    if group.stem_len == self.seed_len {
                        let start = next - self.seed_len as u128;
                        if allows_start(start) {
                            if state.active.len().saturating_add(state.tails.len())
                                >= MAX_STREAM_ENTRIES
                            {
                                return None;
                            }
                            state.tails.push(Tail {
                                depth: group.stem_len,
                                lo: group.representative,
                                hi: group.end,
                            });
                            completed = true;
                        }
                    }
                }
            }
            if state.active.len().saturating_add(state.tails.len()) > MAX_STREAM_ENTRIES {
                return None;
            }
        }
        // depth_at / retain_suffix 也可能读取末尾的部分块。只准备已观察到的深度。
        for &(i, matched) in &state.active {
            let group = &self.groups[i];
            let stem = &self.tokens[group.representative].as_bytes()[..group.stem_len];
            group
                .failure
                .ensure(stem, matched, &self.failure_budget, &mut work)?;
        }
        let next = absolute_start.checked_add(visible.len() as u128)?;
        state.next_offset = Some(next);
        Some(completed)
    }

    pub(super) fn depth_at(
        &self,
        state: &PrefixHintState,
        min_depth: usize,
        max_depth: usize,
        allows: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let mut best = 0;
        let mut work = WORK_SLACK;
        for &(i, matched) in &state.active {
            if work == 0 {
                return None;
            }
            work -= 1;
            let group = &self.groups[i];
            let mut depth = matched;
            while depth > best && depth >= min_depth && depth >= self.seed_len {
                if work == 0 {
                    return None;
                }
                work -= 1;
                if depth <= max_depth && allows(depth) {
                    best = depth;
                    break;
                }
                depth = group.failure.get(depth - 1)? as usize;
            }
        }
        for tail in &state.tails {
            work = work.checked_sub(1)?;
            if tail.depth > best
                && tail.depth >= min_depth
                && tail.depth <= max_depth
                && allows(tail.depth)
            {
                best = tail.depth;
            }
        }
        Some(best)
    }

    pub(super) fn retain_suffix(&self, state: &mut PrefixHintState, visible: usize) {
        let mut work = WORK_SLACK;
        let mut exhausted = false;
        state.active.retain_mut(|(i, matched)| {
            let i = *i;
            let group = &self.groups[i];
            if work == 0 {
                exhausted = true;
                return true;
            }
            work -= 1;
            while *matched > visible {
                if work == 0 {
                    exhausted = true;
                    return true;
                }
                work -= 1;
                let Some(next) = group.failure.get(*matched - 1) else {
                    exhausted = true;
                    return true;
                };
                *matched = next as usize;
            }
            *matched >= self.seed_len
        });
        state.invalid |= exhausted;
        state.tails.retain(|tail| tail.depth <= visible);
    }

    pub(super) fn may_have_long_tail(&self, state: &PrefixHintState) -> bool {
        !state.tails.is_empty()
    }
    #[cfg(test)]
    pub(super) fn may_have_strict_tail(&self, state: &PrefixHintState) -> bool {
        state.tails.iter().any(|tail| {
            self.tokens[tail.lo..tail.hi]
                .iter()
                .any(|token| token.len() > tail.depth + 1)
        })
    }
    pub(super) fn max_short_len(&self) -> usize {
        self.max_short_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(mut values: Vec<String>, seed: usize) -> PrefixHint {
        values.sort();
        PrefixHint::build(Arc::new(values), seed, 64 * 1024 * 1024).unwrap()
    }

    #[test]
    fn many_groups_and_all_seed_splits() {
        let values: Vec<_> = (0..80)
            .map(|n| format!("{n:03}-abcdefghijkl-tail"))
            .collect();
        let hint = index(values.clone(), 8);
        assert_eq!(hint.groups.len(), 80);
        for split in 0..=8 {
            let mut state = hint.start_state();
            let bytes = values[52].as_bytes();
            assert_eq!(
                hint.advance(&mut state, &bytes[..split], 0, 0, |_| true),
                Some(false)
            );
            assert_eq!(
                hint.advance(&mut state, &bytes[..bytes.len() - 1], split, 0, |_| true),
                Some(true)
            );
            assert!(hint.may_have_long_tail(&state));
        }
    }

    #[test]
    fn every_256_byte_seed_split() {
        let stem = format!("{}-seed", "a".repeat(251));
        let hint = index(vec![format!("{stem}X"), format!("{stem}Ymore")], 256);
        for split in 0..=256 {
            let mut state = hint.start_state();
            let bytes = stem.as_bytes();
            assert_eq!(
                hint.advance(&mut state, &bytes[..split], 0, 0, |_| true),
                Some(split == 256)
            );
            assert_eq!(
                hint.advance(&mut state, bytes, split, 0, |_| true),
                Some(split < 256)
            );
            assert!(hint.may_have_long_tail(&state));
        }
    }

    #[test]
    fn tail_candidates_disappear_immediately_on_mismatch() {
        let hint = index(vec!["abcXlong".into(), "abcYlong".into()], 2);
        let mut state = hint.start_state();
        assert_eq!(hint.advance(&mut state, b"abc", 0, 0, |_| true), Some(true));
        assert!(hint.may_have_long_tail(&state));
        assert_eq!(
            hint.advance(&mut state, b"abc-", 3, 0, |_| true),
            Some(false)
        );
        assert!(!hint.may_have_long_tail(&state));
    }

    #[test]
    fn tail_interval_removes_finished_alias_but_keeps_its_extensions() {
        let hint = index(
            vec!["abX".into(), "abXY".into(), "abXYZ".into(), "abZQ".into()],
            2,
        );
        let mut state = hint.start_state();
        assert_eq!(hint.advance(&mut state, b"abX", 0, 0, |_| true), Some(true));
        assert!(hint.may_have_long_tail(&state));
        assert_eq!(hint.depth_at(&state, 2, 3, |_| true), Some(3));
        assert_eq!(
            hint.advance(&mut state, b"abXY", 3, 0, |_| true),
            Some(false)
        );
        assert_eq!(hint.depth_at(&state, 2, 4, |_| true), Some(4));
        assert_eq!(
            hint.advance(&mut state, b"abXYZ", 4, 0, |_| true),
            Some(false)
        );
        assert!(!hint.may_have_long_tail(&state));
    }

    #[test]
    fn overlapping_stems_keep_only_viable_tail_depths() {
        let hint = index(vec!["aaaX1".into(), "aaaY2".into()], 2);
        let mut state = hint.start_state();
        assert_eq!(
            hint.advance(&mut state, b"aaaa", 0, 0, |_| true),
            Some(true)
        );
        assert_eq!(
            hint.advance(&mut state, b"aaaaX", 4, 0, |_| true),
            Some(false)
        );
        assert_eq!(hint.depth_at(&state, 2, 5, |_| true), Some(4));
        hint.retain_suffix(&mut state, 3);
        assert!(!hint.may_have_long_tail(&state));
    }

    #[test]
    fn exact_seed_stem_and_tail_survive_kmp_loss() {
        let hint = index(vec!["abcX".into(), "abcYYY".into()], 3);
        let mut state = hint.start_state();
        assert_eq!(hint.advance(&mut state, b"abc", 0, 0, |_| true), Some(true));
        assert!(hint.may_have_strict_tail(&state));
        assert_eq!(
            hint.advance(&mut state, b"abc-", 3, 0, |_| true),
            Some(false)
        );
        assert!(state.active.is_empty());
        assert!(!hint.may_have_long_tail(&state));
        hint.retain_suffix(&mut state, 2);
        assert!(!hint.may_have_long_tail(&state));
    }

    #[test]
    fn shorter_failure_suffix_and_retention() {
        let hint = index(vec!["abababX".into(), "abababYextra".into()], 2);
        let mut state = hint.start_state();
        assert_eq!(
            hint.advance(&mut state, b"abababab", 0, 0, |at| at != 0),
            Some(true)
        );
        assert_eq!(hint.depth_at(&state, 2, 8, |depth| depth != 6), Some(4));
        hint.retain_suffix(&mut state, 5);
        assert_eq!(hint.depth_at(&state, 2, 8, |_| true), Some(4));
        assert!(!hint.may_have_long_tail(&state));
    }

    #[test]
    fn rejected_stem_and_forced_fallback() {
        let hint = index(vec!["abcX".into(), "abcYYY".into()], 2);
        let mut state = hint.start_state();
        assert_eq!(
            hint.advance(&mut state, b"abc", 0, 0, |_| false),
            Some(false)
        );
        assert!(!hint.may_have_long_tail(&state));
        PrefixHint::force_budget_exhaustion(&mut state);
        assert_eq!(hint.advance(&mut state, b"abcd", 3, 0, |_| true), None);
    }

    #[test]
    fn failure_budget_and_short_length() {
        let values = Arc::new(vec!["aa123X".to_owned(), "bb123X".to_owned()]);
        let hint = PrefixHint::build(Arc::clone(&values), 2, MAX_FAILURE_BYTES).unwrap();
        let metadata = hint.failure_budget.used();
        assert!(PrefixHint::build(Arc::clone(&values), 2, metadata - 1).is_none());
        let budget = metadata + FAILURE_BLOCK_SIZE * std::mem::size_of::<u32>();
        let limited = PrefixHint::build(values, 2, budget).unwrap();
        let mut state = limited.start_state();
        assert_eq!(
            limited.advance(&mut state, b"aa123", 0, 0, |_| true),
            Some(true)
        );
        assert_eq!(limited.failure_budget.used(), budget);
        assert_eq!(
            limited.advance(&mut state, b"aa123bb123", 5, 0, |_| true),
            None
        );
        assert_eq!(limited.failure_budget.used(), budget);
        let hint = index(vec!["ab".into(), "abcX".into(), "abcY".into()], 2);
        assert_eq!(hint.max_short_len(), 2);
    }

    #[test]
    fn depth_and_retention_budget_force_exact_fallback() {
        let stem = "a".repeat(12000);
        let hint = index(vec![format!("{stem}X"), format!("{stem}Y")], 2);
        let mut state = hint.start_state();
        assert_eq!(
            hint.advance(&mut state, stem.as_bytes(), 0, 0, |_| true),
            Some(true)
        );
        assert_eq!(hint.depth_at(&state, 2, stem.len(), |_| false), None);
        hint.retain_suffix(&mut state, 1);
        assert_eq!(hint.advance(&mut state, b"aa", 1, 11999, |_| true), None);
    }

    #[test]
    fn compressed_failure_matches_naive_oracle() {
        let mut rng = 23u64;
        let mut inputs = vec![
            "a".repeat(1025),
            format!("a01{}", "a".repeat(1025)),
            "abc".repeat(400),
            "abcdabce".repeat(200),
        ];
        for _ in 0..30 {
            let mut text = String::new();
            for _ in 0..800 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push(b"abc"[((rng >> 32) as usize) % 3] as char);
            }
            inputs.push(text);
        }
        for stem in inputs {
            let hint = index(vec![format!("{stem}X")], 2);
            let mut state = hint.start_state();
            assert_eq!(
                hint.advance(&mut state, stem.as_bytes(), 0, 0, |_| true),
                Some(true)
            );
            let mut reference = vec![0usize; stem.len()];
            let b = stem.as_bytes();
            for i in 1..b.len() {
                let mut j = reference[i - 1];
                while j > 0 && b[j] != b[i] {
                    j = reference[j - 1];
                }
                if b[j] == b[i] {
                    j += 1;
                }
                reference[i] = j;
            }
            for (i, expected) in reference.into_iter().enumerate() {
                assert_eq!(
                    hint.groups[0].failure.get(i),
                    Some(expected as u32),
                    "failure index {i}"
                );
            }
        }
    }

    #[test]
    fn long_group_tables_are_shared_and_prepared_only_to_observed_depth() {
        let tokens = (0..90)
            .flat_map(|n| {
                let stem = format!("{n:02}{}", "a".repeat(270_000));
                [format!("{stem}X"), format!("{stem}Y")]
            })
            .collect();
        let hint = index(tokens, 2);
        assert_eq!(hint.groups.len(), 90);
        assert!(hint
            .groups
            .iter()
            .all(|group| group.failure.published_blocks() == 0));

        let exercised = 52;
        let group = &hint.groups[exercised];
        let stem = &hint.tokens[group.representative].as_bytes()[..group.stem_len];
        let mut a = hint.start_state();
        assert_eq!(
            hint.advance(&mut a, &stem[..1025], 0, 0, |_| true),
            Some(false)
        );
        assert_eq!(group.failure.published_blocks(), 4);
        assert!(hint
            .groups
            .iter()
            .enumerate()
            .all(|(id, group)| { id == exercised || group.failure.published_blocks() == 0 }));
        let used = hint.failure_budget.used();

        let mut b = hint.start_state();
        assert_eq!(
            hint.advance(&mut b, &stem[..1025], 0, 0, |_| true),
            Some(false)
        );
        assert_eq!(group.failure.published_blocks(), 4);
        assert_eq!(hint.failure_budget.used(), used);
    }

    #[test]
    fn randomized_incremental_matches_stem_oracle() {
        let hint = index(
            vec![
                "abababXend".into(),
                "abababYmore-tail".into(),
                "bababaXend".into(),
                "bababaYtail".into(),
            ],
            2,
        );
        let stems: Vec<Vec<u8>> = hint
            .groups
            .iter()
            .map(|g| hint.tokens[g.representative].as_bytes()[..g.stem_len].to_vec())
            .collect();
        let mut state = hint.start_state();
        let mut retained = Vec::new();
        let mut offset = 0u128;
        let mut rng = 19u64;
        for _ in 0..8000 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let old = retained.len();
            retained.push(b"abababXYmore-tail"[((rng >> 32) as usize) % 16]);
            let eligible = |at: u128| at % 3 != 1;
            let completed = hint
                .advance(&mut state, &retained, old, offset, eligible)
                .unwrap();
            let expected = stems.iter().any(|s| {
                retained.ends_with(s) && eligible(offset + (retained.len() - s.len()) as u128)
            });
            assert_eq!(completed, expected);
            let depth = stems
                .iter()
                .flat_map(|s| (2..=s.len()).map(move |n| &s[..n]))
                .filter(|s| retained.ends_with(s) && s.len() % 2 == 0)
                .map(|s| s.len())
                .max()
                .unwrap_or(0);
            assert_eq!(
                hint.depth_at(&state, 2, retained.len(), |n| n % 2 == 0),
                Some(depth)
            );
            let drop = retained.len().saturating_sub(((rng >> 24) as usize) % 19);
            retained.drain(..drop);
            offset += drop as u128;
            hint.retain_suffix(&mut state, retained.len());
        }
    }
}
