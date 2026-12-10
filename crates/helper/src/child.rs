//! 補助プロセス側の通信。本体が渡したソケットで要求を受け取り、応答を返す。

use crate::{FD_ENV, LIMIT_ENV, ipc};
use serde::{Serialize, de::DeserializeOwned};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// 本体とつながったソケット。
pub struct Connection {
    socket: OwnedFd,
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
    /// 本体から起動された補助プロセスの最初の準備をして、本体とつながる。本体が先に終了しても
    /// 残らないようにし、メモリーの上限（RLIMIT_DATA）を設定する。ソケット（3以上の記述子）が
    /// 渡されていなければNone。
    pub fn accept() -> Option<Self> {
        // 本体が先に終了しても残らないようにする。
        // SAFETY: prctlは呼び出したプロセス自身の属性だけを変える。
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        }
        let fd = std::env::var(FD_ENV)
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
            .filter(|fd| *fd >= 3 && is_socket(*fd))?;
        // SAFETY: 本体がexec前に複製した、このプロセスだけが持つ記述子（標準入出力ではなく、
        // 開いているソケットであることを上で確かめた）。
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: 自分の記述子にCLOEXECを付けるだけ。
        unsafe {
            libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        if let Some(limit) = std::env::var(LIMIT_ENV)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            let limit = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            // SAFETY: 自分のプロセスのデータ領域の上限を設定する。
            unsafe {
                libc::setrlimit(libc::RLIMIT_DATA, &limit);
            }
        }
        Some(Self { socket })
    }

    /// 次の要求と、付いていた記述子を待つ。
    pub fn recv<T: DeserializeOwned>(&self) -> Result<(T, Vec<OwnedFd>), Ended> {
        let (payload, fds) = ipc::recv(&self.socket, None).map_err(|_| Ended::Closed)?;
        let request = serde_json::from_slice(&payload).map_err(|_| Ended::Invalid)?;
        Ok((request, fds))
    }

    /// 応答を送る。fdsは応答に付ける記述子。
    pub fn reply<T: Serialize>(&self, response: &T, fds: &[&OwnedFd]) -> std::io::Result<()> {
        let payload = serde_json::to_vec(response).expect("responses serialize");
        let fds: Vec<_> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
        ipc::send(&self.socket, &payload, &fds)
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

/// 解放済みのヒープの空きをOSへ返す（メモリー逼迫への対応）。
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trimに前提条件はない。
    unsafe {
        libc::malloc_trim(0);
    }
}
