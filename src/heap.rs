//! 復号1回ぶんのヒープ使用量に上限を付けるグローバルアロケーター。
//! `Meter::scope` の中にいるスレッドの確保だけを数え、上限を超える大きな確保を失敗させる。
//! それ以外のスレッドの確保は、そのままシステムのアロケーターへ渡す。
//!
//! 失敗を扱わない確保（`Vec::push` や `vec![]`）を失敗させると、プロセスが中止される。
//! 失敗させる確保は、呼び出し側が失敗をエラーとして扱うものに寄せる。いまの利用者はJPEG XLの
//! デコーダー（jxlクレート）で、画像のバッファーを8バイト境界で新しく確保し、失敗をエラーと
//! して返す。そこで、新しく確保する1 MiB以上・8バイト境界以上のブロックだけを失敗させ、
//! 伸ばす確保（`realloc`。`Vec::push` が使う）は数えるだけにする。同じ大きさと境界で、失敗を
//! 扱わずに新しく確保する箇所はjxlクレートに残っている（docs/architecture.md）。

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// 上限を超えたときに失敗させる確保の、大きさと境界の下限。どちらかが小さい確保は、
/// 数えるだけで失敗させない。
const REFUSE_MIN: usize = 1024 * 1024;
const REFUSE_ALIGN: usize = 8;

thread_local! {
    /// このスレッドの確保を数える先。nullなら数えない。初期化と後始末の要らない型にして、
    /// アロケーターの中から安全に読めるようにする。
    static METER: Cell<*const Meter> = const { Cell::new(std::ptr::null()) };
}

/// 1回の復号が確保してよい量と、いま確保している量。
pub struct Meter {
    used: AtomicUsize,
    cap: usize,
    refused: AtomicBool,
}
impl Meter {
    pub fn new(cap: u64) -> Self {
        Self {
            used: AtomicUsize::new(0),
            cap: usize::try_from(cap).unwrap_or(usize::MAX),
            refused: AtomicBool::new(false),
        }
    }

    /// `work` の間、このスレッドの確保と解放を数える。
    pub fn scope<T>(&self, work: impl FnOnce() -> T) -> T {
        let _restore = Restore(METER.replace(self));
        work()
    }

    /// 上限を超える確保を失敗させたか。
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    /// `layout` のブロックを新しく確保することを数える。上限を超える大きな確保はfalseを
    /// 返し、数えない。数えてから判定して戻すと、その間に別のスレッドの確保が誤って上限を
    /// 超えたことになるので、超えない場合だけ足す。
    fn charge(&self, layout: Layout) -> bool {
        let refusable = layout.size() >= REFUSE_MIN && layout.align() >= REFUSE_ALIGN;
        let charged = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let total = used.saturating_add(layout.size());
                (!refusable || total <= self.cap).then_some(total)
            })
            .is_ok();
        if !charged {
            self.refused.store(true, Ordering::Relaxed);
        }
        charged
    }

    /// `size` バイトの確保を数える。失敗させない。
    fn count(&self, size: usize) {
        self.used
            .update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.saturating_add(size)
            });
    }

    /// `size` バイトの解放を数える。数え始める前に確保したブロックの解放で0を下回らせない。
    fn release(&self, size: usize) {
        self.used
            .update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.saturating_sub(size)
            });
    }
}

/// `Meter::scope` がスレッドに置いたポインターを、抜けるとき（巻き戻しを含む）に元へ戻す。
/// `scope` の中でだけ作って手放すので、置いたポインターの先の `Meter` は生きている。
struct Restore(*const Meter);
impl Drop for Restore {
    fn drop(&mut self) {
        METER.set(self.0);
    }
}

/// このスレッドが数える先。スレッドの終了処理中で読めない場合はNone。
fn meter<'a>() -> Option<&'a Meter> {
    let meter = METER.try_with(Cell::get).ok()?;
    // SAFETY: nullでないポインターは `Meter::scope` が置いたもので、`scope` が `Meter` を
    // 借りている間だけ置かれている。
    unsafe { meter.as_ref() }
}

/// システムのアロケーターに、`Meter` による上限を足したもの。
pub struct Capped;

