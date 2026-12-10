//! 本体側の仲介（レーン）。1本の仲介スレッドが最大1つの補助プロセスを持ち、補助プロセスとの
//! 送受信はそのスレッドだけが行う。仕事は種類（[`Class`]）の順に1件ずつ処理する。1件の仕事は、
//! 仲介スレッドが補助プロセスと行う会話（[`Exchange`]）で、応答の検査まで終えてから次の仕事へ
//! 進む。待つ人がいなくなった処理の停止・時間制限・失敗の記録・起動し直しを受け持つ。

mod exchange;
mod helper;
mod queue;
mod strikes;

pub use exchange::Exchange;
#[cfg(test)]
pub(crate) use helper::Helper;
pub(crate) use queue::{Job, Queue};
pub(crate) use strikes::Strikebook;

use crate::Launch;
use exchange::Service;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use strikes::MAX_STRIKES;

/// 補助プロセスとのやり取りの決まり（役割ごと）。要求と応答はJSONで送る。
pub trait Protocol: 'static {
    type Request: Serialize + Send + 'static;
    type Response: DeserializeOwned + Send + 'static;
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
    /// 役割が準備できないと答えた（PDFではPDFiumを読み込めない）。
    Unavailable,
    /// 補助プロセスを起動できない（実行できない、準備完了の前に終わった・時間切れ・読めない応答、
    /// スレッドの数やseccompで断った）。原因はプロセス全体で1回だけ標準エラーへ出す。
    Startup,
    /// 補助プロセスが異常終了した。
    Crashed,
    /// 制限時間内に終わらなかった。
    Timeout,
    /// 呼び出し側が待つのをやめた、または新しい要求に置き換えられた。
    Cancelled,
    /// 呼び出し側の誤り（送れない数の記述子）。送らずに返す。
    Invalid,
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
            strikes: Strikebook::new(MAX_STRIKES),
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
        // 処理がパニックしても仲介スレッドは止めない。やり取りの途中かもしれない補助プロセスは捨て、
        // 対象の異常終了として数える（決まってパニックする応答を返す入力を、先読みのたびに試さない）。
        let task: Task<P> = Box::new(move |exchange| {
            let result = exchange.and_then(|exchange| {
                std::panic::catch_unwind(AssertUnwindSafe(|| work(&mut *exchange))).map_err(|_| {
                    exchange.crashed();
                    Error::Crashed
                })
            });
            let _ = reply.send(result);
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

enum Message<P: Protocol> {
    Job(Job<P>),
    Trim {
        aggressive: bool,
    },
    /// ファイルの失敗の記録を消す（利用者が開き直したとき）。
    Forget(Identity),
}
