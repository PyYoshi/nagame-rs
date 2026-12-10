//! 本体側の仲介（レーン）。1本の仲介スレッドが最大1つの補助プロセスを持ち、補助プロセスとの
//! 送受信はそのスレッドだけが行う。仕事は種類（[`Class`]）の順に1件ずつ処理する。1件の仕事は、
//! 仲介スレッドが補助プロセスと行う会話（[`Exchange`]）で、応答の検査まで終えてから次の仕事へ
//! 進む。待つ人がいなくなった処理の停止・時間制限・失敗の記録・起動し直しを受け持つ。

use crate::{FD_ENV, LIMIT_ENV, Launch, ipc};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    os::{
        fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, process::CommandExt},
    },
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// 補助プロセスとのやり取りの決まり（役割ごと）。要求と応答はJSONで送る。
pub trait Protocol: 'static {
    type Request: Serialize + Send + 'static;
    type Response: DeserializeOwned + Send + 'static;
    /// 起動して準備が済んだことを示す応答か。
    fn ready(response: &Self::Response) -> bool;
    /// 開いている資源を閉じさせる要求（メモリー逼迫への対応）。
    fn trim() -> Self::Request;
    /// trimに応えた応答か。違えば補助プロセスを止める。
    fn trimmed(response: &Self::Response) -> bool;
}

/// レーンの設定値。
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// 起動から準備完了の応答までの制限時間。
    pub start_timeout: Duration,
    /// 仕事の外で送る要求（[`Protocol::trim`]）の制限時間。仕事の要求の制限時間は
    /// [`Exchange::call`] に渡す。
    pub trim_timeout: Duration,
    /// 待つ人がいなくなった処理を、別の要求のために止めるまでの時間。
    pub abandon_after: Duration,
    /// 応答を待つ間に、新しい要求と中止を確かめる間隔。
    pub poll: Duration,
    /// 呼び出し側が中止を確かめる間隔。
    pub cancel_check: Duration,
    /// 同じ対象でこの回数だけ異常終了（時間切れ）したら、再試行しない。
    pub crash_limit: u8,
    /// 補助プロセスのメモリー上限（RLIMIT_DATA。バイト）。
    pub data_limit: u64,
}

/// 要求の種類。現在、表示解像度、先読みの順に処理し、新しい要求は同じ種類の
/// 未着手の要求を置き換える。開く要求は順に処理し、最優先にする。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Open,
    Current,
    Display,
    Prefetch,
}

/// レーンが決める失敗。補助プロセスが返す失敗は、役割の応答の中で返る。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// 対象のファイルを調べられない。
    Io,
    /// 補助プロセスを起動できない、または準備完了の応答がない。
    Unavailable,
    /// 補助プロセスが異常終了した。
    Crashed,
    /// 制限時間内に終わらなかった。
    Timeout,
    /// 呼び出し側が待つのをやめた、または新しい要求に置き換えられた。
    Cancelled,
}

/// ファイルの同一性（失敗の記録と、補助プロセスのキャッシュのキー）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified: i64,
    modified_nanos: i64,
}
impl Identity {
    pub fn of(file: &File) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
        })
    }
}

/// 1本の仲介スレッドと、それが持つ最大1つの補助プロセス。破棄すると仲介スレッドへ終了を
/// 知らせる。仲介スレッドは、処理中の仕事が終わるか時間切れになってから終わり、補助プロセスを
/// 止める。
pub struct Lane<P: Protocol> {
    sender: mpsc::Sender<Message<P>>,
    rss: Arc<AtomicU64>,
    cancel_check: Duration,
}

