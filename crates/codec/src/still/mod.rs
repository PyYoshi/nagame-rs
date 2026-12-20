//! 静止画の補助プロセス（`--helper still`）と、本体が使うクライアント。形式の判定・寸法・復号
//! （GIFは先頭フレーム）を補助プロセスで行い、本体は検査した形式名・寸法と、BGRAの画素だけを
//! 受け取る。画素は本体が作る転送バッファーで、収まらない画像は帯に分けて運ぶ。
//! 設計はdocs/decode-isolation.mdを参照。
//!
//! 1件の仕事はレーンの中の会話で、次の順に行う（拡張子のないファイルを一覧に載せるかを決める
//! **見分ける**（`Request::Identify`。[`Client::identify`]）は、それだけで1件の仕事）。
//!
//! 1. **調べる**（[`Request::Probe`]。ファイルの記述子を付ける）: 補助プロセスは形式を判定して
//!    ヘッダーを読み、形式名と、向きを反映した寸法を返す。記述子は読んだら閉じる。寸法だけが要る
//!    呼び出し（[`Client::probe`]）はここで終わる。
//! 2. **本体が検査する**: 幅と高さが1以上16,384以下、幅×高さ×4が展開上限以下。外れたら復号させずに
//!    「寸法が不正」「上限」にする。
//! 3. **書かせる**（[`Request::Decode`]。最初の帯には同じファイルの記述子をもう一度付ける）:
//!    補助プロセスは最初の帯で復号し、寸法が調べたときと違えば書かずに「壊れている」を返す。
//!    記述子は復号が済んだら閉じ、2帯目以降は持っている出力だけを使う（補助プロセスは入力の
//!    ファイルを要求をまたいで持たない。待機中に止められた補助プロセスが利用者のファイルを開いた
//!    ままにしない）。RGBAからBGRAへの並べ替えは、転送バッファーへ写すときに行う。

mod helper;
#[cfg(test)]
mod tests;

pub use crate::decode::Content;
use crate::{
    Failure,
    client::{RoleClient, no_descriptors},
    decode::Refused,
};
pub(crate) use helper::rules as helper_rules;
pub use helper::run as run_helper;
use nagame_helper::{Band, Class, Exchange, Inherit, Launch, Protocol, Settings, printable};
use serde::{Deserialize, Serialize};
use std::{
    os::fd::OwnedFd,
    path::Path,
    time::{Duration, Instant},
};

