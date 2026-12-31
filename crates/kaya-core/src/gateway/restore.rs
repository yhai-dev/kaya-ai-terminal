//! 响应还原引擎(模型网关 Phase 1 Task 4)。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md` §6.5、§14.7;
//! 实施依据 `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-4-brief.md`。
//!
//! **唯一生产入口是 [`TokenRestorer`]**:流式 hold-back 还原器(§6.5),按
//! chunk 投喂模型响应流,令牌可能跨 chunk 拆断,因此暂留有匹配可能的尾部,
//! 最多 `max_token_len - 1` 字节,凑齐完整令牌再替换;跨安全点的完整
//! 匹配把安全点后移到该匹配起点。非流式文档共用匹配规则及恢复计数，
//! 在替换和最终 JSON 序列化时限制输出。
//!
//! `restore_tokens` 是同语义的全量字符串替换,2026-10-22 起**只留测试用**
//! (`#[cfg(test)]`,作为 TokenRestorer 的逐字对照口径)。生产侧曾有调用点
//! 全部迁移到 TokenRestorer 后,保留它会让人误以为存在两条生产还原路径。
//!
//! 安全性依据(§16-E4):令牌 alphabet 只含 `[A-Za-z0-9._@-]`(全 ASCII 单行),
//! 故全部走字节级匹配/替换,切分点多字节 UTF-8 字符无碍 —— 输出是字节流,
//! 下游按 chunk 拼接后自然还原合法 UTF-8。

use aho_corasick::AhoCorasick;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

#[path = "restore_json.rs"]
mod json;
#[path = "restore_prefix_hint.rs"]
mod prefix_hint;
#[path = "restore_stems.rs"]
mod stems;

use prefix_hint::{PrefixHint, PrefixHintState};
use stems::{StemIndex, StemState};

const HISTORY_BYTES: usize = 12;
const EXACT_PREFIX_BYTES: usize = 256;
const MATCH_BATCH_BYTES: usize = 16 * 1024;
// 限制小索引规模；少量超限令牌使用紧凑 KMP。
const PREFIX_INDEX_TOKEN_BYTES: usize = 256 * 1024;
const MULTI_KMP_MAX_TOKENS: usize = 8;
// 多令牌 KMP 的共享 failure 表最多 64 MiB；超限保留原有保守回退。
const MULTI_KMP_MAX_FAILURE_BYTES: usize = 64 * 1024 * 1024;
// 稀疏 trie 按唯一前缀计费；输入遍历及失败链接构建也有独立预算。
const SPARSE_PREFIX_MAX_STATES: usize = PREFIX_INDEX_TOKEN_BYTES + 1;
const SPARSE_PREFIX_MAX_WORK: usize = 16 * 1024 * 1024;
const NO_EDGE: u32 = u32::MAX;

/// 用完整令牌构建共享增量索引，检测完整匹配及严格前缀深度。
/// 小索引使用稀疏 trie，按唯一前缀及构建工作量限额。
/// 超限时优先使用 KMP / Hybrid，不能使用时再尝试稀疏 trie。
struct PrefixIndex {
    automaton: PrefixAutomaton,
}

struct SparseNode {
    first: u32,
    fail: u32,
    depth: u32,
    strict_depth: u32,
    terminal: u32,
    dict_link: u32,
}

struct SparseEdge {
    byte: u8,
    target: u32,
    next: u32,
}

struct SparsePrefix {
    nodes: Vec<SparseNode>,
    edges: Vec<SparseEdge>,
}

impl SparsePrefix {
    fn build(tokens: &[String], max_states: usize, max_work: usize) -> Option<Self> {
        if max_states == 0 {
            return None;
        }
        let mut trie = SparsePrefix {
            nodes: vec![SparseNode {
                first: NO_EDGE,
                fail: 0,
                depth: 0,
                strict_depth: 0,
                terminal: NO_EDGE,
                dict_link: NO_EDGE,
            }],
            edges: Vec::new(),
        };
        let mut work = 0usize;
        for (index, token) in tokens.iter().enumerate() {
            if token.is_empty() {
                return None;
            }
            let mut state = 0u32;
            for &byte in token.as_bytes() {
                work = work.checked_add(1)?;
                let next = trie.edge(state, byte, &mut work);
                if work > max_work {
                    return None;
                }
                state = if let Some(next) = next {
                    next
                } else {
                    if trie.nodes.len() >= max_states {
                        return None;
                    }
                    if trie.nodes.len() == trie.nodes.capacity() {
                        let growth = trie.nodes.len().min(max_states - trie.nodes.len());
                        trie.nodes.try_reserve_exact(growth).ok()?;
                    }
                    if trie.edges.len() == trie.edges.capacity() {
                        let growth = trie
                            .edges
                            .len()
                            .max(1)
                            .min(max_states - 1 - trie.edges.len());
                        trie.edges.try_reserve_exact(growth).ok()?;
                    }
                    let target = u32::try_from(trie.nodes.len()).ok()?;
                    let depth = trie.nodes[state as usize].depth.checked_add(1)?;
                    let edge = u32::try_from(trie.edges.len()).ok()?;
                    trie.nodes.push(SparseNode {
                        first: NO_EDGE,
                        fail: 0,
                        depth,
                        strict_depth: 0,
                        terminal: NO_EDGE,
                        dict_link: NO_EDGE,
                    });
                    trie.edges.push(SparseEdge {
                        byte,
                        target,
                        next: trie.nodes[state as usize].first,
                    });
                    trie.nodes[state as usize].first = edge;
                    target
                };
            }
            let terminal = &mut trie.nodes[state as usize].terminal;
            if *terminal == NO_EDGE {
                *terminal = u32::try_from(index)
                    .ok()
                    .filter(|&index| index != NO_EDGE)?;
            }
        }
        // 广度优先保证失败链接所指状态已处理；只汇总最长输出，避免输出列表倍增。
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(0u32);
        while let Some(state) = queue.pop_front() {
            let fail = trie.nodes[state as usize].fail;
            if state != 0 {
                let fallback = &trie.nodes[fail as usize];
                let strict = fallback.strict_depth;
                let dict_link = if fallback.terminal != NO_EDGE {
                    fail
                } else {
                    fallback.dict_link
                };
                let node = &mut trie.nodes[state as usize];
                node.dict_link = dict_link;
                node.strict_depth = if node.first != NO_EDGE {
                    node.depth
                } else {
                    strict
                };
            }
            let mut edge = trie.nodes[state as usize].first;
            while edge != NO_EDGE {
                let SparseEdge { byte, target, next } = trie.edges[edge as usize];
                let mut fallback = fail;
                if state != 0 {
                    loop {
                        work = work.checked_add(1)?;
                        let next_state = trie.edge(fallback, byte, &mut work);
                        if work > max_work {
                            return None;
                        }
                        if let Some(next_state) = next_state {
                            trie.nodes[target as usize].fail = next_state;
                            break;
                        }
                        if fallback == 0 {
                            break;
                        }
                        fallback = trie.nodes[fallback as usize].fail;
                    }
                }
                queue.push_back(target);
                edge = next;
            }
        }
        Some(trie)
    }

    fn advance(&self, mut state: u32, byte: u8) -> u32 {
        let mut ignored = 0;
        loop {
            if let Some(next) = self.edge(state, byte, &mut ignored) {
                return next;
            }
            if state == 0 {
                return 0;
            }
            state = self.nodes[state as usize].fail;
        }
    }

    fn retain_suffix(&self, mut state: u32, visible: usize) -> u32 {
        if visible == 0 {
            return 0;
        }
        while self.nodes[state as usize].depth as usize > visible {
            state = self.nodes[state as usize].fail;
        }
        state
    }

    fn depth_at(
        &self,
        mut state: u32,
        min_depth: usize,
        max_depth: usize,
        allows: &impl Fn(usize) -> bool,
    ) -> usize {
        while state != 0 {
            let node = &self.nodes[state as usize];
            if (node.strict_depth as usize) < min_depth {
                break;
            }
            let depth = node.depth as usize;
            if node.first != NO_EDGE && depth <= max_depth && allows(depth) {
                return depth;
            }
            state = node.fail;
        }
        0
    }

    fn first_output(&self, state: u32) -> u32 {
        let node = &self.nodes[state as usize];
        if node.terminal == NO_EDGE {
            node.dict_link
        } else {
            state
        }
    }

    fn longest_output(&self, state: u32) -> usize {
        self.nodes
            .get(self.first_output(state) as usize)
            .map_or(0, |node| node.depth as usize)
    }

    fn outputs(&self, state: u32) -> impl Iterator<Item = usize> + '_ {
        let mut next = self.first_output(state);
        std::iter::from_fn(move || {
            if next == NO_EDGE {
                return None;
            }
            let node = &self.nodes[next as usize];
            next = node.dict_link;
            Some(node.terminal as usize)
        })
    }

    fn edge(&self, state: u32, byte: u8, work: &mut usize) -> Option<u32> {
        let mut edge = self.nodes[state as usize].first;
        while edge != NO_EDGE {
            *work = work.saturating_add(1);
            let entry = &self.edges[edge as usize];
            if entry.byte == byte {
                return Some(entry.target);
            }
            edge = entry.next;
        }
        None
    }
}

#[cfg(test)]
mod sparse_prefix_tests {
    use super::SparsePrefix;

    #[test]
    fn output_links_match_suffixes_without_duplicate_pattern_ids() {
        let tokens: Vec<String> = ["a", "ba", "cba", "ba", "bc", "abax"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let trie = SparsePrefix::build(&tokens, 1024, 100_000).unwrap();
        let mut state = 0;
        for &byte in b"cba" {
            state = trie.advance(state, byte);
        }
        assert_eq!(trie.outputs(state).collect::<Vec<_>>(), vec![2, 1, 0]);
        assert_eq!(trie.longest_output(state), 3);
        assert_eq!(trie.nodes[state as usize].strict_depth, 1);
        assert!(SparsePrefix::build(&tokens, 2, 100_000).is_none());
        assert!(SparsePrefix::build(&tokens, 1024, 1).is_none());
    }

    #[test]
    fn output_links_match_naive_suffixes() {
        let mut seed = 37u64;
        for _ in 0..100 {
            let mut tokens = Vec::new();
            for _ in 0..25 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let len = (seed as usize % 15) + 1;
                let mut token = String::new();
                for _ in 0..len {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    token.push((b'a' + ((seed >> 32) % 3) as u8) as char);
                }
                tokens.push(token);
            }
            let trie = SparsePrefix::build(&tokens, 1024, 100_000).unwrap();
            let mut state = 0;
            let mut seen = Vec::new();
            for _ in 0..300 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let byte = b'a' + ((seed >> 32) % 4) as u8;
                seen.push(byte);
                state = trie.advance(state, byte);
                let mut expected: Vec<_> = tokens
                    .iter()
                    .enumerate()
                    .filter(|(index, token)| {
                        seen.ends_with(token.as_bytes()) && !tokens[..*index].contains(token)
                    })
                    .map(|(index, _)| index)
                    .collect();
                expected.sort_unstable_by_key(|&index| std::cmp::Reverse(tokens[index].len()));
                assert_eq!(trie.outputs(state).collect::<Vec<_>>(), expected);
            }
        }
    }
}

enum PrefixAutomaton {
    Sparse(Arc<SparsePrefix>),
    // 共享原有 token 文本，每字节增加一个 u32 失败链接。
    Kmp {
        tokens: Arc<Vec<String>>,
        indices: Vec<usize>,
        failure: Vec<u32>,
        offsets: Vec<usize>,
    },
    Stems(StemIndex),
    Hybrid {
        short: Box<PrefixIndex>,
        short_indices: Vec<usize>,
        long: Box<PrefixIndex>,
    },
}

// 只有 KMP 和 Hybrid 路径为响应分配状态向量或组合状态。
enum PrefixState {
    Sparse(u32),
    Kmp(Vec<u32>),
    Stems(StemState),
    Hybrid(Box<(PrefixState, PrefixState)>),
}

impl PrefixIndex {
    #[cfg(test)]
    fn build(tokens: &Arc<Vec<String>>) -> Option<Self> {
        Self::build_large(tokens).or_else(|| Self::build_sparse(tokens))
    }

    fn build_large(tokens: &Arc<Vec<String>>) -> Option<Self> {
        let bytes = tokens
            .iter()
            .try_fold(0usize, |total, token| total.checked_add(token.len()))?;
        if bytes > PREFIX_INDEX_TOKEN_BYTES {
            if tokens.len() <= MULTI_KMP_MAX_TOKENS
                && (tokens.len() == 1
                    || bytes.checked_mul(std::mem::size_of::<u32>())?
                        <= MULTI_KMP_MAX_FAILURE_BYTES)
            {
                return Self::build_kmp(tokens, (0..tokens.len()).collect(), bytes);
            }
            // 短令牌总量和稀疏 trie 构建峰值均有界；长令牌共享原文本，最多逐字节更新 8 条。
            let mut short = Vec::new();
            let mut short_indices = Vec::new();
            let mut short_bytes = 0usize;
            let mut long_indices = Vec::new();
            let mut long_bytes = 0usize;
            for (i, token) in tokens.iter().enumerate() {
                if token.len() <= EXACT_PREFIX_BYTES {
                    short_bytes = short_bytes.checked_add(token.len())?;
                    if short_bytes > PREFIX_INDEX_TOKEN_BYTES {
                        return None;
                    }
                    short.push(token.clone());
                    short_indices.push(i);
                } else {
                    long_bytes = long_bytes.checked_add(token.len())?;
                    long_indices.push(i);
                }
            }
            if long_indices.is_empty() {
                return None;
            }
            let stem_bytes = MULTI_KMP_MAX_FAILURE_BYTES / std::mem::size_of::<u32>();
            let long = if long_indices.len() <= MULTI_KMP_MAX_TOKENS && long_bytes <= stem_bytes {
                Self::build_kmp(tokens, long_indices, long_bytes)?
            } else {
                Self {
                    automaton: PrefixAutomaton::Stems(StemIndex::build(
                        Arc::clone(tokens),
                        long_indices,
                        MULTI_KMP_MAX_TOKENS,
                        MULTI_KMP_MAX_FAILURE_BYTES,
                    )?),
                }
            };
            if short.is_empty() {
                return Some(long);
            }
            let short = Box::new(Self::build_sparse(&Arc::new(short))?);
            return Some(Self {
                automaton: PrefixAutomaton::Hybrid {
                    short,
                    short_indices,
                    long: Box::new(long),
                },
            });
        }
        None
    }

    fn from_sparse(trie: Arc<SparsePrefix>) -> Self {
        Self {
            automaton: PrefixAutomaton::Sparse(trie),
        }
    }

    fn build_sparse(tokens: &Arc<Vec<String>>) -> Option<Self> {
        SparsePrefix::build(tokens, SPARSE_PREFIX_MAX_STATES, SPARSE_PREFIX_MAX_WORK)
            .map(|trie| Self::from_sparse(Arc::new(trie)))
    }

    fn build_kmp(tokens: &Arc<Vec<String>>, indices: Vec<usize>, bytes: usize) -> Option<Self> {
        let mut failure = Vec::new();
        failure.try_reserve_exact(bytes).ok()?;
        let mut offsets = Vec::new();
        offsets.try_reserve_exact(indices.len()).ok()?;
        for &index in &indices {
            let token = tokens[index].as_bytes();
            u32::try_from(token.len()).ok()?;
            let offset = failure.len();
            offsets.push(offset);
            failure.push(0);
            let mut prefix = 0usize;
            for pos in 1..token.len() {
                while prefix > 0 && token[prefix] != token[pos] {
                    prefix = failure[offset + prefix - 1] as usize;
                }
                if token[prefix] == token[pos] {
                    prefix += 1;
                }
                failure.push(u32::try_from(prefix).ok()?);
            }
        }
        Some(Self {
            automaton: PrefixAutomaton::Kmp {
                tokens: Arc::clone(tokens),
                indices,
                failure,
                offsets,
            },
        })
    }

    fn start_state(&self) -> PrefixState {
        match &self.automaton {
            PrefixAutomaton::Sparse(_) => PrefixState::Sparse(0),
            PrefixAutomaton::Kmp { indices, .. } => PrefixState::Kmp(vec![0; indices.len()]),
            PrefixAutomaton::Stems(index) => PrefixState::Stems(index.start_state()),
            PrefixAutomaton::Hybrid { short, long, .. } => {
                PrefixState::Hybrid(Box::new((short.start_state(), long.start_state())))
            }
        }
    }

    fn step_matches(
        &self,
        state: &mut PrefixState,
        byte: u8,
        output: &mut dyn FnMut(usize),
    ) -> usize {
        match (&self.automaton, state) {
            (PrefixAutomaton::Sparse(trie), PrefixState::Sparse(state)) => {
                *state = trie.advance(*state, byte);
                trie.outputs(*state).for_each(output);
                trie.longest_output(*state)
            }
            (
                PrefixAutomaton::Kmp {
                    tokens,
                    indices,
                    failure,
                    offsets,
                },
                PrefixState::Kmp(states),
            ) => {
                let mut max_match = 0;
                for ((&index, &offset), state) in indices.iter().zip(offsets).zip(states) {
                    let token = tokens[index].as_bytes();
                    let mut prefix = *state as usize;
                    while prefix > 0 && (prefix == token.len() || token[prefix] != byte) {
                        prefix = failure[offset + prefix - 1] as usize;
                    }
                    if token[prefix] == byte {
                        prefix += 1;
                    }
                    *state = prefix as u32; // 构建时验证状态上限
                    if prefix == token.len() {
                        max_match = max_match.max(prefix);
                        output(index);
                    }
                }
                max_match
            }
            (PrefixAutomaton::Stems(index), PrefixState::Stems(state)) => {
                index.step(state, byte, output)
            }
            (
                PrefixAutomaton::Hybrid {
                    short,
                    short_indices,
                    long,
                },
                PrefixState::Hybrid(states),
            ) => {
                let short =
                    short.step_matches(&mut states.0, byte, &mut |i| output(short_indices[i]));
                short.max(long.step_matches(&mut states.1, byte, output))
            }
            _ => unreachable!("索引与响应状态类型一致"),
        }
    }

    #[cfg(test)]
    fn step(&self, state: &mut PrefixState, byte: u8) -> usize {
        self.step_matches(state, byte, &mut |_| {})
    }

    fn depth(&self, state: &PrefixState) -> usize {
        match (&self.automaton, state) {
            (PrefixAutomaton::Sparse(trie), PrefixState::Sparse(state)) => {
                trie.nodes[*state as usize].strict_depth as usize
            }
            (
                PrefixAutomaton::Kmp {
                    tokens,
                    indices,
                    failure,
                    offsets,
                },
                PrefixState::Kmp(states),
            ) => indices
                .iter()
                .zip(offsets)
                .zip(states)
                .map(|((&index, &offset), &state)| {
                    let depth = state as usize;
                    if depth == tokens[index].len() {
                        failure[offset + depth - 1] as usize
                    } else {
                        depth
                    }
                })
                .max()
                .unwrap_or(0),
            (PrefixAutomaton::Stems(index), PrefixState::Stems(state)) => index.depth(state),
            (PrefixAutomaton::Hybrid { short, long, .. }, PrefixState::Hybrid(states)) => {
                short.depth(&states.0).max(long.depth(&states.1))
            }
            _ => unreachable!("索引与响应状态类型一致"),
        }
    }

    fn depth_at(
        &self,
        state: &PrefixState,
        min_depth: usize,
        max_depth: usize,
        allows: &impl Fn(usize) -> bool,
    ) -> usize {
        match (&self.automaton, state) {
            (PrefixAutomaton::Sparse(trie), PrefixState::Sparse(state)) => {
                trie.depth_at(*state, min_depth, max_depth, allows)
            }
            (
                PrefixAutomaton::Kmp {
                    tokens,
                    indices,
                    failure,
                    offsets,
                },
                PrefixState::Kmp(states),
            ) => {
                let mut best = 0;
                for ((&index, &offset), &state) in indices.iter().zip(offsets).zip(states) {
                    let mut depth = state as usize;
                    if depth == tokens[index].len() {
                        depth = failure[offset + depth - 1] as usize;
                    }
                    while depth > best && depth >= min_depth {
                        if depth <= max_depth && allows(depth) {
                            best = depth;
                            break;
                        }
                        depth = failure[offset + depth - 1] as usize;
                    }
                }
                best
            }
            (PrefixAutomaton::Stems(index), PrefixState::Stems(state)) => {
                index.depth_at(state, min_depth, max_depth, allows)
            }
            (PrefixAutomaton::Hybrid { short, long, .. }, PrefixState::Hybrid(states)) => {
                let best = short.depth_at(&states.0, min_depth, max_depth, allows);
                if best == max_depth {
                    return best;
                }
                best.max(long.depth_at(&states.1, min_depth.max(best + 1), max_depth, allows))
            }
            _ => unreachable!("索引与响应状态类型一致"),
        }
    }