impl<P: Protocol> Lane<P> {
    /// nameは仲介スレッドと診断の出力に使う名前。補助プロセスは最初の要求で起動する。
    pub fn new(name: &str, launch: Launch, settings: Settings) -> Self {
        let (sender, input) = mpsc::channel();
        let rss = Arc::<AtomicU64>::default();
        let service = Service {
            name: name.to_owned(),
            launch,
            settings,
            rss: rss.clone(),
            helper: None,
            queue: Queue::default(),
            strikes: HashMap::new(),
            trim: None,
        };
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || service.run(input))
            .expect("start the lane thread");
        Self {
            sender,
            rss,
            cancel_check: settings.cancel_check,
        }
    }

    /// fileを対象にした仕事を頼み、その結果を返す。workは仲介スレッドで動き、[`Exchange`] で
    /// 補助プロセスと1回以上やり取りして、応答の検査まで済ませた結果を返す。partは、失敗の記録で
    /// 同じファイルの中の対象を分ける番号（PDFのページ）。cancelledがtrueになったら待つのをやめる
    /// （処理中の補助プロセスは、別の要求が待っていなければ最後まで続ける）。
    pub fn call<T: Send + 'static>(
        &self,
        file: File,
        part: Option<u32>,
        class: Class,
        work: impl FnOnce(&mut Exchange<'_, P>) -> T + Send + 'static,
        cancelled: impl Fn() -> bool,
    ) -> Result<T, Error> {
        let (reply, result) = mpsc::channel();
        let abandoned = Arc::new(AtomicBool::new(false));
        let task: Task<P> = Box::new(move |exchange| {
            let _ = reply.send(exchange.map(work));
        });
        self.sender
            .send(Message::Job(Job {
                class,
                file,
                part,
                task,
                abandoned: abandoned.clone(),
            }))
            .map_err(|_| Error::Crashed)?;
        loop {
            match result.recv_timeout(self.cancel_check) {
                Ok(reply) => return reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancelled() {
                        abandoned.store(true, Ordering::Relaxed);
                        return Err(Error::Cancelled);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Crashed),
            }
        }
    }

    /// メモリー逼迫への対応。aggressiveでなければ開いている資源を閉じさせ（[`Protocol::trim`]）、
    /// aggressiveなら補助プロセスを停止させる（次の要求で起動し直す）。
    pub fn trim(&self, aggressive: bool) {
        let _ = self.sender.send(Message::Trim { aggressive });
    }

    /// identityのファイルで記録した異常終了・時間切れを消し、もう一度試せるようにする。
    pub fn forget(&self, identity: Identity) {
        let _ = self.sender.send(Message::Forget(identity));
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。
    pub fn rss(&self) -> u64 {
        self.rss.load(Ordering::Relaxed)
    }
}

/// 仲介スレッドで行う仕事の処理。始める前に失敗が決まったら、その失敗を受け取る。
type Task<P> = Box<dyn FnOnce(Result<&mut Exchange<'_, P>, Error>) + Send>;

pub(crate) struct Job<P: Protocol> {
    pub(crate) class: Class,
    pub(crate) file: File,
    pub(crate) part: Option<u32>,
    pub(crate) task: Task<P>,
    /// 呼び出し側が待つのをやめた。未着手なら処理しない。
    pub(crate) abandoned: Arc<AtomicBool>,
}

enum Message<P: Protocol> {
    Job(Job<P>),
    Trim {
        aggressive: bool,
    },
    /// ファイルの失敗の記録を消す（利用者が開き直したとき）。
    Forget(Identity),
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
    fn is_empty(&self) -> bool {
        self.opens.is_empty()
            && self.current.is_none()
            && self.display.is_none()
            && self.prefetch.is_none()
    }
}

/// 対象（ファイルと、その中の番号）ごとの失敗の記録。
#[derive(Clone, Copy, Default)]
struct Strikes {
    crashes: u8,
    timeouts: u8,
}

type Strikebook = HashMap<(Identity, Option<u32>), Strikes>;

/// 仲介スレッドの状態。
struct Service<P: Protocol> {
    name: String,
    launch: Launch,
    settings: Settings,
    rss: Arc<AtomicU64>,
    helper: Option<Helper>,
    queue: Queue<P>,
    strikes: Strikebook,
    /// 処理の合間に行う、メモリー逼迫への対応（trueなら補助プロセスを止める）。
    trim: Option<bool>,
}

/// 届いたメッセージを反映する。補助プロセスとの送受信は行わない（処理中にも呼ぶため）。
fn accept<P: Protocol>(
    queue: &mut Queue<P>,
    trim: &mut Option<bool>,
    strikes: &mut Strikebook,
    message: Message<P>,
) {
    match message {
        Message::Job(job) => queue.push(job),
        Message::Trim { aggressive } => *trim = Some(aggressive || trim.unwrap_or(false)),
        Message::Forget(identity) => strikes.retain(|(id, _), _| *id != identity),
    }
}

impl<P: Protocol> Service<P> {
    fn run(mut self, input: mpsc::Receiver<Message<P>>) {
        loop {
            if self.queue.is_empty() && self.trim.is_none() {
                match input.recv() {
                    Ok(message) => {
                        accept(&mut self.queue, &mut self.trim, &mut self.strikes, message)
                    }
                    Err(_) => return,
                }
            }
            while let Ok(message) = input.try_recv() {
                accept(&mut self.queue, &mut self.trim, &mut self.strikes, message);
            }
            match self.trim.take() {
                Some(true) => self.helper = None,
                Some(false) => {
                    if let Some(helper) = &self.helper
                        && !matches!(
                            helper.call::<P>(
                                &P::trim(),
                                &[],
                                &mut || false,
                                self.settings.poll,
                                self.settings.trim_timeout,
                            ),
                            Ok((response, _)) if P::trimmed(&response)
                        )
                    {
                        self.helper = None;
                    }
                }
                None => {}
            }
            if let Some(job) = self.queue.pop()
                && !job.abandoned.load(Ordering::Relaxed)
            {
                self.execute(job, &input);
            }
            self.rss.store(
                self.helper.as_ref().map_or(0, Helper::rss),
                Ordering::Relaxed,
            );
        }
    }

    /// 失敗の記録を確かめてから、仕事の処理を動かす。
    fn execute(&mut self, job: Job<P>, input: &mpsc::Receiver<Message<P>>) {
        let Job {
            class,
            file,
            part,
            task,
            abandoned,
        } = job;
        let Some(identity) = Identity::of(&file) else {
            return task(Err(Error::Io));
        };
        let key = (identity, part);
        let crash_limit = self.settings.crash_limit;
        let strikes = self.strikes.get(&key).copied().unwrap_or_default();
        if strikes.crashes >= crash_limit {
            return task(Err(Error::Crashed));
        }
        // 時間内に終わらなかった対象は、先読みと表示解像度の描き直しでは試さない。
        // 利用者が開いた対象だけを、上限まで試し直す。
        let tries = match class {
            Class::Prefetch | Class::Display => 1,
            Class::Open | Class::Current => crash_limit,
        };
        if strikes.timeouts >= tries {
            return task(Err(Error::Timeout));
        }
        task(Ok(&mut Exchange {
            service: self,
            input,
            file: &file,
            key,
            abandoned: &abandoned,
            sent: false,
            failed: None,
        }));
    }
}

/// 1件の仕事の間の、補助プロセスとのやり取りの口。仲介スレッドだけが持つ。
pub struct Exchange<'a, P: Protocol> {
    service: &'a mut Service<P>,
    input: &'a mpsc::Receiver<Message<P>>,
    /// 仕事の対象。最初の要求に付けて送る。
    file: &'a File,
    key: (Identity, Option<u32>),
    abandoned: &'a AtomicBool,
    /// 最初の要求を送った。
    sent: bool,
    /// 失敗したやり取り。以後のやり取りも同じ失敗にする。
    failed: Option<Error>,
}

