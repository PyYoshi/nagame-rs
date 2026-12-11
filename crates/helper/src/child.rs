//! 補助プロセス側の準備と通信。本体が渡したソケット（記述子3）で要求を受け取り、応答を返す。
//!
//! 準備は役割によらず次の順に行う。1〜4は [`Connection::accept`]、5は役割、6〜7は
//! [`Connection::restrict`]、8は [`Connection::ready`]。
//!
//! 1. 本体が終了したら終わるようにし（PR_SET_PDEATHSIG）、親が本体であることを確かめる。
//!    `setsid` で本体とセッション・プロセスグループを分ける。
//! 2. 通信用のソケットと標準入出力のほかに残っている記述子を閉じる。
//! 3. メモリーが尽きたときに本体より先に止められるよう、OOMの優先度を最大にする
//!    （`/proc/self/oom_score_adj` に1000）。コアダンプを作らない（RLIMIT_COREを0、
//!    PR_SET_DUMPABLEを0。DUMPABLEを0にすると `/proc/self` の所有者がrootになるので、その前に書く）。
//! 4. メモリーの上限（RLIMIT_DATA）を設定し、glibcのアロケーターを本体と同じ設定にして、アリーナの
//!    数の上限を決めておく（[`tune_helper_allocator`]）。以後のソフトリミットは本体が外から設定し、
//!    補助プロセス自身は変えられない（seccomp）。
//! 5. 役割の準備（ライブラリーと設定の読み込み）。
//! 6. 残りの資源制限（RLIMIT_MEMLOCK・RLIMIT_MSGQUEUEを0、RLIMIT_NOFILEを小さく）。
//! 7. 権限を絞る（スレッドが1本であることを確かめてから。seccompを掛けられなければ断る。
//!    [`crate::sandbox`]）。
//! 8. 準備完了と、掛けた制限を本体へ返す。

use crate::{LIMIT_ENV, PARALLELISM_ENV, PARENT_ENV, SOCKET, Start, ipc, sandbox};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::Cell,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
};

/// 補助プロセスが開いておける記述子の数。PDFの補助プロセスが同時に開くのは、標準入出力・
/// ソケット・開いた文書（2件）・転送バッファーと、要求に付いた記述子（2件まで）で10未満
/// （計測で7）。フォントはパスごとに読み込んで閉じる。余裕を見て64にする。
const OPEN_FILES: u64 = 64;

/// 本体とつながったソケット。
pub struct Connection {
    pub(crate) socket: OwnedFd,
    /// 最後に受け取った要求の番号（応答に付ける）。受け取る前は握手の0。
    pub(crate) sequence: Cell<u64>,
    /// 本体が渡した並列度（[`Connection::parallelism`]）。
    parallelism: Option<usize>,
}

/// このプロセスのCPUのアフィニティの数（読めなければ1）。本体は補助プロセスの並列度をこれから決める。
pub fn affinity_count() -> usize {
    affinity().map_or(1, |mask| count(&mask).max(1))
}

/// アフィニティのマスクの1要素。カーネルは、マスクの長さがunsigned longの倍数であることを求める
/// ので、この単位で持つ（整列も満たす）。
type Word = libc::c_ulong;
const WORD_BITS: usize = Word::BITS as usize;
/// マスクを最初に読む要素の数（glibcの `cpu_set_t` と同じ1,024 CPU分）。
const MASK_WORDS: usize = 1024 / WORD_BITS;
/// マスクを大きくして読み直す上限（262,144 CPU分）。
const MAX_MASK_WORDS: usize = 262_144 / WORD_BITS;

