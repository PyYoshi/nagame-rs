//! PDFのページを描く補助プロセスと、本体が使うクライアント。
//! PDFiumは補助プロセス（`nagame --helper pdf`）だけがロードする。本体はページ数・寸法と、
//! 描いたBGRAの画素だけを受け取る。画素は本体が作る転送バッファーで、収まらないページは帯に分けて
//! 運ぶ。設計と選定理由はdocs/pdf-support.mdを参照。

mod fonts;
mod helper;
#[cfg(any(test, feature = "synthetic"))]
pub mod synthetic;

pub use helper::run as run_helper;
pub use nagame_helper::Class;
use nagame_helper::{Band, Error, Exchange, Identity, Lane, Launch, Protocol, Settings};
use serde::{Deserialize, Serialize};
use std::{
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// 文字・図形を含むページの基準解像度（DPI）。
pub const BASE_DPI: f32 = 150.;
/// 1辺の上限（GPUIのテクスチャと既存の画像の上限に揃える）。
pub const MAX_SIDE: u32 = 16384;
/// 補助プロセスの役割の名前（`--helper pdf`）。
pub const ROLE: &str = "pdf";
/// PDFiumの共有ライブラリーの絶対パス。開発時は.cargo/config.tomlが設定する。
const LIBRARY_ENV: &str = "NAGAME_PDFIUM_LIBRARY";
/// 本体が求めたホームディレクトリーの候補（[`encode_paths`] の形）。補助プロセスはフォントの
/// ディレクトリーからこれらと祖先を除く。
const HOMES_ENV: &str = "NAGAME_HELPER_PDF_HOMES";
/// 補助プロセスの起動と1件の処理の制限時間。超えたら停止させて起動し直す。
/// 描画は、調べる要求と書かせる要求（帯ごと）を合わせて1件の制限時間に収める。1件の制限時間は、
/// 最初の要求を送った時点から数える（補助プロセスの起動を含まない）。
const START_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 止めた補助プロセスの終了を確かめるまで待つ時間。過ぎたら転送バッファーを作り直す。
const REAP_TIMEOUT: Duration = Duration::from_millis(100);
/// 仕事の後、次の要求が来ないまま補助プロセスを止める（SIGSTOP）までの時間と、止めている間に
/// 止まったままであることを確かめる間隔。
const IDLE_AFTER: Duration = Duration::from_millis(100);
const WATCH: Duration = Duration::from_secs(1);
/// 同じページでこの回数だけ異常終了（時間切れ）したら、再試行しない。
const CRASH_LIMIT: u8 = 2;
/// 待つ人がいなくなった描画を、別の要求のために止めるまでの時間。
const ABANDON_AFTER: Duration = Duration::from_secs(1);
/// 応答を待つ間に、新しい要求と中止を確かめる間隔。
const POLL: Duration = Duration::from_millis(50);
/// 呼び出し側が中止を確かめる間隔。
const CANCEL_CHECK: Duration = Duration::from_millis(10);
/// 受け付けるページ数の上限。壊れた応答で大量に確保しない。
const MAX_PAGES: usize = 1_000_000;
/// ページの1辺の論理寸法（pt）の範囲。1/72 pt（1/5184インチ）から、PDFのユーザー空間の上限
/// （14,400）にUserUnitの上限（75）を掛けた値まで。
const PAGE_SIDE: std::ops::RangeInclusive<f32> = 1. / 72.0..=14_400. * 75.;
/// 開く応答の長さの上限。ページ寸法1件のJSON（`[1.2345678e-5,1.2345678e-5],`）は34バイト以下。
const OPEN_MESSAGE: usize = MAX_PAGES * 34 + 1024;
/// ほかの応答の長さの上限。
const SMALL_MESSAGE: usize = 4096;

/// PDFのレーンの設定値。data_limitは補助プロセスのメモリー上限（RLIMIT_DATA。バイト）、
/// transfer_limitは転送バッファーの大きさ（保持の上限。バイト）。
fn settings(data_limit: u64, transfer_limit: u64) -> Settings {
    Settings {
        start_timeout: START_TIMEOUT,
        reap_timeout: REAP_TIMEOUT,
        idle_after: IDLE_AFTER,
        watch: WATCH,
        abandon_after: ABANDON_AFTER,
        // 移行前と同じく、待つ人がいる描画は止めない。PDFiumはスレッドを作れない（seccomp）。
        preempt_prefetch: false,
        max_threads: None,
        poll: POLL,
        cancel_check: CANCEL_CHECK,
        crash_limit: CRASH_LIMIT,
        data_limit,
        transfer_limit,
    }
}

/// 拡張子からPDFか判定する。
pub fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("pdf"))
}

