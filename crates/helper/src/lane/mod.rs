//! 本体側の仲介（レーン）。1本の仲介スレッドが最大1つの補助プロセスを持ち、補助プロセスとの
//! 送受信はそのスレッドだけが行う。仕事は種類（[`Class`]）の順に1件ずつ処理する。1件の仕事は、
//! 仲介スレッドが補助プロセスと行う会話（[`Exchange`]）で、応答の検査まで終えてから次の仕事へ
//! 進む。待つ人がいなくなった処理と上位の仕事を待たせている先読みの停止・時間制限・スレッド数の
//! 上限・失敗の記録・起動し直しと、転送バッファーの保持（手放すときは補助プロセスも止め、止めた
//! 補助プロセスの終了を確かめてから使い回す）を受け持つ。

mod exchange;
mod helper;
mod queue;
mod strikes;

pub use exchange::Exchange;
pub use helper::printable;
#[cfg(test)]
pub(crate) use helper::{Helper, crowded};
pub(crate) use queue::{Job, Queue};
pub(crate) use strikes::Strikebook;

use crate::{Input, Launch, transfer::Retained};
use exchange::Service;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use strikes::MAX_STRIKES;

/// 補助プロセスとのやり取りの決まり（役割ごと）。要求と応答はJSONで送る。
pub trait Protocol: 'static {
    type Request: Serialize + Send + 'static;
    type Response: DeserializeOwned + Send + 'static;
}

/// レーンの設定値。
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// 起動から準備完了の応答までの制限時間。
    pub start_timeout: Duration,
    /// 止めた補助プロセスの終了（回収）を確かめるまで待つ時間。過ぎたら転送バッファーを使い回さず
    /// に作り直す（回収は別のスレッドで待つ）。
    pub reap_timeout: Duration,
    /// 仕事の後、次の要求が来ないまま補助プロセスをSIGSTOPで止めるまでの時間（補助プロセスが
    /// 応答の後に行う後始末の猶予）。次の仕事の最初の要求の前にSIGCONTで動かす。
    pub idle_after: Duration,
    /// 止めている間に、止まったまま（状態がT）でスレッドの数が上限以下であることを確かめる間隔。
    /// 違えば（読めなければ）止めて終わらせる（失敗には数えない。待機中で、どの対象のせいか
    /// 分からない）。
    pub watch: Duration,
    /// 待つ人がいなくなった処理を、別の要求のために止めるまでの時間。preempt_prefetchなら、
    /// 先読みを上位の要求のために止めるまでの時間にも使う。
    pub abandon_after: Duration,
    /// 先読み（[`Class::Prefetch`]）の仕事がabandon_afterを超え、それより上位の種類の仕事が
    /// 待っていれば、待つ人がいても補助プロセスを止めて中止にする。
    pub preempt_prefetch: bool,
    /// 補助プロセスのスレッド数の上限。仕事の開始時・応答を待つ間・待機に入って止める前に確かめる。
    /// `/proc/PID/status` を読めなければ超えたとみなす。応答を待つ間に超えたら止めて異常終了、
    /// 待機に入るときと仕事の開始時なら止める（失敗に数えない。次の仕事で起動し直す）。起動した
    /// 直後に超えていれば起動の失敗。
    pub max_threads: Option<usize>,
    /// 応答を待つ間に、新しい要求と中止を確かめる間隔。
    pub poll: Duration,
    /// 呼び出し側が中止を確かめる間隔。
    pub cancel_check: Duration,
    /// 同じ対象でこの回数だけ異常終了（時間切れ）したら、再試行しない。
    pub crash_limit: u8,
    /// 補助プロセスのメモリー上限（RLIMIT_DATA。バイト）の初期値。起動時にソフトとハードの両方に
    /// 設定する。仕事ごとのソフトリミットは [`Exchange::set_data_limit`] で本体が設定する。
    /// [`Lane::set_data_limit`] で変える。
    pub data_limit: u64,
    /// 転送バッファーの大きさ（保持の上限。バイト）の初期値。[`Lane::set_transfer_limit`] で変える。
    pub transfer_limit: u64,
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
    /// スレッドの数やseccompで断った、標準エラーを受けるスレッドを作れない）。原因はプロセス全体で
    /// 1回だけ標準エラーへ出す。
    Startup,
    /// 補助プロセスが異常終了した。
    Crashed,
    /// 制限時間内に終わらなかった。
    Timeout,
    /// 呼び出し側が待つのをやめた、または新しい要求に置き換えられた。
    Cancelled,
    /// 呼び出し側の誤り（送れない数の記述子、空の出力）。送らずに返す。
    Invalid,
    /// 転送バッファーを作れない、または読めない（本体の資源の不足）。
    Buffer,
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
    /// fileの同一性（補助プロセスの中では、受け取った記述子のキャッシュのキー）。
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
    pid: Arc<AtomicU32>,
    retained: Arc<AtomicU64>,
    transfer_limit: Arc<AtomicU64>,
    data_limit: Arc<AtomicU64>,
    cancel_check: Duration,
}