/// 呼び出したスレッドのCPUのアフィニティのマスク（CPUの番号順のビット）。読めなければNone。
fn affinity() -> Option<Vec<Word>> {
    grown_mask(MASK_WORDS, |mask| {
        // SAFETY: maskはmask.len()要素の書ける領域で、glibcとカーネルはその大きさ（バイト）までしか
        // 書かない（cpu_set_tへのポインターとして渡すが、大きさは別に伝える）。
        let result = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of_val(mask), mask.as_mut_ptr().cast())
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
}

/// wordsの要素のマスクをreadで読む。カーネルのCPUの数（`nr_cpu_ids`）がマスクより多い機械
/// （1,024を超える）では `EINVAL` が返るので、要素の数を倍にして読み直す（[`MAX_MASK_WORDS`] まで）。
/// ほかの失敗ならNone。
fn grown_mask(
    mut words: usize,
    mut read: impl FnMut(&mut [Word]) -> std::io::Result<()>,
) -> Option<Vec<Word>> {
    loop {
        let mut mask = vec![0; words];
        match read(&mut mask) {
            Ok(()) => return Some(mask),
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) && words < MAX_MASK_WORDS => {
                words *= 2;
            }
            Err(_) => return None,
        }
    }
}

/// マスクのCPUの数。
fn count(mask: &[Word]) -> usize {
    mask.iter().map(|word| word.count_ones() as usize).sum()
}

/// CPUのアフィニティを、受け継いだものの先頭からwanted個（0なら1個）に絞り、絞った後の数を返す
/// （受け継いだ数を超えない）。読めない・設定できなければNone。
fn narrow_affinity(wanted: usize) -> Option<usize> {
    let inherited = affinity()?;
    let narrowed = first_cpus(&inherited, wanted.max(1));
    // SAFETY: 自分（呼び出したスレッド。準備の間は1本）のアフィニティを、読んだのと同じ大きさの
    // マスクで設定するだけ。
    let result = unsafe {
        libc::sched_setaffinity(
            0,
            std::mem::size_of_val(&narrowed[..]),
            narrowed.as_ptr().cast(),
        )
    };
    let kept = count(&narrowed);
    (kept > 0 && result == 0).then_some(kept)
}

/// maskのCPUのうち、番号の小さいほうからwanted個だけを残したマスク。
fn first_cpus(mask: &[Word], wanted: usize) -> Vec<Word> {
    let mut narrowed = vec![0; mask.len()];
    let mut kept = 0;
    for (index, word) in mask.iter().enumerate() {
        for bit in 0..WORD_BITS {
            if kept == wanted {
                return narrowed;
            }
            if word & (1 << bit) != 0 {
                narrowed[index] |= 1 << bit;
                kept += 1;
            }
        }
    }
    narrowed
}

/// 応答を返した後に、補助プロセスがすること（[`Connection::serve`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Afterwards {
    /// 解放したヒープの空きをOSへ返す（[`release_free_memory`]）。出力を運び終えたか、仕事が失敗した
    /// ときに使う。本体は次の仕事の最初の要求の前にソフトリミット（RLIMIT_DATA）を外から設定し直す
    /// ので、前の仕事の残りが空きとして残っていると、下げた上限で次の確保が失敗し得る。
    ReleaseFreeMemory,
    /// 何もしない（出力の続きの帯を持っている、または空きを返さない役割）。
    Nothing,
}

/// 要求を受け取れなかった理由。
#[derive(Debug)]
pub enum Ended {
    /// 本体が閉じた（通常の終了）。
    Closed,
    /// 読めない要求が届いた。
    Invalid,
}

