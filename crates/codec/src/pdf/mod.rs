//! PDFのページを描く補助プロセスと、本体が使うクライアント。
//! PDFiumは補助プロセス（`nagame --helper pdf`）だけがロードする。本体はページ数・寸法と、
//! 描いたBGRAの画素だけを受け取る。設計と選定理由はdocs/pdf-support.mdを参照。

mod fonts;
mod helper;
#[cfg(any(test, feature = "synthetic"))]
pub mod synthetic;

pub use helper::run as run_helper;
pub use nagame_helper::Class;
use nagame_helper::{Error, Identity, Lane, Launch, Protocol, Settings};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::{fd::OwnedFd, unix::fs::FileExt},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

/// 文字・図形を含むページの基準解像度（DPI）。
pub const BASE_DPI: f32 = 150.;
/// 1辺の上限（GPUIのテクスチャと既存の画像の上限に揃える）。
pub const MAX_SIDE: u32 = 16384;
/// 補助プロセスの役割の名前（`--helper pdf`）。
pub const ROLE: &str = "pdf";
/// PDFiumの共有ライブラリーの絶対パス。開発時は.cargo/config.tomlが設定する。
const LIBRARY_ENV: &str = "NAGAME_PDFIUM_LIBRARY";
/// 補助プロセスの起動と1件の処理の制限時間。超えたら停止させて起動し直す。
const START_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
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