    fn retain_suffix(&self, state: &mut PrefixState, visible: usize) {
        match (&self.automaton, state) {
            (PrefixAutomaton::Sparse(trie), PrefixState::Sparse(state)) => {
                *state = trie.retain_suffix(*state, visible);
            }
            (
                PrefixAutomaton::Kmp {
                    failure, offsets, ..
                },
                PrefixState::Kmp(states),
            ) => {
                if visible == 0 {
                    states.fill(0);
                } else {
                    for (&offset, state) in offsets.iter().zip(states) {
                        while *state as usize > visible {
                            *state = failure[offset + *state as usize - 1];
                        }
                    }
                }
            }
            (PrefixAutomaton::Stems(index), PrefixState::Stems(state)) => {
                index.retain_suffix(state, visible);
            }
            (PrefixAutomaton::Hybrid { short, long, .. }, PrefixState::Hybrid(states)) => {
                short.retain_suffix(&mut states.0, visible);
                long.retain_suffix(&mut states.1, visible);
            }
            _ => unreachable!("索引与响应状态类型一致"),
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static NON_STREAM_JSON_DECODES: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

pub(super) fn decode_non_stream_json(bytes: &[u8]) -> serde_json::Result<serde_json::Value> {
    #[cfg(test)]
    NON_STREAM_JSON_DECODES.with(|count| count.set(count.get() + 1));
    serde_json::from_slice(bytes)
}

pub(super) struct BoundedSizeWriter(pub(super) usize);

impl std::io::Write for BoundedSizeWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("restored response exceeds its budget"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 达到输出预算时在分配/复制前拒绝，同时限制 Vec 的几何扩容。
fn append_output(out: &mut Vec<u8>, bytes: &[u8], limit: Option<usize>) -> bool {
    if let Some(limit) = limit {
        let Some(required) = out
            .len()
            .checked_add(bytes.len())
            .filter(|len| *len <= limit)
        else {
            return false;
        };
        if required > out.capacity() {
            let capacity = out.capacity().saturating_mul(2).max(required).min(limit);
            if out.try_reserve_exact(capacity - out.len()).is_err() {
                return false;
            }
        }
    }
    out.extend_from_slice(bytes);
    true
}

fn is_identifier_punctuation(c: char) -> bool {
    matches!(c, '.' | '_' | '@' | '-')
}

#[derive(Clone, Copy)]
struct LeftContext<'a> {
    history: &'a [u8],
    current: &'a [u8],
    odd_backslashes: &'a [bool],
}

impl LeftContext<'_> {
    fn len(self) -> usize {
        self.history.len() + self.current.len()
    }

    fn byte(self, at: usize) -> Option<u8> {
        if at < self.history.len() {
            self.history.get(at).copied()
        } else {
            self.current.get(at - self.history.len()).copied()
        }
    }

    fn tail<const N: usize>(self, start: usize) -> Option<[u8; N]> {
        let mut bytes = [0u8; N];
        for (offset, byte) in bytes.iter_mut().enumerate() {
            *byte = self.byte(start + offset)?;
        }
        Some(bytes)
    }

    fn has_odd_backslash_run(self, at: usize) -> bool {
        if let Some(&odd) = at
            .checked_sub(self.history.len())
            .and_then(|at| self.odd_backslashes.get(at))
        {
            return odd;
        }
        let mut count = 0usize;
        let mut i = at;
        loop {
            if self.byte(i) != Some(b'\\') {
                return count % 2 == 1;
            }
            count += 1;
            if i == 0 {
                return count % 2 == 1;
            }
            i -= 1;
        }
    }

    fn without_last(self, consumed: usize) -> Self {
        if consumed <= self.current.len() {
            Self {
                history: self.history,
                current: &self.current[..self.current.len() - consumed],
                odd_backslashes: self.odd_backslashes,
            }
        } else {
            let history_consumed = consumed - self.current.len();
            Self {
                history: &self.history[..self.history.len() - history_consumed],
                current: &[],
                odd_backslashes: &[],
            }
        }
    }

    fn decode_prev(self, json: bool) -> Option<(char, usize)> {
        let last = self.byte(self.len().checked_sub(1)?)?;
        if json {
            if self.len() >= 6 {
                let start = self.len() - 6;
                if self.byte(start) == Some(b'\\')
                    && self.byte(start + 1) == Some(b'u')
                    && self.has_odd_backslash_run(start)
                {
                    let bytes = self.tail::<6>(start)?;
                    if bytes[2..].iter().all(|b| b.is_ascii_hexdigit()) {
                        if let Some(decoded) = decode_json_escape(&bytes, true) {
                            return Some(decoded);
                        }
                    }
                }
            }
            if self.len() >= 2 {
                let start = self.len() - 2;
                if self.byte(start) == Some(b'\\') && self.has_odd_backslash_run(start) {
                    let bytes = self.tail::<2>(start)?;
                    if let Some(decoded) = decode_json_escape(&bytes, true) {
                        return Some(decoded);
                    }
                }
            }
        }
        Some((last as char, 1))
    }
}

fn decode_json_escape(bytes: &[u8], eof: bool) -> Option<(char, usize)> {
    if bytes.len() < 2 {
        return eof.then_some(('\\', 1));
    }
    let simple = match bytes[1] {
        b'\\' => ('\\', 2),
        b'"' => ('"', 2),
        b'/' => ('/', 2),
        b'b' => ('\u{8}', 2),
        b'f' => ('\u{c}', 2),
        b'n' => ('\n', 2),
        b'r' => ('\r', 2),
        b't' => ('\t', 2),
        b'u' => {
            if bytes.len() < 6 {
                return if eof { Some(('\\', 1)) } else { None };
            }
            let hex = std::str::from_utf8(&bytes[2..6]).ok()?;
            let code = u32::from_str_radix(hex, 16).ok()?;
            return Some((char::from_u32(code).unwrap_or('\u{fffd}'), 6));
        }
        other => (other as char, 2),
    };
    Some(simple)
}

fn decode_next(bytes: &[u8], json: bool, eof: bool) -> Option<(char, usize)> {
    let first = *bytes.first()?;
    if !json || first != b'\\' {
        return Some((first as char, 1));
    }
    decode_json_escape(bytes, eof)
}

fn left_continues_identifier(left: LeftContext<'_>, json: bool) -> bool {
    if let Some((c, consumed)) = left.decode_prev(json) {
        if c.is_ascii_alphanumeric() {
            return true;
        }
        if is_identifier_punctuation(c)
            && left
                .without_last(consumed)
                .decode_prev(json)
                .is_some_and(|(previous, _)| previous.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

fn right_continues_identifier(right: &[u8], json: bool, eof: bool) -> Option<bool> {
    if right.is_empty() {
        if !eof {
            return None;
        }
    } else {
        let (c, consumed) = decode_next(right, json, eof)?;
        if c.is_ascii_alphanumeric() {
            return Some(true);
        }
        if is_identifier_punctuation(c) {
            if right.len() == consumed {
                if !eof {
                    return None;
                }
            } else if decode_next(&right[consumed..], json, eof)?
                .0
                .is_ascii_alphanumeric()
            {
                return Some(true);
            }
        }
    }
    Some(false)
}

fn starts_inside_json_escape(left: LeftContext<'_>) -> bool {
    let end = left.len();
    for distance in 1..=5.min(end) {
        let slash = end - distance;
        if left.byte(slash) != Some(b'\\') || !left.has_odd_backslash_run(slash) {
            continue;
        }
        if distance == 1
            || (left.byte(slash + 1) == Some(b'u')
                && (slash + 2..end).all(|index| {
                    left.byte(index)
                        .is_some_and(|byte| byte.is_ascii_hexdigit())
                }))
        {
            return true;
        }
    }
    false
}

fn boundary_decision(
    buf: &[u8],
    start: usize,
    end: usize,
    history: &[u8],
    json: bool,
    eof: bool,
) -> Option<bool> {
    let left = LeftContext {
        history,
        current: &buf[..start],
        odd_backslashes: &[],
    };
    if !left_boundary(left, json) {
        return Some(false);
    }
    right_continues_identifier(&buf[end..], json, eof).map(|continued| !continued)
}

fn left_boundary(left: LeftContext<'_>, json: bool) -> bool {
    // 不能把内层 JSON 的 `\u0061` 中的 `u0061` 或 `\n` 中的 `n` 当作令牌。
    !(json && starts_inside_json_escape(left)) && !left_continues_identifier(left, json)
}

/// 解码文本中的 token 边界:字母数字直接相连,或经 `._@-` 连接到另一侧
/// 字母数字时,都视为更长标识符的一部分;独立句读不构成阻断。
pub(crate) fn has_token_boundaries(text: &[u8], start: usize, end: usize) -> bool {
    boundary_decision(text, start, end, &[], false, true).unwrap_or(false)
}

/// 扩到最小可独立恢复单元。与恢复/引用共用左右边界判定,只吸收实际
/// 连接标识符的 `._@-`,不吞句号、Markdown 下划线或独立连字符。
pub(crate) fn expand_token_boundaries(
    text: &[u8],
    mut range: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    while range.start > 0
        && left_continues_identifier(
            LeftContext {
                history: &[],
                current: &text[..range.start],
                odd_backslashes: &[],
            },
            false,
        )
    {
        range.start -= 1;
    }
    while range.end < text.len()
        && right_continues_identifier(&text[range.end..], false, true) == Some(true)
    {
        range.end += 1;
    }
    range
}

/// 非流式全量还原(§14.7):text 中出现的所有已知 token → 真值。
///
/// **test-only**(2026-10-22):生产路径统一走 `TokenRestorer`(需要恢复
/// 计数;两者匹配语义逐字相同,本函数是它的对照基准)。
#[cfg(test)]
pub fn restore_tokens(text: &str, vault: &[(String, String)]) -> String {
    let mut restorer = TokenRestorer::new(vault.to_vec());
    let mut out = restorer.feed(text.as_bytes());
    out.extend_from_slice(&restorer.finish());
    String::from_utf8(out).expect("测试真值与输入均为 UTF-8")
}

/// 同一代映射可共享的只读匹配表。流窗口和恢复计数由各响应独立持有。
#[derive(Clone, Default)]
pub(super) struct RestoreMatcher {
    /// 空 vault → None(直通,零匹配开销)
    ac: Option<ResponseAutomaton>,
    /// 较长令牌的定长前缀索引，避免普通 delta 按最长令牌长度积压。
    long_prefixes: Option<Arc<LongPrefixes>>,
    prefix_hint: Option<Arc<PrefixHint>>,
    /// 有界增量索引；各响应共享，只保存各自的当前状态。
    prefix_index: Option<Arc<PrefixIndex>>,
    /// 真值表,与 AC patterns 同序(replace_all_bytes 按下标取替换串)
    originals: Arc<Vec<String>>,
    /// 与 patterns 同序的令牌原文(恢复回报用,2026-10-21)。
    tokens: Arc<Vec<String>>,
    /// 所有令牌出现过的字节；其他字节可精确排除跨越它的前缀候选。
    token_bytes: [u64; 4],
    /// 最长令牌字节长;hold-back 量 = max_token_len - 1
    max_token_len: usize,
}

#[derive(Clone)]
enum ResponseAutomaton {
    Sparse(Arc<SparsePrefix>),
    Indexed,
    /// 超出 trie 构建预算时索引候选尾字节、长度和滚动指纹。
    ByLastByte(Arc<LiteralFallback>),
}

struct LongPrefixes {
    matcher: AhoCorasick,
    max_lengths: Vec<usize>,
    max_short_len: usize,
}

impl LongPrefixes {
    fn build(tokens: &[String]) -> Option<Self> {
        let mut prefixes = Vec::<&[u8]>::new();
        let mut max_lengths = Vec::<usize>::new();
        let mut max_short_len = 0;
        for token in tokens {
            if token.len() <= EXACT_PREFIX_BYTES {
                max_short_len = max_short_len.max(token.len());
                continue;
            }
            let prefix = &token.as_bytes()[..EXACT_PREFIX_BYTES];
            if prefixes.last() == Some(&prefix) {
                let len = max_lengths.last_mut().expect("前缀与长度同序");
                *len = (*len).max(token.len());
            } else {
                prefixes.push(prefix);
                max_lengths.push(token.len());
            }
        }
        if prefixes.is_empty() {
            return None;
        }
        Some(Self {
            matcher: AhoCorasick::new(prefixes).expect("定长前缀非空"),
            max_lengths,
            max_short_len,
        })
    }

    /// 只检查本片新补全的种子。记录最晚可能完成的长令牌终点，
    /// 即使该候选随后失效，也只会少跳过一次精确回退。
    fn latest_possible_end(&self, input: MatchInput<'_>, old_len: usize) -> u128 {
        if old_len == input.bytes.len() {
            return 0;
        }
        let start = old_len.saturating_sub(EXACT_PREFIX_BYTES - 1);
        self.matcher
            .find_overlapping_iter(&input.bytes[start..])
            .filter_map(|m| {
                let at = start + m.start();
                input.allows_left(at).then(|| {
                    input.offset + at as u128 + self.max_lengths[m.pattern().as_usize()] as u128
                })
            })
            .max()
            .unwrap_or(0)
    }
}

const HASH_CHECKPOINT_BYTES: usize = 32;

struct LiteralFallback {
    base: u64,
    endings: [BTreeMap<usize, HashedPatterns>; 256],
}

struct HashedPatterns {
    factor: u64,
    patterns: HashMap<u64, Vec<usize>>,
}

fn roll_hash(base: u64, hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        hash.wrapping_mul(base).wrapping_add(u64::from(byte) + 1)
    })
}

impl LiteralFallback {
    fn new(tokens: &[String]) -> Self {
        let base = (RandomState::new().hash_one(0_u8) | 1).max(257);
        let mut endings: [BTreeMap<usize, HashedPatterns>; 256] =
            std::array::from_fn(|_| BTreeMap::new());
        for (pattern, token) in tokens.iter().enumerate() {
            let bytes = token.as_bytes();
            let last = usize::from(*bytes.last().expect("令牌为非空"));
            let len = bytes.len();
            let group = endings[last].entry(len).or_insert_with(|| HashedPatterns {
                factor: wrapping_power(base, len),
                patterns: HashMap::new(),
            });
            group
                .patterns
                .entry(roll_hash(base, 0, bytes))
                .or_default()
                .push(pattern);
        }
        Self { base, endings }
    }
}

fn wrapping_power(mut base: u64, mut exponent: usize) -> u64 {
    let mut power = 1_u64;
    while exponent != 0 {
        if exponent & 1 != 0 {
            power = power.wrapping_mul(base);
        }
        base = base.wrapping_mul(base);
        exponent >>= 1;
    }
    power
}

#[derive(Default)]
struct HashCheckpoints {
    hashes: Vec<u64>,
    last: u64,
}

impl HashCheckpoints {
    fn append(&mut self, base: u64, old_len: usize, chunk: &[u8]) {
        if self.hashes.is_empty() {
            self.hashes.push(0);
        }
        let mut len = old_len;
        for &byte in chunk {
            self.last = self
                .last
                .wrapping_mul(base)
                .wrapping_add(u64::from(byte) + 1);
            len += 1;
            if len % HASH_CHECKPOINT_BYTES == 0 {
                self.hashes.push(self.last);
            }
        }
    }

    fn prefix(&self, base: u64, text: &[u8], end: usize) -> u64 {
        let block = end / HASH_CHECKPOINT_BYTES;
        roll_hash(
            base,
            self.hashes[block],
            &text[block * HASH_CHECKPOINT_BYTES..end],
        )
    }
}

#[derive(Clone, Copy)]
struct HashContext<'a> {
    checkpoints: &'a HashCheckpoints,
    text: &'a [u8],
    offset: usize,
}

impl ResponseAutomaton {
    fn advance(&self, state: u32, byte: u8) -> u32 {
        match self {
            Self::Sparse(trie) => trie.advance(state, byte),
            Self::ByLastByte(_) => u32::from(byte),
            Self::Indexed => unreachable!("索引路径使用共享前缀状态"),
        }
    }

    fn may_match(&self, state: u32) -> bool {
        match self {
            Self::Sparse(trie) => trie.first_output(state) != NO_EDGE,
            Self::ByLastByte(fallback) => !fallback.endings[state as usize].is_empty(),
            Self::Indexed => unreachable!("索引路径直接提供候选"),
        }
    }
}

impl RestoreMatcher {
    pub(super) fn is_empty(&self) -> bool {
        self.ac.is_none()
    }
}

impl From<Vec<(String, String)>> for RestoreMatcher {
    fn from(mut vault: Vec<(String, String)>) -> Self {
        // 空 token 整对过滤，保持 pattern 下标与 originals 同序。
        vault.retain(|(token, _)| !token.is_empty());
        if vault.is_empty() {
            return Self::default();
        }
        // 稳定排序保留同形令牌先后次序，也支持分片尾部的前缀查询。
        vault.sort_by(|(left, _), (right, _)| left.cmp(right));
        let max_token_len = vault
            .iter()
            .map(|(token, _)| token.len())
            .max()
            .unwrap_or(0);
        let mut token_bytes = [0u64; 4];
        for byte in vault.iter().flat_map(|(token, _)| token.bytes()) {
            token_bytes[usize::from(byte) / 64] |= 1u64 << (byte % 64);
        }
        let (tokens, originals): (Vec<_>, Vec<_>) = vault.into_iter().unzip();
        let tokens = Arc::new(tokens);
        let trie = SparsePrefix::build(&tokens, SPARSE_PREFIX_MAX_STATES, SPARSE_PREFIX_MAX_WORK)
            .map(Arc::new);
        let prefix_index = (max_token_len > EXACT_PREFIX_BYTES)
            .then(|| {
                trie.as_ref()
                    .map(|trie| PrefixIndex::from_sparse(Arc::clone(trie)))
                    .or_else(|| PrefixIndex::build_large(&tokens))
                    .map(Arc::new)
            })
            .flatten();
        let ac = if let Some(trie) = trie {
            ResponseAutomaton::Sparse(trie)
        } else if prefix_index.is_some() {
            ResponseAutomaton::Indexed
        } else {
            ResponseAutomaton::ByLastByte(Arc::new(LiteralFallback::new(&tokens)))
        };
        let long_prefixes = if max_token_len > EXACT_PREFIX_BYTES && prefix_index.is_none() {
            LongPrefixes::build(&tokens).map(Arc::new)
        } else {
            None
        };
        let prefix_hint = long_prefixes
            .is_some()
            .then(|| {
                PrefixHint::build(
                    Arc::clone(&tokens),
                    EXACT_PREFIX_BYTES,
                    MULTI_KMP_MAX_FAILURE_BYTES,
                )
                .map(Arc::new)
            })
            .flatten();
        Self {
            ac: Some(ac),
            long_prefixes,
            prefix_hint,
            prefix_index,
            originals: Arc::new(originals),
            tokens,
            token_bytes,
            max_token_len,
        }
    }
}

#[derive(Clone, Copy)]
struct MatchInput<'a> {
    bytes: &'a [u8],
    history: &'a [u8],
    odd_backslashes: &'a [bool],
    tokens: &'a [String],
    hashes: Option<HashContext<'a>>,
    max_literal_len: Option<usize>,
    offset: u128,
    json: bool,
    eof: bool,
}

impl MatchInput<'_> {
    fn allows_left(self, start: usize) -> bool {
        left_boundary(
            LeftContext {
                history: self.history,
                current: &self.bytes[..start],
                odd_backslashes: self.odd_backslashes,
            },
            self.json,
        )
    }
}

enum MatchOutputs {
    Sparse(u32),
    Indexed(Vec<usize>),
    LastByte(u8),
}

enum PrefixProbe {
    Found(usize),
    Absent,
    BudgetExhausted,
}

#[derive(Default)]
struct ResponseMatches {
    state: u32,
    /// 右侧语境不足时只记自动机状态和结束位置。JSON 任一侧最多解码两个转义。
    awaiting: Vec<(u128, MatchOutputs, u128)>,
    /// 已通过边界的候选按起点排序，同起点只保留最长者。
    ready: BTreeMap<u128, (u128, usize)>,
    /// 稠密后缀链按结束位置推进；只检查新增区间的左边界。
    left_checked_end: u128,
    newest_left: Option<u128>,
    #[cfg(test)]
    peak_ready: usize,
    #[cfg(test)]
    literal_checks: usize,
    #[cfg(test)]
    sparse_output_checks: usize,
}

impl ResponseMatches {
    fn scan(
        &mut self,
        ac: &ResponseAutomaton,
        input: MatchInput<'_>,
        new_from: usize,
        mut prefix: Option<(&PrefixIndex, &mut PrefixState)>,
    ) {
        let mut awaiting = std::mem::take(&mut self.awaiting);
        awaiting.retain_mut(|(end, outputs, first)| {
            if let Some(right_ok) = Self::right(input, *end) {
                if right_ok {
                    self.record(ac, input, outputs, *end, true, None);
                }
                false
            } else {
                *first >= input.offset
                    || self
                        .record(ac, input, outputs, *end, false, None)
                        .is_some_and(|start| {
                            *first = start;
                            true
                        })
            }
        });
        let mut indexed = Vec::new();
        for (at, &byte) in input.bytes.iter().enumerate().skip(new_from) {
            let mut outputs = if let Some((index, state)) = prefix.as_mut() {
                index.step_matches(state, byte, &mut |pattern| indexed.push(pattern));
                if indexed.is_empty() {
                    continue;
                }
                MatchOutputs::Indexed(std::mem::take(&mut indexed))
            } else {
                self.state = ac.advance(self.state, byte);
                if !ac.may_match(self.state) {
                    continue;
                }
                match ac {
                    ResponseAutomaton::Sparse(_) => MatchOutputs::Sparse(self.state),
                    ResponseAutomaton::ByLastByte(_) => MatchOutputs::LastByte(byte),
                    ResponseAutomaton::Indexed => unreachable!("索引路径直接提供候选"),
                }
            };
            let end = input.offset + at as u128 + 1;
            match Self::right(input, end) {
                Some(true) => {
                    self.record(ac, input, &outputs, end, true, None);
                }
                Some(false) => {}
                None => {
                    let mut verified = Vec::new();
                    if let Some(first) = self.record(
                        ac,
                        input,
                        &outputs,
                        end,
                        false,
                        matches!(outputs, MatchOutputs::LastByte(_)).then_some(&mut verified),
                    ) {
                        if matches!(outputs, MatchOutputs::LastByte(_)) {
                            outputs = MatchOutputs::Indexed(verified);
                        }
                        awaiting.push((end, outputs, first));
                        continue;
                    }
                }
            }
            if let MatchOutputs::Indexed(mut indices) = outputs {
                indices.clear();
                indexed = indices;
            }
        }
        self.awaiting = awaiting;
        #[cfg(test)]
        {
            self.peak_ready = self.peak_ready.max(self.ready.len());
        }
    }

    fn right(input: MatchInput<'_>, end: u128) -> Option<bool> {
        if end < input.offset {
            return Some(false);
        }
        let right = &input.bytes[(end - input.offset) as usize..];
        match right_continues_identifier(right, input.json, input.eof) {
            Some(continues) => Some(!continues),
            // 最长语境已到齐仍无法解码时，保留原有拒绝替换语义。
            None if input.eof || right.len() >= HISTORY_BYTES => Some(false),
            None => None,
        }
    }

    /// 允许的起点必须小于返回值。较旧的待决终点可能在前沿更新后才复查，
    /// 此时用终点本身作为上界，让每个非空候选照常校验。
    fn left_start_limit(&mut self, input: MatchInput<'_>, end: u128) -> u128 {
        if end < self.left_checked_end {
            return end;
        }
        self.newest_left = self.newest_left.filter(|&start| start >= input.offset);
        let begin = self.left_checked_end.max(input.offset);
        for start in (begin..end).rev() {
            let at = (start - input.offset) as usize;
            if input.allows_left(at) {
                self.newest_left = Some(start);
                break;
            }
        }
        self.left_checked_end = end;
        self.newest_left.map_or(input.offset, |start| start + 1)
    }

    fn prefix_start_limit(&mut self, input: MatchInput<'_>) -> usize {
        let end = input.offset + input.bytes.len() as u128;
        (self.left_start_limit(input, end) - input.offset) as usize
    }