/// 描く解像度の決め方。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Mode {
    /// 基準解像度。limitは出力の上限（バイト）で、超える場合は縮める。
    Base { limit: u64 },
    /// 1ptあたりscale画素。見開きで2ページの倍率を揃えるときに使う。
    Scale { scale: f32, limit: u64 },
    /// 指定の画素寸法。表示解像度での描き直しに使う。
    Size { width: u32, height: u32 },
}
impl Mode {
    /// 本体が受け取る画素データの上限（バイト）。補助プロセスの応答をこれで検査する。
    fn limit(self) -> u64 {
        match self {
            Self::Base { limit } | Self::Scale { limit, .. } => limit,
            Self::Size { width, height } => u64::from(width) * u64::from(height) * 4,
        }
    }
}

/// 開けない・描けない理由。利用者へ示す文言は本体が翻訳する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// PDFiumが見つからない、または読み込めない。
    Library,
    /// 補助プロセスを起動できない（実行できない、準備完了の前に終わった、権限を絞れなかった等）。
    Startup,
    /// 利用者パスワードで暗号化されている、または未対応の暗号化。
    Encrypted,
    /// PDFとして読めない。
    Corrupt,
    /// ページがない。
    Empty,
    /// ページを読めない、または描けない。
    Page,
    /// 補助プロセスが異常終了した。
    Crashed,
    /// 制限時間内に終わらなかった。
    Timeout,
    /// ファイルを読めない。
    Io,
    /// 呼び出し側が待つのをやめた、または新しい要求に置き換えられた。
    Cancelled,
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Io => Self::Io,
            Error::Unavailable => Self::Library,
            Error::Startup => Self::Startup,
            Error::Crashed => Self::Crashed,
            Error::Timeout => Self::Timeout,
            Error::Cancelled => Self::Cancelled,
            // PDFの仕事が送る記述子は転送バッファーの1つだけで、空の出力は検査で断る。
            Error::Invalid | Error::Buffer => Self::Page,
        }
    }
}

/// 描いたページ。pixelsの中身はBGRA（型名はRGBA）。
pub struct Rendered {
    pub pixels: image::RgbaImage,
    /// 1ptあたりの画素数。
    pub scale: f32,
    /// 文字・図形を含むページ（固有の画素寸法がない）。
    pub vector: bool,
    /// 上限（Mode::Base・Scaleのlimit）に合わせて縮めた。
    pub limited: bool,
}

/// 補助プロセスへの要求。ハンドルを含まない平文のデータで、PDFは記述子で渡す。
///
/// ページの描画は1件の仕事の中の会話で、[`Request::Measure`]（PDFの記述子を付ける）で描く寸法を
/// 調べ、本体が検査してから [`Request::Render`]（転送バッファーの記述子を付ける）で帯ごとに書かせる。
/// 本体は検査で断ったら書かせる要求を送らずに会話を終える（補助プロセスは次の要求を新しい仕事と
/// して受ける）。帯の途中で会話を終えるときは、本体が補助プロセスを止める。
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Request {
    Open,
    /// pageをmodeで描く寸法と倍率・分類を調べる。
    Measure {
        page: u32,
        mode: Mode,
    },
    /// 同じ仕事の調べる要求で開いた文書のpageをwidth×heightのBGRAで描いた出力の、帯bandを
    /// 転送バッファーの先頭へ書く。`offset` が0の帯で描き、続きの帯は描いた出力から写す
    /// （[`Band`]）。
    Render {
        page: u32,
        width: u32,
        height: u32,
        band: Band,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    /// ページごとの論理寸法（pt。回転とCropBoxを反映）。
    Opened {
        pages: Vec<[f32; 2]>,
    },
    /// 描く寸法と倍率・分類。
    Measured {
        width: u32,
        height: u32,
        scale: f32,
        vector: bool,
        limited: bool,
    },
    /// 転送バッファーへ帯を書いた出力の寸法（幅×4バイトの行が高さ分）。
    Rendered {
        width: u32,
        height: u32,
    },
    Failed(Refused),
}

/// 補助プロセスが名乗れる失敗（入力に関するものだけ）。異常終了・時間切れ・中止は本体だけが
/// 決めるので、ここにはない（補助プロセスが名乗っても読めない応答になる）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Refused {
    Encrypted,
    Corrupt,
    Empty,
    Page,
    Io,
}
impl From<Refused> for Failure {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Encrypted => Self::Encrypted,
            Refused::Corrupt => Self::Corrupt,
            Refused::Empty => Self::Empty,
            Refused::Page => Self::Page,
            Refused::Io => Self::Io,
        }
    }
}

