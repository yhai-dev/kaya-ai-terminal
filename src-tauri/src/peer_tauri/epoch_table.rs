//! 有界单调纪元表（零 ABA 防复用 + 活跃键隔离保护）。
//!
//! 用于约束跨机协同中的设备/标签页纪元映射容量：
//! - 任一键 `k` 的有效纪元 `get(k)` 在任何操作下永不回退；
//! - 对 `key` 执行 `bump_with_pins` 严格将其纪元推进至 `prev.max(floor) + 1`；
//! - 满载需要淘汰时优先零代价清理已不活跃的低于 `floor` 条目，必要时逐步抬高全局 `floor`
//!   并将仍在活跃集合中的隐式键物化保留在旧 `floor`，避免误伤无关活跃设备/标签页；
//! - 物理条目数始终严格不超过 `max_entries`。

use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub(crate) struct BoundedEpochTable {
    floor: u64,
    entries: HashMap<String, u64>,
    max_entries: usize,
}

impl BoundedEpochTable {
    /// 创建一个容量上限为 `max_entries`（至少为 1）的有界单调纪元表。
    pub(crate) fn new(max_entries: usize) -> Self {
        assert!(
            max_entries >= 1,
            "BoundedEpochTable max_entries must be >= 1"
        );
        Self {
            floor: 0,
            entries: HashMap::new(),
            max_entries,
        }
    }

    /// 读取 `key` 当前的有效纪元（未显式驻留的键继承全局 `floor`）。
    pub(crate) fn get(&self, key: &str) -> u64 {
        self.entries.get(key).copied().unwrap_or(self.floor)
    }