/// 補助プロセスの役割の名前（`--helper still`）。
pub const ROLE: &str = "still";
/// 1辺の上限（GPUIのテクスチャの上限）。
pub const MAX_SIDE: u32 = crate::decode::MAX_SIDE;
/// libheifのタイルの並列度の上限（libheifの既定の4）。CPUの数まで上げるとスレッドが数百本になり、
/// スレッドの数の上限と `RLIMIT_DATA` の式（スレッドのスタックを数える）の根拠が変わるので、上げない。
const MAX_TILES: usize = 4;
/// 本体の環境から静止画の補助プロセスへ写す変数（基盤の共通の表に足す）。`LIBHEIF_PLUGIN_PATH` は、
/// 配布物（AppImage）の `AppRun` が同梱のlibheifのプラグインを指すために設定する（なければlibheifは
/// 組み込みの場所を探し、ホストのプラグインを読み込むか、AVIF・HEICを復号できない）。
pub(crate) const INHERITED: Inherit = Inherit {
    always: &["LIBHEIF_PLUGIN_PATH"],
    profiling: &[],
};
/// [`Client::new`] が受け付ける並列度Pの上限（安全のための値）。本体はPを32までに抑えて渡す
/// （`RLIMIT_DATA` の余裕から。src/still.rsの `MAX_PARALLELISM`）。
const MAX_PARALLELISM: usize = 256;
/// 補助プロセスの起動の制限時間。
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// 「調べる」の制限時間。
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// 書かせる仕事の制限時間は、これに展開後の大きさ [`BYTES_PER_SECOND`] ごとに1秒を足す（大きい画像は
/// 正当に時間が掛かる。8000×6000のHEICで3.5秒）。会話の最初の要求を送った時点から数える
/// （補助プロセスの起動を含まない）。
const DECODE_TIMEOUT: Duration = Duration::from_secs(20);
const BYTES_PER_SECOND: u64 = 4 << 20;
/// 止めた補助プロセスの終了を確かめるまで待つ時間。過ぎたら転送バッファーを作り直す。
const REAP_TIMEOUT: Duration = Duration::from_millis(100);
/// 仕事の後、次の要求が来ないまま補助プロセスを止める（SIGSTOP）までの時間と、止めている間に
/// 止まったままであることを確かめる間隔。
const IDLE_AFTER: Duration = Duration::from_millis(100);
const WATCH: Duration = Duration::from_secs(1);
/// 待つ人がいなくなった仕事と、上位の仕事を待たせている先読みを止めるまでの時間（起動し直しの
/// 約19 msの5倍。これより短い処理は終わるのを待つほうが速い）。
const ABANDON_AFTER: Duration = Duration::from_millis(100);
/// 同じファイルでこの回数だけ異常終了（時間切れ）したら、再試行しない。
const CRASH_LIMIT: u8 = 2;
/// 応答を待つ間に、新しい要求と中止を確かめる間隔。
const POLL: Duration = Duration::from_millis(50);
/// 呼び出し側が中止を確かめる間隔。
const CANCEL_CHECK: Duration = Duration::from_millis(10);
/// 応答の長さの上限（エラーの詳細の文を含む）。
const SMALL_MESSAGE: usize = 4096;
/// 形式名の長さの上限（文字）。
const FORMAT_CHARS: usize = 32;
/// 拡張子の手がかりの長さの上限（バイト）。
const HINT_BYTES: usize = 16;
/// 補助プロセスのRLIMIT_DATAの、展開上限に対する倍率と足す量。4Kの画像を `RLIMIT_DATA` で測った
/// 復号に要る量の最大は展開後の3.9倍（出力の `Vec` とlibheifの初期化を含む）。足す量は、
/// ライブラリー・スレッドのスタック・アロケーターが返していない分。
const DATA_FACTOR: u64 = 4;
const DATA_EXTRA: u64 = 256 << 20;

/// 展開上限limitで復号する仕事の、補助プロセスのRLIMIT_DATA（アニメーションの役割も同じ式）。
pub(crate) fn data_limit(limit: u64) -> u64 {
    limit.saturating_mul(DATA_FACTOR).saturating_add(DATA_EXTRA)
}

/// 並列度Pのときのlibheifのタイルの並列度T（min(P, 4)。libheifの既定の並列度を超えない）。
fn tiles(parallelism: usize) -> usize {
    parallelism.clamp(1, MAX_TILES)
}

/// 並列度Pの補助プロセスに許すスレッドの数。補助プロセスは準備の初めにCPUのアフィニティをP個に
/// 絞る（`nagame_helper::Launch::parallelism`）ので、JPEG XLの並列実行の本数W、AV1のデコーダー
/// （dav1d）がアフィニティの数から自分で決めるスレッドの数D、libheifのタイルの並列度Tは、W＝D＝P、
/// T＝min(P, 4)。式は 1＋max(W, T×(D＋1))＋8。本体がPを32までに抑えるので最大141本（この関数は
/// [`MAX_PARALLELISM`] の256まで受け付け、そのときは1,037本）。
///
/// 補助プロセスの外から `/proc/PID/status` で数えた最大（2026-12-10、Ryzen 16スレッド、3840×2160の
/// 合成画像。待機に入って止めた後は、どの形式も1本＝仕事の後に残るスレッドはない）:
/// - PNG・JPEG・WebP・TIFF・GIF・ICO・ICNS: 1本（Pによらない）
/// - JPEG XL: W本（自前の並列実行。仕事ごとに起こして待ち合わせる）
/// - HEIC（libde265。タイルごとにワーカー1本）: 単一の画像は2本、4×4のグリッドは1＋T×2
/// - AVIF（dav1d）: 単一の画像は1＋D（D＝16で17本）、4×4のグリッドは1＋T×(D＋1)（69本）
///
/// 上限の検査は仲介スレッドの抜き取り（50 msごと）なので、正当な復号が上限を超えないことは、この
/// 式が実測の最大を覆うことで保証する。
fn max_threads(parallelism: usize) -> usize {
    let tiles = tiles(parallelism);
    parallelism
        .max(tiles.saturating_mul(parallelism + 1))
        .saturating_add(1 + THREAD_MARGIN)
}

