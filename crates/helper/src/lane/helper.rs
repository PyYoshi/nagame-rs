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

/// 動いている補助プロセス。破棄すると停止させ、別のスレッドで回収する（スレッドを作れなければ、その場
/// で回収を確かめる上限まで試す。終了を確かめるなら [`Helper::stop`]）。
pub(crate) struct Helper {
    child: Option<Child>,
    pub(super) socket: OwnedFd,
    /// 最後に送った要求の番号（握手は0）。
    sequence: u64,
    /// 最後に設定したRLIMIT_DATAのソフトリミット（実際に設定した値。起動時はハードリミットと同じ値）。
    data_limit: u64,
    /// 待機中でSIGSTOPで止めてある。
    paused: bool,
    /// 止めた後に終了（回収）を確かめる上限（[`Settings::reap_timeout`]）。
    reap_timeout: Duration,
    /// 試験用: この補助プロセスのために本体が作るスレッドの作成を失敗させる
    /// （[`Launch::threads_fail_for_tests`]）。
    #[cfg(any(test, feature = "probe"))]
    threads_fail: bool,
}
impl Helper {
    /// launchの補助プロセスを起動し、準備完了の応答を待つ。nameは診断の出力に使う名前。
    /// 役割が準備できないと答えたらUnavailable、起動できない（握手が届かない・読めない、seccompが
    /// 掛かっていない、標準エラーを受けるスレッドを作れない）ならStartup。
    pub(crate) fn start(name: &str, launch: &Launch, settings: &Settings) -> Result<Self, Error> {
        let (socket, remote) = ipc::pair().map_err(|_| not_started(name, "socketpair failed"))?;
        let raw = remote.as_raw_fd();
        let parent = std::process::id() as i32;
        // 診断の出力を求められていれば、補助プロセスの標準エラーをパイプで受けて、本体が表示できない
        // 文字を除いてから出す（[`forward_stderr`]）。そうでなければ捨てる（パイプもスレッドも作らない）。
        let profiling = launch.profiling();
        let mut command = launch.command();
        command
            .env(PARENT_ENV, parent.to_string())
            .env(LIMIT_ENV, settings.data_limit.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(if profiling {
                Stdio::piped()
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
        let mut child = command
            .spawn()
            .map_err(|_| not_started(name, "could not execute"))?;
        drop(remote);
        let stderr = child.stderr.take();
        let helper = Self {
            child: Some(child),
            socket,
            sequence: 0,
            data_limit: settings.data_limit,
            paused: false,
            reap_timeout: settings.reap_timeout,
            #[cfg(any(test, feature = "probe"))]
            threads_fail: launch.threads_fail(),
        };
        // 標準エラーを受けるスレッドを作れなければ、この補助プロセスは使わない（読み口を閉じて使うと、
        // 補助プロセスの標準エラーへの書き込みが失敗し、`eprint!` がパニックして落ちる）。ほかの
        // 起動の失敗と同じく、破棄して（Drop）止め、回収する。
        if let Some(stderr) = stderr
            && forward_stderr(name, stderr, launch.stderr_sink(), helper.thread()).is_err()
        {
            return Err(not_started(name, "could not start the stderr thread"));
        }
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

    /// 止めて、withinの間に終了を確かめられたら（回収できたら）true。確かめられなければ、回収は
    /// 別のスレッドで待って（作れなければ諦めて）false。SIGKILLの後、短い間隔で確かめる。
    pub(super) fn stop(mut self, within: Duration) -> bool {
        let Some(mut child) = self.child.take() else {
            return true;
        };
        let _ = child.kill();
        let deadline = Instant::now() + within;
        loop {
            let now = Instant::now();
            if now >= deadline {
                // 既にwithinの間待ったので、スレッドを作れなければ、その場ではもう待たない。
                reap(child, self.thread(), Duration::ZERO);
                return false;
            }
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
        }
    }

    /// RLIMIT_DATAのソフトリミットを、本体から（`prlimit64`）bytesにする。起動時のハードリミットを
    /// 超える値はハードリミットにする。最後に設定した値と同じなら何もしない。補助プロセスは回収する
    /// までゾンビとして残るので、pidが別のプロセスを指すことはない。
    pub(crate) fn set_data_limit(&mut self, bytes: u64) -> std::io::Result<()> {
        if bytes == self.data_limit {
            return Ok(());
        }
        let pid = self.pid() as libc::pid_t;
        if pid == 0 {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: 自分の子の資源制限を読み（limitへ書くだけ）、設定する（limitを読むだけ）。
        unsafe {
            if libc::prlimit(pid, libc::RLIMIT_DATA, std::ptr::null(), &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = bytes.min(limit.rlim_max);
            if libc::prlimit(pid, libc::RLIMIT_DATA, &limit, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        self.data_limit = limit.rlim_cur;
        Ok(())
    }

    /// 待機に入った補助プロセスをSIGSTOPで止める（待機中は何もできない。スレッドも作れず、CPUも
    /// 使わない）。止めた後も、SIGKILLでの停止と回収はそのまま効く。
    pub(super) fn pause(&mut self) {
        if !self.paused && self.signal(libc::SIGSTOP) {
            self.paused = true;
        }
    }

    /// 止めてあればSIGCONTで動かす（仕事の最初の要求の前）。
    pub(super) fn resume(&mut self) {
        if self.paused {
            self.signal(libc::SIGCONT);
            self.paused = false;
        }
    }

    pub(super) fn paused(&self) -> bool {
        self.paused
    }

    /// 止まっている（/proc/PID/statの状態がT）。読めなければfalse。
    pub(super) fn stopped(&self) -> bool {
        state(self.pid()) == Some('T')
    }

    /// 回収していない自分の子へシグナルを送る（pidは別のプロセスを指さない）。
    fn signal(&self, signal: libc::c_int) -> bool {
        let pid = self.pid() as libc::pid_t;
        // SAFETY: 自分の子へシグナルを送るだけ。
        pid != 0 && unsafe { libc::kill(pid, signal) } == 0
    }

    /// 補助プロセスが既に終わっている。
    pub(super) fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
    }

    /// この補助プロセスのために本体が作るスレッド（標準エラーの転送・回収）の作り方。
    fn thread(&self) -> std::thread::Builder {
        // 試験用: 作れないほど大きなスタック（256 TiB。プロセスのアドレス空間より大きい）を求めて、
        // 作成を実際に失敗させる。
        #[cfg(any(test, feature = "probe"))]
        if self.threads_fail {
            return std::thread::Builder::new().stack_size(1 << 48);
        }
        std::thread::Builder::new()
    }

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
            reap(child, self.thread(), self.reap_timeout);
        }
    }
}

/// 止めた子を別のスレッドで回収する。入出力で止まったプロセスはSIGKILLでもすぐには終わらない
/// ので、仲介スレッドを止めない。スレッドを作れなければ（パニックせず）、その場でwithinの間だけ
/// 短い間隔で回収を試み、確かめられなければ諦める（ゾンビは本体の終了まで残りうる。回収を
/// 確かめられなかった扱いは、スレッドで待つ場合と同じ）。
fn reap(mut child: Child, thread: std::thread::Builder, within: Duration) {
    let pid = child.id() as libc::pid_t;
    let spawned = thread.spawn(move || {
        let _ = child.wait();
    });
    if spawned.is_ok() {
        return;
    }
    // 子のハンドルは、作れなかったスレッドの処理と一緒に捨てられた（回収はしない）ので、pidで回収
    // する。回収するまで、pidは別のプロセスを指さない。
    let deadline = Instant::now() + within;
    loop {
        // SAFETY: 回収していない自分の子を、待たずに（WNOHANG）回収する。状態は受け取らない。
        let reaped = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        // 回収した（pid）か、もう回収できない（-1）。
        if reaped != 0 {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(1)));
    }
}

/// /proc/PID/statのプロセスの状態（commに空白や括弧が入り得るので、最後の `)` の後から読む）。
/// 読めなければNone。
fn state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// /proc/PID/statusのスレッド数。読めなければNone。
fn threads(pid: u32) -> Option<usize> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))?
        .trim()
        .parse()
        .ok()
}

/// スレッド数の上限limitがあり、pidのスレッドがそれを超えている、または数を読めない（監視できない
/// ので止める）。そのときは理由を返す。
pub(crate) fn crowded(limit: Option<usize>, pid: u32) -> Option<String> {
    let limit = limit?;
    match threads(pid) {
        Some(count) if count <= limit => None,
        Some(count) => Some(format!("too many threads: {count}")),
        None => Some("thread count unreadable".into()),
    }
}

/// 準備完了の応答の長さの上限。
const SMALL_MESSAGE: usize = 4096;

/// 補助プロセスを起動できなかった。原因（本体が決めた固定の文字列。補助プロセスに由来する文字列は
/// 含めない）を、プロセス全体で1回だけ標準エラーへ知らせる。
pub(super) fn not_started(name: &str, cause: &str) -> Error {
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

/// 補助プロセスの標準エラーの1行の上限（バイト）。超えた分は次の行として出す（読む側のメモリーが
/// 入力に比例して伸びない）。[`printable`] が切る長さ（256文字）以下なので、切られて消える分はない。
const STDERR_LINE: usize = 256;

/// 補助プロセスの標準エラー（`NAGAME_PROFILE` のとき）を、専用のスレッドで1行ずつ読み、[`printable`]
/// を通して、補助プロセスの名前を前に付けて出し先（launchの試験用のsink。なければ本体の標準エラー。
/// 書けなければ捨てる）へ出す。補助プロセスが終わってパイプが閉じたら、スレッドも終わる（起動し
/// 直しのたびに溜まらない。ただし本体の標準エラーへの書き込みで詰まったスレッドは、補助プロセスが
/// 止められても書き込みを待ったまま残るので、詰まったまま起動し直すと、その回数分のスレッドが
/// 溜まる）。仲介スレッドは読むのを待たない。スレッドを作れなければErr（読み口は閉じる。呼び出し側は
/// その補助プロセスを使わない）。
fn forward_stderr(
    name: &str,
    from: std::process::ChildStderr,
    sink: Option<crate::launch::Sink>,
    thread: std::thread::Builder,
) -> std::io::Result<()> {
    use std::io::Write;
    let prefix = format!("{name} helper: ");
    // 出し先へ書けなくても（本体の標準エラーが閉じたパイプなど）、パニックせずに読み続けて捨てる
    // （読むのをやめると、補助プロセスの書き込みが失敗して、補助プロセスが落ちる）。
    let emit = move |line: &[u8]| {
        let text = format!("{prefix}{}\n", printable(&String::from_utf8_lossy(line)));
        let _ = match &sink {
            Some(sink) => sink
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .write_all(text.as_bytes()),
            None => std::io::stderr().lock().write_all(text.as_bytes()),
        };
    };
    thread
        .name(format!("nagame-{name}-stderr"))
        .spawn(move || read_lines(from, emit))
        .map(drop)
}

/// fromを行ごと（改行を除く）にemitへ渡す。[`STDERR_LINE`] バイトを超える行は、UTF-8の文字の途中で
/// 切らずに分けて渡す。読めなくなったら（閉じた）、残りを渡して終わる。
fn read_lines(from: impl std::io::Read, mut emit: impl FnMut(&[u8])) {
    use std::io::{BufRead, Read};
    let mut from = std::io::BufReader::new(from);
    let mut line = Vec::with_capacity(STDERR_LINE);
    // 直前に上限で切り、まだ改行を読んでいない（上限ちょうどで終わった行の改行を、空の行として
    // 出さない）。
    let mut cut_at_limit = false;
    loop {
        let room = (STDERR_LINE - line.len()) as u64;
        match (&mut from).take(room).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if !(cut_at_limit && line.is_empty()) {
                emit(&line);
            }
            line.clear();
            cut_at_limit = false;
        } else if line.len() >= STDERR_LINE {
            cut_at_limit = true;
            // 文字の途中なら、その文字の先頭からを次の行へ回す（不正なバイト列はそのまま切る）。
            let cut = match std::str::from_utf8(&line) {
                Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
                    error.valid_up_to()
                }
                _ => line.len(),
            };
            emit(&line[..cut]);
            line.drain(..cut);
        }
    }
    if !line.is_empty() {
        emit(&line);
    }
}

