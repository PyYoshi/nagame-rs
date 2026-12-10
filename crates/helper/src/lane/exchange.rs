//! 仲介スレッドの処理（[`Service`]）と、1件の仕事の間の補助プロセスとの会話（[`Exchange`]）。

use super::{
    Class, Error, Identity, Job, Message, Protocol, Queue, Settings, Strikebook,
    helper::{CallError, Helper, SMALL_MESSAGE, printable},
    strikes::Target,
};
use crate::{Launch, ipc};
use std::{
    fs::File,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// 仲介スレッドの状態。
pub(super) struct Service<P: Protocol> {
    pub(super) name: String,
    pub(super) launch: Launch,
    pub(super) settings: Settings,
    pub(super) rss: Arc<AtomicU64>,
    pub(super) helper: Option<Helper>,
    pub(super) queue: Queue<P>,
    pub(super) strikes: Strikebook,
    /// 処理の合間に行う、メモリー逼迫への対応（trueなら補助プロセスを止める）。
    pub(super) trim: Option<bool>,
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
        Message::Forget(identity) => strikes.forget(identity),
    }
}

impl<P: Protocol> Service<P> {
    pub(super) fn run(mut self, input: mpsc::Receiver<Message<P>>) {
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
                    if let Some(helper) = &mut self.helper
                        && !matches!(
                            helper.call::<P>(
                                &P::trim(),
                                &[],
                                &mut || false,
                                self.settings.poll,
                                self.settings.trim_timeout,
                                SMALL_MESSAGE,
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
        let strikes = self.strikes.get(&key);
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
    key: Target,
    abandoned: &'a AtomicBool,
    /// 最初の要求を送った。
    sent: bool,
    /// 失敗したやり取り。以後のやり取りも同じ失敗にする。
    failed: Option<Error>,
}

impl<P: Protocol> Exchange<'_, P> {
    /// requestを送り、timeoutまでに届いた応答と、付いていた記述子を返す。fdsは追加で送る記述子
    /// （最初の要求では、仕事の対象と合わせて2つまで。超えたら送らずにInvalid）。応答がlimit
    /// バイトより長ければ異常終了とする。最初の要求の前に補助プロセスを起動し、送れなければ
    /// （待機中に終わっていた）起動し直して1回だけ送り直す。2回目以降の要求は送り直さず、送れなければ
    /// 異常終了とする。待つ人がいなくなった仕事が長引き、別の要求が待っていれば、応答の途中でも
    /// 補助プロセスを止めて中止にする。
    pub fn call(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
        limit: usize,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if fds.len() + usize::from(!self.sent) > ipc::MAX_FDS {
            return Err(Error::Invalid);
        }
        let result = self.send(request, fds, timeout, limit);
        if let Err(error) = result {
            self.failed = Some(error);
        }
        result
    }

    /// 仕事の処理がパニックした。補助プロセスを止め、対象の異常終了として数える。この会話で既に
    /// 異常終了・時間切れを記録していれば、1回の出来事を二重に数えない。
    pub(super) fn crashed(&mut self) {
        self.service.helper = None;
        if !matches!(self.failed, Some(Error::Crashed | Error::Timeout)) {
            self.service.strikes.entry(self.key).crashes += 1;
        }
    }

    fn send(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
        limit: usize,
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
                // 待機中に終わっていた補助プロセス（OOM killer等）と、頼んでいない応答を送ってきた
                // 補助プロセスは、起動し直す（この対象の失敗には数えない）。
                if service
                    .helper
                    .as_mut()
                    .is_some_and(|helper| helper.exited() || ipc::unread(&helper.socket))
                {
                    service.helper = None;
                }
                if service.helper.is_none() {
                    service.helper = Some(Helper::start(
                        &service.name,
                        &service.launch,
                        &service.settings,
                    )?);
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
            let Some(helper) = helper.as_mut() else {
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
            // 会話の途中で頼んでいない応答が届いていたら、この仕事の異常として扱う。
            let result = if ipc::unread(&helper.socket) {
                Err(CallError::Broken("unexpected data".into()))
            } else {
                helper.call::<P>(request, &raw, &mut interrupt, settings.poll, timeout, limit)
            };
            let service = &mut *self.service;
            match result {
                Ok(reply) => return Ok(reply),
                // 送れなかった（待機中に終わっていた）か、最初の要求に前の要求の番号の応答が
                // 返った（送る前の検査の後に届いた、頼んでいない応答）なら、起動し直して1回だけ
                // 送り直す（この対象の失敗には数えない）。
                Err(CallError::Send | CallError::Unexpected) if first && attempt == 0 => {
                    service.helper = None
                }
                Err(CallError::Interrupted) => {
                    service.helper = None;
                    return Err(Error::Cancelled);
                }
                Err(CallError::Timeout) => {
                    service.helper = None;
                    service.strikes.entry(self.key).timeouts += 1;
                    return Err(Error::Timeout);
                }
                Err(error) => {
                    if std::env::var_os("NAGAME_PROFILE").is_some() {
                        let detail = match &error {
                            CallError::Broken(detail) => detail.as_str(),
                            CallError::Unexpected => "unexpected response number",
                            _ => "send failed",
                        };
                        eprintln!("{} helper stopped: {}", service.name, printable(detail));
                    }
                    service.helper = None;
                    service.strikes.entry(self.key).crashes += 1;
                    return Err(Error::Crashed);
                }
            }
        }
        Err(Error::Crashed)
    }
}