impl Connection {
    /// 本体から起動された補助プロセスの最初の準備（1〜4）をして、本体とつながる。親が本体でない、
    /// またはソケットが渡されていなければNone。
    pub fn accept() -> Option<Self> {
        // 1. 本体が先に終了しても残らないようにする。設定する前に本体が終わっていたら、親は
        //    本体ではなくなっている。
        // SAFETY: prctl・getppid・setsidは呼び出したプロセス自身の属性だけを扱う。
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        }
        let parent = std::env::var(PARENT_ENV)
            .ok()
            .and_then(|value| value.parse::<i32>().ok())?;
        // SAFETY: 同上。
        if unsafe { libc::getppid() } != parent {
            return None;
        }
        // SAFETY: 同上。プロセスグループのリーダーでなければ成功する（失敗しても続ける）。
        unsafe {
            libc::setsid();
        }
        // 2. ソケットは記述子3。ほかに残っている記述子を閉じる。
        if !is_socket(SOCKET) {
            return None;
        }
        close_from(SOCKET + 1);
        // SAFETY: 本体がexec前に複製した、このプロセスだけが持つ記述子（開いているソケットで
        // あることを上で確かめた）。
        let socket = unsafe { OwnedFd::from_raw_fd(SOCKET) };
        // SAFETY: 自分の記述子にCLOEXECを付けるだけ。
        unsafe {
            libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // 3. メモリーが尽きたら本体より先に止められる（上げるのに特権は要らない。失敗しても続ける）。
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
        //    コアダンプを作らない（利用者の画像の中身を残さず、上限に当たって中止するたびに
        //    ダンプを書く時間も掛けない）。
        set_limit(libc::RLIMIT_CORE, 0);
        // SAFETY: 自分のプロセスの属性を変えるだけ。
        unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0);
        }
        // 4. メモリーの上限と、アロケーターの設定。
        if let Some(limit) = std::env::var(LIMIT_ENV)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            set_limit(libc::RLIMIT_DATA, limit);
        }
        tune_helper_allocator();
        //    並列度が渡されていれば、CPUのアフィニティを先頭からその数に絞る（役割の準備でライブラリー
        //    を読み込む前。スレッドはまだ1本で、後で作るスレッドは受け継ぐ）。AV1のデコーダー（dav1d）
        //    は、同梱するlibheif 1.17ではスレッドの数を指定できず、アフィニティの数から自分で決める
        //    ので、スレッドのスタック（RLIMIT_DATAに数えられる）を並列度で抑えるために絞る（指定できる
        //    版に上げたら、指定に替える）。絞れなければ準備を続けない（起動の失敗）。seccompで
        //    `sched_setaffinity` を拒否しないのは、これが正直なライブラリーの挙動を決めるための設定で、
        //    守りは `RLIMIT_DATA` とスレッドの数の検査が受け持つため。
        let parallelism = match std::env::var(PARALLELISM_ENV) {
            Ok(value) => Some(narrow_affinity(value.parse::<usize>().ok()?)?),
            Err(_) => None,
        };
        Some(Self {
            socket,
            sequence: Cell::new(0),
            parallelism,
        })
    }

    /// 本体が渡した並列度（アフィニティを絞った後のCPUの数。本体から受け継いだ数を超えない）。
    /// 渡されていなければNone（アフィニティはそのまま）。
    pub fn parallelism(&self) -> Option<usize> {
        self.parallelism
    }

    /// 役割の準備ができなかったことを本体へ知らせる（準備完了の代わり）。
    pub fn unavailable(&self) {
        let _ = self.reply(&Start::Unavailable, &[]);
    }

    /// 残りの資源制限を設定し（6）、権限を絞る（7）。readableは読み取りを許すディレクトリー、
    /// extraは役割が足すseccompの項目。スレッドが1本でなければ絞らずに断り、seccompを掛けられ
    /// なければ断る（どちらも、呼び出し側は準備完了を返さずに終了する。本体は起動の失敗とする）。
    pub fn restrict(
        &self,
        readable: &[&Path],
        extra: &[sandbox::Rule],
    ) -> Result<sandbox::Report, sandbox::Refused> {
        set_limit(libc::RLIMIT_MEMLOCK, 0);
        set_limit(libc::RLIMIT_MSGQUEUE, 0);
        set_limit(libc::RLIMIT_NOFILE, OPEN_FILES);
        sandbox::restrict(readable, extra)
    }

    /// 準備完了と、掛けた制限を本体へ返す（8）。
    pub fn ready(&self, report: sandbox::Report) -> std::io::Result<()> {
        self.reply(&Start::Ready(report), &[])
    }

    /// 次の要求と、付いていた記述子を待つ。
    pub fn recv<T: DeserializeOwned>(&self) -> Result<(T, Vec<OwnedFd>), Ended> {
        let (sequence, payload, fds) = ipc::recv(&self.socket, None, ipc::MAX_MESSAGE, None, None)
            .map_err(|_| Ended::Closed)?;
        self.sequence.set(sequence);
        let request = serde_json::from_slice(&payload).map_err(|_| Ended::Invalid)?;
        Ok((request, fds))
    }

    /// 準備完了を返した後の、補助プロセスの受信の繰り返し。要求と付いていた記述子をrespondへ渡し、
    /// 返った応答を送って、[`Afterwards`] に従う（応答の後に行い、本体を待たせない）。respondは、
    /// 使い終えた記述子を閉じる（入力のファイルを要求をまたいで持たない）。本体がソケットを閉じたら
    /// 0、読めない要求が届いたら1、応答を送れなければ（本体が閉じた）0を返す（補助プロセスの終了
    /// コード）。
    pub fn serve<Q: DeserializeOwned, R: Serialize>(
        &self,
        mut respond: impl FnMut(Q, Vec<OwnedFd>) -> (R, Afterwards),
    ) -> i32 {
        loop {
            let (request, fds) = match self.recv::<Q>() {
                Ok(received) => received,
                Err(Ended::Closed) => return 0,
                Err(Ended::Invalid) => return 1,
            };
            let (response, afterwards) = respond(request, fds);
            if self.reply(&response, &[]).is_err() {
                return 0;
            }
            if afterwards == Afterwards::ReleaseFreeMemory {
                release_free_memory();
            }
        }
    }

    /// 最後に受け取った要求への応答を送る（準備の結果は要求の前に送る）。fdsは応答に付ける記述子。
    pub fn reply<T: Serialize>(&self, response: &T, fds: &[&OwnedFd]) -> std::io::Result<()> {
        let payload = serde_json::to_vec(response).expect("responses serialize");
        let fds: Vec<_> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
        ipc::send(&self.socket, self.sequence.get(), &payload, &fds)
    }
}