/// 補助プロセスに由来する文字列を、表示や標準エラーへ出せる形にする（制御文字（Cc）、書式の文字
/// （Cf。双方向の制御・ゼロ幅の文字・タグ文字など）、行と段落の区切り（Zl・Zp）を除き、256文字で
/// 切る）。
pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .take(256)
        .collect()
}

/// 書式の文字（Unicode 16.0の一般カテゴリーCf）と、行・段落の区切り（Zl・Zp）。
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::{STDERR_LINE, read_lines};

    /// 1回の読みで1バイトずつ返す（結果が読みの区切りに左右されないことを確かめる）。
    struct Trickle<'a>(&'a [u8]);
    impl std::io::Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            match (self.0.split_first(), buffer.first_mut()) {
                (Some((byte, rest)), Some(slot)) => {
                    *slot = *byte;
                    self.0 = rest;
                    Ok(1)
                }
                _ => Ok(0),
            }
        }
    }

    /// inputを [`read_lines`] で分けた行（まとめて読んでも、1バイトずつ読んでも同じ）。
    fn lines(input: &[u8]) -> Vec<Vec<u8>> {
        let mut whole = Vec::new();
        read_lines(input, |line| whole.push(line.to_vec()));
        let mut trickled = Vec::new();
        read_lines(Trickle(input), |line| trickled.push(line.to_vec()));
        assert_eq!(whole, trickled);
        whole
    }

    fn lengths(input: &[u8]) -> Vec<usize> {
        lines(input).iter().map(Vec::len).collect()
    }

    fn repeated(byte: u8, count: usize, tail: &[u8]) -> Vec<u8> {
        [vec![byte; count], tail.to_vec()].concat()
    }

    /// 上限ちょうど（とその倍数）で終わる行の後に、空の行を出さない。入力にある空の行は残す。
    #[test]
    fn lines_ending_at_the_limit_are_not_followed_by_an_empty_line() {
        assert_eq!(STDERR_LINE, 256);
        assert_eq!(lengths(&repeated(b'x', 255, b"\n")), [255]);
        assert_eq!(lengths(&repeated(b'x', 256, b"\n")), [256]);
        assert_eq!(lengths(&repeated(b'x', 257, b"\n")), [256, 1]);
        assert_eq!(lengths(&repeated(b'x', 256, b"")), [256]);
        assert_eq!(lengths(&repeated(b'x', 512, b"\n")), [256, 256]);
        assert_eq!(lengths(&repeated(b'x', 512, b"")), [256, 256]);
        assert_eq!(
            lengths(&repeated(b'x', 768, b"\nnext\n")),
            [256, 256, 256, 4]
        );
        // 不正なバイト列はそのまま切る（上限ちょうどでも空の行を出さない）。
        assert_eq!(lengths(&repeated(0xff, 256, b"\n")), [256]);
        // 入力にある空の行は、上限ちょうどの行の後でも残す。
        assert_eq!(lengths(b"\n\n"), [0, 0]);
        assert_eq!(lengths(&repeated(b'x', 256, b"\n\n")), [256, 0]);
        assert_eq!(lengths(&repeated(b'x', 256, b"\n\nnext")), [256, 0, 4]);
        assert_eq!(lengths(&repeated(b'x', 256, b"\nnext\n\n")), [256, 4, 0]);
    }

    /// 上限をまたぐ複数バイトの文字は、その文字の前で分ける。上限ちょうどで終わる文字は分けない。
    #[test]
    fn characters_across_the_limit_are_not_split() {
        let wide = "あ".as_bytes();
        assert_eq!(wide.len(), 3);
        // 253＋3＝256バイトちょうど。分けず、空の行も出さない。
        let fits = repeated(b'x', 253, wide);
        assert_eq!(lines(&[fits.as_slice(), b"\n"].concat()), [fits.as_slice()]);
        assert_eq!(lines(&fits), [fits]);
        // 文字が上限をまたぐ（2バイト目・3バイト目が上限の外）。
        for before in [254, 255] {
            let text = repeated(b'x', before, &[wide, b"\n"].concat());
            assert_eq!(lines(&text), [vec![b'x'; before], wide.to_vec()]);
        }
        // 3バイトの文字だけの行: 85文字（255バイト）ごとに分ける。86文字目が上限をまたぐ。
        let line = "あ".repeat(86);
        assert_eq!(
            lines(format!("{line}\n").as_bytes()),
            ["あ".repeat(85).into_bytes(), wide.to_vec()]
        );
    }
}
