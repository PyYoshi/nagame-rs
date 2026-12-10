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
//! 4. メモリーの上限（RLIMIT_DATA）を設定し、glibcのアロケーターを本体と同じ設定にする。以後の
//!    ソフトリミットは本体が外から設定し、補助プロセス自身は変えられない（seccomp）。
//! 5. 役割の準備（ライブラリーと設定の読み込み）。
//! 6. 残りの資源制限（RLIMIT_MEMLOCK・RLIMIT_MSGQUEUEを0、RLIMIT_NOFILEを小さく）。
//! 7. 権限を絞る（スレッドが1本であることを確かめてから。seccompを掛けられなければ断る。
//!    [`crate::sandbox`]）。
//! 8. 準備完了と、掛けた制限を本体へ返す。

use crate::{LIMIT_ENV, PARENT_ENV, SOCKET, Start, ipc, sandbox};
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
        tune_allocator();
        Some(Self {
            socket,
            sequence: Cell::new(0),
        })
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

/// 解放済みのヒープの空き（1 MiB未満のブロックが残したもの）をOSへ返す。本体はメモリー逼迫への
/// 対応と画像を手放した後に呼ぶ。
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trimに前提条件はない。
    unsafe {
        libc::malloc_trim(0);
    }
}