/// fdが開いているソケットか。
fn is_socket(fd: i32) -> bool {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstatはstatusへ書くだけ。失敗したら読まない。
    unsafe {
        libc::fstat(fd, status.as_mut_ptr()) == 0
            && status.assume_init().st_mode & libc::S_IFMT == libc::S_IFSOCK
    }
}

/// first以上の記述子をすべて閉じる。close_rangeがなければ、RLIMIT_NOFILEの範囲を1つずつ閉じる。
fn close_from(first: i32) {
    // SAFETY: この時点で、このプロセスはfirst以上の記述子を所有するオブジェクトを持たない。
    let closed = unsafe { libc::syscall(libc::SYS_close_range, first as u32, u32::MAX, 0u32) };
    if closed == 0 {
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimitはlimitへ書くだけ。
    unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
    }
    for fd in first..limit.rlim_cur.min(1 << 20) as i32 {
        // SAFETY: 同上。開いていなければEBADFになるだけ。
        unsafe {
            libc::close(fd);
        }
    }
}

/// 資源制限のソフトリミットとハードリミットをvalueにする（ハードリミットは上げられない）。
fn set_limit(resource: libc::__rlimit_resource_t, value: u64) {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: 自分のプロセスの資源制限を設定する。
    unsafe {
        libc::setrlimit(resource, &limit);
    }
}

/// glibcは大きなブロックの解放後にmmapの閾値を最大32 MiBまで引き上げるため、以後の大きな確保が
/// ヒープから行われ、解放してもRSSが下がらない。閾値を固定して、1 MiB以上のブロックを解放時に
/// OSへ返す。本体は起動直後に、補助プロセスは準備の4で呼ぶ（ソフトリミットを下げた直後に、前の
/// 仕事の残りで確保が失敗しないように）。
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: 起動直後、他のスレッドが確保を始める前に一度だけ呼ぶ。
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
    }
}

