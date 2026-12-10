//! 仲介スレッドの処理（[`Service`]）と、1件の仕事の間の補助プロセスとの会話（[`Exchange`]）。

use super::{
    Class, Error, Job, Message, Protocol, Queue, Settings, Strikebook,
    helper::{CallError, Helper, crowded, not_started, printable},
    strikes::Target,
};
use crate::{
    Input, Launch, ipc,
    transfer::{Band, Retained, Slot},
};
use std::{
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

/// 仲介スレッドの状態。
pub(super) struct Service<P: Protocol> {
    pub(super) name: String,
    pub(super) launch: Launch,
    pub(super) settings: Settings,
    pub(super) rss: Arc<AtomicU64>,
    /// 動いている補助プロセスのpid（なければ0）。
    pub(super) pid: Arc<AtomicU32>,
    pub(super) helper: Option<Helper>,
    pub(super) queue: Queue<P>,
    pub(super) strikes: Strikebook,
    /// 処理の合間に行う、メモリー逼迫への対応（転送バッファーを手放し、補助プロセスを止める）。
    pub(super) trim: bool,
    /// 保持している転送バッファー。
    pub(super) transfer: Retained,
    /// 転送バッファーの大きさ（保持の上限）。[`super::Lane::set_transfer_limit`] が変える。
    pub(super) transfer_limit: Arc<AtomicU64>,
    /// 補助プロセスのメモリー上限（ハードリミット）。[`super::Lane::set_data_limit`] が変える。
    /// 動いている補助プロセスの値は `settings.data_limit`。
    pub(super) data_limit: Arc<AtomicU64>,
    /// 補助プロセスがなければ、仕事を待たずに起動する（[`super::Lane::start`]）。
    pub(super) start: bool,
    /// 最後に振った出力の番号（[`Band::output`]）。
    pub(super) outputs: u64,
}

/// 待つ人がいなくなった仕事が長引き、別の要求が待っている。または先読みが長引き、上位の要求が
/// 待っている（preemptのとき。待つ人がいても）。時間は仕事の開始（began）から数える。
fn yields<P: Protocol>(
    abandoned: bool,
    preempt: bool,
    queue: &Queue<P>,
    began: Instant,
    settings: &Settings,
) -> bool {
    began.elapsed() >= settings.abandon_after
        && ((abandoned && !queue.is_empty()) || (preempt && queue.has_above_prefetch()))
}

/// 1回のやり取りの結果のうち、最初の要求を送り直すもの。
enum Attempt {
    /// 補助プロセスを起動し直した。要求を作り直して1回だけ送り直す。
    Again,
    Failed(Error),
}

impl From<Error> for Attempt {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// 届いたメッセージを反映する。補助プロセスとの送受信は行わない（処理中にも呼ぶため）。
/// 転送バッファーの大きさの変更は、処理の合間に共有の場所から読む（メッセージは起こすだけ）。
fn accept<P: Protocol>(
    queue: &mut Queue<P>,
    trim: &mut bool,
    start: &mut bool,
    strikes: &mut Strikebook,
    message: Message<P>,
) {
    match message {
        Message::Job(job) => queue.push(job),
        Message::Trim => *trim = true,
        Message::Start => *start = true,
        Message::Limit => {}
        Message::Forget(identity) => strikes.forget(identity),
    }
}

impl<P: Protocol> Service<P> {
    pub(super) fn run(mut self, input: mpsc::Receiver<Message<P>>) {
        loop {
            if self.queue.is_empty() && !self.trim {
                // 待機に入った補助プロセスは、後始末の猶予（idle_after）の後に止めておき、止めて
                // いる間はwatchごとに止まったままであることを確かめる。
                let wait = match self.helper.as_ref().map(Helper::paused) {
                    Some(false) => Some(self.settings.idle_after),
                    Some(true) => Some(self.settings.watch),
                    None => None,
                };
                let message = match wait {
                    Some(wait) => match input.recv_timeout(wait) {
                        Ok(message) => message,
                        Err(RecvTimeoutError::Timeout) => {
                            self.idle();
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    },
                    None => match input.recv() {
                        Ok(message) => message,
                        Err(_) => return,
                    },
                };
                accept(
                    &mut self.queue,
                    &mut self.trim,
                    &mut self.start,
                    &mut self.strikes,
                    message,
                );
            }
            while let Ok(message) = input.try_recv() {
                accept(
                    &mut self.queue,
                    &mut self.trim,
                    &mut self.start,
                    &mut self.strikes,
                    message,
                );
            }
            // 転送バッファーを手放すときは、補助プロセスも止める（手放したバッファーのマッピングを
            // 持ち続けて、RLIMIT_DATAの外でメモリーを使えるため）。バッファーを捨てるので、終了を
            // 確かめる必要はなく、破棄（Drop）して回収を別のスレッドに任せる（そのスレッドを作れない
            // ときだけ、Dropがその場で最大reap_timeoutの間、回収を試みる）。
            let limit = self.transfer_limit.load(Ordering::Relaxed);
            if std::mem::take(&mut self.trim) || self.transfer.exceeds(limit) {
                self.transfer.release();
                self.helper = None;
            }
            // 動いている補助プロセスのハードリミットは上げられないので、止めて次の起動で使う。
            let data_limit = self.data_limit.load(Ordering::Relaxed);
            if data_limit != self.settings.data_limit {
                self.settings.data_limit = data_limit;
                self.stop();
            }
            if std::mem::take(&mut self.start) && self.helper.is_none() && self.queue.is_empty() {
                self.prestart();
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
            self.pid.store(
                self.helper.as_ref().map_or(0, Helper::pid),
                Ordering::Relaxed,
            );
        }
    }

    /// 待機中の補助プロセスの扱い。動いていれば止めておき、止めた後にスレッドの数を確かめる。
    /// 止めてあれば、止まったまま（状態がT）であることも確かめる（補助プロセスが自分で動き出す
    /// 未知の経路への備え）。応答の後に作ったスレッドで上限を超えていれば（数を読めなければ）、
    /// または動いていれば（状態を読めなければ）、終わらせる（失敗には数えない）。
    fn idle(&mut self) {
        let max = self.settings.max_threads;
        let Some(helper) = &mut self.helper else {
            return;
        };
        let running = if helper.paused() {
            !helper.stopped()
        } else {
            // 止めてから数える（数えた後・止まる前に作ったスレッドを残さない）。止まり切る前に
            // 数えた分は、次の仕事の最初の要求の前（SIGCONTの前）の検査で拾う。
            helper.pause();
            false
        };
        if running || crowded(max, helper.pid()).is_some() {
            self.stop();
        }
    }

    /// 仕事を待たずに補助プロセスを起動する。起動できなければ（スレッドの数を監視できなければ）
    /// 使わない。失敗は次の仕事の起動で改めて返る（ここでは記録しない）。
    fn prestart(&mut self) {
        if let Ok(helper) = Helper::start(&self.name, &self.launch, &self.settings)
            && crowded(self.settings.max_threads, helper.pid()).is_none()
        {
            self.helper = Some(helper);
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
        let Some(identity) = file.identity() else {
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
            class,
            began: Instant::now(),
            abandoned: &abandoned,
            sent: None,
            data_limit: None,
            failed: None,
            resend_input: false,
        }));
    }

    /// 補助プロセスを止める。転送バッファーを持っていれば、終了（回収）を確かめてから前の内容を
    /// 消し（本体が頼んだ範囲を0で埋め、後ろに穴を開ける）、次の補助プロセスへ渡せるようにする
    /// （止められる途中のプロセスの書き込みを次の画像に混ぜず、前の画像を新しい補助プロセスへ
    /// 見せない）。確かめられなければ、または消せなければ、バッファーを捨てる（次の仕事で作り直す）。
    pub(super) fn stop(&mut self) {
        let Some(helper) = self.helper.take() else {
            return;
        };
        if self.transfer.size().is_none() {
            return;
        }
        if !helper.stop(self.settings.reap_timeout) || self.transfer.wipe().is_err() {
            self.transfer.release();
        }
    }
}

/// 1件の仕事の間の、補助プロセスとのやり取りの口。仲介スレッドだけが持つ。
pub struct Exchange<'a, P: Protocol> {
    service: &'a mut Service<P>,
    input: &'a mpsc::Receiver<Message<P>>,
    /// 仕事の対象（[`open_input`](crate::open_input) で検査したもの）。最初の要求に付けて送る。
    file: &'a Input,
    key: Target,
    class: Class,
    /// 仕事を始めた時刻（待つ人がいない仕事と先読みを止める判断に使う）。
    began: Instant,
    abandoned: &'a AtomicBool,
    /// 最初の要求を送った時刻（補助プロセスの起動を含まない）。
    sent: Option<Instant>,
    /// 要求を送る前に設定する、補助プロセスのRLIMIT_DATAのソフトリミット。
    data_limit: Option<u64>,
    /// 失敗したやり取り。以後のやり取りも同じ失敗にする。
    failed: Option<Error>,
    /// 次に送る要求に、仕事の対象をもう一度付ける（[`Exchange::attach_input`]）。
    resend_input: bool,
}

impl<'a, P: Protocol> Exchange<'a, P> {
    /// requestを送り、timeoutまでに届いた応答と、付いていた記述子を返す。補助プロセスへ付けて送る
    /// 記述子は、最初の要求と [`Exchange::attach_input`] の後の要求に付く仕事の対象（[`Input`]）だけ
    /// （画素の転送バッファーは [`Exchange::receive`] が付ける）。任意の記述子を付けて送る公開の手段は
    /// ない。応答がlimitバイトより長ければ異常終了とする。最初の要求の前に補助プロセスを起動し
    /// （止めてあれば動かし）、RLIMIT_DATAのソフトリミットを設定する。送れなければ（待機中に終わって
    /// いた）起動し直して1回だけ送り直す。2回目以降の要求は送り直さず、送れなければ異常終了とする。
    /// 待つ人がいなくなった仕事が長引き、別の要求が待っていれば、応答の途中でも補助プロセスを止めて
    /// 中止にする（[`Settings::preempt_prefetch`] なら、上位の要求を待たせている先読みも、待つ人が
    /// いても止める。時間は仕事の開始から数える）。補助プロセスのスレッドが
    /// [`Settings::max_threads`] を超えたら（数を読めなければ）止めて異常終了とする。
    pub fn call(
        &mut self,
        request: &P::Request,
        timeout: Duration,
        limit: usize,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        self.send(request, &[], timeout, limit)
    }

    /// 試験用: [`Exchange::call`] に、追加の記述子fdsを付けて送る（最初の要求では、仕事の対象と
    /// 合わせて2つまで。超えたら送らずにInvalid）。製品のビルドからは呼べない。
    #[cfg(any(test, feature = "probe"))]
    pub fn call_with_descriptors_for_tests(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
        limit: usize,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        self.send(request, fds, timeout, limit)
    }

    /// requestにfds（仕事の対象の後に並ぶ追加の記述子）を付けて送り、応答を待つ。
    fn send(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
        limit: usize,
    ) -> Result<(P::Response, Vec<OwnedFd>), Error> {
        self.converse(fds.len(), |this, retry| {
            this.attempt(request, fds, timeout, limit, retry)
        })
    }

    /// 仕事の種類。
    pub fn class(&self) -> Class {
        self.class
    }

    /// 次のやり取り（[`Exchange::call`]、または [`Exchange::receive`] の最初の帯）の要求に、仕事の
    /// 対象のファイルの記述子をもう一度付ける（最初の要求には必ず付く）。記述子は転送バッファーの記述子より前に
    /// 並ぶ。補助プロセスが入力のファイルを要求をまたいで持たない役割で、2つ目の要求にも対象が要る
    /// ときに使う。印はそのやり取りだけのもので、要求を送る前に失敗しても（転送バッファーを用意
    /// できない、空の出力など）、続くやり取りへ持ち越さない。
    pub fn attach_input(&mut self) {
        self.resend_input = true;
    }

    /// 仕事の対象のファイルの大きさ（バイト）。本体が開いたときの同一性（失敗の記録のキー）の値で、
    /// 補助プロセスの申告ではない。読む量の上限を、本体の値で決めるのに使う。
    pub fn input_size(&self) -> u64 {
        self.key.0.size
    }

    /// この会話の最初の要求を送った時刻（補助プロセスの起動を含まない）。まだ送っていなければNone。
    /// 会話全体の時間制限を、ここから数える。
    pub fn started(&self) -> Option<Instant> {
        self.sent
    }

    /// この会話で送る要求の前に、補助プロセスのRLIMIT_DATAのソフトリミットをbytes（起動時の
    /// ハードリミットまで）にする。指定しなければ、仕事の最初の要求でハードリミットの値に戻す（前の
    /// 仕事が下げた値を残さない）。本体が外から（`prlimit64`）設定するので、補助プロセスは自分で
    /// 上げられない（seccompで拒否）。最初の要求で設定できなければ起動し直して1回だけ試し、起動した
    /// 直後の補助プロセスでも設定できなければ起動の失敗とする。会話の途中で設定できなければ異常終了。
    pub fn set_data_limit(&mut self, bytes: u64) {
        self.data_limit = Some(bytes);
    }

    /// bytesバイトの出力を、転送バッファーで帯に分けて受け取り、1つの `Vec` に読む。バッファーより
    /// 大きい出力は、バッファーの大きさの帯を先頭から順に頼む（収まる出力は1回）。requestは帯の
    /// 要求を作り（最初の帯の `offset` は0。出力の番号はここで振る）、acceptは応答を検査する。
    /// 帯の要求には転送バッファーの記述子を付ける。deadlineは会話全体の期限で、各帯の時間制限は
    /// 残り時間。本体が読むのは、自分が決めた帯の長さだけ。帯と帯の間でも、待つ人がいない仕事・
    /// 先読みを止める条件を確かめ、当たれば中止にする。帯が残っているのに終わるとき（acceptが断った、
    /// 中止、読めない）は、補助プロセスを止める（途中の出力をヒープに持ったまま残さない）。
    pub fn receive<E: From<Error>>(
        &mut self,
        bytes: u64,
        deadline: Instant,
        limit: usize,
        request: impl FnMut(Band) -> P::Request,
        mut accept: impl FnMut(P::Response, Vec<OwnedFd>) -> Result<(), E>,
    ) -> Result<Vec<u8>, E> {
        let mut output =
            self.receive_parts(bytes, 1, deadline, limit, request, |response, fds| {
                accept(response, fds).map(|()| None)
            })?;
        output.pop().ok_or_else(|| Error::Invalid.into())
    }

    /// [`Exchange::receive`] と同じく受け取るが、出力をpart_bytesバイトの部分parts個（例: フレーム）
    /// とみなし、部分ごとに別の `Vec` へ読む（1つに読んでから分けない）。最初の帯の応答のacceptが
    /// `Some(k)` を返したら、補助プロセスが書いたのは先頭のk個（parts以下）だけで、本体はそのk個だけを
    /// 読み、k個を読み終えたら会話を終える（残りの帯は頼まない。補助プロセスは、書かなかった部分の
    /// 出力を持ち続けないこと。本体は止めない）。`None` ならparts個すべて。続きの帯のacceptの値は
    /// 使わない。確保する量（部分ごとの容量）と読む範囲は、part_bytes×partsとkだけで決まる。
    pub fn receive_parts<E: From<Error>>(
        &mut self,
        part_bytes: u64,
        parts: usize,
        deadline: Instant,
        limit: usize,
        mut request: impl FnMut(Band) -> P::Request,
        mut accept: impl FnMut(P::Response, Vec<OwnedFd>) -> Result<Option<usize>, E>,
    ) -> Result<Vec<Vec<u8>>, E> {
        // 対象を付け直す印は最初の帯のもの。帯を送る前に失敗しても持ち越さない。
        let attach = std::mem::take(&mut self.resend_input);
        let part_length = usize::try_from(part_bytes).map_err(|_| Error::Invalid)?;
        let length = part_length.checked_mul(parts).ok_or(Error::Invalid)?;
        if length == 0 {
            return Err(Error::Invalid.into());
        }
        self.service.outputs += 1;
        let output_id = self.service.outputs;
        // 0で埋めない（ページの確保は、帯を分けて読むスレッドで並べて進める）。
        let mut outputs = Vec::new();
        outputs
            .try_reserve_exact(parts)
            .map_err(|_| Error::Buffer)?;
        for _ in 0..parts {
            let mut output = Vec::new();
            output
                .try_reserve_exact(part_length)
                .map_err(|_| Error::Buffer)?;
            outputs.push(output);
        }
        // 補助プロセスが書いた部分の数（最初の帯の応答で決まる）。
        let mut written = parts;
        let mut offset = 0;
        while offset < written * part_length {
            if offset > 0 && self.yields() {
                self.service.stop();
                self.failed = Some(Error::Cancelled);
                return Err(Error::Cancelled.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            self.resend_input = attach && offset == 0;
            let result = self.converse(1, |this, retry| {
                // 送り直しでは、バッファーを取り直して要求を作り直す（止めた補助プロセスの
                // バッファーは捨てたかもしれない）。
                let slot = this.slot().map_err(|_| Error::Buffer)?;
                let part =
                    (length - offset).min(usize::try_from(slot.size()).unwrap_or(usize::MAX));
                this.service.transfer.claim(part as u64);
                let band = Band {
                    buffer: slot.id(),
                    output: output_id,
                    offset: offset as u64,
                    length: part as u64,
                };
                this.attempt(&request(band), &[slot.as_fd()], left, limit, retry)
                    .map(|reply| (reply, part))
            });
            let ((response, fds), part) = match result {
                Ok(reply) => reply,
                Err(error) => {
                    // 帯をまだ送っていない失敗（バッファーを作れない等）では、正常な補助プロセスを
                    // 止めない（開いている文書を捨てない）。
                    if offset > 0 {
                        self.service.stop();
                    }
                    return Err(error.into());
                }
            };
            let last = offset + part == length;
            match accept(response, fds) {
                Ok(declared) if offset == 0 => {
                    if let Some(declared) = declared {
                        if declared > parts {
                            if !last {
                                self.service.stop();
                            }
                            return Err(Error::Invalid.into());
                        }
                        written = declared;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if !last {
                        self.service.stop();
                    }
                    return Err(error);
                }
            }
            // この帯のうち、書かれた部分に当たる範囲を、部分ごとに読む。
            let end = (offset + part).min(written * part_length);
            let mut at = offset;
            while at < end {
                let index = at / part_length;
                let count = (end - at).min(part_length - at % part_length);
                if self
                    .service
                    .transfer
                    .append(&mut outputs[index], (at - offset) as u64, count)
                    .is_err()
                {
                    if !last {
                        self.service.stop();
                    }
                    self.failed = Some(Error::Buffer);
                    return Err(Error::Buffer.into());
                }
                at += count;
            }
            offset += part;
        }
        outputs.truncate(written);
        Ok(outputs)
    }

    /// レーンの転送バッファー（なければ作る）。
    fn slot(&mut self) -> std::io::Result<Slot<'a>> {
        let limit = self.service.transfer_limit.load(Ordering::Relaxed);
        self.service.transfer.slot(limit)
    }

    /// レーンの転送バッファーをそのまま渡す（テストと制限の確認用。製品の経路は
    /// [`Exchange::receive`]）。
    #[cfg(any(test, feature = "probe"))]
    pub fn transfer(&mut self) -> std::io::Result<Slot<'a>> {
        self.slot()
    }

    /// 仕事の処理がパニックした。補助プロセスを止め、対象の異常終了として数える。この会話で既に
    /// 異常終了・時間切れを記録していれば、1回の出来事を二重に数えない。
    pub(super) fn crashed(&mut self) {
        self.service.stop();
        if !matches!(self.failed, Some(Error::Crashed | Error::Timeout)) {
            self.service.strikes.entry(self.key).crashes += 1;
        }
    }

    /// 待つ人がいない仕事・先読みを止める条件に当たる（届いたメッセージを反映してから確かめる）。
    fn yields(&mut self) -> bool {
        let service = &mut *self.service;
        while let Ok(message) = self.input.try_recv() {
            accept(
                &mut service.queue,
                &mut service.trim,
                &mut service.start,
                &mut service.strikes,
                message,
            );
        }
        let preempt = service.settings.preempt_prefetch && self.class == Class::Prefetch;
        yields(
            self.abandoned.load(Ordering::Relaxed),
            preempt,
            &service.queue,
            self.began,
            &service.settings,
        )
    }

    /// 1回のやり取り（once）を行い、最初の要求が送り直しになったら1回だけやり直す。extraは追加で
    /// 送る記述子の数。失敗したら、以後のやり取りも同じ失敗にする。
    fn converse<T>(
        &mut self,
        extra: usize,
        mut once: impl FnMut(&mut Self, bool) -> Result<T, Attempt>,
    ) -> Result<T, Error> {
        let result = if let Some(error) = self.failed {
            Err(error)
        } else if extra + usize::from(self.sent.is_none() || self.resend_input) > ipc::MAX_FDS {
            Err(Error::Invalid)
        } else {
            let result = match once(self, true) {
                Err(Attempt::Again) => once(self, false),
                result => result,
            }
            .map_err(|attempt| match attempt {
                Attempt::Failed(error) => error,
                Attempt::Again => Error::Crashed,
            });
            if let Err(error) = result {
                self.failed = Some(error);
            }
            result
        };
        // 対象を付け直す印は、このやり取りの要求だけのもの。送る前に失敗しても次へ持ち越さない。
        self.resend_input = false;
        result
    }

    /// requestを1回送り、応答を待つ。最初の要求で、retryなら、送れない・前の要求の番号の応答・
    /// ソフトリミットを設定できない場合に、補助プロセスを止めてAgainを返す。
    fn attempt(
        &mut self,
        request: &P::Request,
        fds: &[BorrowedFd<'_>],
        timeout: Duration,
        limit: usize,
        retry: bool,
    ) -> Result<(P::Response, Vec<OwnedFd>), Attempt> {
        let first = self.sent.is_none();
        let mut raw: Vec<RawFd> = Vec::new();
        let again = std::mem::take(&mut self.resend_input);
        if first || again {
            raw.push(self.file.file().as_raw_fd());
        }
        raw.extend(fds.iter().map(AsRawFd::as_raw_fd));
        let service = &mut *self.service;
        if first {
            // 待機中に終わっていた補助プロセス（OOM killer等）と、頼んでいない応答を送ってきた
            // 補助プロセス、スレッドの数が上限を超えた補助プロセスは、起動し直す（この対象の
            // 失敗には数えない）。止めてあっても確かめられる。
            let max = service.settings.max_threads;
            if service.helper.as_mut().is_some_and(|helper| {
                helper.exited()
                    || ipc::unread(&helper.socket)
                    || crowded(max, helper.pid()).is_some()
            }) {
                service.stop();
            }
            let fresh = service.helper.is_none();
            if fresh {
                let helper = Helper::start(&service.name, &service.launch, &service.settings)?;
                // 起動した直後から上限を超えている（数を読めない）補助プロセスは、監視できない
                // ので使わない。転送バッファーはまだ渡していない。
                if crowded(max, helper.pid()).is_some() {
                    return Err(not_started(&service.name, "threads cannot be watched").into());
                }
                service.helper = Some(helper);
            }
            let helper = service.helper.as_mut().expect("started above");
            // 前の仕事が下げたソフトリミットを残さない。
            let wanted = self.data_limit.unwrap_or(service.settings.data_limit);
            if helper.set_data_limit(wanted).is_err() {
                service.stop();
                return Err(if fresh || !retry {
                    not_started(&service.name, "could not set the data limit").into()
                } else {
                    Attempt::Again
                });
            }
            helper.resume();
            self.sent = Some(Instant::now());
        }
        let Service {
            helper,
            queue,
            trim,
            start,
            strikes,
            settings,
            ..
        } = service;
        let Some(helper) = helper.as_mut() else {
            return Err(Error::Crashed.into());
        };
        let abandoned = self.abandoned;
        let input = self.input;
        let preempt = settings.preempt_prefetch && self.class == Class::Prefetch;
        let began = self.began;
        let pid = helper.pid();
        let mut over = None;
        let mut interrupt = || {
            while let Ok(message) = input.try_recv() {
                accept(queue, trim, start, strikes, message);
            }
            // スレッドを作り続ける補助プロセスは、上限を超えたら（数を読めなければ）止める。
            if let Some(detail) = crowded(settings.max_threads, pid) {
                over = Some(detail);
                return true;
            }
            yields(
                abandoned.load(Ordering::Relaxed),
                preempt,
                queue,
                began,
                settings,
            )
        };
        // 会話の途中で頼んでいない応答が届いていたら、この仕事の異常として扱う。
        let result = if ipc::unread(&helper.socket) {
            Err(CallError::Broken("unexpected data".into()))
        } else if !first
            && let Some(bytes) = self.data_limit
            && helper.set_data_limit(bytes).is_err()
        {
            Err(CallError::Broken("could not set the data limit".into()))
        } else {
            let result =
                helper.call::<P>(request, &raw, &mut interrupt, settings.poll, timeout, limit);
            match (result, over) {
                (Err(CallError::Interrupted), Some(detail)) => Err(CallError::Broken(detail)),
                (result, _) => result,
            }
        };
        let service = &mut *self.service;
        match result {
            Ok(reply) => Ok(reply),
            // 送れなかった（待機中に終わっていた）か、最初の要求に前の要求の番号の応答が
            // 返った（送る前の検査の後に届いた、頼んでいない応答）なら、起動し直して1回だけ
            // 送り直す（この対象の失敗には数えない）。
            Err(CallError::Send | CallError::Unexpected) if first && retry => {
                service.stop();
                self.sent = None;
                Err(Attempt::Again)
            }
            Err(CallError::Interrupted) => {
                service.stop();
                Err(Error::Cancelled.into())
            }
            Err(CallError::Timeout) => {
                service.stop();
                service.strikes.entry(self.key).timeouts += 1;
                Err(Error::Timeout.into())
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
                service.stop();
                service.strikes.entry(self.key).crashes += 1;
                Err(Error::Crashed.into())
            }
        }
    }
}
