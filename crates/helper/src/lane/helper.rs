//! 補助プロセスの起動（`pre_exec` を含む）と、1件の送受信。

use super::{Error, Protocol, Settings};
use crate::{LIMIT_ENV, Launch, PARENT_ENV, SOCKET, Start, ipc};
use std::{
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// 補助プロセスとの1件のやり取りの失敗。
#[derive(Debug)]
pub(super) enum CallError {
    /// 送れなかった（補助プロセスが既に終わっていた）。
    Send,
    /// 待つのをやめた（interruptがtrueを返した）。
    Interrupted,
    Timeout,
    /// 応答の番号が、送った要求の番号と違う（頼んでいない応答）。
    Unexpected,
    /// 応答の途中で閉じた、または読めない応答。
    Broken(String),
}

/// 動いている補助プロセス。破棄すると停止させ、別のスレッドで回収する。
pub(crate) struct Helper {
    child: Option<Child>,
    pub(super) socket: OwnedFd,
    /// 最後に送った要求の番号（握手は0）。
    sequence: u64,
}
impl Helper {
    /// launchの補助プロセスを起動し、準備完了の応答を待つ。nameは診断の出力に使う名前。
    /// 役割が準備できないと答えたらUnavailable、起動できない（握手が届かない・読めない、seccompが
    /// 掛かっていない）ならStartup。
    pub(crate) fn start(name: &str, launch: &Launch, settings: &Settings) -> Result<Self, Error> {
        let (socket, remote) = ipc::pair().map_err(|_| not_started(name, "socketpair failed"))?;
        let raw = remote.as_raw_fd();
        let parent = std::process::id() as i32;
        let profile = std::env::var_os("NAGAME_PROFILE").is_some();
        let mut command = launch.command();
        command
            .env(PARENT_ENV, parent.to_string())
            .env(LIMIT_ENV, settings.data_limit.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(if profile {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        // SAFETY: fork後・exec前に、非同期シグナル安全な生のシステムコール（dup2・fcntl・
        // close_range・getrlimit・prctl・getppid）だけを呼び、確保をしない。
        unsafe {
            command.pre_exec(move || {
                // dup2は複製先のCLOEXECを外す。同じ番号ならdup2は何もしないので明示的に外す。
                let result = if raw == SOCKET {
                    libc::fcntl(SOCKET, libc::F_SETFD, 0)
                } else {
                    libc::dup2(raw, SOCKET)
                };
                if result < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // ソケットより後の記述子は、execで閉じる（今閉じると、標準ライブラリーがexecの
                // 失敗を伝えるパイプまで閉じてしまう）。
                if libc::syscall(
                    libc::SYS_close_range,
                    (SOCKET + 1) as u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) != 0
                {
                    let mut limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
                    for fd in SOCKET + 1..limit.rlim_cur.min(1 << 20) as i32 {
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                }
                // 本体が終了したら終わる。設定する前に本体が終わっていたら起動しない。
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|_| not_started(name, "could not execute"))?;
        drop(remote);
        let helper = Self {
            child: Some(child),
            socket,
            sequence: 0,
        };
        let deadline = Some(Instant::now() + settings.start_timeout);
        let payload = match ipc::recv(&helper.socket, Some(0), SMALL_MESSAGE, deadline, None) {
            Ok((_, payload, _)) => payload,
            Err(error) => {
                return Err(not_started(
                    name,
                    match error {
                        ipc::RecvError::Timeout => "handshake timed out",
                        ipc::RecvError::Closed => "closed before handshake",
                        ipc::RecvError::Unexpected => "unexpected handshake number",
                        ipc::RecvError::TooLong => "handshake too long",
                        ipc::RecvError::Interrupted | ipc::RecvError::Io(_) => {
                            "could not read the handshake"
                        }
                    },
                ));
            }
        };
        match serde_json::from_slice::<Start>(&payload) {
            // seccompが掛かっていない補助プロセスは使わない（補助プロセスも、掛けられなければ
            // 準備完了を返さずに終わる）。Landlockはカーネルが対応しなければ使えないので、
            // 知らせて続ける（書き込み用に開くことはseccompが拒否する）。
            Ok(Start::Ready(report)) if report.seccomp => {
                if report.landlock.is_none() {
                    warn_unrestricted(name, &report);
                }
                Ok(helper)
            }
            Ok(Start::Ready(_)) => Err(not_started(name, "seccomp was not applied")),
            Ok(Start::Unavailable) => Err(Error::Unavailable),
            Err(_) => Err(not_started(name, "unreadable handshake")),
        }
    }

    /// 1件を送り、応答を待つ。待つ間はpollごとにinterruptを呼び、trueなら待つのをやめる。
    pub(super) fn call<P: Protocol>(
        &mut self,
        request: &P::Request,
        fds: &[RawFd],
        interrupt: &mut dyn FnMut() -> bool,
        poll: Duration,
        timeout: Duration,
        limit: usize,
    ) -> Result<(P::Response, Vec<OwnedFd>), CallError> {
        let payload = serde_json::to_vec(request).expect("requests serialize");
        self.sequence += 1;
        let sequence = self.sequence;
        ipc::send(&self.socket, sequence, &payload, fds).map_err(|_| CallError::Send)?;
        let deadline = Some(Instant::now() + timeout);
        let (_, payload, fds) = ipc::recv(
            &self.socket,
            Some(sequence),
            limit,
            deadline,
            Some((interrupt, poll)),
        )
        .map_err(|error| match error {
            ipc::RecvError::Timeout => CallError::Timeout,
            ipc::RecvError::Interrupted => CallError::Interrupted,
            ipc::RecvError::Unexpected => CallError::Unexpected,
            ipc::RecvError::TooLong => CallError::Broken("response too long".into()),
            ipc::RecvError::Closed => CallError::Broken("closed".into()),
            ipc::RecvError::Io(error) => CallError::Broken(error.to_string()),
        })?;
        let response = serde_json::from_slice(&payload)
            .map_err(|error| CallError::Broken(error.to_string()))?;
        Ok((response, fds))
    }

    /// 補助プロセスが既に終わっている。
    pub(super) fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// /proc/PID/statmの常駐ページ数から求めた常駐メモリー。
    pub(crate) fn rss(&self) -> u64 {
        let Some(child) = &self.child else {
            return 0;
        };
        std::fs::read_to_string(format!("/proc/{}/statm", child.id()))
            .ok()
            .and_then(|text| text.split_whitespace().nth(1)?.parse::<u64>().ok())
            // SAFETY: sysconfは値を返すだけ。
            .map_or(0, |pages| {
                pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64
            })
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // 入出力で止まったプロセスはSIGKILLでもすぐには終わらない。仲介スレッドを
            // 止めないよう、回収は別のスレッドで待つ。
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// 準備完了とtrimの応答の長さの上限。
pub(super) const SMALL_MESSAGE: usize = 4096;

/// 補助プロセスを起動できなかった。原因（本体が決めた固定の文字列。補助プロセスに由来する文字列は
/// 含めない）を、プロセス全体で1回だけ標準エラーへ知らせる。
fn not_started(name: &str, cause: &str) -> Error {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("{name} helper failed to start: {cause}");
    }
    Error::Startup
}

/// Landlockが掛からなかったことを、プロセス全体で1回だけ標準エラーへ知らせる。
fn warn_unrestricted(name: &str, report: &crate::sandbox::Report) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("{name} helper not fully restricted: {report:?}");
    }
}

/// 補助プロセスに由来する文字列を、標準エラーへ出せる形にする（制御文字と双方向の制御文字を除き、
/// 長さを切る）。
pub(super) fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(256)
        .collect()
}
