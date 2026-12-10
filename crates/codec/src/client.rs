//! 役割によらない、本体側のクライアントの部分。レーン（仲介スレッドと最大1つの補助プロセス）を
//! 最初の要求で作って持ち、転送バッファーの大きさ・逼迫への対応・失敗の記録の消去・起動できな
//! かったことの記録と、仕事を頼む手順（中止の確認 → 起動できない記録 → 対象を開く → レーンへ頼む
//! → 起動の失敗の記録）を受け持つ。各役割（[`crate::still`]・[`crate::pdf`]）は、レーンの起動の
//! しかた、要求と応答の型、役割に固有の検査だけを持つ。

use crate::Failure;
use nagame_helper::{Class, Error, Exchange, Lane, Launch, Protocol, Settings};
use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// F5で、異常終了・時間切れの記録を消す対象（ファイルの同一性）。対象を開く検査
/// （[`nagame_helper::open_input`]）を通して1回だけ求め、全部の役割の `forget` へ渡す（役割ごとに
/// 開き直さない）。開けなければ（消えたファイル等）、起動できなかった記録だけを消す。
pub struct Target(Option<nagame_helper::Identity>);
impl Target {
    pub fn of(path: &Path) -> Self {
        Self(
            nagame_helper::open_input(path)
                .ok()
                .as_ref()
                .and_then(nagame_helper::Input::identity),
        )
    }
}

/// 1つの役割のクライアントの、役割によらない部分。破棄するとレーンを通して補助プロセスを止める。
pub(crate) struct RoleClient<P: Protocol> {
    /// 役割の名前（仲介スレッドと診断の出力に使う）。
    name: &'static str,
    /// レーンの設定値（転送バッファーの大きさは、レーンを作るときの [`RoleClient::transfer_limit`]）。
    settings: Settings,
    /// 転送バッファーの大きさ（保持の上限。バイト）。本体がメモリー予算から決める。
    transfer_limit: AtomicU64,
    /// 補助プロセスのメモリー上限（RLIMIT_DATAのハードリミット。バイト）。
    data_limit: AtomicU64,
    lane: OnceLock<Lane<P>>,
    /// 補助プロセスを起動できなかった。以後の要求は起動を試みずにStartupを返す（seccompを使えない
    /// 環境で、要求のたびにfork・execして失敗しない）。forget（F5）で消え、次の要求で試し直す。
    unstartable: AtomicBool,
    /// 役割が準備できないと答えたとき（[`Error::Unavailable`]）の失敗。
    unavailable: Failure,
}

impl<P: Protocol> RoleClient<P> {
    /// unavailableは、役割が準備できないと答えたときの失敗（PDFiumを読み込めないPDFはLibrary、
    /// 準備できないと答えない静止画はStartup）。
    pub(crate) fn new(name: &'static str, settings: Settings, unavailable: Failure) -> Self {
        Self {
            name,
            settings,
            transfer_limit: AtomicU64::new(settings.transfer_limit),
            data_limit: AtomicU64::new(settings.data_limit),
            lane: OnceLock::new(),
            unstartable: AtomicBool::new(false),
            unavailable,
        }
    }

