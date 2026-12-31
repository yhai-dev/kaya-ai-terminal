//! 有界共享 stem 匹配器：长公共前缀只建立一份 KMP，短分支逐字节精确跟踪。
use std::sync::Arc;

const MAX_TAIL: usize = 32;
const MAX_GROUPS: usize = 32;
const MAX_TAIL_BYTES: usize = 65_536;
const MAX_BUILD_WORK: usize = 16 * 1024 * 1024;
const NONE: usize = usize::MAX;

struct Node {
    first: usize,
    terminal: usize,
    depth: usize,
}

struct Edge {
    byte: u8,
    next: usize,
    target: usize,
}

struct StemGroup {
    token: usize,
    stem_len: usize,
    failure: Vec<u32>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

pub(super) struct StemIndex {
    tokens: Arc<Vec<String>>,
    groups: Vec<StemGroup>,
}

struct GroupState {
    stem: usize,
    // 每个输入字节最多产生一个新的 stem 终点；最长分支为 MAX_TAIL。
    tails: [usize; MAX_TAIL],
    tail_count: usize,
    strict_depth: usize,
}

pub(super) struct StemState {
    groups: Vec<GroupState>,
}

impl StemGroup {
    fn edge(&self, node: usize, byte: u8) -> Option<usize> {
        let mut edge = self.nodes[node].first;
        while edge != NONE {
            let current = &self.edges[edge];
            if current.byte == byte {
                return Some(current.target);
            }
            edge = current.next;
        }
        None
    }
}

impl StemIndex {
    pub(super) fn build(
        tokens: Arc<Vec<String>>,
        mut long_indices: Vec<usize>,
        max_groups: usize,
        max_failure_bytes: usize,
    ) -> Option<Self> {
        if long_indices.is_empty() || long_indices.len() > MAX_TAIL_BYTES || max_groups == 0 {
            return None;
        }
        // 先限制排序比较可能触及的源数据总量（包括重复索引）。
        let mut input_bytes = 0usize;
        for &index in &long_indices {
            let len = tokens.get(index)?.len();
            if len < 2 {
                return None;
            }
            input_bytes = input_bytes.checked_add(len)?;
            if input_bytes > MAX_BUILD_WORK {
                return None;
            }
        }
        // 生产调用通常已按 token 排序；先按数值整理下标，再验证并跳过昂贵排序。
        long_indices.sort_unstable();
        long_indices.dedup();
        if !long_indices
            .windows(2)
            .all(|pair| tokens[pair[0]].as_bytes() <= tokens[pair[1]].as_bytes())
        {
            long_indices.sort_unstable_by(|&a, &b| {
                tokens[a]
                    .as_bytes()
                    .cmp(tokens[b].as_bytes())
                    .then(a.cmp(&b))
            });
        }

        let mut groups = Vec::new();
        let mut start = 0;
        let mut stem_bytes = 0usize;
        let mut tail_bytes = 0usize;
        let mut work = 0usize;
        while start < long_indices.len() {
            if groups.len() >= max_groups.min(MAX_GROUPS) {
                return None;
            }
            let first = tokens[long_indices[start]].as_bytes();
            // 留至少一个分支字节，使 stem 永远是至少一个令牌的严格前缀。
            let mut stem_len = first.len() - 1;
            let mut longest = first.len();
            let mut end = start + 1;
            while end < long_indices.len() {
                let candidate = tokens[long_indices[end]].as_bytes();
                let mut common = 0usize;
                let max_common = stem_len.min(candidate.len());
                while common < max_common {
                    work = work.checked_add(1)?;
                    if work > MAX_BUILD_WORK {
                        return None;
                    }
                    if first[common] != candidate[common] {
                        break;
                    }
                    common += 1;
                }
                let candidate_longest = longest.max(candidate.len());
                if common == 0 || candidate_longest - common > MAX_TAIL {
                    break;
                }
                stem_len = common;
                longest = candidate_longest;
                end += 1;
            }
            if stem_len > u32::MAX as usize {
                return None;
            }
            stem_bytes = stem_bytes.checked_add(stem_len.checked_mul(4)?)?;
            if stem_bytes > max_failure_bytes {
                return None;
            }
            let mut group_tail_bytes = 0usize;
            for &index in &long_indices[start..end] {
                group_tail_bytes = group_tail_bytes.checked_add(tokens[index].len() - stem_len)?;
            }
            tail_bytes = tail_bytes.checked_add(group_tail_bytes)?;
            if tail_bytes > MAX_TAIL_BYTES {
                return None;
            }
            let stem = &first[..stem_len];
            let mut failure = Vec::new();
            failure.try_reserve_exact(stem_len).ok()?;
            failure.push(0);
            let mut matched = 0usize;
            for position in 1..stem_len {
                while matched > 0 && stem[matched] != stem[position] {
                    matched = failure[matched - 1] as usize;
                }
                if stem[matched] == stem[position] {
                    matched += 1;
                }
                failure.push(matched as u32);
            }
            let mut nodes = Vec::new();
            nodes
                .try_reserve_exact(group_tail_bytes.checked_add(1)?)
                .ok()?;
            let mut edges = Vec::new();
            edges.try_reserve_exact(group_tail_bytes).ok()?;
            nodes.push(Node {
                first: NONE,
                terminal: NONE,
                depth: 0,
            });
            let mut group = StemGroup {
                token: long_indices[start],
                stem_len,
                failure,
                nodes,
                edges,
            };
            for &index in &long_indices[start..end] {
                let mut node = 0usize;
                for &byte in &tokens[index].as_bytes()[stem_len..] {
                    node = if let Some(next) = group.edge(node, byte) {
                        next
                    } else {
                        let target = group.nodes.len();
                        let edge = group.edges.len();
                        group.nodes.push(Node {
                            first: NONE,
                            terminal: NONE,
                            depth: group.nodes[node].depth + 1,
                        });
                        group.edges.push(Edge {
                            byte,
                            next: group.nodes[node].first,
                            target,
                        });
                        group.nodes[node].first = edge;
                        target
                    };
                }
                if group.nodes[node].terminal == NONE {
                    group.nodes[node].terminal = index;
                }
            }
            groups.push(group);
            start = end;
        }
        Some(Self { tokens, groups })
    }