    fn record(
        &mut self,
        ac: &ResponseAutomaton,
        input: MatchInput<'_>,
        outputs: &MatchOutputs,
        end: u128,
        confirmed: bool,
        mut verified: Option<&mut Vec<usize>>,
    ) -> Option<u128> {
        let min_literal_len = if matches!(outputs, MatchOutputs::LastByte(_)) {
            if input.max_literal_len == Some(0) {
                return None;
            }
            let limit = self.left_start_limit(input, end);
            if limit <= input.offset {
                return None;
            }
            (end - limit) as usize + 1
        } else {
            1
        };
        // 单个终态直接检查，避免在普通响应上引入额外逐字节扫描。
        let sparse_limit = match (outputs, ac) {
            (MatchOutputs::Sparse(state), ResponseAutomaton::Sparse(trie)) => {
                let first = trie.first_output(*state);
                if first != NO_EDGE && trie.nodes[first as usize].dict_link != NO_EDGE {
                    self.left_start_limit(input, end)
                } else {
                    end
                }
            }
            _ => end,
        };
        let mut first = None::<u128>;
        let mut record_pattern = |pattern: usize, left_verified: bool| {
            let token = &input.tokens[pattern];
            let Some(start) = end.checked_sub(token.len() as u128) else {
                return;
            };
            let Some(at) = start.checked_sub(input.offset) else {
                return;
            };
            if !left_verified && !input.allows_left(at as usize) {
                return;
            }
            if let Some(patterns) = verified.as_deref_mut() {
                patterns.push(pattern);
            }
            if confirmed {
                let entry = self.ready.entry(start).or_insert((end, pattern));
                if end > entry.0 || (end == entry.0 && pattern < entry.1) {
                    *entry = (end, pattern);
                }
            } else {
                first = Some(first.map_or(start, |existing| existing.min(start)));
            }
        };
        match (outputs, ac) {
            (MatchOutputs::Sparse(state), ResponseAutomaton::Sparse(trie)) => {
                if sparse_limit <= input.offset {
                    return None;
                }
                for pattern in trie.outputs(*state) {
                    #[cfg(test)]
                    {
                        self.sparse_output_checks += 1;
                    }
                    if end - input.tokens[pattern].len() as u128 >= sparse_limit {
                        break;
                    }
                    record_pattern(pattern, false);
                }
            }
            (MatchOutputs::Indexed(indices), _) => {
                for &pattern in indices {
                    record_pattern(pattern, false);
                }
            }
            (MatchOutputs::LastByte(last), ResponseAutomaton::ByLastByte(fallback)) => {
                let hashes = input.hashes.expect("字面回退时已登记滑窗指纹");
                let end = (end - input.offset) as usize;
                let max_len = end.min(input.max_literal_len.unwrap_or(end));
                if min_literal_len > max_len {
                    return None;
                }
                let prefix = |at| {
                    hashes
                        .checkpoints
                        .prefix(fallback.base, hashes.text, hashes.offset + at)
                };
                let tail = prefix(end);
                for (&len, group) in
                    fallback.endings[usize::from(*last)].range(min_literal_len..=max_len)
                {
                    let start = end - len;
                    let hash = tail.wrapping_sub(prefix(start).wrapping_mul(group.factor));
                    if let Some(patterns) = group.patterns.get(&hash) {
                        if !input.allows_left(start) {
                            continue;
                        }
                        for &pattern in patterns {
                            #[cfg(test)]
                            {
                                self.literal_checks += 1;
                            }
                            if input.bytes[start..end] == *input.tokens[pattern].as_bytes() {
                                record_pattern(pattern, true);
                            }
                        }
                    }
                }
            }
            _ => unreachable!("候选来源与匹配器一致"),
        }
        first
    }

    fn safe_end(&self, offset: u128, proposed: usize) -> usize {
        self.awaiting
            .iter()
            .map(|&(_, _, start)| start.saturating_sub(offset) as usize)
            .min()
            .map_or(proposed, |start| start.min(proposed))
    }
}

/// 流式 hold-back 还原器(§6.5):字节级工作,token 全 ASCII,多字节 UTF-8 切分安全
#[derive(Default)]
pub struct TokenRestorer {
    matcher: RestoreMatcher,
    /// pattern 下标 → 本响应恢复次数。
    restored: std::collections::HashMap<usize, u64>,
    /// 尾部保留缓冲:不够判定「令牌是否在此开始」的字节先不发出
    hold: Vec<u8>,
    /// hold 中已发出的前缀，仅在达到摊销阈值时移动剩余内容。
    hold_start: usize,
    /// 已核验 hold 是该令牌的严格前缀，可增量检查新字节。
    prefix_witness: Option<usize>,
    prefix_hint_state: Option<PrefixHintState>,
    prefix_hint_disabled: bool,
    seed_deadline: u128,
    /// 与共享前缀索引配套的本响应流状态。
    prefix_state: Option<PrefixState>,
    matches: ResponseMatches,
    emitted_end: u128,
    /// 已发出的原始输入尾部(跨 chunk 左边界及 JSON 转义判定用)。
    history: Vec<u8>,
    /// 内层 JSON 的反斜杠奇偶与 hold 同步，避免密集候选反复回扫同一串。
    odd_backslashes: Vec<bool>,
    last_backslash_odd: bool,
    literal_hashes: HashCheckpoints,
    /// 是否按 JSON 字符串载体解读两侧转义。
    json_strings: bool,
    /// JSON/SSE 按协议载体解码后恢复;不得在序列化后的整个响应上盲替换。
    json: Option<Box<json::JsonRestorer>>,
    output_limit: Option<usize>,
    overflowed: bool,
    #[cfg(test)]
    long_prefix_scans: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    sliding_window_work: usize,
}

impl TokenRestorer {
    pub fn new(vault: Vec<(String, String)>) -> Self {
        Self::with_matcher(vault.into())
    }

    pub fn new_json(vault: Vec<(String, String)>) -> Self {
        Self::with_json_matcher(vault.into())
    }

    /// HTTP 层已认定的 SSE 不再按首字节猜 JSON body,异常未终止事件也有界。
    pub fn new_sse(vault: Vec<(String, String)>) -> Self {
        Self::with_sse_matcher(vault.into())
    }

    fn with_matcher(matcher: RestoreMatcher) -> Self {
        Self {
            matcher,
            restored: Default::default(),
            hold: Vec::new(),
            hold_start: 0,
            prefix_witness: None,
            prefix_hint_state: None,
            prefix_hint_disabled: false,
            seed_deadline: 0,
            prefix_state: None,
            matches: ResponseMatches::default(),
            emitted_end: 0,
            history: Vec::new(),
            odd_backslashes: Vec::new(),
            last_backslash_odd: false,
            literal_hashes: HashCheckpoints::default(),
            json_strings: false,
            json: None,
            output_limit: None,
            overflowed: false,
            #[cfg(test)]
            long_prefix_scans: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            sliding_window_work: 0,
        }
    }

    fn with_json_matcher(matcher: RestoreMatcher) -> Self {
        let mut restorer = Self::default();
        if !matcher.is_empty() {
            restorer.json = Some(Box::new(json::JsonRestorer::new(matcher)));
        }
        restorer
    }

    pub(super) fn with_sse_matcher(matcher: RestoreMatcher) -> Self {
        let mut restorer = Self::with_json_matcher(matcher);
        if let Some(json) = &mut restorer.json {
            json.set_sse();
        }
        restorer
    }

    #[cfg(test)]
    pub(super) fn restore_document(
        text: &str,
        matcher: RestoreMatcher,
        limit: usize,
    ) -> Option<(Vec<u8>, Vec<(String, u64)>)> {
        Self::restore_decoded_document(
            text,
            decode_non_stream_json(text.as_bytes()).ok(),
            matcher,
            limit,
        )
    }

    pub(super) fn restore_decoded_document(
        text: &str,
        value: Option<serde_json::Value>,
        matcher: RestoreMatcher,
        limit: usize,
    ) -> Option<(Vec<u8>, Vec<(String, u64)>)> {
        if let Some(value) = value {
            return Self::restore_json_document(value, matcher, limit);
        }
        let mut restorer = Self::with_matcher(matcher);
        let out = restorer.restore_complete_text(text.as_bytes(), Some(limit))?;
        Some((out, restorer.take_restored()))
    }

    pub(super) fn restore_json_document(
        value: serde_json::Value,
        matcher: RestoreMatcher,
        limit: usize,
    ) -> Option<(Vec<u8>, Vec<(String, u64)>)> {
        let mut restorer = json::JsonRestorer::new(matcher);
        let out = restorer.restore_document(value, Some(limit))?;
        Some((out, restorer.take_restored()))
    }

    fn restore_complete_text(&mut self, bytes: &[u8], limit: Option<usize>) -> Option<Vec<u8>> {
        if self.matcher.is_empty() {
            return limit
                .is_none_or(|limit| bytes.len() <= limit)
                .then(|| bytes.to_vec());
        }
        // 非流式标量也分段选取候选，避免为整份大文档同时登记所有命中。
        let mut stream = self.fresh();
        stream.output_limit = limit;
        let mut out = stream.feed(bytes);
        if stream.has_failed() {
            return None;
        }
        stream.output_limit = limit.map(|limit| limit - out.len());
        let tail = stream.finish();
        if stream.has_failed() || !append_output(&mut out, &tail, limit) {
            return None;
        }
        for (pattern, count) in stream.restored {
            *self.restored.entry(pattern).or_insert(0) += count;
        }
        Some(out)
    }

    /// 标量/参数流共用已编译匹配表,各自只持有独立的有界滑窗和计数。
    fn fresh(&self) -> Self {
        let mut restorer = Self::with_matcher(self.matcher.clone());
        restorer.json_strings = self.json_strings;
        restorer.output_limit = self.output_limit;
        restorer
    }

    fn argument_template(&self) -> Self {
        let mut restorer = self.fresh();
        restorer.json_strings = true;
        restorer
    }

    /// 仅计未发出的字节；已发前缀在摊销压缩前仍可能占据存储。
    fn pending_len(&self) -> usize {
        self.hold.len() - self.hold_start
    }

    fn append_backslash_parity(out: &mut Vec<bool>, odd: &mut bool, chunk: &[u8]) {
        out.extend(chunk.iter().map(|&byte| {
            *odd = byte == b'\\' && !*odd;
            *odd
        }));
    }