impl<P: Protocol> Lane<P> {
    /// nameは仲介スレッドと診断の出力に使う名前。補助プロセスは最初の要求で起動する。
    pub fn new(name: &str, launch: Launch, settings: Settings) -> Self {
        let (sender, input) = mpsc::channel();
        let rss = Arc::<AtomicU64>::default();
        let pid = Arc::<AtomicU32>::default();
        let retained = Arc::<AtomicU64>::default();
        let transfer_limit = Arc::new(AtomicU64::new(settings.transfer_limit));
        let data_limit = Arc::new(AtomicU64::new(settings.data_limit));
        let service = Service {
            name: name.to_owned(),
            launch,
            settings,
            rss: rss.clone(),
            pid: pid.clone(),
            helper: None,
            queue: Queue::default(),
            strikes: Strikebook::new(MAX_STRIKES),
            trim: false,
            transfer: Retained::new(retained.clone()),
            transfer_limit: transfer_limit.clone(),
            data_limit: data_limit.clone(),
            start: false,
            outputs: 0,
        };
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || service.run(input))
            .expect("start the lane thread");
        Self {
            sender,
            rss,
            pid,
            retained,
            transfer_limit,
            data_limit,
            cancel_check: settings.cancel_check,
        }
    }

    /// 補助プロセスがなければ、仕事を待たずに起動しておく（最初の仕事から準備の時間を隠す）。
    /// 起動できなければ何もしない（次の仕事で起動し直し、そこで起動の失敗として返る）。起動した
    /// 補助プロセスは、ほかの待機中の補助プロセスと同じく止めておく。
    pub fn start(&self) {
        let _ = self.sender.send(Message::Start);
    }

    /// 補助プロセスのメモリー上限（RLIMIT_DATAのハードリミット。バイト）を変える。動いている補助
    /// プロセスのハードリミットは上げられないので、値が変われば、処理中の仕事の後に補助プロセスを
    /// 止める（次の仕事で新しい値で起動し直す。転送バッファーは使い回す）。
    pub fn set_data_limit(&self, bytes: u64) {
        if self.data_limit.swap(bytes, Ordering::Relaxed) != bytes {
            let _ = self.sender.send(Message::Limit);
        }
    }

    /// file（[`open_input`](crate::open_input) で検査したもの）を対象にした仕事を頼み、その結果を返す。workは仲介スレッドで動き、[`Exchange`] で
    /// 補助プロセスと1回以上やり取りして、応答の検査まで済ませた結果を返す。partは、失敗の記録で
    /// 同じファイルの中の対象を分ける番号（PDFのページ）。cancelledがtrueになったら待つのをやめる
    /// （処理中の補助プロセスは、別の要求が待っていなければ最後まで続ける）。
    pub fn call<T: Send + 'static>(
        &self,
        file: Input,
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

    /// メモリー逼迫への対応。処理中の仕事の後に、保持している転送バッファーを手放し、補助プロセスを
    /// 止める（補助プロセスは手放したバッファーのマッピングを持ち続けられるため。次の要求で起動し
    /// 直す）。
    pub fn trim(&self) {
        let _ = self.sender.send(Message::Trim);
    }

    /// 転送バッファーの大きさ（保持の上限。バイト）を変える。保持しているバッファーがこれより
    /// 大きければ、処理中の仕事の後に手放して補助プロセスを止める。小さければそのまま使い続ける
    /// （大きくするための作り直しはしない）。次に作るバッファーはこの大きさ。
    pub fn set_transfer_limit(&self, bytes: u64) {
        if self.transfer_limit.swap(bytes, Ordering::Relaxed) != bytes {
            let _ = self.sender.send(Message::Limit);
        }
    }

    /// identityのファイルで記録した異常終了・時間切れを消し、もう一度試せるようにする。
    pub fn forget(&self, identity: Identity) {
        let _ = self.sender.send(Message::Forget(identity));
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。
    pub fn rss(&self) -> u64 {
        self.rss.load(Ordering::Relaxed)
    }

    /// 補助プロセスのpid。動いていなければ0。仲介スレッドが仕事のたびに更新する（常駐メモリーと
    /// 同じ時点の値。補助プロセスを起動し直したかを見分けるのに使う）。
    pub fn helper_pid(&self) -> u32 {
        self.pid.load(Ordering::Relaxed)
    }

    /// 保持している転送バッファーのうち、実際に確保されているページの量（バイト。補助プロセスが
    /// 頼まれずに書いた分も含む）。バッファーがなければ0。本体の画像以外の保持量として数える。
    pub fn retained_bytes(&self) -> u64 {
        self.retained.load(Ordering::Relaxed)
    }
}

/// 仲介スレッドで行う仕事の処理。始める前に失敗が決まったら、その失敗を受け取る。
type Task<P> = Box<dyn FnOnce(Result<&mut Exchange<'_, P>, Error>) + Send>;

enum Message<P: Protocol> {
    Job(Job<P>),
    Trim,
    /// 補助プロセスがなければ起動しておく。
    Start,
    /// 転送バッファーの大きさか、メモリー上限が変わった（値は共有の場所にある）。
    Limit,
    /// ファイルの失敗の記録を消す（利用者が開き直したとき）。
    Forget(Identity),
}