    pub(super) fn start_state(&self) -> StemState {
        StemState {
            groups: self
                .groups
                .iter()
                .map(|_| GroupState {
                    stem: 0,
                    tails: [0; MAX_TAIL],
                    tail_count: 0,
                    strict_depth: 0,
                })
                .collect(),
        }
    }

    pub(super) fn step(
        &self,
        state: &mut StemState,
        byte: u8,
        output: &mut dyn FnMut(usize),
    ) -> usize {
        let mut max_output = 0usize;
        for (group, state) in self.groups.iter().zip(&mut state.groups) {
            let mut count = 0usize;
            let mut strict = 0usize;
            for i in 0..state.tail_count {
                if let Some(next) = group.edge(state.tails[i], byte) {
                    let node = &group.nodes[next];
                    if node.terminal != NONE {
                        output(node.terminal);
                        max_output = max_output.max(group.stem_len + node.depth);
                    }
                    if node.first != NONE {
                        state.tails[count] = next;
                        count += 1;
                        strict = strict.max(group.stem_len + node.depth);
                    }
                }
            }
            let stem = &self.tokens[group.token].as_bytes()[..group.stem_len];
            let mut matched = state.stem;
            while matched > 0 && (matched == stem.len() || stem[matched] != byte) {
                matched = group.failure[matched - 1] as usize;
            }
            if stem[matched] == byte {
                matched += 1;
            }
            state.stem = matched;
            strict = strict.max(matched);
            if matched == stem.len() {
                let root = &group.nodes[0];
                if root.terminal != NONE {
                    output(root.terminal);
                    max_output = max_output.max(group.stem_len);
                }
                if root.first != NONE {
                    // 最老的分支在 MAX_TAIL 字节内必定结束，故总数不超限。
                    debug_assert!(count < MAX_TAIL);
                    state.tails[count] = 0;
                    count += 1;
                }
            }
            state.tail_count = count;
            state.strict_depth = strict;
        }
        max_output
    }

    pub(super) fn depth(&self, state: &StemState) -> usize {
        state
            .groups
            .iter()
            .map(|state| state.strict_depth)
            .max()
            .unwrap_or(0)
    }

    /// 已输出前缀后，仅保留起点仍在可见后缀中的匹配状态。
    pub(super) fn retain_suffix(&self, state: &mut StemState, visible: usize) {
        for (group, state) in self.groups.iter().zip(&mut state.groups) {
            if visible == 0 {
                state.stem = 0;
                state.tail_count = 0;
                state.strict_depth = 0;
                continue;
            }
            while state.stem > visible {
                state.stem = group.failure[state.stem - 1] as usize;
            }
            let mut strict = state.stem;
            let mut count = 0;
            for i in 0..state.tail_count {
                let node = state.tails[i];
                let depth = group.stem_len + group.nodes[node].depth;
                if depth <= visible {
                    state.tails[count] = node;
                    count += 1;
                    strict = strict.max(depth);
                }
            }
            state.tail_count = count;
            state.strict_depth = strict;
        }
    }