    /// 投喂一个 chunk,返回可安全发出的字节。
    ///
    /// 只有可能在下一片补成令牌的后缀、跨安全点的完整匹配、以及待定右边界
    /// 需要留在滑窗。增量索引超限时，长前缀按定长索引过滤后有界比较。
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        if let Some(json) = &mut self.json {
            return json.feed(chunk);
        }
        if self.overflowed {
            return Vec::new();
        }
        if self.matcher.is_empty() {
            return chunk.to_vec();
        }
        if chunk.len() <= MATCH_BATCH_BYTES {
            return self.feed_text(chunk);
        }
        // 一个传输分片可能含大量已完成匹配。分批释放已就绪前缀，限制候选索引峰值。
        let limit = self.output_limit;
        let mut out = Vec::new();
        for part in chunk.chunks(MATCH_BATCH_BYTES) {
            self.output_limit = limit.map(|limit| limit - out.len());
            let restored = self.feed_text(part);
            if self.overflowed || !append_output(&mut out, &restored, limit) {
                self.overflowed = true;
                self.restored.clear();
                out.clear();
                break;
            }
        }
        self.output_limit = limit;
        out
    }

    fn feed_text(&mut self, chunk: &[u8]) -> Vec<u8> {
        let Some(ac) = &self.matcher.ac else {
            return chunk.to_vec();
        };
        let old_len = self.pending_len();
        self.hold.extend_from_slice(chunk);
        if self.json_strings {
            Self::append_backslash_parity(
                &mut self.odd_backslashes,
                &mut self.last_backslash_odd,
                chunk,
            );
        }
        let literal_base = match ac {
            ResponseAutomaton::ByLastByte(fallback) => {
                self.literal_hashes
                    .append(fallback.base, self.hold.len() - chunk.len(), chunk);
                Some(fallback.base)
            }
            _ => None,
        };
        let hold = &self.hold[self.hold_start..];
        let prefix = if matches!(ac, ResponseAutomaton::Indexed) {
            self.matcher.prefix_index.as_deref().map(|index| {
                let state = self.prefix_state.get_or_insert_with(|| index.start_state());
                (index, state)
            })
        } else {
            None
        };
        let mut input = MatchInput {
            bytes: hold,
            history: &self.history,
            odd_backslashes: self
                .odd_backslashes
                .get(self.hold_start..)
                .unwrap_or_default(),
            tokens: &self.matcher.tokens,
            hashes: literal_base.map(|_| HashContext {
                checkpoints: &self.literal_hashes,
                text: &self.hold,
                offset: self.hold_start,
            }),
            max_literal_len: None,
            offset: self.emitted_end,
            json: self.json_strings,
            eof: false,
        };
        let mut may_have_seed = true;
        let mut seed_overlap = old_len;
        if let Some(hint) = self
            .matcher
            .prefix_hint
            .as_ref()
            .filter(|_| !self.prefix_hint_disabled)
        {
            let state = self
                .prefix_hint_state
                .get_or_insert_with(|| hint.start_state());
            let had_tail = hint.may_have_long_tail(state);
            let advanced = hint.advance(state, hold, old_len, input.offset, |start| {
                start
                    .checked_sub(input.offset)
                    .is_some_and(|start| input.allows_left(start as usize))
            });
            match advanced {
                Some(false) if !had_tail => {
                    // 本分片内没有长令牌能在任何新位置完整结束。
                    input.max_literal_len = Some(hint.max_short_len());
                }
                Some(_) => {}
                None => {
                    self.prefix_hint_disabled = true;
                    self.prefix_hint_state = None;
                    // 旧分片可能已有尚未过期的种子；切换时从整个未发窗口重建。
                    seed_overlap = 0;
                }
            }
        }
        if let Some(seeds) = self
            .matcher
            .long_prefixes
            .as_ref()
            .filter(|_| self.prefix_hint_state.is_none())
        {
            self.seed_deadline = self
                .seed_deadline
                .max(seeds.latest_possible_end(input, seed_overlap));
            if self.seed_deadline <= input.offset + old_len as u128 {
                input.max_literal_len = Some(seeds.max_short_len);
            }
            may_have_seed = self.seed_deadline > input.offset + hold.len() as u128;
        }
        self.matches.scan(ac, input, old_len, prefix);
        #[cfg(test)]
        {
            self.sliding_window_work += chunk.len();
        }
        if let Some(index) = self.prefix_witness.take() {
            let token = self.matcher.tokens[index].as_bytes();
            if self.hold.len() - self.hold_start < token.len()
                && token.get(old_len..self.hold.len() - self.hold_start) == Some(chunk)
            {
                self.prefix_witness = Some(index);
                return Vec::new();
            }
        }
        let ready_limit = self.matches.safe_end(self.emitted_end, hold.len());
        if ready_limit == 0 {
            return Vec::new();
        }
        let window_start = hold
            .len()
            .saturating_sub(self.matcher.max_token_len.saturating_sub(1));
        let indexed = self
            .matcher
            .prefix_index
            .as_ref()
            .zip(self.prefix_state.as_ref());
        let strict_depth = match ac {
            ResponseAutomaton::Sparse(trie) => {
                Some(trie.nodes[self.matches.state as usize].strict_depth as usize)
            }
            ResponseAutomaton::Indexed => indexed.map(|(index, state)| index.depth(state)),
            ResponseAutomaton::ByLastByte(_) => None,
        };
        let mut witness = None;
        let safe = if let Some(raw_depth) = strict_depth {
            let max_depth = hold.len() - window_start;
            let allows = |depth| input.allows_left(hold.len() - depth);
            let depth = if raw_depth == 0 {
                0
            } else if raw_depth <= max_depth && allows(raw_depth) {
                raw_depth
            } else {
                // 较长原始前缀可能因左邻失效；保留失败链上仍合法的较短重叠。
                let limit = self.matches.prefix_start_limit(input).min(ready_limit);
                let min_depth = hold.len() - limit + 1;
                if min_depth > max_depth {
                    0
                } else if let ResponseAutomaton::Sparse(trie) = ac {
                    trie.depth_at(self.matches.state, min_depth, max_depth, &allows)
                } else {
                    let (index, state) = indexed.expect("增量前缀已有索引和状态");
                    index.depth_at(state, min_depth, max_depth, &allows)
                }
            };
            let safe = hold.len() - depth;
            if safe == 0 {
                return Vec::new();
            }
            safe
        } else {
            let impossible_end = chunk
                .iter()
                .rposition(|&byte| {
                    self.matcher.token_bytes[usize::from(byte) / 64] & (1u64 << (byte % 64)) == 0
                })
                .map_or(0, |at| old_len + at + 1);
            let window_start = window_start.max(impossible_end);
            let limit = self.matches.prefix_start_limit(input).min(ready_limit);
            let hint = self
                .matcher
                .prefix_hint
                .as_ref()
                .zip(self.prefix_hint_state.as_ref());
            let depth = hint.map(|(hint, state)| {
                // 提示器精确跟踪有效的长前缀和分支，较短候选另作精确比较。
                let min_depth = hold.len() - limit + 1;
                let max_depth = hold.len() - window_start;
                hint.depth_at(state, min_depth, max_depth, |depth| {
                    input.allows_left(hold.len() - depth)
                })
            });
            if let Some(Some(depth)) = depth {
                let start = hold.len() - depth;
                self.short_prefix_start(input, window_start, limit.min(start), EXACT_PREFIX_BYTES)
                    .unwrap_or(start)
            } else {
                if matches!(depth, Some(None)) {
                    self.prefix_hint_disabled = true;
                    self.prefix_hint_state = None;
                    self.seed_deadline = self
                        .matcher
                        .long_prefixes
                        .as_ref()
                        .map_or(0, |seeds| seeds.latest_possible_end(input, 0));
                    may_have_seed = self.seed_deadline > input.offset + hold.len() as u128;
                }
                if let Some((start, exact)) = may_have_seed
                    .then(|| self.long_prefix_start(input, window_start, limit))
                    .flatten()
                {
                    witness = exact.map(|index| (start, index));
                    start
                } else {
                    self.short_prefix_start(input, window_start, limit, EXACT_PREFIX_BYTES)
                        .unwrap_or(hold.len())
                }
            }
        };
        let proposed = safe.min(ready_limit);
        let (out, safe) = Self::emit_matches(
            &mut self.matches.ready,
            &self.matcher.originals,
            &mut self.restored,
            hold,
            self.emitted_end,
            proposed,
            self.json_strings,
            self.output_limit,
            &mut self.overflowed,
        );
        if self.overflowed {
            self.hold.clear();
            self.hold_start = 0;
            self.history.clear();
            self.odd_backslashes.clear();
            self.literal_hashes = HashCheckpoints::default();
            self.prefix_hint_state = None;
            self.seed_deadline = 0;
            self.matches = ResponseMatches::default();
            self.restored.clear();
            return Vec::new();
        }
        if safe != 0 {
            self.remember_emitted_tail(safe);
            self.emitted_end += safe as u128;
            self.hold_start += safe;
            let remaining = self.hold.len() - self.hold_start;
            if remaining < EXACT_PREFIX_BYTES {
                self.seed_deadline = 0;
            }
            // 未来候选只能从未发送的后缀开始，缩短状态可跳过已发送的终态链。
            match &self.matcher.ac {
                Some(ResponseAutomaton::Sparse(trie)) => {
                    self.matches.state = trie.retain_suffix(self.matches.state, remaining);
                }
                Some(ResponseAutomaton::Indexed) => {
                    if let Some((index, state)) = self
                        .matcher
                        .prefix_index
                        .as_ref()
                        .zip(self.prefix_state.as_mut())
                    {
                        index.retain_suffix(state, remaining);
                    }
                }
                _ => {}
            }
            if let Some((hint, state)) = self
                .matcher
                .prefix_hint
                .as_ref()
                .zip(self.prefix_hint_state.as_mut())
            {
                hint.retain_suffix(state, remaining);
            }
            if self.hold_start >= remaining {
                #[cfg(test)]
                {
                    self.sliding_window_work += remaining;
                }
                self.hold.drain(..self.hold_start);
                if let Some(base) = literal_base {
                    self.literal_hashes.hashes.clear();
                    self.literal_hashes.last = 0;
                    self.literal_hashes.append(base, 0, &self.hold);
                }
                if self.json_strings {
                    self.odd_backslashes.drain(..self.hold_start);
                }
                self.hold_start = 0;
            }
            // 多条参数流可交错存活；按剩余窗释放已发大块的容量。
            if self.hold_start == 0
                && self.hold.capacity() > self.hold.len().max(EXACT_PREFIX_BYTES) * 2
            {
                self.hold.shrink_to_fit();
                self.odd_backslashes.shrink_to_fit();
                self.literal_hashes.hashes.shrink_to_fit();
            }
        }
        // 活动窗口确实从查到的前缀起点开始时，复用那次有界比较的结果。
        if let Some((start, index)) = witness {
            if start == safe {
                self.prefix_witness = Some(index);
            }
        }
        out
    }

    fn remember_emitted_tail(&mut self, end: usize) {
        let context = LeftContext {
            history: &self.history,
            current: &self.hold[self.hold_start..self.hold_start + end],
            odd_backslashes: self
                .odd_backslashes
                .get(self.hold_start..)
                .unwrap_or_default(),
        };
        let start = context.len().saturating_sub(HISTORY_BYTES);
        // 若截断点落在反斜杠串内，前置一个反斜杠以保留省略部分的奇偶。
        let retain_odd = self.json_strings
            && context.byte(start) == Some(b'\\')
            && start
                .checked_sub(1)
                .is_some_and(|last| context.has_odd_backslash_run(last));
        let mut tail = [b'\\'; HISTORY_BYTES + 1];
        let offset = usize::from(retain_odd);
        let bytes = &mut tail[offset..offset + context.len() - start];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = context.byte(start + index).expect("仅复制现有字节");
        }
        let len = offset + bytes.len();
        self.history.clear();
        self.history.extend_from_slice(&tail[..len]);
    }

    fn has_token_prefix(&self, suffix: &[u8]) -> bool {
        let tokens = &self.matcher.tokens;
        let first = tokens.partition_point(|token| token.as_bytes() <= suffix);
        tokens
            .get(first)
            .is_some_and(|token| token.as_bytes().starts_with(suffix))
    }

    fn short_prefix_start(
        &self,
        input: MatchInput<'_>,
        window_start: usize,
        limit: usize,
        max_len: usize,
    ) -> Option<usize> {
        let start = input.bytes.len().saturating_sub(max_len.saturating_sub(1));
        (window_start.max(start)..limit)
            .find(|&at| input.allows_left(at) && self.has_token_prefix(&input.bytes[at..]))
    }

    /// 共享字典按字节排序。找到一个完整证据即可结束，不必再寻找区间下界。
    fn prefix_probe(&self, suffix: &[u8], remaining: &mut usize) -> PrefixProbe {
        let tokens = &self.matcher.tokens;
        let (mut low, mut high) = (0, tokens.len());
        while low < high {
            let mid = low + (high - low) / 2;
            let token = tokens[mid].as_bytes();
            let mut order = token.len().cmp(&suffix.len());
            let mut full_prefix = token.len() > suffix.len();
            for (&a, &b) in token.iter().zip(suffix) {
                let Some(left) = remaining.checked_sub(1) else {
                    return PrefixProbe::BudgetExhausted;
                };
                *remaining = left;
                if a != b {
                    order = a.cmp(&b);
                    full_prefix = false;
                    break;
                }
            }
            if full_prefix {
                return PrefixProbe::Found(mid);
            }
            if order != std::cmp::Ordering::Greater {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        PrefixProbe::Absent
    }

    fn long_prefix_start(
        &self,
        input: MatchInput<'_>,
        window_start: usize,
        left_limit: usize,
    ) -> Option<(usize, Option<usize>)> {
        #[cfg(test)]
        self.long_prefix_scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let prefixes = self.matcher.long_prefixes.as_ref()?;
        if window_start >= left_limit {
            return None;
        }
        let hold = input.bytes;
        let end = hold.len().min(left_limit + EXACT_PREFIX_BYTES - 1);
        let window = &hold[window_start..end];
        if window.len() < EXACT_PREFIX_BYTES {
            return None;
        }
        // 重复定长前缀可能造成大量长后缀比较。耗尽预算时，保守保留本次候选。
        let mut remaining = (hold.len() - window_start).saturating_mul(4);
        prefixes
            .matcher
            .find_overlapping_iter(window)
            .map(|m| window_start + m.start())
            .find_map(|start| {
                if !input.allows_left(start) {
                    return None;
                }
                match self.prefix_probe(&hold[start..], &mut remaining) {
                    PrefixProbe::Found(index) => Some((start, Some(index))),
                    PrefixProbe::Absent => None,
                    PrefixProbe::BudgetExhausted => Some((start, None)),
                }
            })
    }

    /// 冲刷尾部(最后一拍):剩余 hold 全量替换后清空
    pub fn finish(&mut self) -> Vec<u8> {
        if let Some(json) = &mut self.json {
            return json.finish();
        }
        if self.overflowed {
            return Vec::new();
        }
        let Some(ac) = &self.matcher.ac else {
            return Vec::new();
        };
        let hold = &self.hold[self.hold_start..];
        self.matches.scan(
            ac,
            MatchInput {
                bytes: hold,
                history: &self.history,
                odd_backslashes: self
                    .odd_backslashes
                    .get(self.hold_start..)
                    .unwrap_or_default(),
                tokens: &self.matcher.tokens,
                hashes: matches!(ac, ResponseAutomaton::ByLastByte(_)).then_some(HashContext {
                    checkpoints: &self.literal_hashes,
                    text: &self.hold,
                    offset: self.hold_start,
                }),
                max_literal_len: None,
                offset: self.emitted_end,
                json: self.json_strings,
                eof: true,
            },
            hold.len(),
            None,
        );
        let (out, _) = Self::emit_matches(
            &mut self.matches.ready,
            &self.matcher.originals,
            &mut self.restored,
            hold,
            self.emitted_end,
            hold.len(),
            self.json_strings,
            self.output_limit,
            &mut self.overflowed,
        );
        self.hold.clear();
        self.hold_start = 0;
        self.history.clear();
        self.odd_backslashes.clear();
        self.last_backslash_odd = false;
        self.literal_hashes = HashCheckpoints::default();
        self.prefix_witness = None;
        self.prefix_hint_state = None;
        self.prefix_hint_disabled = false;
        self.seed_deadline = 0;
        self.prefix_state = None;
        self.matches = ResponseMatches::default();
        self.emitted_end = 0;
        if self.overflowed {
            self.restored.clear();
        }
        out
    }

    pub fn is_passthrough(&self) -> bool {
        self.matcher.is_empty() && self.json.is_none()
    }

    /// SSE 载体/待决参数状态越界时由 server 发送既有协议错误终帧。
    pub fn has_failed(&self) -> bool {
        self.overflowed || self.json.as_ref().is_some_and(|json| json.has_failed())
    }

    /// 取走本次响应的恢复回报(令牌 → 次数),取后清空。
    pub fn take_restored(&mut self) -> Vec<(String, u64)> {
        if let Some(json) = &mut self.json {
            return json.take_restored();
        }
        self.restored
            .drain()
            .map(|(i, n)| (self.matcher.tokens.get(i).cloned().unwrap_or_default(), n))
            .filter(|(t, _)| !t.is_empty())
            .collect()
    }

    /// 按起点处理已通过边界的候选。跨安全点时先保留整个匹配。
    fn emit_matches(
        ready: &mut BTreeMap<u128, (u128, usize)>,
        originals: &[String],
        restored: &mut std::collections::HashMap<usize, u64>,
        buf: &[u8],
        offset: u128,
        mut emit_end: usize,
        json: bool,
        output_limit: Option<usize>,
        overflowed: &mut bool,
    ) -> (Vec<u8>, usize) {
        let initial_capacity = output_limit.map_or(emit_end, |limit| emit_end.min(limit));
        let mut out = Vec::with_capacity(initial_capacity);
        let mut cursor = 0;
        while let Some((&start, &(end, pattern))) = ready.first_key_value() {
            let start = (start - offset) as usize;
            let end = (end - offset) as usize;
            if start < cursor {
                ready.pop_first();
                continue;
            }
            if start >= emit_end {
                break;
            }
            if end > emit_end {
                emit_end = start;
                break;
            }
            ready.pop_first();
            if !append_output(&mut out, &buf[cursor..start], output_limit) {
                *overflowed = true;
                return (Vec::new(), 0);
            }
            let truth = &originals[pattern];
            let appended = if json {
                json::append_string_contents(&mut out, truth, output_limit)
            } else {
                append_output(&mut out, truth.as_bytes(), output_limit)
            };
            if !appended {
                *overflowed = true;
                return (Vec::new(), 0);
            }
            *restored.entry(pattern).or_insert(0) += 1;
            cursor = end;
        }
        if !append_output(&mut out, &buf[cursor..emit_end], output_limit) {
            *overflowed = true;
            return (Vec::new(), 0);
        }
        (out, emit_end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault() -> Vec<(String, String)> {
        vec![
            (
                "user-a1b2c3d4@example.com".into(),
                "zhangwei@acme.com".into(),
            ),
            ("sk-X9f2kLm4".into(), "sk-realSecret99".into()),
        ]
    }

    #[test]
    fn invalid_boundary_matches_do_not_hide_valid_overlaps() {
        let entries = vec![("---foo---".into(), "restored".into())];
        let input = b"x---foo-----foo---";
        let expected = b"x---foo--restored";
        let mut complete = TokenRestorer::new(entries.clone());
        assert_eq!(
            complete.restore_complete_text(input, None).unwrap(),
            expected
        );
        assert_eq!(complete.take_restored(), vec![("---foo---".into(), 1)]);
        for mid in 0..=input.len() {
            let mut stream = TokenRestorer::new(entries.clone());
            let mut out = stream.feed(&input[..mid]);
            out.extend(stream.feed(&input[mid..]));
            out.extend(stream.finish());
            assert_eq!(out, expected, "split {mid}");
            assert_eq!(stream.take_restored(), vec![("---foo---".into(), 1)]);
        }
    }

    #[test]
    fn longer_boundary_rejected_candidate_leaves_shorter_match() {
        let entries = vec![
            ("abc".into(), "restored".into()),
            ("abc--".into(), "wrong".into()),
        ];
        let input = b"abc--x";
        let expected = b"restored--x";
        for mid in 0..=input.len() {
            let mut stream = TokenRestorer::new(entries.clone());
            let mut out = stream.feed(&input[..mid]);
            out.extend(stream.feed(&input[mid..]));
            out.extend(stream.finish());
            assert_eq!(out, expected, "split {mid}");
            assert_eq!(stream.take_restored(), vec![("abc".into(), 1)]);
        }
    }

    #[test]
    fn bounded_index_fallback_preserves_overlap_and_selection() {
        let entries = vec![
            ("---foo---".into(), "first".into()),
            ("abc".into(), "second".into()),
            ("abc--".into(), "wrong".into()),
        ];
        let input = b"x---foo-----foo--- abc--x";
        let expected = b"x---foo--first second--x";
        for step in 1..=input.len() {
            let mut stream = TokenRestorer::new(entries.clone());
            stream.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
                LiteralFallback::new(&stream.matcher.tokens),
            )));
            let mut out = Vec::new();
            for chunk in input.chunks(step) {
                out.extend(stream.feed(chunk));
            }
            out.extend(stream.finish());
            assert_eq!(out, expected, "step {step}");
        }
    }

    #[test]
    fn literal_fallback_skips_full_comparison_for_invalid_left_boundary() {
        let mut stream = TokenRestorer::new(vec![("Zabc".into(), "private".into())]);
        stream.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
            LiteralFallback::new(&stream.matcher.tokens),
        )));
        let mut out = stream.feed(b"xZabc!");
        let checks = stream.matches.literal_checks;
        out.extend(stream.finish());
        assert_eq!(out, b"xZabc!");
        assert!(stream.take_restored().is_empty());
        assert_eq!(checks, 0);
    }

    #[test]
    fn literal_fallback_verifies_pending_candidate_only_once() {
        for (tail, expected) in [
            (b".!".as_slice(), b"private.!".as_slice()),
            (b".x".as_slice(), b"Zabc.x".as_slice()),
        ] {
            let mut stream = TokenRestorer::new(vec![("Zabc".into(), "private".into())]);
            stream.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
                LiteralFallback::new(&stream.matcher.tokens),
            )));
            let mut out = stream.feed(b"Zabc");
            out.extend(stream.feed(&tail[..1]));
            out.extend(stream.feed(&tail[1..]));
            let checks = stream.matches.literal_checks;
            out.extend(stream.finish());
            assert_eq!(out, expected);
            assert_eq!(checks, 1);
        }
    }

    #[test]
    fn periodic_boundary_rejection_scans_input_incrementally() {
        // 每四字节出现一个完整原始匹配，但其右侧字母让令牌无效。
        let token = format!("{}:a", ":aa:".repeat(2048));
        let input = ":aa:".repeat(6144);
        let mut stream = TokenRestorer::new(vec![(token, "wrong".into())]);
        let mut out = Vec::new();
        for bytes in input.as_bytes().chunks(13) {
            out.extend(stream.feed(bytes));
        }
        out.extend(stream.finish());
        assert_eq!(out, input.as_bytes());
        assert!(stream.take_restored().is_empty());
        assert!(stream.sliding_window_work < input.len() * 8);
    }

    #[test]
    fn dense_suffix_candidates_remain_linear_across_single_byte_chunks() {
        let entries = (1..=128)
            .map(|len| ("a".repeat(len), format!("value-{len}")))
            .collect();
        let input = "a".repeat(4096);
        let mut stream = TokenRestorer::new(entries);
        let mut out = Vec::new();
        for byte in input.as_bytes() {
            out.extend(stream.feed(std::slice::from_ref(byte)));
        }
        let checks = stream.matches.sparse_output_checks;
        out.extend(stream.finish());
        assert_eq!(out, input.as_bytes());
        assert!(stream.take_restored().is_empty());
        assert!(checks < input.len() * 8, "candidate checks: {checks}");
    }

    #[test]
    fn oversized_index_supplies_exact_candidates_without_literal_comparisons() {
        let token = format!("{}a_", "_".repeat(SPARSE_PREFIX_MAX_STATES));
        let mut stream = TokenRestorer::new(vec![(token, "wrong".into())]);
        assert!(matches!(
            stream.matcher.prefix_index.as_ref().unwrap().automaton,
            PrefixAutomaton::Kmp { .. }
        ));
        let input = "_".repeat(SPARSE_PREFIX_MAX_STATES * 2);
        let mut out = stream.feed(input.as_bytes());
        assert_eq!(stream.matches.literal_checks, 0);
        out.extend(stream.finish());
        assert_eq!(out, input.as_bytes());
        assert!(stream.take_restored().is_empty());
    }

    #[test]
    fn invalid_left_prefix_does_not_exhaust_sse_pending_budget() {
        let token = format!("Z{}B", "a".repeat(1_060_000));
        let mut stream = TokenRestorer::new_sse(vec![(token, "original".into())]);
        let text = format!("xZ{}!", "a".repeat(1_050_000));
        let mut output = Vec::new();
        for (index, chunk) in text.as_bytes().chunks(60_000).enumerate() {
            let chunk = std::str::from_utf8(chunk).unwrap();
            let event = serde_json::json!({"choices": [{"index":0, "delta":{"content":chunk}}]});
            output.extend(stream.feed(format!("data: {event}\n\n").as_bytes()));
            assert!(!stream.has_failed(), "frame {index}");
        }
        output.extend(stream.feed(b"data: [DONE]\n\n"));
        output.extend(stream.finish());
        let mut restored = String::new();
        for data in std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
        {
            let event: serde_json::Value = serde_json::from_str(data).unwrap();
            restored.push_str(event["choices"][0]["delta"]["content"].as_str().unwrap());
        }
        assert_eq!(restored, text);
        assert!(stream.take_restored().is_empty());
    }

    #[test]
    fn invalid_left_prefix_keeps_a_shorter_valid_overlap() {
        let entries = vec![("----X".into(), "restored".into())];
        let check = |mut stream: TokenRestorer| {
            assert_eq!(stream.feed(b"x----"), b"x--");
            assert_eq!(stream.feed(b"--X!"), b"restored!");
            assert!(stream.finish().is_empty());
            assert_eq!(stream.take_restored(), vec![("----X".into(), 1)]);
        };
        check(TokenRestorer::new(entries.clone()));

        let mut kmp = TokenRestorer::new(entries.clone());
        kmp.matcher.ac = Some(ResponseAutomaton::Indexed);
        kmp.matcher.prefix_index =
            PrefixIndex::build_kmp(&kmp.matcher.tokens, vec![0], 5).map(Arc::new);
        check(kmp);

        let mut stems = TokenRestorer::new(entries.clone());
        stems.matcher.ac = Some(ResponseAutomaton::Indexed);
        stems.matcher.prefix_index = Some(Arc::new(PrefixIndex {
            automaton: PrefixAutomaton::Stems(
                StemIndex::build(Arc::clone(&stems.matcher.tokens), vec![0], 1, 64).unwrap(),
            ),
        }));
        check(stems);

        let mut fallback = TokenRestorer::new(entries);
        fallback.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
            LiteralFallback::new(&fallback.matcher.tokens),
        )));
        check(fallback);

        let prefix = "-".repeat(300);
        let mut fallback = TokenRestorer::new(vec![(format!("{prefix}X"), "restored".into())]);
        fallback.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
            LiteralFallback::new(&fallback.matcher.tokens),
        )));
        fallback.matcher.long_prefixes =
            LongPrefixes::build(&fallback.matcher.tokens).map(Arc::new);
        assert_eq!(fallback.feed(format!("x{prefix}").as_bytes()), b"x--");
        assert_eq!(fallback.feed(b"--X!"), b"restored!");
        assert!(fallback.finish().is_empty());
    }

    #[test]
    fn json_strict_prefix_checks_decoded_left_context_across_chunks() {
        let restorer = TokenRestorer::new(vec![("namedX".into(), "original".into())]);
        let mut stream = restorer.argument_template();
        assert_eq!(stream.feed(br"\u0061"), br"\u0061");
        assert_eq!(stream.feed(b"named"), b"named");
        assert_eq!(stream.feed(b"X!"), b"X!");
        assert!(stream.finish().is_empty());
        assert!(stream.take_restored().is_empty());
    }

    #[test]
    fn long_shared_stem_keeps_small_fragments_incremental() {
        use std::sync::atomic::Ordering::Relaxed;

        let stem = "_".repeat(SPARSE_PREFIX_MAX_STATES);
        let entries = (0..9)
            .map(|i| (format!("{stem}a{i}_"), format!("value-{i}")))
            .collect();
        let mut stream = TokenRestorer::new(entries);
        assert!(stream.feed(stem.as_bytes()).is_empty());
        let page = b"________________________________________________________________";
        let mut out = Vec::new();
        for _ in 0..192 {
            out.extend(stream.feed(page));
        }
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);
        out.extend(stream.feed(b"a8_!"));
        out.extend(stream.finish());
        let expected = format!("{}value-8!", "_".repeat(page.len() * 192));
        assert_eq!(out, expected.as_bytes());
        assert_eq!(stream.take_restored(), vec![(format!("{stem}a8_"), 1)]);
    }

    #[test]
    fn prefix_probe_reuses_the_first_exact_witness_within_budget() {
        let common = "_".repeat(4096);
        let entries = (0..9)
            .map(|i| (format!("{common}a{i}"), format!("value-{i}")))
            .collect();
        let stream = TokenRestorer::new(entries);
        let mut remaining = common.len();
        let PrefixProbe::Found(index) = stream.prefix_probe(common.as_bytes(), &mut remaining)
        else {
            panic!("一次完整字节比较已证明此前缀");
        };
        assert!(stream.matcher.tokens[index]
            .as_bytes()
            .starts_with(common.as_bytes()));
        assert_eq!(remaining, 0);
    }

    #[test]
    fn disjoint_oversized_prefixes_advance_without_rescanning_the_window() {
        use std::sync::atomic::Ordering::Relaxed;

        let prefix = "_".repeat(SPARSE_PREFIX_MAX_STATES);
        let mut entries = vec![(format!("{prefix}A"), "first".into())];
        entries.extend((0..89).map(|i| (format!("_{i:02}{prefix}B"), format!("value-{i}"))));
        let mut stream = TokenRestorer::new(entries);
        assert!(stream.matcher.prefix_hint.is_some());
        let split = EXACT_PREFIX_BYTES - 1;
        assert!(stream.feed(&prefix.as_bytes()[..split]).is_empty());
        assert!(stream.feed(&prefix.as_bytes()[split..]).is_empty());
        let mut out = Vec::new();
        for _ in 0..192 {
            out.extend(stream.feed(&[b'_'; 64]));
        }
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);
        out.extend(stream.feed(b"A!"));
        out.extend(stream.finish());
        assert_eq!(out, format!("{}first!", "_".repeat(192 * 64)).as_bytes());
        assert_eq!(stream.take_restored(), vec![(format!("{prefix}A"), 1)]);
    }

    #[test]
    fn abandoning_sparse_prefix_hint_recovers_an_older_seed() {
        let token = format!("Z{}B", "a".repeat(400));
        let mut stream = TokenRestorer::new(vec![(token.clone(), "restored".into())]);
        let tokens = &stream.matcher.tokens;
        stream.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
            LiteralFallback::new(tokens),
        )));
        stream.matcher.prefix_index = None;
        stream.matcher.long_prefixes = LongPrefixes::build(tokens).map(Arc::new);
        stream.matcher.prefix_hint =
            PrefixHint::build(Arc::clone(tokens), EXACT_PREFIX_BYTES, 4096).map(Arc::new);

        assert!(stream.feed(&token.as_bytes()[..300]).is_empty());
        let state = stream.prefix_hint_state.as_mut().expect("应启用前缀提示");
        PrefixHint::force_budget_exhaustion(state);

        assert!(stream.feed(&token.as_bytes()[300..380]).is_empty());
        assert!(stream.prefix_hint_disabled);
        let tail = format!("{}!", &token[380..]);
        assert_eq!(stream.feed(tail.as_bytes()), b"restored!");
        assert!(stream.finish().is_empty());
        assert_eq!(stream.take_restored(), vec![(token, 1)]);
    }

    #[test]
    fn literal_fallback_checks_new_seed_bytes_across_fragment_boundaries() {
        use std::sync::atomic::Ordering::Relaxed;

        let alias = format!("Z{}B", "a".repeat(300));
        let mut stream = TokenRestorer::new(vec![
            (alias.clone(), "restored".into()),
            (format!("{alias}X"), "longer".into()),
        ]);
        stream.matcher.ac = Some(ResponseAutomaton::ByLastByte(Arc::new(
            LiteralFallback::new(&stream.matcher.tokens),
        )));
        stream.matcher.long_prefixes = LongPrefixes::build(&stream.matcher.tokens).map(Arc::new);
        let mut out = Vec::new();
        for _ in 0..128 {
            out.extend(stream.feed(b"ordinary "));
        }
        assert_eq!(out, "ordinary ".repeat(128).as_bytes());
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);

        let split = EXACT_PREFIX_BYTES - 1;
        assert!(stream.feed(&alias.as_bytes()[..split]).is_empty());
        assert!(stream.feed(&alias.as_bytes()[split..]).is_empty());
        assert!(stream.feed(b".").is_empty());
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);
        assert_eq!(stream.feed(b"!"), b"restored.!");
        assert!(stream.finish().is_empty());
        assert_eq!(stream.take_restored(), vec![(alias, 1)]);
    }

    #[test]
    fn oversized_long_branches_advance_over_their_shared_prefix() {
        use std::sync::atomic::Ordering::Relaxed;

        let common = "_".repeat(SPARSE_PREFIX_MAX_STATES);
        let tail = "b".repeat(33);
        let mut entries: Vec<_> = (0..9)
            .map(|i| (format!("{common}a{i}{tail}_"), format!("value-{i}")))
            .collect();
        entries.push(("tiny".into(), "small".into()));
        let mut stream = TokenRestorer::new(entries);
        assert!(stream.feed(b"ti").is_empty());
        assert_eq!(stream.feed(b"ny / "), b"small / ");
        assert!(stream.feed(common.as_bytes()).is_empty());
        let page = [b'_'; 64];
        let mut out = Vec::new();
        for _ in 0..192 {
            out.extend(stream.feed(&page));
        }
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);
        out.extend(stream.feed(format!("a8{tail}_!").as_bytes()));
        out.extend(stream.finish());
        let expected = format!("{}value-8!", "_".repeat(page.len() * 192));
        assert_eq!(out, expected.as_bytes());
        let restored: std::collections::HashMap<_, _> =
            stream.take_restored().into_iter().collect();
        assert_eq!(restored.get("tiny"), Some(&1));
        assert_eq!(restored.get(&format!("{common}a8{tail}_")), Some(&1));
        assert_eq!(restored.len(), 2);
    }

    #[test]
    fn complete_stems_with_impossible_branches_do_not_rescan() {
        use std::sync::atomic::Ordering::Relaxed;

        let stem = "_".repeat(SPARSE_PREFIX_MAX_STATES);
        let tail = "b".repeat(33);
        let aliases = (b'A'..=b'I')
            .map(|byte| {
                (
                    format!("{stem}{}{tail}", byte as char),
                    format!("value-{byte}"),
                )
            })
            .collect();
        let mut stream = TokenRestorer::new(aliases);
        let mut out = stream.feed(stem.as_bytes());
        for _ in 0..192 {
            out.extend(stream.feed(&[b'_'; 64]));
        }
        assert_eq!(stream.long_prefix_scans.load(Relaxed), 0);
        out.extend(stream.feed(format!("A{tail}!").as_bytes()));
        out.extend(stream.finish());
        assert_eq!(out, format!("{}value-65!", "_".repeat(192 * 64)).as_bytes());
        assert_eq!(stream.take_restored(), vec![(format!("{stem}A{tail}"), 1)]);
    }

    #[test]
    fn unindexed_long_aliases_filter_repeated_near_matches_before_comparison() {
        let common = "_".repeat(SPARSE_PREFIX_MAX_STATES);
        let tail = "b".repeat(33);
        let entries = (0..9)
            .map(|i| (format!("{common}a{i}{tail}_"), format!("value-{i}")))
            .collect();
        let mut stream = TokenRestorer::new(entries);
        assert!(matches!(
            stream.matcher.ac,
            Some(ResponseAutomaton::ByLastByte(_))
        ));
        let prefix = "_".repeat(SPARSE_PREFIX_MAX_STATES * 2 + 17);
        let mut out = stream.feed(prefix.as_bytes());
        assert_eq!(stream.matches.literal_checks, 0);
        let positive = format!(" / {common}a8{tail}_!");
        for part in positive.as_bytes().chunks(32767) {
            out.extend(stream.feed(part));
        }
        out.extend(stream.finish());
        assert_eq!(out, format!("{prefix} / value-8!").as_bytes());
        assert_eq!(
            stream.take_restored(),
            vec![(format!("{common}a8{tail}_"), 1)]
        );
    }

    #[test]
    fn dense_valid_matches_are_emitted_in_bounded_batches() {
        let mut stream = TokenRestorer::new(vec![("_".into(), "x".into())]);
        let len = MATCH_BATCH_BYTES * 4 + 5;
        let input = vec![b'_'; len];
        let mut out = stream.feed(&input);
        assert!(stream.matches.peak_ready <= MATCH_BATCH_BYTES);
        out.extend(stream.finish());
        assert_eq!(out, vec![b'x'; len]);
        assert_eq!(stream.take_restored(), vec![("_".into(), len as u64)]);
    }

    #[test]
    fn full_restore_round_trip() {
        let s = restore_tokens(
            "邮箱 user-a1b2c3d4@example.com 和 key sk-X9f2kLm4",
            &vault(),
        );
        assert_eq!(s, "邮箱 zhangwei@acme.com 和 key sk-realSecret99");
    }

    #[test]
    // brief 给定夹具逐字(token[..10].as_bytes());此处切片必为 ASCII 边界
    #[allow(clippy::sliced_string_as_bytes)]
    fn streaming_split_token_across_chunks() {
        // 令牌拆 3 段投喂,输出拼接后完整还原
        let mut r = TokenRestorer::new(vault());
        let token = "user-a1b2c3d4@example.com";
        let mut out = Vec::new();
        out.extend(r.feed(format!("data: {{\"text\":\"联{}", "").as_bytes()));
        out.extend(r.feed(token[..10].as_bytes()));
        out.extend(r.feed(token[10..18].as_bytes()));
        out.extend(r.feed(format!("{} 即可\"}}", &token[18..]).as_bytes()));
        out.extend(r.finish());
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("zhangwei@acme.com"));
        assert!(!s.contains("user-a1b2c3d4"));
    }

    #[test]
    fn streaming_non_token_prefix_passes_through() {
        let mut r = TokenRestorer::new(vault());
        let out = r.feed("user-xxxx 不是令牌,放心".as_bytes());
        let rest = r.finish();
        assert_eq!(
            String::from_utf8([out, rest].concat()).unwrap(),
            "user-xxxx 不是令牌,放心"
        );
    }

    #[test]
    fn streaming_tail_latency_under_one_chunk() {
        // feed 完整 token 后,至少前缀部分已出
        let mut r = TokenRestorer::new(vault());
        let out = r.feed(b"prefix sk-X9f2kLm4 suffix-more-bytes-here");
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("prefix"));
    }

    #[test]
    fn empty_vault_passthrough() {
        assert!(TokenRestorer::new(vec![]).is_passthrough());
    }

    #[test]
    fn overlapping_prefix_tokens_restore_longest() {
        // 终审 F-2:互前缀用户令牌(手工 token-map.json 可造出),
        // LeftmostLongest 保证还原文本里最长的那个,短令牌不抢匹配。
        let vault = vec![
            ("tok-abc".into(), "TRUTH-SHORT".into()),
            ("tok-abcdef".into(), "TRUTH-LONG".into()),
        ];
        let s = restore_tokens("甲 tok-abcdef 乙 tok-abc 丙", &vault);
        assert_eq!(s, "甲 TRUTH-LONG 乙 TRUTH-SHORT 丙");
        // 流式路径同口径
        let mut r = TokenRestorer::new(vault);
        let mut out = r.feed(b"x tok-abcdef y");
        out.extend(r.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "x TRUTH-LONG y");
    }

    #[test]
    fn empty_token_filtered_out() {
        // 终审 F-2:空 token 若进 AC 会每位置匹配、把 truth 插满全文;
        // 过滤后其余令牌正常还原,空对被静默丢弃。
        let vault = vec![
            ("".into(), "POISON".into()),
            ("tok-x".into(), "TRUTH-X".into()),
        ];
        let s = restore_tokens("a tok-x b", &vault);
        assert_eq!(s, "a TRUTH-X b");
        // 全空 vault 退化为直通(等价 empty vault)
        assert_eq!(
            restore_tokens("原文", &[("".into(), "POISON".into())]),
            "原文"
        );
        assert!(TokenRestorer::new(vec![("".into(), "POISON".into())]).is_passthrough());
    }

    #[test]
    fn restorer_reports_which_tokens_were_restored() {
        let vault = vec![
            ("kaytok_email_AAA".to_string(), "a@b.com".to_string()),
            ("kaytok_phone_BBB".to_string(), "13800000000".to_string()),
        ];
        let mut r = TokenRestorer::new(vault);
        let out1 = r.feed(b"contact kaytok_email_");
        let out2 = r.feed(b"AAA and kaytok_phone_BBB, again kaytok_email_AAA");
        let mut out = out1;
        out.extend_from_slice(&out2);
        out.extend_from_slice(&r.finish());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("a@b.com") && text.contains("13800000000"));
        let restored = r.take_restored();
        let email = restored
            .iter()
            .find(|(t, _)| t == "kaytok_email_AAA")
            .unwrap();
        assert_eq!(email.1, 2); // 跨 chunk 一次 + 尾部一次
        let phone = restored
            .iter()
            .find(|(t, _)| t == "kaytok_phone_BBB")
            .unwrap();
        assert_eq!(phone.1, 1);
        assert!(r.take_restored().is_empty()); // take 后清空
    }

    #[test]
    fn restorer_passthrough_reports_nothing() {
        let mut r = TokenRestorer::new(vec![]);
        let _ = r.feed(b"anything");
        let _ = r.finish();
        assert!(r.take_restored().is_empty());
    }

    #[test]
    fn token_embedded_in_longer_identifier_is_not_restored() {
        let mut r = TokenRestorer::new(vec![("13800138000".into(), "13911112222".into())]);
        let mut out = r.feed(b"id=xx13800138000yy and 13800138000");
        out.extend_from_slice(&r.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id=xx13800138000yy and 13911112222"
        );
    }

    #[test]
    fn token_after_emitted_identifier_byte_is_not_restored() {
        // 左边界跨 chunk:前缀 "a" 已发出,下一块恰以 11 位令牌开头 ——
        // 仍属更长标识符的一部分,不得恢复。
        let mut r = TokenRestorer::new(vec![("13800138000".into(), "13911112222".into())]);
        let mut out = r.feed(b"a");
        out.extend_from_slice(&r.feed(b"13800138000"));
        out.extend_from_slice(&r.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "a13800138000");
    }

    #[test]
    fn json_restore_escapes_truth_without_changing_semantic_value() {
        let truth = "-----BEGIN PRIVATE KEY-----\na\"b\\c\n-----END PRIVATE KEY-----";
        let mut r =
            TokenRestorer::new_json(vec![("kaytok_private-key_fixture".into(), truth.into())]);
        let input = br#"data: {"text":"kaytok_private-key_fixture"}"#;
        let mut out = Vec::new();
        for chunk in input.chunks(7) {
            out.extend_from_slice(&r.feed(chunk));
        }
        out.extend_from_slice(&r.finish());
        let text = String::from_utf8(out).unwrap();
        let event = text.strip_prefix("data: ").unwrap();
        let value: serde_json::Value = serde_json::from_str(event).unwrap();
        assert_eq!(value["text"], truth);
    }

    #[test]
    fn json_tool_arguments_restore_the_inner_json_value() {
        let truth = "a\"b\\c\nd";
        for input in [
            serde_json::json!({"choices":[{"message":{"tool_calls":[{
                "id":"kaytok_x", "type":"function",
                "function":{"name":"kaytok_x", "arguments":r#"{"value":"kaytok_x"}"#}
            }]}}]}),
            serde_json::json!({"output":[{
                "type":"function_call", "id":"kaytok_x", "name":"kaytok_x",
                "arguments":r#"{"value":"kaytok_x"}"#
            }]}),
        ] {
            let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), truth.into())]);
            let bytes = serde_json::to_vec(&input).unwrap();
            let mut out = Vec::new();
            for chunk in bytes.chunks(3) {
                out.extend(r.feed(chunk));
            }
            out.extend(r.finish());
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            let call = if input.get("choices").is_some() {
                &value["choices"][0]["message"]["tool_calls"][0]
            } else {
                &value["output"][0]
            };
            let function = call.get("function").unwrap_or(call);
            let args: serde_json::Value =
                serde_json::from_str(function["arguments"].as_str().unwrap())
                    .expect("agent 消费的内层参数必须仍是合法 JSON");
            assert_eq!(args["value"], truth);
            assert_eq!(call["id"], "kaytok_x", "协议身份不得按内容恢复");
            assert_eq!(function["name"], "kaytok_x");
        }
    }

    fn restored_sse_values(input: &[u8]) -> (Vec<serde_json::Value>, Vec<(String, u64)>) {
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "a\"b\\c\nd".into())]);
        let mut out = Vec::new();
        for chunk in input.chunks(3) {
            out.extend(r.feed(chunk));
        }
        out.extend(r.finish());
        let text = String::from_utf8(out).unwrap();
        let events = text
            .lines()
            .filter_map(|line| {
                let data = line.strip_prefix("data: ")?;
                (data != "[DONE]").then(|| serde_json::from_str(data).unwrap())
            })
            .collect();
        (events, r.take_restored())
    }

    #[test]
    fn chat_audio_preserves_binary_and_id_while_restoring_transcript() {
        let document = serde_json::json!({"choices":[{"message":{"role":"assistant","audio":{"id":"kaytok_x","data":"kaytok_x","transcript":"kaytok_x","extra":"kaytok_x"},"tool_calls":[{"type":"function","function":{"name":"save","arguments":"{\"audio\":{\"id\":\"kaytok_x\",\"data\":\"kaytok_x\"}}"}}]}},{"message":{"audio":{"id":{"value":"kaytok_x"},"data":["kaytok_x"]}}},{"message":{"audio":[{"id":"kaytok_x","data":"kaytok_x"}]}}]});
        let bytes = restore_fixture(
            &serde_json::to_vec(&document).unwrap(),
            vec![("kaytok_x".into(), "secret".into())],
            false,
        );
        let restored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let audio = &restored["choices"][0]["message"]["audio"];
        assert_eq!(audio["id"], "kaytok_x");
        assert_eq!(audio["data"], "kaytok_x");
        assert_eq!(audio["transcript"], "secret");
        assert_eq!(audio["extra"], "secret");
        let args: serde_json::Value = serde_json::from_str(
            restored["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args["audio"]["id"], "secret");
        assert_eq!(args["audio"]["data"], "secret");
        assert_eq!(
            restored["choices"][1]["message"]["audio"]["id"]["value"],
            "secret"
        );
        assert_eq!(
            restored["choices"][1]["message"]["audio"]["data"][0],
            "secret"
        );
        assert_eq!(
            restored["choices"][2]["message"]["audio"][0]["id"],
            "secret"
        );
        let mut input = String::new();
        for fragment in ["kay", "tok_x ", "kaytok_x", "suffix"] {
            let event = serde_json::json!({"id":"resp_1","choices":[{"index":0,"delta":{"audio":{"id":"kaytok_x","data":"kaytok_x","transcript":fragment}},"finish_reason":null}]});
            input.push_str(&format!("data: {event}\n\n"));
        }
        input.push_str("data: {\"id\":\"resp_1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        let output = restore_fixture(
            input.as_bytes(),
            vec![("kaytok_x".into(), "secret".into())],
            true,
        );
        let events = fixture_events(&output);
        let audio: Vec<_> = events
            .iter()
            .filter_map(|event| event.pointer("/choices/0/delta/audio"))
            .collect();
        assert!(audio
            .iter()
            .all(|item| item["id"] == "kaytok_x" && item["data"] == "kaytok_x"));
        let transcript: String = audio
            .iter()
            .filter_map(|item| item["transcript"].as_str())
            .collect();
        assert_eq!(transcript, "secret kaytok_xsuffix");
    }

    #[test]
    fn text_deltas_restore_across_events_without_matching_identifier_fragments() {
        for protocol in ["chat", "responses", "anthropic"] {
            let mut input = String::new();
            for fragment in ["kay", "tok_x ", "kaytok_x", "suffix"] {
                let event = match protocol {
                    "chat" => {
                        serde_json::json!({"id":"resp_1","choices":[{"index":0,"delta":{"content":fragment},"finish_reason":null}]})
                    }
                    "responses" => {
                        serde_json::json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":fragment})
                    }
                    _ => {
                        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":fragment}})
                    }
                };
                input.push_str(&format!("data: {event}\n\n"));
            }
            let end = match protocol {
                "chat" => {
                    serde_json::json!({"id":"resp_1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
                }
                "responses" => {
                    serde_json::json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"kaytok_x kaytok_xsuffix"})
                }
                _ => serde_json::json!({"type":"content_block_stop","index":0}),
            };
            input.push_str(&format!("data: {end}\n\n"));
            let (events, restored) = restored_sse_values(input.as_bytes());
            let text: String = events
                .iter()
                .filter_map(|event| match protocol {
                    "chat" => event["choices"][0]["delta"]["content"].as_str(),
                    "responses" if event["type"] == "response.output_text.delta" => {
                        event["delta"].as_str()
                    }
                    "anthropic" if event["type"] == "content_block_delta" => {
                        event["delta"]["text"].as_str()
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(text, "a\"b\\c\nd kaytok_xsuffix", "{protocol}");
            assert!(restored
                .iter()
                .any(|(token, count)| token == "kaytok_x" && *count >= 1));
        }
    }

    #[test]
    fn responses_function_call_encrypted_arguments_remain_opaque_in_json_and_sse() {
        let item = serde_json::json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"search",
            "arguments":"{\"value\":\"kaytok_x\"}","encrypted_function_args":["kaytok_x"],"extra":"kaytok_x"});
        let mixed = serde_json::json!({"type":"function_call","name":"search","call_id":"call_2","arguments":"{}","encrypted_function_args":["kaytok_x",{"value":"kaytok_x"}]});
        let other = serde_json::json!({"type":"message","role":"assistant","encrypted_function_args":["kaytok_x"]});
        let malformed =
            serde_json::json!({"type":"function_call","encrypted_function_args":["kaytok_x"]});
        for sse in [false, true] {
            let body = if sse {
                format!(
                    "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\n",
                    serde_json::json!({"type":"response.output_item.done","item":item}),
                    serde_json::json!({"type":"response.output_item.done","item":mixed}),
                    serde_json::json!({"type":"response.output_item.done","item":other}),
                    serde_json::json!({"type":"response.output_item.done","item":malformed})
                )
            } else {
                serde_json::json!({"object":"response","output":[item,mixed,other,malformed]})
                    .to_string()
            };
            let bytes = restore_fixture(
                body.as_bytes(),
                vec![("kaytok_x".into(), "secret".into())],
                sse,
            );
            let values = if sse {
                fixture_events(&bytes)
                    .into_iter()
                    .map(|value| value["item"].clone())
                    .collect::<Vec<_>>()
            } else {
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["output"]
                    .as_array()
                    .unwrap()
                    .clone()
            };
            assert_eq!(
                values[0]["encrypted_function_args"],
                serde_json::json!(["kaytok_x"]),
                "sse={sse}"
            );
            assert_eq!(values[0]["extra"], "secret");
            assert_eq!(values[0]["arguments"], "{\"value\":\"secret\"}");
            assert_eq!(
                values[1]["encrypted_function_args"],
                serde_json::json!(["secret",{"value":"secret"}])
            );
            assert_eq!(
                values[2]["encrypted_function_args"],
                serde_json::json!(["secret"])
            );
            assert_eq!(
                values[3]["encrypted_function_args"],
                serde_json::json!(["secret"])
            );
        }
    }

    #[test]
    fn responses_text_channels_isolate_content_indices_and_match_done_snapshots() {
        let mut input = String::new();
        for (index, delta) in [(0, "kay"), (1, "tok_x"), (0, "tok_x"), (1, " kaytok_x")] {
            let event = serde_json::json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":index,"delta":delta});
            input.push_str(&format!("data: {event}\n\n"));
        }
        for (index, text) in [(0, "kaytok_x"), (1, "tok_x kaytok_x")] {
            let event = serde_json::json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":index,"text":text});
            input.push_str(&format!("data: {event}\n\n"));
        }
        let completed = serde_json::json!({"type":"response.completed","response":{"object":"response","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"kaytok_x"},{"type":"output_text","text":"tok_x kaytok_x"}]}]}});
        input.push_str(&format!("data: {completed}\n\n"));
        let (events, _) = restored_sse_values(input.as_bytes());
        for (index, expected) in [(0, "a\"b\\c\nd"), (1, "tok_x a\"b\\c\nd")] {
            let text: String = events
                .iter()
                .filter(|event| {
                    event["type"] == "response.output_text.delta" && event["content_index"] == index
                })
                .map(|event| event["delta"].as_str().unwrap())
                .collect();
            let done = events
                .iter()
                .find(|event| {
                    event["type"] == "response.output_text.done" && event["content_index"] == index
                })
                .unwrap();
            assert_eq!(text, expected);
            assert_eq!(done["text"], expected);
            let terminal = events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .unwrap();
            assert_eq!(
                terminal["response"]["output"][0]["content"][index as usize]["text"],
                expected
            );
        }
    }

    #[test]
    fn responses_text_channels_obey_shared_active_stream_limit() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "secret".into())]);
        for index in 0..=256 {
            let event = serde_json::json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":index,"delta":"kay"});
            restorer.feed(format!("data: {event}\n\n").as_bytes());
            assert_eq!(restorer.has_failed(), index == 256, "index={index}");
        }
    }

    #[test]
    fn refusal_and_reasoning_deltas_restore_across_events() {
        for field in [
            "refusal",
            "reasoning_content",
            "response.refusal",
            "response.reasoning_text",
            "response.reasoning_summary_text",
        ] {
            let mut input = String::new();
            for fragment in ["kay", "tok_x ", "kaytok_x", "suffix"] {
                let event = if field.starts_with("response.") {
                    serde_json::json!({"type":format!("{field}.delta"),"item_id":"i_1","output_index":0,"content_index":0,"summary_index":0,"delta":fragment})
                } else {
                    serde_json::json!({"id":"resp_1","choices":[{"index":0,"delta":{(field):fragment},"finish_reason":null}]})
                };
                input.push_str(&format!("data: {event}\n\n"));
            }
            let end = if field.starts_with("response.") {
                serde_json::json!({"type":"response.completed","response":{"id":"resp_1","output":[]}})
            } else {
                serde_json::json!({"id":"resp_1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
            };
            input.push_str(&format!("data: {end}\n\n"));
            let (events, _) = restored_sse_values(input.as_bytes());
            let text: String = events
                .iter()
                .filter_map(|event| {
                    if field.starts_with("response.") {
                        (event["type"] == format!("{field}.delta"))
                            .then(|| event["delta"].as_str().unwrap())
                    } else {
                        event["choices"][0]["delta"][field].as_str()
                    }
                })
                .collect();
            assert_eq!(text, "a\"b\\c\nd kaytok_xsuffix", "{field}");
        }
    }

    #[test]
    fn content_part_starts_join_following_text_deltas() {
        for protocol in ["responses", "anthropic"] {
            let events = if protocol == "responses" {
                vec![
                    serde_json::json!({"type":"response.content_part.added","item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"kay"}}),
                    serde_json::json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"tok_x"}),
                    serde_json::json!({"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"kaytok_x"}),
                ]
            } else {
                vec![
                    serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"kay"}}),
                    serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"tok_x"}}),
                    serde_json::json!({"type":"content_block_stop","index":0}),
                ]
            };
            let input: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            let (output, _) = restored_sse_values(input.as_bytes());
            let text: String = output
                .iter()
                .filter_map(|event| match event["type"].as_str().unwrap() {
                    "response.content_part.added" => event["part"]["text"].as_str(),
                    "response.output_text.delta" => event["delta"].as_str(),
                    "content_block_start" => event["content_block"]["text"].as_str(),
                    "content_block_delta" => event["delta"]["text"].as_str(),
                    _ => None,
                })
                .collect();
            assert_eq!(text, "a\"b\\c\nd", "{protocol}");
            if protocol == "responses" {
                let done = output
                    .iter()
                    .find(|event| event["type"] == "response.output_text.done")
                    .unwrap();
                assert_eq!(done["text"], text);
            }
        }
    }

    #[test]
    fn chat_argument_deltas_restore_tokens_split_across_events() {
        let mut input = String::new();
        for fragment in [r#"{"value":"kay"#, "tok_", r#"x"}"#] {
            let event = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":0,"function":{"arguments":fragment}
            }]},"finish_reason":null}]});
            input.push_str(&format!("data: {event}\n\n"));
        }
        input.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
        let (events, restored) = restored_sse_values(input.as_bytes());
        let arguments: String = events
            .iter()
            .filter_map(|event| {
                event["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
            })
            .collect();
        let args: serde_json::Value = serde_json::from_str(&arguments).unwrap();
        assert_eq!(args["value"], "a\"b\\c\nd");
        assert_eq!(restored, vec![("kaytok_x".into(), 1)]);
    }

    #[test]
    fn responses_argument_deltas_restore_tokens_split_across_events() {
        let mut input = String::new();
        for fragment in [r#"{"value":"kay"#, "tok_", r#"x"}"#] {
            let event = serde_json::json!({
                "type":"response.function_call_arguments.delta", "item_id":"fc_1",
                "output_index":0, "delta":fragment
            });
            input.push_str(&format!(
                "event: response.function_call_arguments.delta\ndata: {event}\n\n"
            ));
        }
        let done = serde_json::json!({
            "type":"response.function_call_arguments.done", "item_id":"fc_1",
            "output_index":0, "arguments":r#"{"value":"kaytok_x"}"#
        });
        input.push_str(&format!(
            "event: response.function_call_arguments.done\ndata: {done}\n\n"
        ));
        let (events, _) = restored_sse_values(input.as_bytes());
        let arguments: String = events
            .iter()
            .filter_map(|event| {
                (event["type"] == "response.function_call_arguments.delta")
                    .then(|| event["delta"].as_str().unwrap())
            })
            .collect();
        let args: serde_json::Value = serde_json::from_str(&arguments).unwrap();
        assert_eq!(args["value"], "a\"b\\c\nd");
        let done = events
            .iter()
            .find(|event| event["type"] == "response.function_call_arguments.done")
            .unwrap();
        let done_args: serde_json::Value =
            serde_json::from_str(done["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(done_args["value"], "a\"b\\c\nd");
    }

    #[test]
    fn incomplete_tool_arguments_without_token_prefix_release_following_text() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "secret".into())]);
        let delta = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"function":{"arguments":"{\"value\":\"abc"}
        }]}}]});
        let tool = format!("data: {delta}\n\n");
        let text =
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"independent\"}}]}\n\n";
        let first = restorer.feed(tool.as_bytes());
        assert!(!first.is_empty(), "没有待还原的尾部，应立即交付工具片段");
        let second = String::from_utf8(restorer.feed(text)).unwrap();
        assert!(second.contains("independent"));
    }

    #[test]
    fn utf8_bom_sse_keeps_the_envelope_and_restores_its_data() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "restored".into())]);
        let first = restorer.feed(b"\xef\xbb\xbfdata: {\"delta\":\"kaytok_x\"}\r\n\r\n");
        assert_eq!(first, b"\xef\xbb\xbfdata: {\"delta\":\"restored\"}\r\n\r\n");
    }

    #[test]
    fn interleaved_argument_streams_keep_call_identity_and_utf8() {
        let mut input = String::new();
        for (index, fragment) in [
            (0, r#"{"value":"中kay"#),
            (1, r#"{"value":"other"}"#),
            (0, r#"tok_x"}"#),
        ] {
            let event = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":index,"id":"kaytok_x","function":{"name":"kaytok_x","arguments":fragment}
            }]}}]});
            input.push_str(&format!("data: {event}\n\n"));
        }
        input.push_str("data: [DONE]\n\n");
        let (events, _) = restored_sse_values(input.as_bytes());
        let mut arguments = [String::new(), String::new()];
        for event in events {
            let call = &event["choices"][0]["delta"]["tool_calls"][0];
            let index = call["index"].as_u64().unwrap() as usize;
            arguments[index].push_str(call["function"]["arguments"].as_str().unwrap());
            assert_eq!(call["id"], "kaytok_x");
            assert_eq!(call["function"]["name"], "kaytok_x");
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&arguments[0]).unwrap()["value"],
            "中a\"b\\c\nd"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&arguments[1]).unwrap()["value"],
            "other"
        );
    }

    #[test]
    fn anthropic_partial_json_restores_and_preserves_opaque_sse_fields() {
        let input = concat!(
            ": comment kaytok_x\r\nid: kaytok_x\r\nretry: 42\r\nevent: content_block_delta\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"value\\\":\\\"kay\"}}\r\n\r\n",
            "event: content_block_delta\r\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"tok_x\\\"}\"}}\r\n\r\n",
            "event: content_block_stop\r\ndata: {\"type\":\"content_block_stop\",\"index\":0}\r\n\r\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"kaytok_x\"}}\r\n\r\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"kaytok_x\"}}\r\n\r\n"
        );
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "a\"b\\c\nd".into())]);
        let mut out = Vec::new();
        for chunk in input.as_bytes().chunks(5) {
            out.extend(r.feed(chunk));
        }
        out.extend(r.finish());
        let output = String::from_utf8(out).unwrap();
        assert!(output.starts_with(
            ": comment kaytok_x\r\nid: kaytok_x\r\nretry: 42\r\nevent: content_block_delta\r\n"
        ));
        let events: Vec<serde_json::Value> = output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let arguments: String = events
            .iter()
            .filter_map(|event| event["delta"]["partial_json"].as_str())
            .collect();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&arguments).unwrap()["value"],
            "a\"b\\c\nd"
        );
        assert_eq!(events[events.len() - 2]["delta"]["signature"], "kaytok_x");
        assert_eq!(
            events.last().unwrap()["item"]["encrypted_content"],
            "kaytok_x"
        );
    }

    #[test]
    fn completed_arguments_do_not_buffer_unrelated_live_output() {
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "secret".into())]);
        let mut output = r.feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{}\"}}]}}]}\n\n");
        for _ in 0..2048 {
            output.extend(r.feed(b"data: {\"text\":\"live\"}\n\n"));
        }
        assert!(!r.has_failed(), "已闭合参数不得把后续整条响应扣在待决队列");
        assert!(output.ends_with(b"data: {\"text\":\"live\"}\n\n"));
    }

    #[test]
    fn oversized_sse_carrier_and_pending_call_state_are_bounded() {
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "secret".into())]);
        r.feed(b"data: ");
        r.feed(&vec![b'x'; 1024 * 1024]);
        assert!(r.has_failed());
        assert!(r.finish().is_empty());
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "secret".into())]);
        for index in 0..257 {
            let event = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                "index":index,"function":{"arguments":r#"{"value":"kay"#}
            }]}}]});
            r.feed(format!("data: {event}\n\n").as_bytes());
        }
        assert!(r.has_failed());
        assert!(r.finish().is_empty());
    }

    #[test]
    fn response_identity_change_and_truncation_do_not_join_arguments() {
        let input = concat!(
            "data: {\"id\":\"response-A\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"value\\\":\\\"kay\"}}]}}]}\n\n",
            "data: {\"id\":\"response-B\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"value\\\":\\\"tok_x\\\"}\"}}]}}]}\n\n",
            "data: {\"incomplete\":"
        );
        let mut r = TokenRestorer::new_sse(vec![("kaytok_x".into(), "secret".into())]);
        let mut out = r.feed(input.as_bytes());
        out.extend(r.finish());
        let output = String::from_utf8(out).unwrap();
        assert!(output.ends_with("data: {\"incomplete\":"));
        assert!(!output.contains("secret"));
        assert!(!output.contains("completed"));
        assert!(!output.contains("[DONE]"));
        assert!(r.take_restored().is_empty());
    }

    fn restore_fixture(bytes: &[u8], entries: Vec<(String, String)>, sse: bool) -> Vec<u8> {
        let mut restorer = if sse {
            TokenRestorer::new_sse(entries)
        } else {
            TokenRestorer::new_json(entries)
        };
        let mut out = Vec::new();
        for chunk in bytes.chunks(3) {
            out.extend(restorer.feed(chunk));
        }
        out.extend(restorer.finish());
        assert!(!restorer.has_failed());
        out
    }

    fn fixture_events(bytes: &[u8]) -> Vec<serde_json::Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    #[test]
    fn anthropic_signed_thinking_survives_two_tool_rounds_in_json_and_sse() {
        use crate::gateway::{
            pipeline::{before_request, Protocol},
            tokenize::Tokenizer,
        };
        use crate::llm::scrub::ScrubLevel;
        for (sse, level) in [false, true].into_iter().flat_map(|sse| {
            [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ]
            .into_iter()
            .map(move |level| (sse, level))
        }) {
            let mut tokenizer = Tokenizer::new(
                [7; 32],
                vec![
                    ("sk-realSecret123456".into(), "kaytok_x".into()),
                    ("private-redacted".into(), "c2VjcmV0".into()),
                ],
            );
            let first = serde_json::json!({"model":"kaya/m", "messages":[{"role":"user","content":"sk-realSecret123456 private-redacted"}]});
            before_request(
                &serde_json::to_vec(&first).unwrap(),
                &mut tokenizer,
                level,
                "m",
                Protocol::Anthropic,
            )
            .unwrap();
            let upstream = serde_json::json!([
                {"type":"thinking","thinking":"kaytok_x developer@realmail.net AKIArnHTZ1ZDgkxjo4i7","signature":"sig_unchanged"},
                {"type":"redacted_thinking","data":"c2VjcmV0"},
                {"type":"tool_use","id":"call_1","name":"save","input":{"value":"kaytok_x"}}
            ]);
            let entries = tokenizer.restore_entries_for_request().unwrap();
            let client = if !sse {
                let body =
                    serde_json::json!({"type":"message","role":"assistant","content":upstream});
                let out = restore_fixture(&serde_json::to_vec(&body).unwrap(), entries, false);
                serde_json::from_slice::<serde_json::Value>(&out).unwrap()["content"].clone()
            } else {
                let events = [
                    serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"kaytok_x"}}),
                    serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" developer@realmail.net AKIArnHTZ1ZDgkxjo4i7"}}),
                    serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_unchanged"}}),
                    serde_json::json!({"type":"content_block_stop","index":0}),
                    serde_json::json!({"type":"content_block_start","index":1,"content_block":upstream[1]}),
                    serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"call_1","name":"save","input":{}}}),
                    serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":r#"{"value":"kaytok_x"}"#}}),
                    serde_json::json!({"type":"content_block_stop","index":2}),
                    serde_json::json!({"type":"message_stop"}),
                ];
                let wire: String = events
                    .iter()
                    .map(|event| {
                        format!(
                            "event: {}\ndata: {event}\n\n",
                            event["type"].as_str().unwrap()
                        )
                    })
                    .collect();
                let out = restore_fixture(wire.as_bytes(), entries, true);
                let mut blocks = Vec::new();
                for event in fixture_events(&out) {
                    let index = event["index"].as_u64().unwrap_or(0) as usize;
                    match event["type"].as_str() {
                        Some("content_block_start") => blocks.push(event["content_block"].clone()),
                        Some("content_block_delta") => match event["delta"]["type"].as_str() {
                            Some("thinking_delta") => {
                                blocks[index]["thinking"] = format!(
                                    "{}{}",
                                    blocks[index]["thinking"].as_str().unwrap(),
                                    event["delta"]["thinking"].as_str().unwrap()
                                )
                                .into()
                            }
                            Some("signature_delta") => {
                                blocks[index]["signature"] = event["delta"]["signature"].clone()
                            }
                            Some("input_json_delta") => {
                                blocks[index]["input"] = serde_json::from_str(
                                    event["delta"]["partial_json"].as_str().unwrap(),
                                )
                                .unwrap()
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
                serde_json::Value::Array(blocks)
            };
            assert_eq!(
                client[0], upstream[0],
                "signed thinking 必须完整未改: sse={sse}"
            );
            assert_eq!(client[1], upstream[1], "redacted data 不属于正文");
            assert_eq!(client[2]["input"]["value"], "sk-realSecret123456");
            let next = serde_json::json!({"model":"kaya/m","messages":[first["messages"][0], {"role":"assistant","content":client}, {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"sk-realSecret123456"}]}]});
            let report = before_request(
                &serde_json::to_vec(&next).unwrap(),
                &mut tokenizer,
                level,
                "m",
                Protocol::Anthropic,
            )
            .expect("完整块往返不能触发 SignedThinking 改写拒绝");
            let upstream_next: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(upstream_next["messages"][1]["content"], upstream);
            assert_eq!(
                upstream_next["messages"][2]["content"][0]["content"],
                "kaytok_x"
            );
        }
    }

    #[test]
    fn thinking_opaque_fields_do_not_exempt_extra_fields_or_malformed_objects() {
        let body = serde_json::json!({"content":[
            {"type":"thinking","thinking":{"value":"kaytok_x"},"signature":{"value":"kaytok_x"},"extra":"kaytok_x"},
            {"type":"redacted_thinking","data":{"value":"kaytok_x"},"extra":"kaytok_x"},
            {"type":"tool_use","id":"call_1","name":"save","input":{"type":"thinking","thinking":"kaytok_x","signature":"kaytok_x","encrypted_content":"kaytok_x"}}
        ]});
        let bytes = restore_fixture(
            &serde_json::to_vec(&body).unwrap(),
            vec![("kaytok_x".into(), "secret".into())],
            false,
        );
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["content"][0]["thinking"]["value"], "secret");
        assert_eq!(value["content"][0]["signature"]["value"], "secret");
        assert_eq!(value["content"][0]["extra"], "secret");
        assert_eq!(value["content"][1]["data"]["value"], "secret");
        assert_eq!(value["content"][1]["extra"], "secret");
        assert_eq!(value["content"][2]["input"]["thinking"], "secret");
        assert_eq!(value["content"][2]["input"]["signature"], "secret");
        assert_eq!(value["content"][2]["input"]["encrypted_content"], "secret");
    }

    #[test]
    fn protocol_enums_and_same_named_business_values_use_distinct_contexts() {
        use crate::gateway::{
            pipeline::{before_request, Protocol},
            tokenize::Tokenizer,
        };
        use crate::llm::scrub::ScrubLevel;
        let mut tokenizer = Tokenizer::new(
            [7; 32],
            vec![
                ("private-project".into(), "assistant".into()),
                ("private-ending".into(), "stop".into()),
                ("private-state".into(), "completed".into()),
                ("private-stop".into(), "end_turn".into()),
                ("private-tier".into(), "auto".into()),
            ],
        );
        before_request(br#"{"messages":[{"role":"user","content":"private-project private-ending private-state private-stop private-tier"}]}"#, &mut tokenizer, ScrubLevel::Minimal, "m", Protocol::OpenAiChat).unwrap();
        let business = serde_json::json!({"role":"assistant","finish_reason":"stop","status":"completed","stop_reason":"end_turn","service_tier":"auto"});
        let expected = serde_json::json!({"role":"private-project","finish_reason":"private-ending","status":"private-state","stop_reason":"private-stop","service_tier":"private-tier"});
        let json = serde_json::json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"assistant stop","tool_calls":[{"type":"function","function":{"name":"save","arguments":business.to_string()}}]}}]});
        let out = restore_fixture(
            &serde_json::to_vec(&json).unwrap(),
            tokenizer.restore_entries_for_request().unwrap(),
            false,
        );
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["choices"][0]["message"]["role"], "assistant");
        assert_eq!(value["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            value["choices"][0]["message"]["content"],
            "private-project private-ending"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                value["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            expected
        );
        let events = [
            serde_json::json!({"choices":[{"index":0,"finish_reason":"stop","delta":{"role":"assistant","content":"assistant stop"}}]}),
            serde_json::json!({"type":"response.completed","response":{"object":"response","status":"completed","service_tier":"auto","tool_choice":{"type":"function","name":"assistant"},"output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"assistant"}]}]}}),
            serde_json::json!({"type":"message_start","message":{"type":"message","role":"assistant","content":[{"type":"tool_use","name":"save","id":"call_1","input":business}]}}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}),
            serde_json::json!({"business":business}),
        ];
        let out = restore_fixture(
            &serde_json::to_vec(&events[1]["response"]).unwrap(),
            tokenizer.restore_entries_for_request().unwrap(),
            false,
        );
        let response: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["status"], "completed");
        assert_eq!(response["service_tier"], "auto");
        assert_eq!(response["tool_choice"]["name"], "assistant");
        assert_eq!(response["output"][0]["role"], "assistant");
        let mut anthropic = events[2]["message"].clone();
        anthropic["stop_reason"] = "end_turn".into();
        let out = restore_fixture(
            &serde_json::to_vec(&anthropic).unwrap(),
            tokenizer.restore_entries_for_request().unwrap(),
            false,
        );
        let response: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(response["role"], "assistant");
        assert_eq!(response["stop_reason"], "end_turn");
        assert_eq!(response["content"][0]["input"], expected);
        let wire: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let out = restore_fixture(
            wire.as_bytes(),
            tokenizer.restore_entries_for_request().unwrap(),
            true,
        );
        let values = fixture_events(&out);
        assert_eq!(values[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(values[0]["choices"][0]["finish_reason"], "stop");
        assert_eq!(values[1]["response"]["status"], "completed");
        assert_eq!(values[1]["response"]["service_tier"], "auto");
        assert_eq!(values[1]["response"]["output"][0]["role"], "assistant");
        assert_eq!(values[1]["response"]["output"][0]["status"], "completed");
        assert_eq!(values[2]["message"]["role"], "assistant");
        assert_eq!(values[2]["message"]["content"][0]["input"], expected);
        assert_eq!(values[3]["delta"]["stop_reason"], "end_turn");
        assert_eq!(values[4]["business"], expected);
    }

    #[test]
    fn responses_custom_tool_text_deltas_and_done_agree_for_interleaved_calls() {
        let mut events = Vec::new();
        for (item, index, text) in [
            ("ctc_1", 0, "prefix kay"),
            ("ctc_2", 1, "kay"),
            ("ctc_1", 0, "tok_x suffix"),
            ("ctc_2", 1, "tok_y"),
        ] {
            events.push(serde_json::json!({"type":"response.custom_tool_call_input.delta","item_id":item,"output_index":index,"delta":text}));
        }
        events.push(serde_json::json!({"type":"response.custom_tool_call_input.done","item_id":"ctc_1","output_index":0,"input":"prefix kaytok_x suffix"}));
        events.push(serde_json::json!({"type":"response.custom_tool_call_input.done","item_id":"ctc_2","output_index":1,"input":"kaytok_y"}));
        let wire: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let out = restore_fixture(
            wire.as_bytes(),
            vec![
                ("kaytok_x".into(), "a\"b\\c\nd".into()),
                ("kaytok_y".into(), "other\"\\\n".into()),
            ],
            true,
        );
        let values = fixture_events(&out);
        for (item, expected) in [
            ("ctc_1", "prefix a\"b\\c\nd suffix"),
            ("ctc_2", "other\"\\\n"),
        ] {
            let deltas: String = values
                .iter()
                .filter(|value| {
                    value["item_id"] == item
                        && value["type"] == "response.custom_tool_call_input.delta"
                })
                .map(|value| value["delta"].as_str().unwrap())
                .collect();
            assert_eq!(deltas, expected);
            let done = values
                .iter()
                .find(|value| {
                    value["item_id"] == item
                        && value["type"] == "response.custom_tool_call_input.done"
                })
                .unwrap();
            assert_eq!(done["input"], expected);
        }
    }

    #[test]
    fn custom_text_channels_flush_on_done_error_response_end_and_eof() {
        let truth = "a\"b\\c\nd";
        for terminal in [
            Some(
                serde_json::json!({"type":"response.custom_tool_call_input.done","item_id":"ctc_1","output_index":0,"input":"{} kaytok_x"}),
            ),
            Some(
                serde_json::json!({"type":"response.completed","response":{"status":"completed"}}),
            ),
            Some(
                serde_json::json!({"type":"response.failed","response":{"status":"failed","error":{"code":"upstream_error","message":"failed"}}}),
            ),
            Some(serde_json::json!({"type":"error","code":"upstream_error","message":"failed"})),
            None,
        ] {
            let mut wire = String::new();
            for delta in ["{} kay", "tok_x"] {
                let value = serde_json::json!({"type":"response.custom_tool_call_input.delta","item_id":"ctc_1","output_index":0,"delta":delta});
                wire.push_str(&format!("data: {value}\n\n"));
            }
            if let Some(terminal) = &terminal {
                wire.push_str(&format!("data: {terminal}\n\n"));
            }
            let out = restore_fixture(
                wire.as_bytes(),
                vec![("kaytok_x".into(), truth.into())],
                true,
            );
            let values = fixture_events(&out);
            let text: String = values
                .iter()
                .filter(|value| value["type"] == "response.custom_tool_call_input.delta")
                .map(|value| value["delta"].as_str().unwrap())
                .collect();
            assert_eq!(text, "{} a\"b\\c\nd", "自由文本中的花括号不是参数流终点");
            if let Some(terminal) = terminal {
                assert_eq!(values.last().unwrap()["type"], terminal["type"]);
                if terminal["type"] != "response.custom_tool_call_input.done" {
                    assert_eq!(values.last().unwrap(), &terminal);
                }
            } else {
                assert_eq!(values.len(), 2);
            }
        }
    }

    #[test]
    fn custom_text_channels_share_the_existing_state_limits() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "secret".into())]);
        for index in 0..257 {
            let event = serde_json::json!({"type":"response.custom_tool_call_input.delta","item_id":format!("ctc_{index}"),"output_index":index,"delta":"kay"});
            restorer.feed(format!("data: {event}\n\n").as_bytes());
        }
        assert!(restorer.has_failed());
        assert!(restorer.finish().is_empty());
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "secret".into())]);
        // 只一个活跃流也不能用持续无终点的自由文本占住无限待决事件。
        restorer.feed(b"data: {\"type\":\"response.custom_tool_call_input.delta\",\"item_id\":\"ctc_1\",\"output_index\":0,\"delta\":\"kay\"}\n\n");
        for _ in 0..1024 {
            restorer.feed(b"data: {\"text\":\"live\"}\n\n");
        }
        assert!(restorer.has_failed());
        assert!(restorer.finish().is_empty());
    }

    #[test]
    fn long_historical_token_does_not_delay_unrelated_argument_events() {
        let token = format!("history-{}", "a".repeat(4096));
        let mut restorer = TokenRestorer::new_sse(vec![(token.clone(), "local-value".into())]);
        let feed_delta = |restorer: &mut TokenRestorer, delta| {
            let event = serde_json::json!({"type":"response.custom_tool_call_input.delta","item_id":"ctc_1","output_index":0,"delta":delta});
            restorer.feed(format!("data: {event}\n\n").as_bytes())
        };
        let unrelated = feed_delta(&mut restorer, "plain text ");
        assert_eq!(fixture_events(&unrelated)[0]["delta"], "plain text ");

        let midpoint = token.len() / 2;
        assert!(feed_delta(&mut restorer, &token[..midpoint]).is_empty());
        let mut output = feed_delta(&mut restorer, &token[midpoint..]);
        output.extend(feed_delta(&mut restorer, " "));
        assert_eq!(
            fixture_events(&output)
                .iter()
                .map(|event| event["delta"].as_str().unwrap())
                .collect::<String>(),
            "local-value "
        );
        assert!(!restorer.has_failed());
    }

    #[test]
    fn flushing_custom_argument_counts_escaped_bytes_before_releasing_event() {
        let truth = "\u{0001}".repeat(180 * 1024);
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), truth)]);
        let delta = b"data: {\"type\":\"response.custom_tool_call_input.delta\",\"item_id\":\"ctc_1\",\"output_index\":0,\"delta\":\"kaytok_x\"}\n\n";
        let done = b"data: {\"type\":\"response.custom_tool_call_input.done\",\"item_id\":\"ctc_1\",\"output_index\":0}\n\n";
        assert!(restorer.feed(delta).is_empty());
        assert!(restorer.feed(done).is_empty());
        assert!(restorer.has_failed());
        assert!(restorer.take_restored().is_empty());
    }

    #[test]
    fn inner_json_escapes_on_match_using_the_shared_truth_snapshot() {
        let truth = "before\n\"\\\u{0001} after";
        let plain = TokenRestorer::new(vec![("kaytok_x".into(), truth.into())]);
        let mut inner = plain.argument_template();
        assert!(Arc::ptr_eq(
            &plain.matcher.originals,
            &inner.matcher.originals
        ));
        let original = br#"{"value":"kaytok_x"}"#;
        let restored = inner.restore_complete_text(original, Some(100)).unwrap();
        let restored: serde_json::Value = serde_json::from_slice(&restored).unwrap();
        assert_eq!(restored["value"], truth);
        let mut too_small = plain.argument_template();
        assert!(too_small
            .restore_complete_text(original, Some(20))
            .is_none());
    }

    #[test]
    fn emitted_large_delta_does_not_pin_channel_buffer_capacity() {
        let plain = TokenRestorer::new(vec![("kaytok_x".into(), "local-value".into())]);
        let mut channel = plain.argument_template();
        let mut delta = vec![b'a'; 128 * 1024];
        delta.extend_from_slice(b" kay");
        assert_eq!(channel.feed(&delta), delta[..delta.len() - 3]);
        assert_eq!(&channel.hold[channel.hold_start..], b"kay");
        assert!(channel.hold.capacity() <= 512);
        assert!(channel.history.capacity() <= 2 * (HISTORY_BYTES + 1));
        assert_eq!(channel.feed(b"tok_x"), b"");
        assert_eq!(channel.finish(), b"local-value");
    }

    #[test]
    fn response_schema_structure_and_business_values_use_separate_contexts() {
        use crate::gateway::{
            pipeline::{before_request, Protocol},
            tokenize::Tokenizer,
        };
        use crate::llm::scrub::ScrubLevel;
        let mut tokenizer = Tokenizer::new(
            [7; 32],
            vec![("private-schema-value".into(), "string".into())],
        );
        before_request(
            br#"{"input":"private-schema-value"}"#,
            &mut tokenizer,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        let entries = tokenizer.restore_entries_for_request().unwrap();
        assert_eq!(
            entries,
            vec![("string".into(), "private-schema-value".into())]
        );
        let data = serde_json::json!({"schema":{"type":"string","required":["string"],"$ref":"#/$defs/string"}});
        let schema = serde_json::json!({
            "$schema":"https://string/schema", "$id":"https://string/id", "$anchor":"string", "$dynamicRef":"#string",
            "type":"object", "properties":{
                "string":{"type":["string","null"], "description":"string", "enum":["string"]},
                "value":{"type":"string", "const":"string", "default":data, "examples":["string"], "title":"string"},
                "reference":{"$ref":"#/$defs/string"},
                "nested":{"type":"array","items":{"anyOf":[{"$ref":"#/$defs/string"},{"type":"string","enum":["string"]}]}},
                "tuple":{"type":"array","prefixItems":[{"type":"string"}],"items":false}
            },
            "required":["string","value"], "$defs":{"string":{"type":"string","pattern":"^string$"}},
            "definitions":{"string":{"type":"string"}}, "dependentRequired":{"string":["value"]},
            "dependentSchemas":{"string":{"type":"object","required":["value"]}},
            "allOf":[{"properties":{"string":{"type":"string"}},"required":["string"]}],
            "if":{"properties":{"string":{"const":"string"}}}, "then":{"required":["string"]},
            "else":{"additionalProperties":{"type":"string"}}, "propertyNames":{"pattern":"string"}
        });
        let response = serde_json::json!({"object":"response", "text":{"format":{"type":"json_schema","name":"answer","schema":schema}},
            "tools":[{"type":"function","name":"save","parameters":schema},{"type":"custom","name":"raw","parameters":data}],
            "output":[{"type":"function_call","name":"save","arguments":data.to_string()}], "metadata":data});
        for sse in [false, true] {
            let wire = if sse {
                format!(
                    "data: {}\n\n",
                    serde_json::json!({"type":"response.completed","response":response})
                )
                .into_bytes()
            } else {
                serde_json::to_vec(&response).unwrap()
            };
            let out = restore_fixture(&wire, entries.clone(), sse);
            let value = if sse {
                fixture_events(&out)[0]["response"].clone()
            } else {
                serde_json::from_slice::<serde_json::Value>(&out).unwrap()
            };
            for schema in [
                &value["text"]["format"]["schema"],
                &value["tools"][0]["parameters"],
            ] {
                for (path, expected) in [
                    (
                        "/properties/string/type",
                        serde_json::json!(["string", "null"]),
                    ),
                    ("/properties/value/type", serde_json::json!("string")),
                    ("/required", serde_json::json!(["string", "value"])),
                    (
                        "/properties/reference/$ref",
                        serde_json::json!("#/$defs/string"),
                    ),
                    ("/$defs/string/type", serde_json::json!("string")),
                    ("/$defs/string/pattern", serde_json::json!("^string$")),
                    ("/definitions/string/type", serde_json::json!("string")),
                    ("/$schema", serde_json::json!("https://string/schema")),
                    ("/$id", serde_json::json!("https://string/id")),
                    ("/$anchor", serde_json::json!("string")),
                    ("/$dynamicRef", serde_json::json!("#string")),
                    (
                        "/properties/nested/items/anyOf/0/$ref",
                        serde_json::json!("#/$defs/string"),
                    ),
                    (
                        "/properties/nested/items/anyOf/1/type",
                        serde_json::json!("string"),
                    ),
                    (
                        "/properties/tuple/prefixItems/0/type",
                        serde_json::json!("string"),
                    ),
                    ("/dependentRequired/string", serde_json::json!(["value"])),
                    (
                        "/dependentSchemas/string/required",
                        serde_json::json!(["value"]),
                    ),
                    (
                        "/allOf/0/properties/string/type",
                        serde_json::json!("string"),
                    ),
                    ("/allOf/0/required", serde_json::json!(["string"])),
                    ("/then/required", serde_json::json!(["string"])),
                    (
                        "/else/additionalProperties/type",
                        serde_json::json!("string"),
                    ),
                    ("/propertyNames/pattern", serde_json::json!("string")),
                ] {
                    assert_eq!(schema.pointer(path).unwrap(), &expected, "sse={sse} {path}");
                }
                for path in [
                    "/properties/string/description",
                    "/properties/string/enum/0",
                    "/properties/value/const",
                    "/properties/value/examples/0",
                    "/properties/value/title",
                    "/properties/nested/items/anyOf/1/enum/0",
                    "/if/properties/string/const",
                    "/properties/value/default/schema/type",
                    "/properties/value/default/schema/required/0",
                ] {
                    assert_eq!(
                        schema.pointer(path).unwrap(),
                        "private-schema-value",
                        "业务值 {path}"
                    );
                }
                assert_eq!(
                    schema["properties"]["value"]["default"]["schema"]["$ref"],
                    "#/$defs/private-schema-value"
                );
            }
            let business: serde_json::Value =
                serde_json::from_str(value["output"][0]["arguments"].as_str().unwrap()).unwrap();
            for data in [
                &business,
                &value["metadata"],
                &value["tools"][1]["parameters"],
            ] {
                assert_eq!(data["schema"]["type"], "private-schema-value");
                assert_eq!(data["schema"]["required"][0], "private-schema-value");
                assert_eq!(data["schema"]["$ref"], "#/$defs/private-schema-value");
            }
        }
    }

    #[test]
    fn compaction_restore_protects_only_declared_scalar_fields() {
        use crate::gateway::{
            pipeline::{before_request, Protocol},
            tokenize::Tokenizer,
        };
        use crate::llm::scrub::ScrubLevel;
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let mut tokenizer = Tokenizer::new(
                [7; 32],
                vec![
                    ("private-cipher".into(), "kaytok_x".into()),
                    ("private-id".into(), "cmp_1".into()),
                    ("private-actor".into(), "actor_1".into()),
                    ("private-type".into(), "compaction".into()),
                ],
            );
            before_request(
                br#"{"input":"private-cipher private-id private-actor private-type"}"#,
                &mut tokenizer,
                level,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            let business = serde_json::json!({"type":"compaction","encrypted_content":"kaytok_x","id":"cmp_1"});
            let response = serde_json::json!({"object":"response.compaction","output":[
                {"type":"compaction","id":"cmp_1","created_by":"actor_1","encrypted_content":"kaytok_x","extra":"kaytok_x"},
                {"type":"compaction","encrypted_content":null},
                {"type":"compaction","encrypted_content":{"payload":"kaytok_x"}},
                {"type":"compaction","encrypted_content":["kaytok_x"]},
                {"type":"function_call","name":"save","arguments":business.to_string()},
                {"type":"compaction","id":{"payload":"kaytok_x"},"created_by":["kaytok_x"]}
            ]});
            let bytes = restore_fixture(
                &serde_json::to_vec(&response).unwrap(),
                tokenizer.restore_entries_for_request().unwrap(),
                false,
            );
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                value["output"][0]["encrypted_content"], "kaytok_x",
                "{level:?}"
            );
            assert_eq!(value["output"][0]["id"], "cmp_1");
            assert_eq!(value["output"][0]["created_by"], "actor_1");
            assert_eq!(value["output"][0]["extra"], "private-cipher");
            assert!(value["output"][1]["encrypted_content"].is_null());
            assert_eq!(
                value["output"][2]["encrypted_content"]["payload"],
                "private-cipher"
            );
            assert_eq!(value["output"][3]["encrypted_content"][0], "private-cipher");
            let data: serde_json::Value =
                serde_json::from_str(value["output"][4]["arguments"].as_str().unwrap()).unwrap();
            assert_eq!(data["encrypted_content"], "private-cipher");
            assert_eq!(data["type"], "private-type");
            assert_eq!(data["id"], "private-id");
            assert_eq!(value["output"][5]["id"]["payload"], "private-cipher");
            assert_eq!(value["output"][5]["created_by"][0], "private-cipher");
        }
    }

    #[test]
    fn safe_prefix_end_uses_actual_next_byte_instead_of_fake_eof() {
        let mut r = TokenRestorer::new(vec![("13800138000".into(), "13911112222".into())]);
        let mut out = r.feed(b"id=13800138000X123456789");
        out.extend_from_slice(&r.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "id=13800138000X123456789");
    }

    #[test]
    fn standalone_punctuation_restores_but_identifier_continuation_does_not() {
        let vault = vec![("13800138000".into(), "13911112222".into())];
        assert_eq!(
            restore_tokens("call 13800138000. _13800138000_ 13800138000 - ok", &vault),
            "call 13911112222. _13911112222_ 13911112222 - ok"
        );
        assert_eq!(
            restore_tokens(
                "13800138000.suffix 13800138000-suffix prefix-13800138000",
                &vault
            ),
            "13800138000.suffix 13800138000-suffix prefix-13800138000"
        );
    }

    fn restore_json_text(input: &[u8]) -> String {
        let mut r = TokenRestorer::new_json(vec![("kaytok_x".into(), "secret".into())]);
        let mut out = Vec::new();
        for chunk in input.chunks(2) {
            out.extend_from_slice(&r.feed(chunk));
        }
        out.extend_from_slice(&r.finish());
        let text = String::from_utf8(out).unwrap();
        let event = text.strip_prefix("data: ").unwrap();
        serde_json::from_slice::<serde_json::Value>(event.as_bytes()).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn json_boundaries_use_decoded_escape_context() {
        assert_eq!(
            restore_json_text(br#"data: {"text":"\nkaytok_x"}"#),
            "\nsecret"
        );
        assert_eq!(
            restore_json_text(b"data: {\"text\":\"\\u0020kaytok_x\"}"),
            " secret"
        );
        assert_eq!(
            restore_json_text(br#"data: {"text":"kaytok_x\n"}"#),
            "secret\n"
        );
        assert_eq!(
            restore_json_text(b"data: {\"text\":\"\\u0061kaytok_x\"}"),
            "akaytok_x"
        );
    }

    #[test]
    fn json_escape_parity_survives_history_truncation() {
        for raw_backslashes in [12usize, 14, 24] {
            let input = format!(
                "data: {{\"text\":\"{}nkaytok_x\"}}",
                "\\".repeat(raw_backslashes)
            );
            let expected = format!("{}nkaytok_x", "\\".repeat(raw_backslashes / 2));
            assert_eq!(restore_json_text(input.as_bytes()), expected);
        }
        for raw_backslashes in [13usize, 25] {
            let input = format!(
                "data: {{\"text\":\"{}nkaytok_x\"}}",
                "\\".repeat(raw_backslashes)
            );
            let expected = format!("{}\nsecret", "\\".repeat((raw_backslashes - 1) / 2));
            assert_eq!(restore_json_text(input.as_bytes()), expected);
        }

        let literal_unicode = format!("data: {{\"text\":\"{}u0020kaytok_x\"}}", "\\".repeat(12));
        assert_eq!(
            restore_json_text(literal_unicode.as_bytes()),
            format!("{}u0020kaytok_x", "\\".repeat(6))
        );
        let escaped_space = format!("data: {{\"text\":\"{}u0020kaytok_x\"}}", "\\".repeat(13));
        assert_eq!(
            restore_json_text(escaped_space.as_bytes()),
            format!("{} secret", "\\".repeat(6))
        );
    }

    #[test]
    fn single_chunk_two_tokens_and_similar_prefix() {
        // 同一 chunk 内含两个不同令牌 + 一个非令牌相似前缀,一次 feed 全部正确还原
        let mut r = TokenRestorer::new(vault());
        let mut out =
            r.feed(b"key=sk-X9f2kLm4; fake=user-xxxx; mail=user-a1b2c3d4@example.com end");
        out.extend(r.finish());
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("sk-realSecret99"), "{s}");
        assert!(s.contains("zhangwei@acme.com"), "{s}");
        assert!(s.contains("user-xxxx"), "相似前缀原样保留: {s}");
        assert!(!s.contains("sk-X9f2kLm4"), "{s}");
        assert!(!s.contains("user-a1b2c3d4@example.com"), "{s}");
    }
    #[test]
    fn long_repeated_prefix_mismatches_make_bounded_progress() {
        let token = format!("{}b{}", "a".repeat(256), "c".repeat(20_000));
        let mut restorer = TokenRestorer::new(vec![(token, "private".into())]);
        let input = "a".repeat(20_000);
        let mut out = restorer.feed(input.as_bytes());
        assert!(out.len() >= 100, "only {} bytes released", out.len());
        out.extend(restorer.finish());
        assert_eq!(out, input.as_bytes());
    }

    #[test]
    fn indexed_complete_leaf_with_invalid_left_boundary_is_released() {
        let token = format!("{}b", "a".repeat(320));
        let input = format!("x{token}");
        let vault = vec![(token, "private".into())];
        let mut restorer = TokenRestorer::new(vault.clone());
        let actual = restorer.feed(input.as_bytes());
        assert_eq!(actual, input.as_bytes());
        assert!(restorer.finish().is_empty());
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            actual,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(restorer.take_restored().is_empty());
    }

    #[test]
    fn sliding_long_prefix_has_amortized_window_work() {
        let prefix = "a".repeat(16_384);
        let vault = vec![(format!("{prefix}b"), "private".into())];
        let mut restorer = TokenRestorer::new(vault.clone());
        let mut out = restorer.feed(prefix.as_bytes());
        for _ in 0..4096 {
            out.extend(restorer.feed(b"a"));
        }
        out.extend(restorer.feed(b"!"));
        out.extend(restorer.finish());
        let input = format!("{prefix}{}!", "a".repeat(4096));
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            out,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(restorer.take_restored().is_empty());
        assert!(
            restorer.sliding_window_work < input.len() * 8,
            "sliding work: {}",
            restorer.sliding_window_work
        );
    }

    #[test]
    fn sliding_long_prefix_with_short_matches_preserves_boundaries() {
        let prefix = "a".repeat(320);
        let vault = vec![
            (format!("{prefix}b"), "private".into()),
            ("a".into(), "short".into()),
        ];
        let mut restorer = TokenRestorer::new(vault.clone());
        let mut out = restorer.feed(prefix.as_bytes());
        for _ in 0..512 {
            out.extend(restorer.feed(b"a"));
            assert!(restorer.hold.len() <= 2 * restorer.pending_len());
        }
        out.extend(restorer.feed(b"!"));
        out.extend(restorer.finish());
        let input = format!("{prefix}{}!", "a".repeat(512));
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            out,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(restorer.take_restored().is_empty());
        assert!(
            restorer.sliding_window_work < input.len() * 8,
            "sliding work: {}",
            restorer.sliding_window_work
        );
    }

    #[test]
    fn stable_crossing_match_does_not_rescan_the_window() {
        let prefix = "a".repeat(4096);
        let vault = vec![
            (format!("{prefix}b"), "long".into()),
            ("a".repeat(4095), "short".into()),
        ];
        let input = format!("{prefix}{}!", "a".repeat(2048));
        let mut streaming = TokenRestorer::new(vault.clone());
        let mut out = streaming.feed(prefix.as_bytes());
        for _ in 0..2048 {
            out.extend(streaming.feed(b"a"));
        }
        out.extend(streaming.feed(b"!"));
        out.extend(streaming.finish());
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            out,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert_eq!(streaming.take_restored(), complete.take_restored());
        assert!(
            streaming.sliding_window_work < input.len() * 8,
            "sliding work: {}",
            streaming.sliding_window_work
        );
    }

    #[test]
    fn crossing_cache_rechecks_boundaries_and_longest_match_after_advancing() {
        let prefix = "a".repeat(320);
        let vault = vec![
            (format!("{prefix}b"), "long".into()),
            ("a".repeat(319), "short".into()),
        ];
        for leading in ["", " ", "x", "\\u0020"] {
            for trailing in ["!", " b!", "b!", ".x!", ""] {
                for json in [false, true] {
                    let input = format!("{leading}{prefix}{}{trailing}", "a".repeat(350));
                    let mut complete = TokenRestorer::new(vault.clone());
                    complete.json_strings = json;
                    let expected = complete
                        .restore_complete_text(input.as_bytes(), None)
                        .unwrap();
                    let mut expected_counts = complete.take_restored();
                    expected_counts.sort();
                    let mut streaming = TokenRestorer::new(vault.clone());
                    streaming.json_strings = json;
                    let mut actual = Vec::new();
                    for byte in input.as_bytes() {
                        actual.extend(streaming.feed(std::slice::from_ref(byte)));
                    }
                    actual.extend(streaming.finish());
                    let mut counts = streaming.take_restored();
                    counts.sort();
                    assert_eq!(
                        actual, expected,
                        "leading={leading:?}, trailing={trailing:?}, json={json}"
                    );
                    assert_eq!(counts, expected_counts);
                }
            }
        }
    }

    #[test]
    fn invalid_crossing_match_cannot_defer_zero_output_limit() {
        let prefix = "a".repeat(320);
        let mut restorer = TokenRestorer::new(vec![
            (format!("{prefix}b"), "long".into()),
            ("a".repeat(319), "short".into()),
        ]);
        restorer.output_limit = Some(0);
        assert!(restorer.feed(prefix.as_bytes()).is_empty());
        assert!(!restorer.has_failed());
        // 完整的 319 字节候选已因右侧字母失效；窗口向前移动即可核算首字节。
        assert!(restorer.feed(b"a").is_empty());
        assert!(restorer.has_failed());
        assert!(restorer.finish().is_empty());
        assert!(restorer.take_restored().is_empty());
    }

    #[test]
    fn indexed_mixed_match_lengths_match_complete_across_partitions() {
        let prefix = "a".repeat(300);
        let vault = vec![
            (format!("{prefix}b"), "long".into()),
            (format!("{}c", "a".repeat(275)), "medium".into()),
            ("abc".into(), "short".into()),
            ("cab".into(), "other".into()),
        ];
        let mut seed = 7u64;
        for case in 0..80 {
            let mut input = String::new();
            for _ in 0..30 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                match (seed >> 32) % 8 {
                    0 => input.push_str(&prefix),
                    1 => input.push_str("abc "),
                    2 => input.push_str("cab."),
                    3 => input.push_str(&format!("{prefix}b!")),
                    4 => input.push_str("\\u0020"),
                    5 => input.push(' '),
                    value => input.push((b'a' + value as u8 - 6) as char),
                }
            }
            for json in [false, true] {
                let mut complete = TokenRestorer::new(vault.clone());
                complete.json_strings = json;
                let expected = complete
                    .restore_complete_text(input.as_bytes(), None)
                    .unwrap();
                let mut expected_counts = complete.take_restored();
                expected_counts.sort();
                for size in [1, 7, 41, 301] {
                    let mut streaming = TokenRestorer::new(vault.clone());
                    streaming.json_strings = json;
                    let mut actual = Vec::new();
                    for part in input.as_bytes().chunks(size) {
                        actual.extend(streaming.feed(part));
                    }
                    actual.extend(streaming.finish());
                    let mut counts = streaming.take_restored();
                    counts.sort();
                    assert_eq!(actual, expected, "case={case}, size={size}, json={json}");
                    assert_eq!(
                        counts, expected_counts,
                        "case={case}, size={size}, json={json}"
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_prefix_index_tracks_overlapping_suffixes_and_bounds_states() {
        let tokens = Arc::new(vec![
            "a".into(),
            "ab".into(),
            "abab".into(),
            "b".into(),
            "babx".into(),
        ]);
        let index = PrefixIndex::build_sparse(&tokens).unwrap();
        let mut state = index.start_state();
        let mut seen = Vec::new();
        for &byte in b"abababxabab!babx" {
            seen.push(byte);
            let expected_match = tokens
                .iter()
                .filter(|token| seen.ends_with(token.as_bytes()))
                .map(String::len)
                .max()
                .unwrap_or(0);
            let expected_depth = tokens
                .iter()
                .flat_map(|token| {
                    (1..token.len()).filter(|&length| seen.ends_with(&token.as_bytes()[..length]))
                })
                .max()
                .unwrap_or(0);
            assert_eq!(index.step(&mut state, byte), expected_match);
            assert_eq!(index.depth(&state), expected_depth);
        }
        let too_many_states = Arc::new(vec!["z".repeat(SPARSE_PREFIX_MAX_STATES)]);
        assert!(PrefixIndex::build_sparse(&too_many_states).is_none());
        let too_much_work = Arc::new(vec!["a".repeat(8192); 1100]);
        assert!(PrefixIndex::build_sparse(&too_much_work).is_none());
    }

    #[test]
    fn shared_long_prefix_aliases_use_incremental_index() {
        let prefix = "a".repeat(32 * 1024);
        let tokens: Arc<Vec<String>> = Arc::new((0..9).map(|n| format!("{prefix}{n}")).collect());
        let index = PrefixIndex::build(&tokens).expect("共享前缀应按唯一状态数建立有界索引");
        let mut state = index.start_state();
        for &byte in prefix.as_bytes() {
            assert_eq!(index.step(&mut state, byte), 0);
        }
        assert_eq!(index.depth(&state), prefix.len());
        assert_eq!(index.step(&mut state, b'5'), prefix.len() + 1);
        assert_eq!(index.depth(&state), 0);

        let entries: Vec<_> = tokens
            .iter()
            .map(|token| (token.clone(), "private".into()))
            .collect();
        let input = format!("{}! {prefix}5!", "a".repeat(128 * 1024));
        let mut streaming = TokenRestorer::new(entries.clone());
        let mut output = Vec::new();
        for chunk in input.as_bytes().chunks(64) {
            output.extend(streaming.feed(chunk));
        }
        output.extend(streaming.finish());
        let mut complete = TokenRestorer::new(entries);
        assert_eq!(
            output,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(streaming.sliding_window_work < input.len() * 8);
    }

    #[test]
    fn oversized_single_token_mismatch_and_sliding_match_complete_restore() {
        let prefix = "a".repeat(PREFIX_INDEX_TOKEN_BYTES);
        let vault = vec![(format!("{prefix}ba"), "private".into())];
        let mut restorer = TokenRestorer::new(vault.clone());
        assert!(restorer.matcher.prefix_index.is_some());
        let mut out = restorer.feed(prefix.as_bytes());
        out.extend(restorer.feed(b"bb"));
        for _ in 0..1024 {
            out.extend(restorer.feed(b"a"));
        }
        out.extend(restorer.finish());
        let input = format!("{prefix}bb{}", "a".repeat(1024));
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            out,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(restorer.take_restored().is_empty());
        assert!(restorer.sliding_window_work < input.len() * 8);
    }

    #[test]
    fn oversized_multiple_tokens_preserve_sliding_prefix_without_rescans() {
        let prefix = "a".repeat(PREFIX_INDEX_TOKEN_BYTES);
        let vault = vec![
            (format!("{prefix}b"), "private".into()),
            ("z".into(), "other".into()),
        ];
        let mut restorer = TokenRestorer::new(vault.clone());
        assert!(restorer.matcher.prefix_index.is_some());
        let mut out = restorer.feed(prefix.as_bytes());
        for _ in 0..512 {
            out.extend(restorer.feed(b"a"));
        }
        out.extend(restorer.feed(b"!"));
        out.extend(restorer.finish());
        let input = format!("{prefix}{}!", "a".repeat(512));
        let mut complete = TokenRestorer::new(vault);
        assert_eq!(
            out,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(restorer.take_restored().is_empty());
        assert!(restorer.sliding_window_work < input.len() * 8);
    }

    #[test]
    fn oversized_multiple_tokens_match_complete_across_partitions() {
        let long = "a".repeat(PREFIX_INDEX_TOKEN_BYTES + 1);
        let entries = vec![
            (format!("{long}b"), "long".into()),
            (format!("{long}bc"), "longer".into()),
            ("abc".into(), "short".into()),
            ("bc".into(), "suffix".into()),
        ];
        let input = format!("abc! {long}bc! {long}b! x{long}b! {long}bb");
        for json in [false, true] {
            let mut complete = TokenRestorer::new(entries.clone());
            complete.json_strings = json;
            let expected = complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap();
            let mut expected_counts = complete.take_restored();
            expected_counts.sort();
            for size in [997, 16_384, input.len()] {
                let mut stream = TokenRestorer::new(entries.clone());
                stream.json_strings = json;
                assert!(stream.matcher.prefix_index.is_some());
                let mut output = Vec::new();
                for part in input.as_bytes().chunks(size) {
                    output.extend(stream.feed(part));
                }
                output.extend(stream.finish());
                let mut counts = stream.take_restored();
                counts.sort();
                assert_eq!(output, expected, "size={size}, json={json}");
                assert_eq!(counts, expected_counts, "size={size}, json={json}");
            }
        }
    }

    #[test]
    fn hybrid_index_restores_long_and_many_short_tokens_across_chunks() {
        let long = format!("{}b", "a".repeat(PREFIX_INDEX_TOKEN_BYTES));
        let mut entries = vec![(long.clone(), "long-private".into())];
        entries.extend((0..20).map(|n| (format!("b{n:02}"), format!("short-{n}"))));
        entries.push(("ab".into(), "suffix".into()));
        let mut streaming = TokenRestorer::new(entries.clone());
        assert!(streaming.matcher.prefix_index.is_some());
        let input = format!("b03 {long}! ab b19");
        let mut actual = Vec::new();
        for chunk in input.as_bytes().chunks(997) {
            actual.extend(streaming.feed(chunk));
        }
        actual.extend(streaming.finish());
        assert_eq!(actual, b"short-3 long-private! suffix short-19");
        let mut complete = TokenRestorer::new(entries);
        assert_eq!(
            actual,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        let mut streaming_counts = streaming.take_restored();
        let mut complete_counts = complete.take_restored();
        streaming_counts.sort();
        complete_counts.sort();
        assert_eq!(streaming_counts, complete_counts);
        assert!(streaming.sliding_window_work < input.len() * 8);
    }

    #[test]
    fn hybrid_index_handles_overlapping_long_and_short_tokens() {
        let prefix = "a".repeat(PREFIX_INDEX_TOKEN_BYTES);
        let mut entries = vec![
            (format!("{prefix}bc"), "longer".into()),
            (format!("{prefix}b"), "long".into()),
            ("bc".into(), "short".into()),
            ("abc".into(), "suffix".into()),
        ];
        entries.extend((0..10).map(|n| (format!("x{n}"), format!("value-{n}"))));
        let input = format!("bc {prefix}bc! {prefix}b! abc x9");
        let mut complete = TokenRestorer::new(entries.clone());
        let expected = complete
            .restore_complete_text(input.as_bytes(), None)
            .unwrap();
        let mut expected_counts = complete.take_restored();
        expected_counts.sort();
        for size in [1_003, 65_537] {
            let mut streaming = TokenRestorer::new(entries.clone());
            assert!(matches!(
                streaming.matcher.prefix_index.as_ref().unwrap().automaton,
                PrefixAutomaton::Hybrid { .. }
            ));
            let mut actual = Vec::new();
            for chunk in input.as_bytes().chunks(size) {
                actual.extend(streaming.feed(chunk));
            }
            actual.extend(streaming.finish());
            assert_eq!(actual, expected);
            let mut counts = streaming.take_restored();
            counts.sort();
            assert_eq!(counts, expected_counts);
        }
    }

    #[test]
    fn hybrid_index_covers_over_16_mib_and_respects_long_work_budget() {
        let mut tokens = vec!["a".repeat(MULTI_KMP_MAX_FAILURE_BYTES / 4)];
        tokens.extend((0..9).map(|n| format!("b{n}")));
        assert!(tokens.iter().map(String::len).sum::<usize>() > 16 * 1024 * 1024);
        let tokens = Arc::new(tokens);
        let index = PrefixIndex::build(&tokens).expect("短 trie 与 64 MiB 长 KMP 应建立索引");
        let PrefixAutomaton::Hybrid { long, .. } = &index.automaton else {
            panic!("应使用混合索引")
        };
        let PrefixAutomaton::Kmp {
            tokens: shared,
            failure,
            indices,
            ..
        } = &long.automaton
        else {
            panic!("长令牌应使用 KMP")
        };
        assert!(Arc::ptr_eq(shared, &tokens));
        assert_eq!(
            failure.len() * std::mem::size_of::<u32>(),
            MULTI_KMP_MAX_FAILURE_BYTES
        );
        assert_eq!(indices.len(), 1);
        let mut state = index.start_state();
        assert_eq!(index.step(&mut state, b'b'), 0);
        assert_eq!(index.step(&mut state, b'3'), 2);
        assert_eq!(index.depth(&state), 0);
        let mut unsupported: Vec<_> = (0..9)
            .map(|n| format!("{n}{}b", "a".repeat(EXACT_PREFIX_BYTES)))
            .collect();
        unsupported.push("x".into());
        unsupported.push("z".repeat(PREFIX_INDEX_TOKEN_BYTES));
        assert!(PrefixIndex::build(&Arc::new(unsupported)).is_none());
    }

    #[test]
    fn multi_kmp_index_enforces_count_and_memory_budgets() {
        let mut tokens = vec!["a".repeat(PREFIX_INDEX_TOKEN_BYTES)];
        tokens.extend((0..7).map(|n| format!("b{n}")));
        let tokens = Arc::new(tokens);
        let index = PrefixIndex::build(&tokens).expect("八条令牌应建立索引");
        let PrefixAutomaton::Kmp {
            tokens: shared,
            failure,
            offsets,
            ..
        } = &index.automaton
        else {
            panic!("超限多令牌应使用 KMP 索引");
        };
        assert!(Arc::ptr_eq(shared, &tokens));
        assert_eq!(failure.len(), tokens.iter().map(String::len).sum::<usize>());
        assert_eq!(offsets.len(), MULTI_KMP_MAX_TOKENS);
        let mut too_many = tokens.as_ref().clone();
        too_many.push("extra".into());
        assert!(matches!(
            PrefixIndex::build(&Arc::new(too_many)).unwrap().automaton,
            PrefixAutomaton::Hybrid { .. }
        ));
        let too_large = Arc::new(vec![
            "a".repeat(MULTI_KMP_MAX_FAILURE_BYTES / std::mem::size_of::<u32>() + 33),
            "b".into(),
        ]);
        assert!(PrefixIndex::build(&too_large).is_none());
    }

    #[test]
    fn repeated_alphabet_mismatch_releases_long_prefix_without_rescans() {
        let prefix = "a".repeat(16_384);
        let token = format!("{prefix}ba");
        let entries = vec![(token, "private".into())];
        let mut restorer = TokenRestorer::new(entries.clone());
        assert!(restorer.feed(prefix.as_bytes()).is_empty());
        let mut output = restorer.feed(b"bb");
        assert_eq!(output.len(), prefix.len() + 2);
        for _ in 0..4096 {
            output.extend(restorer.feed(b"a"));
        }
        output.extend(restorer.finish());
        let input = format!("{prefix}bb{}", "a".repeat(4096));
        let mut complete = TokenRestorer::new(entries);
        assert_eq!(
            output,
            complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap()
        );
        assert!(
            restorer
                .long_prefix_scans
                .load(std::sync::atomic::Ordering::Relaxed)
                < 300
        );
    }

    #[test]
    fn indexed_stream_matches_complete_restore_for_boundaries_and_chunkings() {
        let long = "a".repeat(320);
        let vault = vec![
            (format!("{long}ba"), "long-one".into()),
            (format!("{long}bc"), "long-two".into()),
            (format!("{}x", "ab".repeat(160)), "alternating".into()),
            ("ba".into(), "short".into()),
        ];
        let inputs = [
            format!("{long}bb{}", "a".repeat(500)),
            format!("start {long}ba. {long}bc!"),
            format!("x{long}ba {long}ba-next / {long}bc "),
            format!(" {}x! {}xmore", "ab".repeat(160), "ab".repeat(160)),
            format!("{long}b"),
        ];
        for input in &inputs {
            let mut complete = TokenRestorer::new(vault.clone());
            let expected = complete
                .restore_complete_text(input.as_bytes(), None)
                .unwrap();
            let mut expected_counts = complete.take_restored();
            expected_counts.sort();
            for chunk_size in [1, 2, 7, 257, 4096] {
                let mut streaming = TokenRestorer::new(vault.clone());
                let mut actual = Vec::new();
                for chunk in input.as_bytes().chunks(chunk_size) {
                    actual.extend(streaming.feed(chunk));
                }
                actual.extend(streaming.finish());
                let mut counts = streaming.take_restored();
                counts.sort();
                assert_eq!(actual, expected, "chunk_size={chunk_size}");
                assert_eq!(counts, expected_counts, "chunk_size={chunk_size}");
            }
        }
    }

    #[test]
    fn prefix_index_has_a_bounded_shared_allocation_and_fallback() {
        let vault = vec![(format!("{}ba", "a".repeat(16_384)), "private".into())];
        let restorer = TokenRestorer::new(vault);
        let index = restorer.matcher.prefix_index.as_ref().unwrap();
        let PrefixAutomaton::Sparse(trie) = &index.automaton else {
            panic!("普通长令牌应复用稀疏索引");
        };
        assert!(trie.nodes.capacity() <= SPARSE_PREFIX_MAX_STATES);
        assert!(trie.edges.capacity() < SPARSE_PREFIX_MAX_STATES);
        let fresh = restorer.fresh();
        assert!(Arc::ptr_eq(
            index,
            fresh.matcher.prefix_index.as_ref().unwrap()
        ));
        let oversized =
            TokenRestorer::new(vec![("a".repeat(PREFIX_INDEX_TOKEN_BYTES + 1), "x".into())]);
        let oversized_index = oversized.matcher.prefix_index.as_ref().unwrap();
        let PrefixAutomaton::Kmp {
            tokens, failure, ..
        } = &oversized_index.automaton
        else {
            panic!("超限单 token 应使用紧凑 KMP 索引");
        };
        assert!(Arc::ptr_eq(tokens, &oversized.matcher.tokens));
        assert_eq!(failure.len(), PREFIX_INDEX_TOKEN_BYTES + 1);
        let mut many = vec![("a".repeat(PREFIX_INDEX_TOKEN_BYTES), "x".into())];
        many.extend((0..8).map(|n| (format!("b{n}"), "y".into())));
        let hybrid = TokenRestorer::new(many);
        assert!(matches!(
            hybrid.matcher.prefix_index.as_ref().unwrap().automaton,
            PrefixAutomaton::Hybrid { .. }
        ));
    }

    #[test]
    fn impossible_byte_releases_the_previous_long_prefix_immediately() {
        let prefix = "a".repeat(16_384);
        let token = format!("{prefix}b");
        let mut restorer = TokenRestorer::new(vec![(token, "private".into())]);
        assert!(restorer.feed(prefix.as_bytes()).is_empty());
        let out = restorer.feed(b"!");
        assert_eq!(out.len(), prefix.len() + 1);
        assert!(out.starts_with(prefix.as_bytes()));
        assert_eq!(out.last(), Some(&b'!'));
        assert!(restorer.finish().is_empty());
    }

    #[test]
    fn impossible_byte_still_waits_for_a_complete_matches_right_boundary() {
        let mut restorer = TokenRestorer::new(vec![("ab".into(), "private".into())]);
        assert!(restorer.feed(b"ab").is_empty());
        assert!(restorer.feed(b".").is_empty());
        let mut out = restorer.feed(b"z");
        out.extend(restorer.finish());
        assert_eq!(out, b"ab.z");
    }

    #[test]
    fn large_complete_sse_event_without_pending_tokens_is_delivered() {
        let text = "z".repeat(400_000);
        let value = serde_json::json!({"choices":[{"index":0,"delta":{"content":text}}]});
        let input = format!("data: {value}\n\n");
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        let out = restorer.feed(input.as_bytes());
        assert!(!restorer.has_failed());
        let events = fixture_events(&out);
        assert_eq!(events[0]["choices"][0]["delta"]["content"], text);
    }

    #[test]
    fn large_sse_event_behind_pending_token_keeps_queue_budget() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"kay\"}}]}\n\n";
        assert!(restorer.feed(first).is_empty());
        let value =
            serde_json::json!({"choices":[{"index":1,"delta":{"content":"z".repeat(400_000)}}]});
        let out = restorer.feed(format!("data: {value}\n\n").as_bytes());
        assert!(out.is_empty());
        assert!(restorer.has_failed());
    }

    #[test]
    fn large_sse_event_can_release_a_previous_pending_token() {
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), "private".into())]);
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"kay\"}}]}\n\n";
        assert!(restorer.feed(first).is_empty());
        let text = "z".repeat(400_000);
        let value = serde_json::json!({"choices":[{"delta":{"content":text}}]});
        let out = restorer.feed(format!("data: {value}\n\n").as_bytes());
        assert!(!restorer.has_failed());
        let events = fixture_events(&out);
        let contents: String = events
            .iter()
            .map(|v| v["choices"][0]["delta"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(contents, format!("kay{text}"));
    }

    #[test]
    fn immediately_delivered_sse_event_still_has_an_encoded_size_limit() {
        let truth = "x".repeat(1_048_500);
        let mut restorer = TokenRestorer::new_sse(vec![("kaytok_x".into(), truth)]);
        let event = format!(
            ": {}\ndata: {{\"text\":\"kaytok_x \"}}\n\n",
            "x".repeat(100)
        );
        assert!(restorer.feed(event.as_bytes()).is_empty());
        assert!(restorer.has_failed());
        assert!(restorer.take_restored().is_empty());
    }

    #[test]
    fn long_matching_prefix_does_not_rescan_on_every_small_chunk() {
        let token = format!("header-{}", "a".repeat(2048));
        let mut restorer = TokenRestorer::new(vec![(token.clone(), "private".into())]);
        let mut out = Vec::new();
        for chunk in token.as_bytes().chunks(1) {
            out.extend(restorer.feed(chunk));
        }
        out.extend(restorer.feed(b" "));
        out.extend(restorer.finish());
        assert_eq!(out, b"private ");
        assert!(
            restorer
                .long_prefix_scans
                .load(std::sync::atomic::Ordering::Relaxed)
                < 300,
            "{}",
            restorer
                .long_prefix_scans
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[test]
    fn long_prefix_witness_falls_back_for_another_matching_token() {
        let prefix = format!("header-{}", "a".repeat(512));
        let first = format!("{prefix}x");
        let second = format!("{prefix}y");
        let mut restorer =
            TokenRestorer::new(vec![(first, "first".into()), (second, "second".into())]);
        let mut out = Vec::new();
        for chunk in prefix.as_bytes().chunks(1) {
            out.extend(restorer.feed(chunk));
        }
        out.extend(restorer.feed(b"y "));
        out.extend(restorer.finish());
        assert_eq!(out, b"second ");

        let mut restorer = TokenRestorer::new(vec![(format!("{prefix}x"), "first".into())]);
        let mut out = Vec::new();
        for chunk in prefix.as_bytes().chunks(1) {
            out.extend(restorer.feed(chunk));
        }
        out.extend(restorer.feed(b"z more"));
        out.extend(restorer.finish());
        assert_eq!(out, format!("{prefix}z more").as_bytes());
    }

    #[test]
    fn tool_arguments_preserve_json_escape_and_restore_real_token() {
        let input = serde_json::json!({"choices":[{"message":{"tool_calls":[{"function":{"arguments":r#"{"value":"\u0061","other":"u0061"}"#}}]}}]});
        let out = restore_fixture(
            &serde_json::to_vec(&input).unwrap(),
            vec![("u0061".into(), "private".into())],
            false,
        );
        let body: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let arguments = body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(arguments).unwrap();
        assert_eq!(value, serde_json::json!({"value":"a", "other":"private"}));

        for fragments in [
            vec![r#"{"value":"\u0061","other":"u0061"}"#],
            vec![
                r#"{"value":"\"#,
                "u00",
                "61",
                r#"","other":"u0"#,
                r#"061"}"#,
            ],
        ] {
            let mut wire = String::new();
            for fragment in fragments {
                let event = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":fragment}}]}}]});
                wire.push_str(&format!("data: {event}\n\n"));
            }
            let out = restore_fixture(
                wire.as_bytes(),
                vec![("u0061".into(), "private".into())],
                true,
            );
            let arguments: String = fixture_events(&out)
                .iter()
                .map(|event| {
                    event["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
                        .as_str()
                        .unwrap()
                })
                .collect();
            let value: serde_json::Value = serde_json::from_str(&arguments).unwrap();
            assert_eq!(value, serde_json::json!({"value":"a", "other":"private"}));
        }
    }

    #[test]
    fn inner_json_literal_backslash_does_not_hide_following_token() {
        let input = r#"{"value":"\\n"}"#;
        let plain = TokenRestorer::new(vec![("n".into(), "private".into())]);
        let mut inner = plain.argument_template();
        let mut out = Vec::new();
        for byte in input.as_bytes().chunks(1) {
            out.extend(inner.feed(byte));
        }
        out.extend(inner.finish());
        assert_eq!(String::from_utf8(out).unwrap(), r#"{"value":"\\private"}"#);
    }

    #[test]
    fn inner_json_escapes_are_not_independent_tokens_across_chunks() {
        for (token, input) in [
            ("u0061", r#"{"value":"\u0061"}"#),
            ("n", r#"{"value":"\n"}"#),
        ] {
            for width in [1, input.len()] {
                let plain = TokenRestorer::new(vec![(token.into(), "private".into())]);
                let mut inner = plain.argument_template();
                let mut out = Vec::new();
                for chunk in input.as_bytes().chunks(width) {
                    out.extend(inner.feed(chunk));
                }
                out.extend(inner.finish());
                assert_eq!(
                    String::from_utf8(out).unwrap(),
                    input,
                    "{token}, width={width}"
                );
                assert!(inner.take_restored().is_empty());
            }
        }
    }
}