impl<P: Protocol> Exchange<'_, P> {
    /// requestを送り、timeoutまでに届いた応答と、付いていた記述子を返す。fdsは追加で送る記述子
    /// （最初の要求では、仕事の対象と合わせて2つまで）。最初の要求の前に補助プロセスを起動し、
    /// 送れなければ（待機中に終わっていた）起動し直して1回だけ送り直す。2回目以降の要求は
    /// 送り直さず、送れなければ異常終了とする。待つ人がいなくなった仕事が長引き、別の要求が
    /// 待っていれば、補助プロセスを止めて中止にする。
    pub fn call(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let result = self.send(request, fds, timeout);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }

    fn send(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        let first = !self.sent;
        self.sent = true;
        let mut raw: Vec<RawFd> = Vec::new();
        if first {
            raw.push(self.file.as_raw_fd());
        }
        raw.extend(fds.iter().map(AsRawFd::as_raw_fd));
        let tries = if first { 2 } else { 1 };
        for attempt in 0..tries {
            let service = &mut *self.service;
            if first {
                // 待機中に終わっていた補助プロセス（OOM killer等）は、この対象の失敗に数えない。
                if service.helper.as_mut().is_some_and(Helper::exited) {
                    service.helper = None;
                }
                if service.helper.is_none() {
                    service.helper = Some(Helper::start::<P>(&service.launch, &service.settings)?);
                }
            }
            let Service {
                helper,
                queue,
                trim,
                strikes,
                settings,
                ..
            } = service;
            let Some(helper) = helper.as_ref() else {
                return Err(Error::Crashed);
            };
            let started = Instant::now();
            let abandoned = self.abandoned;
            let input = self.input;
            // 待つ人がいなくなった処理が長引き、別の要求が待っているなら、止めて先へ進む。
            let mut interrupt = || {
                while let Ok(message) = input.try_recv() {
                    accept(queue, trim, strikes, message);
                }
                abandoned.load(Ordering::Relaxed)
                    && !queue.is_empty()
                    && started.elapsed() >= settings.abandon_after
            };
            let result = helper.call::<P>(request, &raw, &mut interrupt, settings.poll, timeout);
            let service = &mut *self.service;
            match result {
                Ok(reply) => return Ok(reply),
                // 送れなかった（待機中に終わっていた）ら、起動し直して1回だけ送り直す。
                Err(CallError::Send) if first && attempt == 0 => service.helper = None,
                Err(CallError::Interrupted) => {
                    service.helper = None;
                    return Err(Error::Cancelled);
                }
                Err(CallError::Timeout) => {
                    service.helper = None;
                    service.strikes.entry(self.key).or_default().timeouts += 1;
                    return Err(Error::Timeout);
                }
                Err(error) => {
                    if std::env::var_os("NAGAME_PROFILE").is_some() {
                        let detail = match &error {
                            CallError::Broken(detail) => detail.as_str(),
                            _ => "send failed",
                        };
                        eprintln!("{} helper stopped: {detail}", service.name);
                    }
                    service.helper = None;
                    service.strikes.entry(self.key).or_default().crashes += 1;
                    return Err(Error::Crashed);
                }
            }
        }
        Err(Error::Crashed)
    }
}