    /// 返回范围内通过边界检查的最长严格前缀；不存在时返回 0。
    pub(super) fn depth_at(
        &self,
        state: &StemState,
        min_depth: usize,
        max_depth: usize,
        allows: &impl Fn(usize) -> bool,
    ) -> usize {
        let min_depth = min_depth.max(1);
        if min_depth > max_depth {
            return 0;
        }
        let mut best = 0;
        for (group, state) in self.groups.iter().zip(&state.groups) {
            let deepest = state.strict_depth;
            if deepest < min_depth || deepest <= best {
                continue;
            }
            if deepest <= max_depth && allows(deepest) {
                best = deepest;
                continue;
            }
            // 活跃 tail 中只保留仍有子节点的状态，因此每个都是严格前缀。
            for &node in &state.tails[..state.tail_count] {
                let depth = group.stem_len + group.nodes[node].depth;
                if depth >= min_depth && depth > best && depth <= max_depth && allows(depth) {
                    best = depth;
                }
            }
            // 其余候选都是当前 KMP 匹配的 border，按长度递减遍历。
            let mut depth = state.stem;
            while depth >= min_depth && depth > best {
                if depth <= max_depth && allows(depth) {
                    best = depth;
                    break;
                }
                depth = group.failure[depth - 1] as usize;
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::StemIndex;
    use std::sync::Arc;

    #[test]
    fn retaining_suffix_discards_old_stem_and_tail_matches() {
        for tokens in [vec!["ababababX", "ababababY"], vec!["ababX", "ababababY"]] {
            let tokens = Arc::new(tokens.into_iter().map(str::to_owned).collect::<Vec<_>>());
            let index = StemIndex::build(Arc::clone(&tokens), vec![0, 1], 1, 1024).unwrap();
            for limit in 0..=9 {
                let mut state = index.start_state();
                let mut window = Vec::new();
                for byte in b"ababababababXababababYababababababX" {
                    window.push(*byte);
                    let mut hits = Vec::new();
                    index.step(&mut state, *byte, &mut |id| hits.push(id));
                    hits.sort_unstable();
                    let expected: Vec<_> = tokens
                        .iter()
                        .enumerate()
                        .filter(|(_, token)| window.ends_with(token.as_bytes()))
                        .map(|(id, _)| id)
                        .collect();
                    assert_eq!(hits, expected, "limit {limit}");
                    let visible = limit.min(window.len());
                    window.drain(..window.len() - visible);
                    index.retain_suffix(&mut state, visible);
                    let expected_depth = tokens
                        .iter()
                        .flat_map(|token| {
                            (1..token.len()).filter(|&n| window.ends_with(&token.as_bytes()[..n]))
                        })
                        .max()
                        .unwrap_or(0);
                    assert_eq!(index.depth(&state), expected_depth, "limit {limit}");
                }
            }
        }
    }

    #[test]
    fn filtered_depth_falls_back_through_overlapping_stem_and_tail_prefixes() {
        for (tokens, input, expected) in [
            (vec!["ababababX", "ababababY"], "abababab", 6),
            (vec!["ababX", "ababababY"], "abababab", 6),
        ] {
            let tokens = Arc::new(tokens.into_iter().map(str::to_owned).collect::<Vec<_>>());
            let index = StemIndex::build(Arc::clone(&tokens), vec![0, 1], 1, 1024).unwrap();
            let mut state = index.start_state();
            for byte in input.bytes() {
                index.step(&mut state, byte, &mut |_| {});
            }
            assert_eq!(index.depth(&state), 8);
            assert_eq!(index.depth_at(&state, 1, 8, &|depth| depth != 8), expected);
            assert_eq!(index.depth_at(&state, 1, 5, &|_| true), 4);
            assert_eq!(index.depth_at(&state, 7, 8, &|depth| depth != 8), 0);
            assert_eq!(index.depth_at(&state, 9, 8, &|_| true), 0);
        }
    }

    #[test]
    fn overlapping_stems_preserve_every_completion_and_strict_suffix() {
        let tokens = Arc::new(
            ["ababba", "ababb", "aba", "ababba", "abab", "aba界"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
        let index = StemIndex::build(Arc::clone(&tokens), (0..tokens.len()).collect(), 1, 1024)
            .expect("短分支应共享同一个前缀");
        let mut state = index.start_state();
        let input = "ababababbabababa界aba!ababababb".as_bytes();
        for (at, &byte) in input.iter().enumerate() {
            let seen = &input[..=at];
            let mut hits = Vec::new();
            let longest = index.step(&mut state, byte, &mut |id| hits.push(id));
            hits.sort_unstable();
            let expected: Vec<_> = tokens
                .iter()
                .enumerate()
                .filter(|(id, token)| {
                    seen.ends_with(token.as_bytes()) && !tokens[..*id].contains(token)
                })
                .map(|(id, _)| id)
                .collect();
            assert_eq!(hits, expected, "byte {at}");
            assert_eq!(
                longest,
                expected
                    .iter()
                    .map(|&id| tokens[id].len())
                    .max()
                    .unwrap_or(0),
                "byte {at}"
            );
            let strict = tokens
                .iter()
                .flat_map(|token| {
                    (1..token.len()).filter(move |&n| seen.ends_with(&token.as_bytes()[..n]))
                })
                .max()
                .unwrap_or(0);
            assert_eq!(index.depth(&state), strict, "byte {at}");
            for (min, max) in [(0, 32), (1, 3), (3, 5), (5, 32), (8, 2)] {
                let expected = tokens
                    .iter()
                    .flat_map(|token| {
                        (1..token.len()).filter(move |&n| {
                            n >= min
                                && n <= max
                                && n % 2 == 1
                                && seen.ends_with(&token.as_bytes()[..n])
                        })
                    })
                    .max()
                    .unwrap_or(0);
                assert_eq!(
                    index.depth_at(&state, min, max, &|depth| depth % 2 == 1),
                    expected,
                    "byte {at}, range {min}..={max}"
                );
            }
        }
    }
}