/// 補助プロセスのアロケーターの設定（準備の4。スレッドがまだ1本で、権限を絞る前）。本体と同じ設定
/// （[`tune_allocator`]）に加えて、アリーナの数の上限を決めておく。glibcは、上限が決まるまで、新しい
/// アリーナを作るたびにCPUの数を `get_nprocs`（`/sys/devices/system/cpu/online`）で読む。権限を
/// 絞った後は開けない（復号のスレッドや、大きい帯を写すスレッドが同時に確保すると、その数だけ拒否
/// される）ので、glibcの既定と同じ値（CPUの数の8倍。64ビットの既定）を先に設定する。スレッドを
/// 作れない役割（PDF・アニメーション）では、アリーナはメインの1つだけのまま。本体のアリーナの
/// 設定は変えない（本体は [`tune_allocator`] だけを呼ぶ）。
fn tune_helper_allocator() {
    tune_allocator();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: スレッドがまだ1本の準備の間に、CPUの数を読み、アロケーターの設定を変える。
    unsafe {
        let cpus = libc::sysconf(libc::_SC_NPROCESSORS_ONLN).clamp(1, 1 << 16) as i32;
        libc::mallopt(libc::M_ARENA_MAX, 8 * cpus);
    }
}

/// 解放済みのヒープの空き（1 MiB未満のブロックが残したもの）をOSへ返す。本体はメモリー逼迫への
/// 対応と画像を手放した後に呼ぶ。
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trimに前提条件はない。
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod affinity_tests {
    use super::{MASK_WORDS, MAX_MASK_WORDS, Word, affinity, count, first_cpus, grown_mask};

    #[test]
    fn affinity_masks_match_the_fixed_cpu_set() {
        // SAFETY: 0で初期化したcpu_set_tは有効で、sched_getaffinityは大きさの分だけ書く。
        let expected = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            assert_eq!(
                libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set),
                0
            );
            libc::CPU_COUNT(&set) as usize
        };
        let mask = affinity().unwrap();
        assert_eq!(mask.len(), MASK_WORDS);
        assert_eq!(count(&mask), expected);
        assert_eq!(super::affinity_count(), expected);
    }

    #[test]
    fn masks_grow_only_while_the_kernel_says_they_are_too_small() {
        let einval = || std::io::Error::from_raw_os_error(libc::EINVAL);
        // 4要素より小さければ断るカーネル（CPUが多い機械）: 倍にして読み直し、4要素で読める。
        let mut sizes = vec![];
        let mask = grown_mask(1, |mask| {
            sizes.push(mask.len());
            if mask.len() < 4 {
                return Err(einval());
            }
            mask[3] = 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((sizes, mask.len(), count(&mask)), (vec![1, 2, 4], 4, 1));
        // 断り続けても、上限の大きさで止める。ほかの失敗では読み直さない。
        let mut largest = 0;
        let refused = grown_mask(MASK_WORDS, |mask| {
            largest = mask.len();
            Err(einval())
        });
        assert_eq!((refused, largest), (None, MAX_MASK_WORDS));
        let mut tries = 0;
        let denied = grown_mask(MASK_WORDS, |_| {
            tries += 1;
            Err(std::io::Error::from_raw_os_error(libc::EPERM))
        });
        assert_eq!((denied, tries), (None, 1));
    }

    #[test]
    fn narrowing_keeps_the_lowest_cpus_across_words() {
        // 1要素目に2個（1・3番）、2要素目に2個。
        let mask: Vec<Word> = vec![0b1010, 0b11];
        assert_eq!(first_cpus(&mask, 1), vec![0b10, 0]);
        assert_eq!(first_cpus(&mask, 3), vec![0b1010, 0b1]);
        assert_eq!(first_cpus(&mask, 99), mask);
        assert_eq!(count(&first_cpus(&mask, 3)), 3);
    }
}