/// スレッドの数の上限に足す余裕。
const THREAD_MARGIN: usize = 8;

/// 静止画のレーンの設定値。
fn settings(data_limit: u64, transfer_limit: u64, parallelism: usize) -> Settings {
    Settings {
        start_timeout: START_TIMEOUT,
        reap_timeout: REAP_TIMEOUT,
        idle_after: IDLE_AFTER,
        watch: WATCH,
        abandon_after: ABANDON_AFTER,
        preempt_prefetch: true,
        max_threads: Some(max_threads(parallelism)),
        poll: POLL,
        cancel_check: CANCEL_CHECK,
        crash_limit: CRASH_LIMIT,
        data_limit,
        transfer_limit,
    }
}

/// 補助プロセスへの要求。ハンドルを含まない平文のデータで、ファイルは記述子で渡す。hintは
/// 拡張子（小文字）で、中身から形式を判定できないときの手がかり。limitは展開上限（バイト）。
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Request {
    /// 形式と、向きを反映した寸法を調べる（ファイルの記述子を付ける）。
    Probe { limit: u64, hint: String },
    /// 拡張子を使わず、先頭のバイト列だけで、対応形式の画像か、PDFか、どちらでもないかを見分ける
    /// （ファイルの記述子を付ける。寸法も画素も読まない）。
    Identify,
    /// width×heightのBGRAに復号した出力の、帯bandを転送バッファーの先頭へ書く。`offset` が0の帯は
    /// ファイルの記述子と転送バッファーの記述子を付け（この順）、そこで復号する。続きの帯は転送
    /// バッファーの記述子だけを付け、復号した出力から写す（[`Band`]）。
    Decode {
        limit: u64,
        hint: String,
        width: u32,
        height: u32,
        band: Band,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    /// 見分けた結果。
    Identified(Content),
    /// 形式名と、向きを反映した寸法。
    Probed {
        format: String,
        width: u32,
        height: u32,
    },
    /// 転送バッファーへ帯を書いた出力の寸法と、補助プロセスが測った復号の時間（マイクロ秒。
    /// 復号した最初の帯だけ。本体は信頼せず、計測のログにだけ使う）。
    Decoded {
        width: u32,
        height: u32,
        micros: u64,
    },
    Failed(Refused),
}

/// 静止画の役割のやり取り。
struct Still;
impl Protocol for Still {
    type Request = Request;
    type Response = Response;
}

/// 調べた形式と寸法（検査済み）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probed {
    /// 情報画面に出す形式名（長さを切り詰め、表示できない文字を除いたもの）。
    pub format: String,
    /// 向き（EXIF・HEIFの回転）を反映した幅と高さ。利用者の回転は含まない。
    pub width: u32,
    pub height: u32,
}
impl Probed {
    /// GIF（中身から判定したもの。判定できなければ拡張子による）。本体はアニメーションとして
    /// 再生する。補助プロセスの申告なので、GIFでないファイルがGIFとして扱われても、GIFの
    /// デコーダーが読めずにエラーになるだけ（拡張子が `.gif` のファイルと同じ）。
    pub fn is_gif(&self) -> bool {
        self.format == crate::decode::GIF
    }
}

/// 復号した画像。
pub struct Decoded {
    /// 情報画面に出す形式名。
    pub format: String,
    /// 向きを反映した画素。中身はBGRA（型名はRGBA）。
    pub pixels: image::RgbaImage,
    /// 補助プロセスが測った復号そのものの時間（マイクロ秒）。補助プロセスの申告で、本体は信頼
    /// しない（`decode-bench` と `NAGAME_PROFILE` のログにだけ使う）。
    pub micros: u64,
}

impl Decoded {
    /// GIFの先頭フレーム（[`Probed::is_gif`] と同じ判定）。
    pub fn is_gif(&self) -> bool {
        self.format == crate::decode::GIF
    }
}

