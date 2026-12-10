//! 未着手の要求の列。

use super::{Class, Error, Protocol, Task};
use crate::Input;
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::AtomicBool},
};

pub(crate) struct Job<P: Protocol> {
    pub(crate) class: Class,
    pub(crate) file: Input,
    pub(crate) part: Option<u32>,
    pub(crate) task: Task<P>,
    /// 呼び出し側が待つのをやめた。未着手なら処理しない。
    pub(crate) abandoned: Arc<AtomicBool>,
}

/// 未着手の要求。開く要求は順に、他は種類ごとに最新の1件だけを持つ。
pub(crate) struct Queue<P: Protocol> {
    opens: VecDeque<Job<P>>,
    current: Option<Job<P>>,
    display: Option<Job<P>>,
    prefetch: Option<Job<P>>,
}
impl<P: Protocol> Default for Queue<P> {
    fn default() -> Self {
        Self {
            opens: VecDeque::new(),
            current: None,
            display: None,
            prefetch: None,
        }
    }
}
impl<P: Protocol> Queue<P> {
    pub(crate) fn push(&mut self, job: Job<P>) {
        let slot = match job.class {
            Class::Open => {
                self.opens.push_back(job);
                return;
            }
            Class::Current => &mut self.current,
            Class::Display => &mut self.display,
            Class::Prefetch => &mut self.prefetch,
        };
        if let Some(old) = slot.replace(job) {
            (old.task)(Err(Error::Cancelled));
        }
    }
    pub(crate) fn pop(&mut self) -> Option<Job<P>> {
        self.opens
            .pop_front()
            .or_else(|| self.current.take())
            .or_else(|| self.display.take())
            .or_else(|| self.prefetch.take())
    }
    /// 先読みより上位の種類の仕事が待っている。
    pub(super) fn has_above_prefetch(&self) -> bool {
        !self.opens.is_empty() || self.current.is_some() || self.display.is_some()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.opens.is_empty()
            && self.current.is_none()
            && self.display.is_none()
            && self.prefetch.is_none()
    }
}