    /// pathを対象にした仕事を頼む。partは失敗の記録で同じファイルの中の対象を分ける番号（PDFの
    /// ページ）。launchはレーンをまだ作っていないときだけ呼び、補助プロセスの起動のしかたを返す
    /// （作れない理由があれば、その失敗。レーンは作らない）。workは仲介スレッドで動き、補助
    /// プロセスとの会話と応答の検査（転送バッファーの読み取りを含む）を、次の仕事の前に済ませる。
    /// 検査で断った応答は、補助プロセスを止めず、失敗にも数えない（帯の途中で断ったときは、
    /// レーンが補助プロセスを止める）。cancelledがtrueになったら待つのをやめる。
    pub(crate) fn call<T: Send + 'static>(
        &self,
        path: &Path,
        part: Option<u32>,
        class: Class,
        cancelled: impl Fn() -> bool,
        launch: impl FnOnce() -> Result<Launch, Failure>,
        work: impl FnOnce(&mut Exchange<'_, P>) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        if self.unstartable.load(Ordering::Relaxed) {
            return Err(Failure::Startup);
        }
        let file = nagame_helper::open_input(path).map_err(|_| Failure::Io)?;
        let result = self
            .lane(launch)?
            .call(file, part, class, work, cancelled)
            .map_err(|error| match error {
                Error::Unavailable => self.unavailable.clone(),
                error => error.into(),
            })
            .and_then(|reply| reply);
        // 起動の失敗は、仕事の中の最初のやり取りで返る。
        if matches!(result, Err(Failure::Startup)) {
            self.unstartable.store(true, Ordering::Relaxed);
        }
        result
    }

    /// レーンを返す。まだなければlaunchで起動のしかたを決めて作る（作れない理由があれば、その失敗）。
    fn lane(&self, launch: impl FnOnce() -> Result<Launch, Failure>) -> Result<&Lane<P>, Failure> {
        if let Some(lane) = self.lane.get() {
            return Ok(lane);
        }
        let launch = launch()?;
        Ok(self.lane.get_or_init(|| {
            let settings = Settings {
                transfer_limit: self.transfer_limit.load(Ordering::Relaxed),
                data_limit: self.data_limit.load(Ordering::Relaxed),
                ..self.settings
            };
            Lane::new(self.name, launch, settings)
        }))
    }

    /// 仕事を待たずに補助プロセスを起動しておく（[`Lane::start`]）。launchは [`RoleClient::call`]
    /// と同じ。起動できなかったことは記録しない（最初の仕事で起動し直し、そこで記録する）。
    pub(crate) fn start(&self, launch: impl FnOnce() -> Result<Launch, Failure>) {
        if !self.unstartable.load(Ordering::Relaxed)
            && let Ok(lane) = self.lane(launch)
        {
            lane.start();
        }
    }

    /// 補助プロセスのメモリー上限（RLIMIT_DATAのハードリミット。バイト）を変える。値が変われば、
    /// 処理中の仕事の後に補助プロセスを止める（動いている補助プロセスのハードリミットは上げられない。
    /// 次の仕事で起動し直す）。
    pub(crate) fn set_data_limit(&self, bytes: u64) {
        self.data_limit.store(bytes, Ordering::Relaxed);
        if let Some(lane) = self.lane.get() {
            lane.set_data_limit(bytes);
        }
    }

    /// 転送バッファーの大きさ（保持の上限。バイト）を変える。これを超える出力は帯に分けて運ぶ。
    /// 保持しているバッファーより小さくなれば、処理中の仕事の後にバッファーを手放して補助プロセスを
    /// 止める（次の仕事で起動し直す）。
    pub(crate) fn set_transfer_limit(&self, bytes: u64) {
        self.transfer_limit.store(bytes, Ordering::Relaxed);
        if let Some(lane) = self.lane.get() {
            lane.set_transfer_limit(bytes);
        }
    }

    /// 転送バッファーのうち、実際に確保されているページの量（バイト。バッファーがなければ0）。
    pub(crate) fn transfer_bytes(&self) -> u64 {
        self.lane.get().map_or(0, Lane::retained_bytes)
    }

    /// メモリー逼迫への対応。転送バッファーを手放し、補助プロセスを止める（次の要求で起動し直す）。
    pub(crate) fn trim(&self) {
        if let Some(lane) = self.lane.get() {
            lane.trim();
        }
    }

    /// pathで記録した異常終了・時間切れと、補助プロセスを起動できなかったことを消し、もう一度
    /// 試せるようにする（F5）。
    pub(crate) fn forget(&self, target: &Target) {
        self.unstartable.store(false, Ordering::Relaxed);
        if let Some(lane) = self.lane.get()
            && let Some(identity) = target.0
        {
            lane.forget(identity);
        }
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。
    pub(crate) fn helper_rss(&self) -> u64 {
        self.lane.get().map_or(0, Lane::rss)
    }

    /// 補助プロセスのpid。動いていなければ0。
    pub(crate) fn helper_pid(&self) -> u32 {
        self.lane.get().map_or(0, Lane::helper_pid)
    }

    /// レーンを作ったか（テスト用。PDFiumが見つからなければ作らないことの確認）。
    #[cfg(test)]
    pub(crate) fn has_lane(&self) -> bool {
        self.lane.get().is_some()
    }
}

/// 補助プロセスの応答は信頼しない（デコーダーやPDFiumの脆弱性で乗っ取られた場合も、本体に過大な
/// 確保をさせない）。どの役割の応答にも記述子は付かない（画素は本体が渡した転送バッファーにある）。
pub(crate) fn no_descriptors(fds: &[OwnedFd]) -> Result<(), Failure> {
    if fds.is_empty() {
        Ok(())
    } else {
        Err(Failure::Corrupt(None))
    }
}