/// 静止画の補助プロセスのクライアント。1本の仲介スレッド（レーン）と、最大1つの補助プロセスを
/// 持つ。レーンは最初の要求で作る。破棄すると補助プロセスを止める。
pub struct Client {
    launch: Launch,
    /// 「調べる」の制限時間と、書かせる仕事の制限時間の基本（テストで短くする）。
    probe_timeout: Duration,
    decode_timeout: Duration,
    role: RoleClient<Still>,
}

impl Client {
    /// launchで起動する補助プロセスを使う。limitは逼迫していないときの展開上限（バイト）で、
    /// 補助プロセスのメモリー上限（RLIMIT_DATAのハードリミット）を「limit×4＋256 MiB」にする
    /// （要求ごとのソフトリミットは、その要求の展開上限から同じ式で決める）。transfer_limitは
    /// 転送バッファーの大きさ（保持の上限。[`Client::set_transfer_limit`]）。parallelismは並列度P
    /// （1〜256に収める。本体は32以下を渡す）で、必ず補助プロセスへ渡し（静止画の役割は、渡されな
    /// ければ起動しない）、スレッドの数の上限もここから決める。
    pub fn new(launch: Launch, limit: u64, transfer_limit: u64, parallelism: usize) -> Self {
        let threads = parallelism.clamp(1, MAX_PARALLELISM);
        Self {
            launch: launch.parallelism(threads).inherit(INHERITED),
            probe_timeout: PROBE_TIMEOUT,
            decode_timeout: DECODE_TIMEOUT,
            // 静止画の役割は、準備できないと答えない（答えたら起動の失敗として扱う）。
            role: RoleClient::new(
                ROLE,
                settings(data_limit(limit), transfer_limit, threads),
                Failure::Startup,
            ),
        }
    }