/// PDFの役割のやり取り。
struct Pdf;
impl Protocol for Pdf {
    type Request = Request;
    type Response = Response;
}

/// PDFの補助プロセスのクライアント。1本の仲介スレッド（レーン）と、最大1つの補助プロセスを持つ。
/// レーンはPDFiumが見つかった最初の要求で作る。破棄すると補助プロセスを止める。
pub struct Client {
    launch: Launch,
    settings: Settings,
    /// 1件の処理の制限時間（[`REQUEST_TIMEOUT`]。テストで短くする）。
    timeout: Duration,
    /// 転送バッファーの大きさ（保持の上限。バイト）。本体がメモリー予算から決める。レーンを作る
    /// ときに渡す。
    transfer_limit: AtomicU64,
    /// PDFiumの共有ライブラリーを探す。見つかるまで要求のたびに探す。
    locate: fn() -> Option<PathBuf>,
    lane: OnceLock<Lane<Pdf>>,
    /// 補助プロセスを起動できなかった。以後の要求は起動を試みずにStartupを返す（seccompを使えない
    /// 環境で、要求のたびにfork・execして失敗しない）。forget（F5）で消え、次の要求で試し直す。
    unstartable: AtomicBool,
}
impl Client {
    /// launchで起動する補助プロセスを使う。data_limitは補助プロセスのメモリー上限
    /// （RLIMIT_DATA。バイト）で、本体がメモリーの量から決める。transfer_limitは転送バッファーの
    /// 大きさ（保持の上限。[`Client::set_transfer_limit`]）。
    pub fn new(launch: Launch, data_limit: u64, transfer_limit: u64) -> Self {
        Self::with_locator(launch, data_limit, transfer_limit, library)
    }

    fn with_locator(
        launch: Launch,
        data_limit: u64,
        transfer_limit: u64,
        locate: fn() -> Option<PathBuf>,
    ) -> Self {
        Self {
            launch,
            settings: settings(data_limit, transfer_limit),
            timeout: REQUEST_TIMEOUT,
            transfer_limit: AtomicU64::new(transfer_limit),
            locate,
            lane: OnceLock::new(),
            unstartable: AtomicBool::new(false),
        }
    }

    /// レーン。PDFiumが見つからなければ、補助プロセスを起動せずにLibraryにする（アプリの起動後に
    /// 入れたPDFiumも、次の要求で見つけられる）。見つかった後はそのライブラリーを使い続ける。
    fn lane(&self) -> Result<&Lane<Pdf>, Failure> {
        if let Some(lane) = self.lane.get() {
            return Ok(lane);
        }
        let library = (self.locate)().ok_or(Failure::Library)?;
        let launch = self
            .launch
            .clone()
            .env(LIBRARY_ENV, library)
            .env(HOMES_ENV, encode_paths(&homes()));
        Ok(self.lane.get_or_init(|| {
            let settings = Settings {
                transfer_limit: self.transfer_limit.load(Ordering::Relaxed),
                ..self.settings
            };
            Lane::new("pdf", launch, settings)
        }))
    }

    /// PDFを開き、ページごとの論理寸法を返す。一覧の解決（バックグラウンド）から呼ぶ。
    pub fn open(&self, path: &Path) -> Result<Vec<[f32; 2]>, Failure> {
        // 異常終了・時間切れは、開く要求では文書ごとに記録する。
        let timeout = self.timeout;
        self.call(
            path,
            None,
            Class::Open,
            || false,
            move |exchange| {
                let (response, fds) = exchange.call(&Request::Open, &[], timeout, OPEN_MESSAGE)?;
                opened(response, fds)
            },
        )
    }