/// 補助プロセスとの1件のやり取りの失敗。
#[derive(Debug)]
enum CallError {
    /// 送れなかった（補助プロセスが既に終わっていた）。
    Send,
    /// 待つのをやめた（interruptがtrueを返した）。
    Interrupted,
    Timeout,
    /// 応答の途中で閉じた、または読めない応答。
    Broken(String),
}

/// 動いている補助プロセス。破棄すると停止させ、別のスレッドで回収する。
pub(crate) struct Helper {
    child: Option<Child>,
    socket: OwnedFd,
}
impl Helper {
    /// launchの補助プロセスを起動し、準備完了の応答を待つ。
    pub(crate) fn start<P: Protocol>(launch: &Launch, settings: &Settings) -> Result<Self, Error> {
        let (socket, remote) = ipc::pair().map_err(|_| Error::Unavailable)?;
        let raw = remote.as_raw_fd();
        let mut command = launch.command();
        command
            .env(FD_ENV, "3")
            .env(LIMIT_ENV, settings.data_limit.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // SAFETY: fork後・exec前に、非同期シグナル安全なdup2とfcntlだけを呼ぶ。
        unsafe {
            command.pre_exec(move || {
                // dup2は複製先のCLOEXECを外す。同じ番号ならdup2は何もしないので明示的に外す。
                let result = if raw == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0)
                } else {
                    libc::dup2(raw, 3)
                };
                if result < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|_| Error::Unavailable)?;
        drop(remote);
        let helper = Self {
            child: Some(child),
            socket,
        };
        match ipc::recv(
            &helper.socket,
            Some(Instant::now() + settings.start_timeout),
        ) {
            Ok((payload, _)) => match serde_json::from_slice::<P::Response>(&payload) {
                Ok(response) if P::ready(&response) => Ok(helper),
                _ => Err(Error::Unavailable),
            },
            Err(_) => Err(Error::Unavailable),
        }
    }

    /// 1件を送り、応答を待つ。待つ間はpollごとにinterruptを呼び、trueなら待つのをやめる。
    fn call<P: Protocol>(
        &self,
        request: &P::Request,
        fds: &[RawFd],
        interrupt: &mut dyn FnMut() -> bool,
        poll: Duration,
        timeout: Duration,
    ) -> Result<(P::Response, Vec<OwnedFd>), CallError> {
        let payload = serde_json::to_vec(request).expect("requests serialize");
        ipc::send(&self.socket, &payload, fds).map_err(|_| CallError::Send)?;
        let deadline = Instant::now() + timeout;
        loop {
            if ipc::readable(&self.socket, poll)
                .map_err(|error| CallError::Broken(error.to_string()))?
            {
                break;
            }
            if interrupt() {
                return Err(CallError::Interrupted);
            }
            if Instant::now() >= deadline {
                return Err(CallError::Timeout);
            }
        }
        let (payload, fds) =
            ipc::recv(&self.socket, Some(deadline)).map_err(|error| match error {
                ipc::RecvError::Timeout => CallError::Timeout,
                ipc::RecvError::Closed => CallError::Broken("closed".into()),
                ipc::RecvError::Io(error) => CallError::Broken(error.to_string()),
            })?;
        let response = serde_json::from_slice(&payload)
            .map_err(|error| CallError::Broken(error.to_string()))?;
        Ok((response, fds))
    }

    /// 補助プロセスが既に終わっている。
    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// /proc/PID/statmの常駐ページ数から求めた常駐メモリー。
    fn rss(&self) -> u64 {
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