    /// pathの形式と、向きを反映した寸法を調べる（画素は展開しない）。limitは展開上限（バイト。
    /// 補助プロセスのメモリー上限に使う）。cancelledがtrueになったら待つのをやめる。
    pub fn probe(
        &self,
        path: &Path,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Probed, Failure> {
        let hint = hint(path);
        let timeout = self.probe_timeout;
        self.call(path, class, cancelled, move |exchange| {
            exchange.set_data_limit(data_limit(limit));
            probe(exchange, hint, limit, timeout)
        })
    }

    /// pathの中身を、拡張子を使わずに先頭のバイト列だけで見分ける（対応形式の画像・PDF・どちらでも
    /// ない）。拡張子のないファイルを一覧に載せるか・PDFとして開くかを決めるのに使う。展開しないので
    /// メモリー上限のソフトリミットは下げない（仕事の最初の要求でハードリミットに戻る。下げると、前の
    /// 復号で確保したメモリーを抱えた補助プロセスが落ちうる）。cancelledがtrueになったら待つのを
    /// やめる。
    pub fn identify(
        &self,
        path: &Path,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Content, Failure> {
        let timeout = self.probe_timeout;
        self.call(path, class, cancelled, move |exchange| {
            let (response, fds) = exchange.call(&Request::Identify, timeout, SMALL_MESSAGE)?;
            identified(response, fds)
        })
    }

    /// pathを、向きを反映したBGRAへ復号する（GIFは先頭フレーム）。limitは展開上限（バイト）で、
    /// 展開後の大きさがこれを超える画像は復号させずに上限のエラーにする。cancelledがtrueになったら
    /// 待つのをやめる。
    pub fn decode(
        &self,
        path: &Path,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Decoded, Failure> {
        self.decode_unless(path, limit, class, cancelled, |_| false)
            .map(|decoded| decoded.unwrap_or_else(|_| unreachable!("never skipped")))
    }

    /// [`Client::decode`] と同じだが、調べた結果でskipがtrueなら復号させずにErr(調べた結果)を
    /// 返す（同じ仕事の中で決めるので、調べる要求は1回。GIFをアニメーションとして開くときに使う）。
    pub fn decode_unless(
        &self,
        path: &Path,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
        skip: fn(&Probed) -> bool,
    ) -> Result<Result<Decoded, Probed>, Failure> {
        let hint = hint(path);
        let (probe_timeout, decode_timeout) = (self.probe_timeout, self.decode_timeout);
        self.call(path, class, cancelled, move |exchange| {
            exchange.set_data_limit(data_limit(limit));
            let probed = probe(exchange, hint.clone(), limit, probe_timeout)?;
            if skip(&probed) {
                return Ok(Err(probed));
            }
            // 補助プロセスは調べた後にファイルを閉じたので、最初の帯にもう一度付ける。
            exchange.attach_input();
            write(exchange, probed, hint, limit, decode_timeout).map(Ok)
        })
    }

    /// 別の仕事で調べた結果（probed）の寸法で、pathを書かせる（この仕事では調べ直さない）。返る
    /// 画像の寸法は必ずprobedと同じ: 本体はその大きさだけを読み、補助プロセスは復号した寸法が
    /// 要求と違えば書かずに「壊れている」を返す（調べてから書かせるまでにファイルが変わった場合）。
    /// 調べた寸法で予算を決めてから読む呼び出し（比較の組）に使う。
    pub fn decode_probed(
        &self,
        path: &Path,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
        probed: &Probed,
    ) -> Result<Decoded, Failure> {
        let hint = hint(path);
        let decode_timeout = self.decode_timeout;
        let probed = probed.clone();
        self.call(path, class, cancelled, move |exchange| {
            exchange.set_data_limit(data_limit(limit));
            write(exchange, probed, hint, limit, decode_timeout)
        })
    }

    /// 仕事を待たずに補助プロセスを起動しておく（libheifの読み込みを最初の画像から隠す）。
    /// 起動できなくても何もしない（最初の仕事で起動し直し、そこで起動の失敗として返る）。
    pub fn start(&self) {
        self.role.start(|| Ok(self.launch.clone()));
    }

    /// 逼迫していないときの展開上限（バイト）を変える（設定でメモリーの予算を変えたとき）。
    /// 補助プロセスのメモリー上限（RLIMIT_DATAのハードリミット）が「limit×4＋256 MiB」で変われば、
    /// 処理中の仕事の後に補助プロセスを止める（次の仕事で起動し直す）。
    pub fn set_limit(&self, limit: u64) {
        self.role.set_data_limit(data_limit(limit));
    }

    /// 転送バッファーの大きさ（保持の上限。バイト）を変える。これを超える画像は帯に分けて運ぶ。
    /// 保持しているバッファーより小さくなれば、処理中の仕事の後にバッファーを手放して補助プロセスを
    /// 止める（次の仕事で起動し直す）。
    pub fn set_transfer_limit(&self, bytes: u64) {
        self.role.set_transfer_limit(bytes);
    }

    /// 転送バッファーのうち、実際に確保されているページの量（バイト。バッファーがなければ0）。
    /// 本体の画像以外の保持量として数える。
    pub fn transfer_bytes(&self) -> u64 {
        self.role.transfer_bytes()
    }

    /// メモリー逼迫への対応。転送バッファーを手放し、補助プロセスを止める（次の要求で起動し直す）。
    pub fn trim(&self) {
        self.role.trim();
    }

    /// target（[`crate::Target::of`]）で記録した異常終了・時間切れと、補助プロセスを起動できな
    /// かったことを消し、もう一度試せるようにする（F5）。
    pub fn forget(&self, target: &crate::Target) {
        self.role.forget(target);
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。NAGAME_PROFILEのログ用。
    pub fn helper_rss(&self) -> u64 {
        self.role.helper_rss()
    }

    /// pathを対象にした仕事を頼む（[`RoleClient::call`]）。
    fn call<T: Send + 'static>(
        &self,
        path: &Path,
        class: Class,
        cancelled: impl Fn() -> bool,
        work: impl FnOnce(&mut Exchange<'_, Still>) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        self.role.call(
            path,
            None,
            class,
            cancelled,
            || Ok(self.launch.clone()),
            work,
        )
    }
}

/// 拡張子の手がかり（小文字）。ASCIIでない、または長すぎる拡張子は空にする。
fn hint(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| extension.is_ascii() && extension.len() <= HINT_BYTES)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

/// 調べた結果（probed）の寸法で書かせて受け取る。probedは呼び出し側が作れる値なので、ここで1辺の
/// 範囲（[`check_sides`]）と展開上限（幅×高さ×4がlimit以下）を検査し直し、外れていれば補助
/// プロセスへ何も送らずに失敗する。仕事の最初の帯にはファイルが付いている（付け直すのは呼び出し側）。
fn write(
    exchange: &mut Exchange<'_, Still>,
    probed: Probed,
    hint: String,
    limit: u64,
    decode_timeout: Duration,
) -> Result<Decoded, Failure> {
    check_sides(probed.width, probed.height)?;
    let bytes = u64::from(probed.width) * u64::from(probed.height) * 4;
    if bytes > limit {
        return Err(Failure::Limit(limit));
    }
    let deadline = exchange.started().unwrap_or_else(Instant::now)
        + decode_timeout
        + Duration::from_secs(bytes / BYTES_PER_SECOND);
    let (width, height) = (probed.width, probed.height);
    let mut micros = 0;
    // 補助プロセスが何を書いても、読むのは検査した大きさだけ。
    let pixels = exchange.receive(
        bytes,
        deadline,
        SMALL_MESSAGE,
        |band| Request::Decode {
            limit,
            hint: hint.clone(),
            width,
            height,
            band,
        },
        |response, fds| decoded(response, fds, [width, height], limit, &mut micros),
    )?;
    let pixels = image::RgbaImage::from_raw(width, height, pixels).ok_or(Failure::Io)?;
    Ok(Decoded {
        format: probed.format,
        pixels,
        micros,
    })
}

/// 調べる会話。形式と寸法を調べ、1辺の範囲を検査する（展開上限との比較は、復号するときだけ）。
fn probe(
    exchange: &mut Exchange<'_, Still>,
    hint: String,
    limit: u64,
    timeout: Duration,
) -> Result<Probed, Failure> {
    let (response, fds) = exchange.call(&Request::Probe { limit, hint }, timeout, SMALL_MESSAGE)?;
    probed(response, fds, limit)
}

/// 補助プロセスが名乗った失敗。limitは要求の展開上限。
pub(crate) fn refused(refused: Refused, limit: u64) -> Failure {
    match refused {
        Refused::Io => Failure::Io,
        Refused::Corrupt(detail) => Failure::Corrupt(Some(printable(&detail))),
        Refused::Limit => Failure::Limit(limit),
        Refused::Large => Failure::Oversize,
        Refused::Size => Failure::Size,
        Refused::Empty => Failure::Empty,
    }
}

/// 寸法が1以上 [`MAX_SIDE`] 以下であることを確かめる。
pub(crate) fn check_sides(width: u32, height: u32) -> Result<(), Failure> {
    if width == 0 || height == 0 {
        Err(Failure::Size)
    } else if width > MAX_SIDE || height > MAX_SIDE {
        Err(Failure::Oversize)
    } else {
        Ok(())
    }
}

/// 調べる要求の応答を検査する（1辺の範囲。形式名は切り詰めて、表示できない文字を除く）。
fn probed(response: Response, fds: Vec<OwnedFd>, limit: u64) -> Result<Probed, Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Probed {
            format,
            width,
            height,
        } => {
            check_sides(width, height)?;
            Ok(Probed {
                format: printable(&format).chars().take(FORMAT_CHARS).collect(),
                width,
                height,
            })
        }
        Response::Failed(failure) => Err(refused(failure, limit)),
        Response::Decoded { .. } | Response::Identified(_) => Err(Failure::Corrupt(None)),
    }
}

/// 見分ける要求の応答を検査する。
fn identified(response: Response, fds: Vec<OwnedFd>) -> Result<Content, Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Identified(content) => Ok(content),
        Response::Failed(Refused::Io) => Err(Failure::Io),
        // 先頭を読んで比べるだけなので、読めない以外の失敗は名乗れない。
        _ => Err(Failure::Corrupt(None)),
    }
}

/// 書かせる要求の応答を検査する（書いた寸法が、検査した寸法と同じ）。補助プロセスが測った復号の
/// 時間をmicrosへ足す。
fn decoded(
    response: Response,
    fds: Vec<OwnedFd>,
    size: [u32; 2],
    limit: u64,
    micros: &mut u64,
) -> Result<(), Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Decoded {
            width,
            height,
            micros: spent,
        } if [width, height] == size => {
            *micros = micros.saturating_add(spent);
            Ok(())
        }
        Response::Failed(failure) => Err(refused(failure, limit)),
        _ => Err(Failure::Corrupt(None)),
    }
}