    /// pageを描く。cancelledがtrueになったら待つのをやめる（描画中の処理は最後まで続く）。
    pub fn render(
        &self,
        path: &Path,
        page: u32,
        mode: Mode,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Rendered, Failure> {
        let timeout = self.timeout;
        // 異常終了・時間切れは、描画ではページごとに記録する。
        self.call(path, Some(page), class, cancelled, move |exchange| {
            draw(exchange, page, mode, timeout)
        })
    }

    /// 転送バッファーの大きさ（保持の上限。バイト）を変える。これを超えるページは帯に分けて運ぶ。
    /// 保持しているバッファーより小さくなれば、処理中の描画の後にバッファーを手放して補助プロセスを
    /// 止める（次の描画で起動し直す）。
    pub fn set_transfer_limit(&self, bytes: u64) {
        self.transfer_limit.store(bytes, Ordering::Relaxed);
        if let Some(lane) = self.lane.get() {
            lane.set_transfer_limit(bytes);
        }
    }

    /// 転送バッファーのうち、それまでに使った範囲（バイト。バッファーがなければ0）。本体の画像以外の
    /// 保持量として数える。
    pub fn transfer_bytes(&self) -> u64 {
        self.lane.get().map_or(0, Lane::retained_bytes)
    }

    /// メモリー逼迫への対応。転送バッファーを手放し、補助プロセスを止める（開いている文書も
    /// 閉じる。次の要求で起動し直す）。
    pub fn trim(&self) {
        if let Some(lane) = self.lane.get() {
            lane.trim();
        }
    }

    /// pathの文書で記録した異常終了・時間切れと、補助プロセスを起動できなかったことを消し、
    /// もう一度試せるようにする（F5）。
    pub fn forget(&self, path: &Path) {
        self.unstartable.store(false, Ordering::Relaxed);
        if let Some(lane) = self.lane.get()
            && let Some(identity) = nagame_helper::open_input(path)
                .ok()
                .as_ref()
                .and_then(Identity::of)
        {
            lane.forget(identity);
        }
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。NAGAME_PROFILEのログ用。
    pub fn helper_rss(&self) -> u64 {
        self.lane.get().map_or(0, Lane::rss)
    }

    /// pathを対象にした仕事を頼む。workは仲介スレッドで動き、補助プロセスとの会話と応答の検査
    /// （転送バッファーの読み取りを含む）を、次の仕事の前に済ませる。検査で断った応答は、補助
    /// プロセスを止めず、失敗にも数えない（移行前と同じ）。
    fn call<T: Send + 'static>(
        &self,
        path: &Path,
        part: Option<u32>,
        class: Class,
        cancelled: impl Fn() -> bool,
        work: impl FnOnce(&mut Exchange<'_, Pdf>) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        if self.unstartable.load(Ordering::Relaxed) {
            return Err(Failure::Startup);
        }
        let file = nagame_helper::open_input(path).map_err(|_| Failure::Io)?;
        let lane = self.lane()?;
        let result = lane
            .call(file, part, class, work, cancelled)
            .map_err(Failure::from)
            .and_then(|reply| reply);
        // 起動の失敗は、仕事の中の最初のやり取りで返る。
        if matches!(result, Err(Failure::Startup)) {
            self.unstartable.store(true, Ordering::Relaxed);
        }
        result
    }
}

/// pageを描く会話。描く寸法を調べ、検査してから転送バッファーへ帯ごとに書かせて読む。すべての
/// やり取りを合わせて、最初の要求を送った時点からtimeoutに収める（補助プロセスの起動を含まない）。
fn draw(
    exchange: &mut Exchange<'_, Pdf>,
    page: u32,
    mode: Mode,
    timeout: Duration,
) -> Result<Rendered, Failure> {
    let (response, fds) = exchange.call(
        &Request::Measure { page, mode },
        &[],
        timeout,
        SMALL_MESSAGE,
    )?;
    let size = measured(response, fds, mode)?;
    let deadline = exchange.started().unwrap_or_else(Instant::now) + timeout;
    // 補助プロセスが何を書いても、読むのは検査した大きさだけ。
    let pixels = exchange.receive(
        size.bytes(),
        deadline,
        SMALL_MESSAGE,
        |band| Request::Render {
            page,
            width: size.width,
            height: size.height,
            band,
        },
        |response, fds| written(response, fds, &size),
    )?;
    let pixels =
        image::RgbaImage::from_raw(size.width, size.height, pixels).ok_or(Failure::Page)?;
    Ok(Rendered {
        pixels,
        scale: size.scale,
        vector: size.vector,
        limited: size.limited,
    })
}

/// 検査した、描く寸法と倍率・分類。
#[derive(Clone, Copy, Debug, PartialEq)]
struct Measured {
    width: u32,
    height: u32,
    scale: f32,
    vector: bool,
    limited: bool,
}
impl Measured {
    /// 画素データの大きさ（BGRA）。
    fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }
}