    /// 严格推进 `key` 的纪元，同时保护 `pinned_active`（自动排除 `key` 自身）中的活跃键不被抬升。
    pub(crate) fn bump_with_pins<'a>(
        &mut self,
        key: &str,
        pinned_active: impl IntoIterator<Item = &'a str>,
    ) -> u64 {
        let cur = self.get(key);
        if let Some(entry) = self.entries.get_mut(key) {
            let next = cur.max(self.floor).saturating_add(1);
            *entry = next;
            return next;
        }

        if self.entries.len() < self.max_entries {
            let next = cur.max(self.floor).saturating_add(1);
            self.entries.insert(key.to_owned(), next);
            return next;
        }

        let pinned: HashSet<String> = pinned_active
            .into_iter()
            .filter(|&k| k != key)
            .map(str::to_owned)
            .collect();

        // Step 1：先免费回收已不活跃且不高于当前 floor 的历史物化键（有效纪元单调落回 floor）。
        self.entries
            .retain(|k, v| pinned.contains(k.as_str()) || *v > self.floor);
        if self.entries.len() < self.max_entries {
            let target_val = cur.max(self.floor).saturating_add(1);
            self.entries.insert(key.to_owned(), target_val);
            return target_val;
        }

        // Step 2：逐步把 floor 抬升至最小非活跃条目，并把仍在活跃集合中的隐式键物化到 old_floor。
        let old_floor = self.floor;
        let mut new_floor = old_floor;
        let implicit_pinned: Vec<String> = pinned
            .iter()
            .filter(|k| !self.entries.contains_key(k.as_str()))
            .cloned()
            .collect();

        loop {
            let projected_len = if new_floor > old_floor {
                self.entries.len() + implicit_pinned.len() + 1
            } else {
                self.entries.len() + 1
            };
            if projected_len <= self.max_entries {
                break;
            }
            let min_inactive = self
                .entries
                .iter()
                .filter(|(k, _)| !pinned.contains(k.as_str()))
                .map(|(_, &v)| v)
                .min();
            match min_inactive {
                Some(m) => {
                    new_floor = new_floor.max(m);
                    self.entries
                        .retain(|k, v| pinned.contains(k.as_str()) || *v > new_floor);
                }
                None => {
                    let max_all = self.entries.values().copied().max().unwrap_or(new_floor);
                    new_floor = new_floor.max(max_all).saturating_add(1);
                    self.entries.clear();
                    break;
                }
            }
        }

        if new_floor > old_floor {
            self.floor = new_floor;
            if self.entries.len() + implicit_pinned.len() < self.max_entries {
                for pk in implicit_pinned {
                    self.entries.entry(pk).or_insert(old_floor);
                }
            }
        }

        let final_val = cur.max(self.floor).saturating_add(1);
        if self.entries.len() < self.max_entries {
            self.entries.insert(key.to_owned(), final_val);
            final_val
        } else {
            self.bump_all_and_clear()
        }
    }

    /// 将所有键（含显式与隐式）的有效纪元严格推进至当前最大值之上并清空驻留表。
    pub(crate) fn bump_all_and_clear(&mut self) -> u64 {
        let max_val = self.entries.values().copied().max().unwrap_or(self.floor);
        self.floor = self.floor.max(max_val).saturating_add(1);
        self.entries.clear();
        self.floor
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn floor(&self) -> u64 {
        self.floor
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedEpochTable;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn monotonicity_and_hard_cap_under_heavy_churn() {
        let max_entries = 64;
        let mut table = BoundedEpochTable::new(max_entries);
        let mut high_water: HashMap<String, u64> = HashMap::new();

        // 覆盖 5,500+ 个不同键的高频抖动与重复 bump，验证单调性、严格递增与硬容量上限。
        for i in 0..5_500usize {
            let key = format!("dev-{i}");
            let prev = table.get(&key);
            if let Some(&hw) = high_water.get(&key) {
                assert!(prev >= hw);
            } else {
                assert_eq!(prev, table.floor());
            }

            let next = table.bump_with_pins(&key, std::iter::empty::<&str>());
            assert!(next > prev, "bump must strictly advance epoch for {key}");
            assert_eq!(table.get(&key), next);
            assert!(
                table.len() <= max_entries,
                "len {} exceeded cap {}",
                table.len(),
                max_entries
            );
            high_water.insert(key, next);

            // 每 100 步抽查全部已见键（含已退休键），绝不可出现任何纪元回退（zero ABA）。
            if i % 100 == 0 {
                for (seen_key, &expected_min) in &high_water {
                    let cur = table.get(seen_key);
                    assert!(
                        cur >= expected_min,
                        "monotonicity violated for {seen_key}: {cur} < {expected_min}"
                    );
                }
            }

            // 周期性对早期老键再次 bump（可能已退休到 floor），仍必须严格大于其历史最高纪元。
            if i >= 200 && i % 97 == 0 {
                let old_key = format!("dev-{}", i - 200);
                let old_prev = table.get(&old_key);
                assert!(old_prev >= *high_water.get(&old_key).unwrap());
                let old_next = table.bump_with_pins(&old_key, std::iter::empty::<&str>());
                assert!(old_next > old_prev);
                assert!(table.len() <= max_entries);
                high_water.insert(old_key, old_next);
            }
        }

        // 全量检查全部 5,500+ 键后触发 bump_all_and_clear，验证 len 归 0 且全部键严格超越历史最大值。
        let mut global_max = table.floor();
        for (seen_key, &expected_min) in &high_water {
            let cur = table.get(seen_key);
            assert!(cur >= expected_min);
            global_max = global_max.max(cur);
        }

        let cleared_floor = table.bump_all_and_clear();
        assert_eq!(table.len(), 0);
        assert!(cleared_floor > global_max);
        assert_eq!(table.floor(), cleared_floor);
        for seen_key in high_water.keys() {
            assert_eq!(table.get(seen_key), cleared_floor);
        }
        assert_eq!(table.get("brand-new-never-seen"), cleared_floor);
    }

    #[test]
    fn pinned_keys_preserve_exact_epoch_across_floor_advances_then_retire_cleanly() {
        let max_entries = 8;
        let mut table = BoundedEpochTable::new(max_entries);

        // pinned-implicit 初始未入表（有效纪元为 old_floor = 0）；pinned-bumped 先显式 bump 到 1。
        let pinned_implicit = "pinned-implicit";
        let pinned_bumped = "pinned-bumped";
        let bumped_initial = table.bump_with_pins(pinned_bumped, std::iter::empty::<&str>());
        assert_eq!(bumped_initial, 1);
        assert_eq!(table.get(pinned_implicit), 0);

        // 大量无关设备抖动抬升多次 floor，活跃 pin 必须始终保持精确纪元不变。
        for round in 0..200usize {
            let churn_key = format!("churn-{round}");
            let _ = table.bump_with_pins(&churn_key, [pinned_implicit, pinned_bumped]);
            assert!(table.len() <= max_entries);
            assert_eq!(
                table.get(pinned_implicit),
                0,
                "implicit pinned key must retain exact epoch 0 across floor advance (round {round})"
            );
            assert_eq!(
                table.get(pinned_bumped),
                bumped_initial,
                "explicit pinned key must retain exact epoch 1 across floor advance (round {round})"
            );
        }
        let floor_after_churn = table.floor();
        assert!(
            floor_after_churn > 1,
            "floor should have advanced well past 1: {floor_after_churn}"
        );

        // 若某时刻对仍驻留于 old_floor 的 pinned_implicit 执行 bump，其纪元必须严格跃迁到 floor 之上。
        let jumped = table.bump_with_pins(pinned_implicit, [pinned_bumped]);
        assert_eq!(jumped, floor_after_churn + 1);
        assert!(jumped > table.floor());
        assert_eq!(table.get(pinned_bumped), bumped_initial);

        // 将 pinned_bumped 解除 pin 并继续推入新键：Step 1 应直接免费回收该低于 floor 的旧条目，
        // 使其单调跃升至 floor 而无需再次抬升 floor。
        let floor_before_unpin_reap = table.floor();
        for extra in 0..32usize {
            let k = format!("post-unpin-{extra}");
            let _ = table.bump_with_pins(&k, std::iter::empty::<&str>());
            assert!(table.len() <= max_entries);
        }
        assert!(table.floor() >= floor_before_unpin_reap);
        assert!(
            table.get(pinned_bumped) >= floor_before_unpin_reap,
            "unpinned retired key must monotonically advance to at least floor"
        );
        assert!(table.get(pinned_bumped) > bumped_initial);
    }

    #[test]
    fn bump_with_pins_excludes_target_key_and_handles_pinned_overflow_fallback() {
        let max_entries = 4;
        let mut table = BoundedEpochTable::new(max_entries);

        // 1. 即使 pinned_active 包含目标 key 自身，目标 key 仍必须严格推进。
        for i in 0..4usize {
            let k = format!("k-{i}");
            assert_eq!(table.bump_with_pins(&k, [k.as_str()]), 1);
        }
        assert_eq!(table.len(), 4);

        // 2. 极端退化场景：|pinned| >= max_entries（全量被 pin 占满，min_inactive 为 None）。
        //    仍必须硬守 len <= max_entries 且对任意键严格单调不减/目标键严格推进。
        let pinned_all: Vec<String> = (0..6).map(|i| format!("p-{i}")).collect();
        let mut snapshot: HashMap<String, u64> = HashMap::new();
        for i in 0..20usize {
            let target = format!("overflow-{i}");
            let prev = table.get(&target);
            snapshot.entry(target.clone()).or_insert(prev);

            let pins: Vec<&str> = pinned_all
                .iter()
                .map(String::as_str)
                .chain(std::iter::once(target.as_str()))
                .collect();
            let next = table.bump_with_pins(&target, pins);
            assert!(table.len() <= max_entries);
            assert!(next > prev, "target {target} must advance strictly");
            snapshot.insert(target, next);

            let mut seen: HashSet<String> = snapshot.keys().cloned().collect();
            seen.extend(pinned_all.iter().cloned());
            for k in seen {
                let cur = table.get(&k);
                let prev_k = snapshot.get(&k).copied().unwrap_or(0);
                assert!(cur >= prev_k, "key {k} regressed from {prev_k} to {cur}");
                snapshot.insert(k, cur);
            }
        }
    }
}
