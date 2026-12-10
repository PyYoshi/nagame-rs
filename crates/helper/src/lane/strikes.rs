//! 対象ごとの失敗（異常終了・時間切れ）の記録。

use super::Identity;
use std::collections::{HashMap, VecDeque};

/// 対象（ファイルと、その中の番号）ごとの失敗の記録。
#[derive(Clone, Copy, Default)]
pub(crate) struct Strikes {
    pub(crate) crashes: u8,
    pub(super) timeouts: u8,
}

/// 失敗の記録の件数の上限。超えたら古いものから捨てる。
pub(super) const MAX_STRIKES: usize = 4096;

pub(super) type Target = (Identity, Option<u32>);

/// 対象ごとの失敗の記録。件数に上限を設け、古いものから捨てる。
pub(crate) struct Strikebook {
    strikes: HashMap<Target, Strikes>,
    /// 記録した順。
    order: VecDeque<Target>,
    limit: usize,
}
impl Strikebook {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            strikes: HashMap::new(),
            order: VecDeque::new(),
            limit,
        }
    }
    pub(super) fn get(&self, target: &Target) -> Strikes {
        self.strikes.get(target).copied().unwrap_or_default()
    }
    /// targetの記録。なければ作る。
    pub(crate) fn entry(&mut self, target: Target) -> &mut Strikes {
        if !self.strikes.contains_key(&target) {
            while self.strikes.len() >= self.limit {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.strikes.remove(&oldest);
            }
            self.order.push_back(target);
        }
        self.strikes.entry(target).or_default()
    }
    pub(super) fn forget(&mut self, identity: Identity) {
        self.strikes.retain(|(id, _), _| *id != identity);
        self.order.retain(|(id, _)| *id != identity);
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.strikes.len()
    }
}