/// 補助プロセスの応答は信頼しない（PDFiumの脆弱性で乗っ取られた場合も、本体に過大な確保を
/// させない）。どの応答にも記述子は付かない（画素は本体が渡した転送バッファーにある）。
fn no_descriptors(fds: &[OwnedFd]) -> Result<(), Failure> {
    if fds.is_empty() {
        Ok(())
    } else {
        Err(Failure::Corrupt)
    }
}

/// 開く要求の応答を検査する。
fn opened(response: Response, fds: Vec<OwnedFd>) -> Result<Vec<[f32; 2]>, Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Opened { pages } => {
            if pages.is_empty() {
                return Err(Failure::Empty);
            }
            if pages.len() > MAX_PAGES
                || pages
                    .iter()
                    .flatten()
                    .any(|value| !PAGE_SIDE.contains(value))
            {
                return Err(Failure::Corrupt);
            }
            Ok(pages)
        }
        Response::Failed(refused) => Err(refused.into()),
        _ => Err(Failure::Corrupt),
    }
}

/// 調べる要求の応答を検査する（1辺の範囲、modeの展開上限、指定寸法の描き直しは要求と同じ寸法）。
fn measured(response: Response, fds: Vec<OwnedFd>, mode: Mode) -> Result<Measured, Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Measured {
            width,
            height,
            scale,
            vector,
            limited,
        } => {
            let size = Measured {
                width,
                height,
                scale,
                vector,
                limited,
            };
            let sized = match mode {
                Mode::Size {
                    width: w,
                    height: h,
                } => w == width && h == height,
                _ => true,
            };
            if width == 0
                || height == 0
                || width > MAX_SIDE
                || height > MAX_SIDE
                || size.bytes() > mode.limit().max(4)
                || !sized
                || !scale.is_finite()
                || scale <= 0.
            {
                return Err(Failure::Page);
            }
            Ok(size)
        }
        Response::Failed(refused) => Err(refused.into()),
        _ => Err(Failure::Corrupt),
    }
}

/// 書かせる要求の応答を検査する（書いた寸法が、検査した寸法と同じ）。
fn written(response: Response, fds: Vec<OwnedFd>, size: &Measured) -> Result<(), Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Rendered { width, height } if width == size.width && height == size.height => {
            Ok(())
        }
        Response::Rendered { .. } => Err(Failure::Page),
        Response::Failed(refused) => Err(refused.into()),
        _ => Err(Failure::Corrupt),
    }
}

/// 本体のホームディレクトリーの候補（`$HOME` とパスワードデータベースの `pw_dir`。同じなら1つ）。
/// 補助プロセスの中ではNSSのモジュール（スレッドやデーモンへのソケットを残しうる）を呼ばないよう、
/// 本体で求める。
fn homes() -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .into_iter()
        .chain(password_home())
        .collect();
    homes.dedup();
    homes
}

/// パスワードデータベースにある、自分のホームディレクトリー。
fn password_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0u8; 4096];
    loop {
        // SAFETY: 全フィールドを0にしたpasswdは有効な初期値。
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: entryとbufferはこの呼び出しの間有効で、bufferの長さを渡す。
        let result = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if result == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if result != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: pw_dirはbufferの中のNUL終端の文字列。
        let directory = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
        let directory = std::ffi::OsStr::from_bytes(directory.to_bytes());
        return (!directory.is_empty()).then(|| PathBuf::from(directory));
    }
}

/// 経路の一覧を環境変数の値にする。各経路のバイト列を16進数で書き、`,` で区切る（経路にどの
/// バイトが含まれても区切りと混ざらない）。
fn encode_paths(paths: &[PathBuf]) -> String {
    use std::os::unix::ffi::OsStrExt;
    paths
        .iter()
        .map(|path| {
            path.as_os_str()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// [`encode_paths`] の逆。空なら空の一覧、形が違えばNone。
fn decode_paths(text: &str) -> Option<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    if text.is_empty() {
        return Some(Vec::new());
    }
    text.split(',')
        .map(|part| {
            if part.is_empty() || part.len() % 2 != 0 || !part.is_ascii() {
                return None;
            }
            let bytes = (0..part.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&part[at..at + 2], 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
        })
        .collect()
}

/// PDFiumの共有ライブラリー。環境変数（絶対パスのみ）、なければ実行ファイルから見た
/// `../lib/libpdfium.so`（AppImageと通常のインストール配置）。作業ディレクトリは探さない。
fn library() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(LIBRARY_ENV) {
        let path = PathBuf::from(path);
        return path.is_absolute().then_some(path);
    }
    let executable = std::env::current_exe().ok()?;
    let candidate = executable.parent()?.join("../lib/libpdfium.so");
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
mod tests;