/// PDFのレーンの設定値。data_limitは補助プロセスのメモリー上限（RLIMIT_DATA。バイト）。
fn settings(data_limit: u64) -> Settings {
    Settings {
        start_timeout: START_TIMEOUT,
        trim_timeout: REQUEST_TIMEOUT,
        abandon_after: ABANDON_AFTER,
        poll: POLL,
        cancel_check: CANCEL_CHECK,
        crash_limit: CRASH_LIMIT,
        data_limit,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// PDFiumが見つからない、または読み込めない。
    Library,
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
            Error::Crashed => Self::Crashed,
            Error::Timeout => Self::Timeout,
            Error::Cancelled => Self::Cancelled,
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
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Request {
    Open,
    Render {
        page: u32,
        mode: Mode,
    },
    /// 開いている文書を閉じる。
    Trim,
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    /// 起動してPDFiumを読み込めた。
    Ready,
    /// ページごとの論理寸法（pt。回転とCropBoxを反映）。
    Opened {
        pages: Vec<[f32; 2]>,
    },
    /// 画素は付けたmemfdにある（幅×4バイトの行が高さ分）。
    Rendered {
        width: u32,
        height: u32,
        scale: f32,
        vector: bool,
        limited: bool,
    },
    Trimmed,
    Failed(Failure),
}

/// PDFの役割のやり取り。
struct Pdf;
impl Protocol for Pdf {
    type Request = Request;
    type Response = Response;
    fn ready(response: &Response) -> bool {
        matches!(response, Response::Ready)
    }
    fn trim() -> Request {
        Request::Trim
    }
    fn trimmed(response: &Response) -> bool {
        matches!(response, Response::Trimmed)
    }
}

/// PDFの補助プロセスのクライアント。1本の仲介スレッド（レーン）と、最大1つの補助プロセスを持つ。
/// レーンはPDFiumが見つかった最初の要求で作る。破棄すると補助プロセスを止める。
pub struct Client {
    launch: Launch,
    settings: Settings,
    /// PDFiumの共有ライブラリーを探す。見つかるまで要求のたびに探す。
    locate: fn() -> Option<PathBuf>,
    lane: OnceLock<Lane<Pdf>>,
}
impl Client {
    /// launchで起動する補助プロセスを使う。data_limitは補助プロセスのメモリー上限
    /// （RLIMIT_DATA。バイト）で、本体がメモリーの量から決める。
    pub fn new(launch: Launch, data_limit: u64) -> Self {
        Self::with_locator(launch, data_limit, library)
    }

    fn with_locator(launch: Launch, data_limit: u64, locate: fn() -> Option<PathBuf>) -> Self {
        Self {
            launch,
            settings: settings(data_limit),
            locate,
            lane: OnceLock::new(),
        }
    }

    /// レーン。PDFiumが見つからなければ、補助プロセスを起動せずにLibraryにする（アプリの起動後に
    /// 入れたPDFiumも、次の要求で見つけられる）。見つかった後はそのライブラリーを使い続ける。
    fn lane(&self) -> Result<&Lane<Pdf>, Failure> {
        if let Some(lane) = self.lane.get() {
            return Ok(lane);
        }
        let library = (self.locate)().ok_or(Failure::Library)?;
        let launch = self.launch.clone().env(LIBRARY_ENV, library);
        Ok(self
            .lane
            .get_or_init(|| Lane::new("pdf", launch, self.settings)))
    }

    /// PDFを開き、ページごとの論理寸法を返す。一覧の解決（バックグラウンド）から呼ぶ。
    pub fn open(&self, path: &Path) -> Result<Vec<[f32; 2]>, Failure> {
        match self.call(path, Request::Open, Class::Open, || false)? {
            Reply::Opened(pages) => Ok(pages),
            _ => Err(Failure::Corrupt),
        }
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
        match self.call(path, Request::Render { page, mode }, class, cancelled)? {
            Reply::Rendered(rendered) => Ok(rendered),
            _ => Err(Failure::Corrupt),
        }
    }

    /// メモリー逼迫への対応。aggressiveでなければ開いている文書を閉じさせ、aggressiveなら
    /// 補助プロセスを停止させる（次の要求で起動し直す）。
    pub fn trim(&self, aggressive: bool) {
        if let Some(lane) = self.lane.get() {
            lane.trim(aggressive);
        }
    }

    /// pathの文書で記録した異常終了・時間切れを消し、もう一度試せるようにする（F5）。
    pub fn forget(&self, path: &Path) {
        if let Some(lane) = self.lane.get()
            && let Some(identity) = File::open(path).ok().as_ref().and_then(Identity::of)
        {
            lane.forget(identity);
        }
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。NAGAME_PROFILEのログ用。
    pub fn helper_rss(&self) -> u64 {
        self.lane.get().map_or(0, Lane::rss)
    }

    fn call(
        &self,
        path: &Path,
        request: Request,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Reply, Failure> {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        let file = File::open(path).map_err(|_| Failure::Io)?;
        let lane = self.lane()?;
        // 異常終了・時間切れは、ページ（開く要求は文書）ごとに記録する。
        let page = match request {
            Request::Render { page, .. } => Some(page),
            _ => None,
        };
        // 応答の検査（memfdの読み取りを含む）は、仲介スレッドが次の仕事の前に済ませる。
        // 検査で断った応答は、補助プロセスを止めず、失敗にも数えない（移行前と同じ）。
        lane.call(
            file,
            page,
            class,
            move |exchange| {
                let (response, fds) = exchange.call(&request, &[], REQUEST_TIMEOUT)?;
                decode(response, fds, &request)
            },
            cancelled,
        )?
    }
}

enum Reply {
    Opened(Vec<[f32; 2]>),
    Rendered(Rendered),
}

/// 補助プロセスの応答を検査して、本体の値にする。補助プロセスは信頼しない
/// （PDFiumの脆弱性で乗っ取られた場合も、本体に過大な確保をさせない）。
fn decode(response: Response, fds: Vec<OwnedFd>, request: &Request) -> Result<Reply, Failure> {
    match (response, request) {
        (Response::Opened { pages }, Request::Open) => {
            if pages.is_empty() {
                return Err(Failure::Empty);
            }
            if pages.len() > MAX_PAGES
                || pages
                    .iter()
                    .flatten()
                    .any(|value| !value.is_finite() || *value <= 0.)
            {
                return Err(Failure::Corrupt);
            }
            Ok(Reply::Opened(pages))
        }
        (
            Response::Rendered {
                width,
                height,
                scale,
                vector,
                limited,
            },
            Request::Render { mode, .. },
        ) => {
            let bytes = u64::from(width) * u64::from(height) * 4;
            let sized = match *mode {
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
                || bytes > mode.limit().max(4)
                || !sized
                || !scale.is_finite()
                || scale <= 0.
            {
                return Err(Failure::Page);
            }
            let memory = File::from(fds.into_iter().next().ok_or(Failure::Page)?);
            if memory.metadata().map_err(|_| Failure::Page)?.len() < bytes {
                return Err(Failure::Page);
            }
            let mut pixels = vec![0; bytes as usize];
            memory
                .read_exact_at(&mut pixels, 0)
                .map_err(|_| Failure::Page)?;
            let pixels = image::RgbaImage::from_raw(width, height, pixels).ok_or(Failure::Page)?;
            Ok(Reply::Rendered(Rendered {
                pixels,
                scale,
                vector,
                limited,
            }))
        }
        (Response::Failed(failure), _) => Err(failure),
        _ => Err(Failure::Corrupt),
    }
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
