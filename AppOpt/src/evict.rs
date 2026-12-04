//! 有上限的表在满表时的淘汰。
//!
//! 以前几处都是「满了整表清空」（`arbiter::GATE`、`cache::MIG`、`auto_assign::SEEN`）。
//! 清空瞬间所有限流/冷却/观察同时失效，下一轮集中动作——3.3.6 真机上
//! 「200 线程整包搬进搬出」就是这类同步化尖峰。这里改成「先留有效项、
//! 再按时间丢最旧的 1/4」，任何时刻都不会出现全表放行。

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Instant;

/// 满表时腾位置。`keep` 判断条目还应保留，`at` 给出条目时间戳（越旧越先丢）。
///
/// 只在 `len >= cap` 时才做工作，正常路径零开销
pub fn make_room<K, V>(
    map: &mut HashMap<K, V>,
    cap: usize,
    keep: impl Fn(&V) -> bool,
    at: impl Fn(&V) -> Instant,
) where
    K: Eq + Hash + Clone,
{
    if map.len() < cap {
        return;
    }
    map.retain(|_, v| keep(v));
    if map.len() < cap {
        return;
    }
    // 丢最旧的 1/4：既腾出空间，又不会像 clear() 那样让所有条目同时消失
    let drop_n = (map.len() / 4).max(1);
    let mut ages: Vec<(Instant, K)> = map.iter().map(|(k, v)| (at(v), k.clone())).collect();
    ages.sort_by_key(|(t, _)| *t);
    for (_, k) in ages.into_iter().take(drop_n) {
        map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 满表时丢最旧的一小撮，而不是整表清空：后者会让所有限流同时解除
    #[test]
    fn evicts_oldest_quarter_instead_of_clearing() {
        let mut map: HashMap<i32, (Instant, u8)> = HashMap::new();
        let base = Instant::now();
        for i in 0..12 {
            map.insert(i, (base + Duration::from_millis(i as u64), i as u8));
        }
        make_room(&mut map, 10, |_| true, |(at, _)| *at);
        assert_eq!(map.len(), 9, "从 12 条里丢最旧的 1/4（3 条）");
        assert!(!map.contains_key(&0), "最旧的应被淘汰");
        assert!(map.contains_key(&11), "最新的必须留下");
    }

    /// `keep` 为假的条目先被清掉，若仍满才按时间淘汰
    #[test]
    fn invalid_entries_are_removed_first() {
        let mut map: HashMap<i32, (bool, Instant)> = HashMap::new();
        let base = Instant::now();
        for i in 0..10 {
            map.insert(i, (i % 2 == 0, base + Duration::from_millis(i as u64)));
        }
        make_room(&mut map, 10, |(valid, _)| *valid, |(_, at)| *at);
        assert!(map.values().all(|(valid, _)| *valid));
    }
}