// SAFETY: 確保・解放はすべて `System` へ渡す。足しているのは数の管理と、確保の前にnullを
// 返す分岐だけで、nullは確保の失敗として `GlobalAlloc` の契約に含まれる。
unsafe impl GlobalAlloc for Capped {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if meter().is_some_and(|meter| !meter.charge(layout)) {
            return std::ptr::null_mut();
        }
        // SAFETY: 呼び出し側が `GlobalAlloc::alloc` の条件を満たしている。
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if meter().is_some_and(|meter| !meter.charge(layout)) {
            return std::ptr::null_mut();
        }
        // SAFETY: 呼び出し側が `GlobalAlloc::alloc_zeroed` の条件を満たしている。
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        if let Some(meter) = meter() {
            meter.release(layout.size());
        }
        // SAFETY: 呼び出し側が `GlobalAlloc::dealloc` の条件を満たしている。
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // 伸ばす確保は、失敗を扱わない `Vec::push` が使う。数えるだけで失敗させない。
        let meter = meter();
        let grown = size.saturating_sub(layout.size());
        if let Some(meter) = meter {
            meter.count(grown);
        }
        // SAFETY: 呼び出し側が `GlobalAlloc::realloc` の条件を満たしている。
        let moved = unsafe { System.realloc(pointer, layout, size) };
        if let Some(meter) = meter {
            // 失敗したら元のブロックが残る。縮めた場合は減った分を戻す。
            meter.release(if moved.is_null() {
                grown
            } else {
                layout.size().saturating_sub(size)
            });
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    /// 8バイト境界の `len` バイトを、失敗をエラーにして確保する。
    fn reserve(len: usize) -> Result<Vec<u64>, std::collections::TryReserveError> {
        let mut block = Vec::new();
        block.try_reserve_exact(len / 8)?;
        Ok(block)
    }

    #[test]
    fn meter_refuses_new_large_aligned_allocations_over_the_cap() {
        let meter = Meter::new(4 * MIB as u64);
        let used = || meter.used.load(Ordering::Relaxed);
        let (third, grown) = meter.scope(|| {
            let first = reserve(3 * MIB).unwrap();
            assert!(!meter.refused());
            // 上限を超える確保は失敗し、数えない。
            assert!(reserve(2 * MIB).is_err());
            assert!(meter.refused());
            let second = reserve(MIB).unwrap();
            assert_eq!(used(), 4 * MIB);
            // 小さい確保と、境界の小さい確保（失敗を扱わないコードのもの）は、超えていても通す。
            let small = reserve(MIB / 2).unwrap();
            let bytes: Vec<u8> = vec![0; 2 * MIB];
            assert_eq!(used(), 6 * MIB + MIB / 2);
            // 解放した分は、また確保できる。
            drop((first, small, bytes));
            assert_eq!(used(), MIB);
            let third = reserve(3 * MIB).unwrap();
            // 伸ばす確保は、上限を超えても失敗させずに数える（`Vec::push` を中止させない）。
            let mut grown = second;
            grown.try_reserve_exact(4 * MIB / 8).unwrap();
            assert_eq!(used(), 7 * MIB);
            // 縮めた分は戻す。
            grown.shrink_to(MIB / 8);
            assert_eq!(used(), 4 * MIB);
            (third, grown)
        });
        // 外では数えず、失敗もさせない。
        let outside = reserve(8 * MIB).unwrap();
        assert_eq!(used(), 4 * MIB);
        drop((third, grown, outside));
    }

    #[test]
    fn meter_counts_only_the_threads_inside_its_scope() {
        let meter = Meter::new(MIB as u64);
        std::thread::scope(|scope| {
            scope.spawn(|| meter.scope(|| assert!(reserve(2 * MIB).is_err())));
            scope.spawn(|| assert!(reserve(2 * MIB).is_ok()));
        });
        assert!(meter.refused());
        assert_eq!(meter.used.load(Ordering::Relaxed), 0);
        // 入れ子で入り、抜けると元の `Meter` へ戻る。巻き戻しで抜けても戻る。
        let inner = Meter::new(u64::MAX);
        meter.scope(|| {
            inner.scope(|| {
                let block = reserve(2 * MIB).unwrap();
                assert_eq!(inner.used.load(Ordering::Relaxed), 2 * MIB);
                drop(block);
            });
            assert!(reserve(2 * MIB).is_err());
            let unwound = std::panic::catch_unwind(|| inner.scope(|| panic!("unwind")));
            assert!(unwound.is_err());
            assert!(reserve(2 * MIB).is_err());
        });
        assert!(reserve(2 * MIB).is_ok());
    }
}
