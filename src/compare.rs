//! 画像比較モードの組（基準・現在・差分画像）、命名規則からの相方の検出、組の読み込み、
//! 比較中の状態（`Session`）。検出はファイルの一覧だけを見て、画像を開かない。
//! 設計と規則の出所はdocs/compare.mdを参照。

use crate::i18n::tr;
use crate::model::{Viewport, extensionless, supported};
use crate::{diff, memory, pdf, resample, still};
use gpui::{ImageId, RenderImage};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 組の中での画像の役割。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 基準（VRTの期待値）。
    Baseline,
    /// 現在（VRTの実際の画面）。
    Current,
    /// VRTツールが出力した差分画像。
    Diff,
}

impl Role {
    pub fn label(self) -> String {
        match self {
            Self::Baseline => tr!("compare-baseline"),
            Self::Current => tr!("compare-current"),
            Self::Diff => tr!("compare-diff-image"),
        }
    }
}

/// 役割を表す語。先頭ほど優先する。Playwrightは `-expected` `-actual` `-diff` `-previous`、
/// reg-cliは `expected` `actual` `diff` のディレクトリーを使う。
const WORDS: [(Role, &[&str]); 3] = [
    (
        Role::Baseline,
        &[
            "expected",
            "baseline",
            "reference",
            "golden",
            "before",
            "previous",
        ],
    ),
    (Role::Current, &["actual", "received", "current", "after"]),
    (Role::Diff, &["diff"]),
];

/// ファイル名の本体と役割の語の間に置く区切り。
const SEPARATORS: [char; 3] = ['-', '_', '.'];

/// 役割の語を探してさかのぼるディレクトリーの段数。
const DEPTH: usize = 4;

/// 比較する組のパス。
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub baseline: PathBuf,
    pub current: PathBuf,
    pub diff: Option<PathBuf>,
}

/// 語が表す役割と、その役割の中での優先順位（大文字小文字は区別しない）。
fn role_of_word(word: &str) -> Option<(Role, usize)> {
    let word = word.to_ascii_lowercase();
    WORDS.iter().find_map(|(role, words)| {
        words
            .iter()
            .position(|w| *w == word)
            .map(|rank| (*role, rank))
    })
}

/// `名前-actual` のような、役割の語で終わるファイル名の本体。
struct Name<'a> {
    prefix: &'a str,
    separator: char,
    role: Role,
    rank: usize,
}

fn parse(stem: &str) -> Option<Name<'_>> {
    let (index, separator) = stem
        .char_indices()
        .rev()
        .find(|(_, c)| SEPARATORS.contains(c))?;
    let (role, rank) = role_of_word(&stem[index + separator.len_utf8()..])?;
    let prefix = &stem[..index];
    (!prefix.is_empty()).then_some(Name {
        prefix,
        separator,
        role,
        rank,
    })
}

/// 役割ごとの相方の候補。小さいキーを優先する（同じ拡張子、語の優先順位、パスの順）。
#[derive(Default)]
struct Found([Option<(bool, usize, PathBuf)>; 3]);

impl Found {
    fn offer(&mut self, role: Role, other_extension: bool, rank: usize, path: PathBuf) {
        let slot = &mut self.0[role as usize];
        let key = (other_extension, rank, path);
        if slot.as_ref().is_none_or(|best| key < *best) {
            *slot = Some(key);
        }
    }

    /// 開いている画像を含めて、基準と現在がそろえば組にする。
    fn pair(mut self, own: Role, path: &Path) -> Option<Pair> {
        let mut member = |role: Role| {
            if role == own {
                Some(path.to_path_buf())
            } else {
                self.0[role as usize].take().map(|(_, _, path)| path)
            }
        };
        Some(Pair {
            baseline: member(Role::Baseline)?,
            current: member(Role::Current)?,
            diff: member(Role::Diff),
        })
    }
}

/// ディレクトリーにある対応形式のファイル（`detect` に渡す一覧の実装）。
pub fn files(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| supported(path) && path.is_file())
        .collect()
}

/// 命名規則から、pathと組になる画像を探す。listはディレクトリーにある対応形式のファイルを返す。
/// 1. 同じディレクトリーの接尾辞違い（`名前-expected.png` と `名前-actual.png`）。
/// 2. 役割の語を名前に持つ祖先のディレクトリーを置き換えた、同じ相対パス
///    （`expected/a/b.png` と `actual/a/b.png`）。拡張子は違ってよい。
///
/// 基準と現在がそろわなければNone。
pub fn detect(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    if !supported(path) {
        return None;
    }
    by_suffix(path, list).or_else(|| by_directory(path, list))
}

fn by_suffix(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    let own = parse(path.file_stem()?.to_str()?)?;
    let mut found = Found::default();
    for sibling in list(path.parent()?) {
        let Some(name) = sibling.file_stem().and_then(|s| s.to_str()).and_then(parse) else {
            continue;
        };
        if name.prefix == own.prefix && name.separator == own.separator && name.role != own.role {
            let other_extension = sibling.extension() != path.extension();
            found.offer(name.role, other_extension, name.rank, sibling.clone());
        }
    }
    found.pair(own.role, path)
}

/// 語を、手本と同じ大文字小文字の書き方にしたもの（`Actual` に対して `Expected`）。
fn styled(word: &str, like: &str) -> String {
    let mut letters = like.chars().filter(|c| c.is_alphabetic());
    let first_upper = letters.next().is_some_and(char::is_uppercase);
    if first_upper && letters.all(char::is_uppercase) {
        word.to_uppercase()
    } else if first_upper {
        let mut styled = word.to_owned();
        styled[..1].make_ascii_uppercase();
        styled
    } else {
        word.to_owned()
    }
}

fn by_directory(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    let stem = path.file_stem()?;
    // 役割の語を持つディレクトリーから、ファイルのあるディレクトリーまでの相対パス。
    let mut relative = PathBuf::new();
    let mut directory = path.parent()?;
    for _ in 0..DEPTH {
        let name = directory.file_name()?.to_str()?;
        let root = directory.parent()?;
        if let Some((own, _)) = role_of_word(name) {
            let mut found = Found::default();
            for (role, words) in WORDS.iter().filter(|(role, _)| *role != own) {
                for (rank, word) in words.iter().enumerate() {
                    let other = root.join(styled(word, name)).join(&relative);
                    for candidate in list(&other) {
                        if candidate.file_stem() == Some(stem) {
                            let other_extension = candidate.extension() != path.extension();
                            found.offer(*role, other_extension, rank, candidate);
                        }
                    }
                }
            }
            if let Some(pair) = found.pair(own, path) {
                return Some(pair);
            }
        }
        relative = Path::new(directory.file_name()?).join(&relative);
        directory = root;
    }
    None
}

/// 名前（接尾辞、または祖先のディレクトリー）から分かる役割。
fn role_of(path: &Path) -> Option<Role> {
    let suffix = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(parse)
        .map(|name| name.role);
    suffix.or_else(|| {
        path.ancestors()
            .skip(1)
            .take(DEPTH)
            .filter_map(|directory| directory.file_name()?.to_str())
            .find_map(|name| role_of_word(name).map(|(role, _)| role))
    })
}

impl Pair {
    /// 利用者が指定した2〜3個のパスを組にする。名前から分かる役割を先に割り当て、残りのパスを
    /// 空いた役割へ基準・現在・差分画像の順に、指定の順で割り当てる。2個のときは差分画像の
    /// 名前も役割に使わない。同じ役割の名前が重なれば、すべて指定の順にする。ドロップの順は
    /// ファイルマネージャーが決めるので、名前を優先する。対応形式でないパスを含むならNone。
    pub fn from_paths(paths: &[PathBuf]) -> Option<Self> {
        if !(2..=3).contains(&paths.len()) || !paths.iter().all(|path| supported(path)) {
            return None;
        }
        // 役割（基準・現在・差分画像の順）ごとのパス。2個なら差分画像の役割は無い。
        let mut slots: Vec<Option<&PathBuf>> = vec![None; paths.len()];
        let mut rest = Vec::new();
        for path in paths {
            match role_of(path).map(|role| role as usize) {
                Some(slot) if slot < slots.len() => {
                    if slots[slot].replace(path).is_some() {
                        // 同じ役割の名前が重なった。
                        return Some(Self {
                            baseline: paths[0].clone(),
                            current: paths[1].clone(),
                            diff: paths.get(2).cloned(),
                        });
                    }
                }
                _ => rest.push(path),
            }
        }
        let mut rest = rest.into_iter();
        for slot in slots.iter_mut().filter(|slot| slot.is_none()) {
            *slot = rest.next();
        }
        Some(Self {
            baseline: slots[0]?.clone(),
            current: slots[1]?.clone(),
            diff: slots.get(2).copied().flatten().cloned(),
        })
    }

    /// 基準と現在を入れ替える。
    pub fn swapped(self) -> Self {
        Self {
            baseline: self.current,
            current: self.baseline,
            diff: self.diff,
        }
    }
}

/// 画像を開く操作のあとで、比較に入るか。
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// 入らない（F5・前後移動・フォルダ移動など、開いている一覧の中での移動）。
    None,
    /// 設定 `compare_on_open` が有効なら、開いた画像と組になる画像を探し、見つかれば入る。
    Detect,
    /// 利用者が指定した組で入る。
    Explicit(Pair),
}

/// 起動引数・ドロップしたパスの開き方（開くパスと、その後の比較）。2〜3個がすべて対応形式の
/// ファイル（PDF・フォルダを除く）なら、組の基準を開いて比較に入る。1個なら開いて組になる
/// 画像を探し、それ以外は1件目を開くだけにする。is_fileは通常のファイルかを調べる。
pub fn opening(paths: &[PathBuf], is_file: &dyn Fn(&Path) -> bool) -> Option<(PathBuf, Request)> {
    let first = paths.first()?;
    if paths.len() == 1 {
        return Some((first.clone(), Request::Detect));
    }
    // フォルダは、名前が対応形式に見えても組にしない。
    match Pair::from_paths(paths).filter(|_| paths.iter().all(|path| is_file(path))) {
        Some(pair) => Some((pair.baseline.clone(), Request::Explicit(pair))),
        None => Some((first.clone(), Request::None)),
    }
}

/// 比較の表示方法。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// 1枚ずつ切り替えて見せる。
    Toggle,
    /// 領域を等分して全メンバーを並べる。
    #[default]
    SideBySide,
    /// 境界線の左に基準、右に現在を見せる。
    Swipe,
    /// 基準の上に、現在を半透明で重ねる。
    Overlay,
    /// 薄い無彩色にした現在の上に、しきい値を超える差を色で示し、まとまりを枠で囲む。
    Difference,
}

impl Layout {
    /// Tabで切り替える順。
    pub const ALL: &'static [Self] = &[
        Self::Toggle,
        Self::SideBySide,
        Self::Swipe,
        Self::Overlay,
        Self::Difference,
    ];

    pub fn label(self) -> String {
        match self {
            Self::Toggle => tr!("compare-layout-toggle"),
            Self::SideBySide => tr!("compare-layout-side-by-side"),
            Self::Swipe => tr!("compare-layout-swipe"),
            Self::Overlay => tr!("compare-layout-overlay"),
            Self::Difference => tr!("compare-layout-difference"),
        }
    }

    /// 次（directionが負なら前）の表示方法。端では反対の端へ回る。
    pub fn next(self, direction: isize) -> Self {
        let count = Self::ALL.len() as isize;
        let index = Self::ALL.iter().position(|l| *l == self).unwrap_or(0) as isize;
        Self::ALL[(index + direction.signum()).rem_euclid(count) as usize]
    }
}

/// 組の1枚。
pub struct Member {
    pub role: Role,
    pub path: PathBuf,
    /// 元の解像度の画像（BGRA、1フレーム）。
    pub image: Arc<RenderImage>,
    pub size: [u32; 2],
    /// このメンバーの表示用リサイズ。補間結果は `Session::retire` で退役させる。
    pub resampling: resample::State,
    /// 元の画像がGPUのテクスチャに載らず、縮めた画像より細かく表示するときの小片。
    pub tiles: crate::tiles::Tiles,
}

impl Member {
    /// 不一致度の計算に渡す画素。
    fn pixels(&self) -> Option<diff::Pixels<'_>> {
        Some(diff::Pixels {
            bgra: self.image.as_bytes(0)?,
            width: self.size[0],
            height: self.size[1],
        })
    }
}

/// 読み込んだ組。メンバーは基準・現在・差分画像の順。
pub struct Loaded {
    pub members: Vec<Member>,
    /// 基準と現在の不一致度。
    pub field: diff::Field,
}

/// 表示に使うファイル名。
pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// 組の全メンバーを読み、基準と現在の不一致度を求める。キャッシュは使わない（VRTを
/// 再実行した後に、古い画像を混ぜないため）。GIF等は先頭フレームだけを使う。
/// 読む前に寸法を調べ、元画像・不一致度・差分マップの合計が予算に収まらない組は展開しない。
pub fn load(
    pair: &Pair,
    budget: memory::Budget,
    still: &still::Client,
    cancelled: impl Fn() -> bool,
) -> Result<Loaded, String> {
    let failed = |path: &Path, failure: nagame_codec::Failure| {
        tr!(
            "compare-load-error",
            filename = file_name(path),
            error = crate::failure::message(failure)
        )
    };
    let paths: Vec<(Role, &Path)> = [
        (Role::Baseline, Some(&pair.baseline)),
        (Role::Current, Some(&pair.current)),
        (Role::Diff, pair.diff.as_ref()),
    ]
    .into_iter()
    .filter_map(|(role, path)| Some((role, path?.as_path())))
    .collect();
    let mut bytes = 0u64;
    let mut frame = [0u32; 2];
    let mut probes = Vec::with_capacity(paths.len());
    for (_, path) in &paths {
        if pdf::is_pdf(path) {
            return Err(tr!("compare-pdf"));
        }
        // 拡張子のないファイルは、通常の表示では中身を見分けて開けるが、組にはしない。
        if extensionless(path) {
            return Err(tr!("compare-extensionless", filename = file_name(path)));
        }
        if !supported(path) {
            return Err(tr!("compare-unsupported", filename = file_name(path)));
        }
        let probed = still
            .probe(path, budget.still, still::Class::Open, &cancelled)
            .map_err(|e| failed(path, e))?;
        let [width, height] = [probed.width, probed.height];
        bytes += u64::from(width) * u64::from(height) * 4;
        frame = [frame[0].max(width), frame[1].max(height)];
        probes.push(probed);
    }
    // 枠の1画素につき、不一致度が1バイト、差分マップの画像が4バイト。
    let required = bytes + u64::from(frame[0]) * u64::from(frame[1]) * 5;
    if required > budget.total {
        let (required, limit) = (required.div_ceil(memory::MIB), budget.total / memory::MIB);
        return Err(tr!("compare-too-large", required = required, limit = limit));
    }
    let mut members = Vec::with_capacity(paths.len());
    for ((role, path), probed) in paths.into_iter().zip(&probes) {
        if cancelled() {
            return Err("cancelled".into());
        }
        // GIFは先頭フレームだけの画像になる。予算を検査した寸法のとおりに書かせる（調べてから
        // ファイルが変わった、または補助プロセスの申告が仕事によって違っても、予算を超えない）。
        let decoded = still
            .decode_probed(path, budget.still, still::Class::Open, &cancelled, probed)
            .map_err(|e| failed(path, e))?;
        let (width, height) = decoded.pixels.dimensions();
        members.push(Member {
            role,
            path: path.to_path_buf(),
            size: [width, height],
            image: Arc::new(RenderImage::new(vec![image::Frame::new(decoded.pixels)])),
            resampling: resample::State::default(),
            tiles: Default::default(),
        });
    }
    let field = members[0]
        .pixels()
        .zip(members[1].pixels())
        .and_then(|(base, current)| diff::compare(base, current, &cancelled))
        .ok_or("cancelled")?;
    Ok(Loaded { members, field })
}

/// スワイプの境界線をつかめる距離（論理ピクセル）。
pub const SPLIT_GRAB: f32 = 8.;

/// 比較バーのスライダーの帯の上の位置（xは帯の左端から、widthは帯の幅）を、0〜1の割合にする。
/// 帯の外は端で止まる。幅が0以下なら0。
pub fn slider_fraction(x: f32, width: f32) -> f32 {
    if width > 0. {
        (x / width).clamp(0., 1.)
    } else {
        0.
    }
}

/// 差分マップのしきい値を、前へ・次への1回で動かす量（不一致度の0〜255の段）。
const THRESHOLD_STEP: u8 = 5;

/// 枠を出す差分のまとまりの上限。超えたら枠を出さない（差分が全体に散っている）。
const REGION_LIMIT: usize = 64;

/// 差分マップの寸法かしきい値が変わってから作り直すまでの待ち時間。倍率の変更中や
/// しきい値の連続した調整の途中では作らない。
const MAP_DELAY: Duration = Duration::from_millis(60);

/// 差分マップの画像の寸法（Fieldの寸法以下）としきい値。どちらかが変わったら作り直す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapKey {
    pub size: [u32; 2],
    pub threshold: u8,
}

/// 背景で差分マップを作る要求。
pub struct MapRequest {
    pub field: Arc<diff::Field>,
    pub key: MapKey,
    /// 枠も求める（しきい値が変わった）。
    pub regions: bool,
    /// この要求の世代。latestは送った要求の最新の世代（`DiffMap` と共有）。
    pub generation: u64,
    latest: Arc<AtomicU64>,
}

impl MapRequest {
    /// 作り直しで新しい要求に置き換えられた（または差分マップを手放した）。
    fn superseded(&self) -> bool {
        self.latest.load(Ordering::Relaxed) != self.generation
    }
}

/// 背景で作った差分マップの画像と枠。どの不一致度から作ったかを持ち、反映時に照合する。
pub struct DrawnMap {
    field: Arc<diff::Field>,
    key: MapKey,
    image: Arc<RenderImage>,
    regions: Option<Option<Vec<[u32; 4]>>>,
}

/// 差分マップの画像（BGRA）と、求めるなら枠を作る。cancelledが真になるか、新しい要求に
/// 置き換えられたら中止してNone。
pub fn draw_map(request: MapRequest, cancelled: impl Fn() -> bool) -> Option<DrawnMap> {
    let stop = || request.superseded() || cancelled();
    let (pixels, [width, height]) = diff::render(
        &request.field,
        request.key.size,
        request.key.threshold,
        stop,
    )?;
    let regions = if request.regions {
        Some(diff::regions(
            &request.field,
            request.key.threshold,
            REGION_LIMIT,
            stop,
        )?)
    } else {
        None
    };
    let frame = image::RgbaImage::from_raw(width, height, pixels)?;
    Some(DrawnMap {
        field: request.field,
        key: request.key,
        image: Arc::new(RenderImage::new(vec![image::Frame::new(frame)])),
        regions,
    })
}

/// 差分マップの画像と枠、その作り直しの状態。画像は表示寸法とFieldの寸法の小さい方で作り、
/// Fieldより大きく表示するときは最近傍で拡大する（GPUの線形補間ではぼやける）。
pub struct DiffMap {
    /// 表示する画像と、作ったときのキー。新しい画像が届くまでは古い画像を引き伸ばして使う。
    image: Option<(MapKey, Arc<RenderImage>)>,
    /// 今の表示に必要な画像のキーと、それが変わった時刻。
    wanted: Option<MapKey>,
    since: Instant,
    /// wantedの作成を背景へ送った。
    sent: bool,
    /// 枠と、それを求めたしきい値。枠がNoneならまとまりが上限を超えた。
    regions: Option<(u8, Option<Vec<[u32; 4]>>)>,
    /// 背景へ送った要求の世代。送るたびと手放すときに進め、置き換えた要求の作成を中止する。
    generation: Arc<AtomicU64>,
    /// Fieldより大きく表示するときの拡大（常に最近傍）。
    pub resampling: resample::State,
}

impl Default for DiffMap {
    fn default() -> Self {
        Self {
            image: None,
            wanted: None,
            since: Instant::now(),
            sent: false,
            regions: None,
            generation: Arc::default(),
            resampling: resample::State::default(),
        }
    }
}

impl DiffMap {
    /// 実ウィンドウのテストが待ちの時間切れのときに出す、作り直しの状態。
    #[cfg(feature = "ui-smoke")]
    pub fn describe(&self) -> String {
        format!(
            "image {:?}, wanted {:?}, sent {}, since {:?}, regions {}, generation {}",
            self.image.as_ref().map(|(key, _)| key),
            self.wanted,
            self.sent,
            self.since.elapsed(),
            self.regions.is_some(),
            self.generation.load(Ordering::Relaxed)
        )
    }

    /// 表示する画像（キーが今の表示と違うこともある）。
    pub fn image(&self) -> Option<&Arc<RenderImage>> {
        self.image.as_ref().map(|(_, image)| image)
    }

    /// 最後に求めた枠。Some(None)ならまとまりが上限を超えて枠を出さない。
    pub fn regions(&self) -> Option<Option<&[[u32; 4]]>> {
        self.regions.as_ref().map(|(_, regions)| regions.as_deref())
    }

    /// 今の表示に必要な画像のキー。変わったら、待ち時間の後に作り直す。
    pub fn want(&mut self, key: MapKey) {
        if self.wanted != Some(key) {
            self.wanted = Some(key);
            self.since = Instant::now();
            self.sent = false;
        }
    }

    /// 作り直す時期になっていれば、背景へ送る要求を返す。画像がまだ無ければ待たない。
    /// 前に送った要求は、作り終えていなければ中止される。
    pub fn due(&mut self, field: &Arc<diff::Field>) -> Option<MapRequest> {
        let key = self.wanted?;
        if self.sent || (self.image.is_some() && self.since.elapsed() < MAP_DELAY) {
            return None;
        }
        self.sent = true;
        let regions = self.regions.as_ref().map(|(threshold, _)| *threshold) != Some(key.threshold);
        if !regions && self.image.as_ref().map(|(k, _)| *k) == Some(key) {
            return None;
        }
        Some(MapRequest {
            field: field.clone(),
            key,
            regions,
            generation: self.generation.fetch_add(1, Ordering::Relaxed) + 1,
            latest: self.generation.clone(),
        })
    }

    /// 背景で作った結果を反映する。別の不一致度（読み直す前の組）から作った結果と、
    /// キーが今の表示と違う結果は捨てる（画像がまだ無ければ、届くまでの代わりに使う）。
    /// 比較の世代は見ない（読み直しを始めても、同じ不一致度から作り終えた結果は使える）。
    /// 置き換えた画像は解放待ちへ移す。反映したらtrue。
    pub fn accept(
        &mut self,
        drawn: DrawnMap,
        field: &Arc<diff::Field>,
        threshold: u8,
        retired: &mut Vec<Arc<RenderImage>>,
    ) -> bool {
        if !Arc::ptr_eq(&drawn.field, field) {
            return false;
        }
        let mut changed = false;
        if let Some(regions) = drawn.regions
            && drawn.key.threshold == threshold
        {
            self.regions = Some((threshold, regions));
            changed = true;
        }
        if self.wanted == Some(drawn.key) || self.image.is_none() {
            if let Some((_, old)) = self.image.replace((drawn.key, drawn.image)) {
                retired.push(old);
            }
            changed = true;
        }
        changed
    }

    /// generationの要求の作成が中止された。その後に要求を送っていなければ（比較の世代が
    /// 進んだが、同じ不一致度を表示している）、次のdueで送り直す。新しい要求に置き換えて
    /// 中止した場合は、新しい要求が作る。
    pub fn retry(&mut self, generation: u64) {
        if self.generation.load(Ordering::Relaxed) == generation {
            self.sent = false;
        }
    }

    /// 画像と拡大結果を解放待ちへ移し、背景で作っている要求を中止する。
    fn retire(mut self, retired: &mut Vec<Arc<RenderImage>>) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.resampling.clear(retired);
        retired.extend(self.image.take().map(|(_, image)| image));
    }
}

/// 比較中の状態。手放すときは必ず `retire` を通す（`resample::State` は破棄されても
/// 補間結果を退役させないため、そのまま破棄するとGPUのテクスチャが残る）。
pub struct Session {
    pub pair: Pair,
    /// 基準・現在・差分画像（ある場合）の順。
    pub members: Vec<Member>,
    /// 基準と現在の不一致度。差分マップを作る背景の処理と共有する。
    pub field: Arc<diff::Field>,
    pub layout: Layout,
    /// 全メンバーで共有する倍率とパン。
    pub view: Viewport,
    /// 切り替えで見せているメンバー。
    pub shown: usize,
    /// スワイプの境界の位置。表示領域の幅に対する割合（0〜1）で、倍率やパンでは動かない。
    pub split: f32,
    /// 重ねる表示での、現在の不透明度（0〜1）。
    pub opacity: f32,
    /// スワイプの境界線をドラッグしている。
    pub split_drag: bool,
    /// 比較バーのスライダーをドラッグしている（スワイプの境界線のドラッグとは別）。
    pub slider_drag: bool,
    /// 差分マップのしきい値（不一致度の0〜255）。これを超える画素を差分として示す。
    pub threshold: u8,
    pub map: DiffMap,
}

impl Session {
    pub fn new(pair: Pair, loaded: Loaded, layout: Layout, view: Viewport) -> Self {
        Self {
            pair,
            members: loaded.members,
            field: Arc::new(loaded.field),
            layout,
            view,
            shown: 0,
            split: 0.5,
            opacity: 0.5,
            split_drag: false,
            slider_drag: false,
            threshold: 0,
            map: DiffMap::default(),
        }
    }

    /// 読み直した組へ、前の表示方法・倍率・調整値を引き継ぐ。
    pub fn inherit(&mut self, previous: &Self) {
        self.layout = previous.layout;
        self.view = previous.view;
        // 差分画像が無くなっていることがある。
        self.shown = previous.shown.min(self.members.len() - 1);
        self.split = previous.split;
        self.opacity = previous.opacity;
        self.threshold = previous.threshold;
    }

    /// 全メンバーを左上で揃えて収める枠（各メンバーの幅・高さの最大値）。
    pub fn frame(&self) -> [f32; 2] {
        let side = |axis: usize| {
            self.members
                .iter()
                .map(|member| member.size[axis])
                .max()
                .unwrap_or(1) as f32
        };
        [side(0), side(1)]
    }

    /// 1枚の画像を描く領域。並べる表示では、領域の幅をメンバーの数で等分する。
    pub fn pane(&self, area: [f32; 2]) -> [f32; 2] {
        match self.layout {
            Layout::Toggle | Layout::Swipe | Layout::Overlay | Layout::Difference => area,
            Layout::SideBySide => [area[0] / self.members.len() as f32, area[1]],
        }
    }

    /// ウィンドウタイトルに出す、基準と現在のファイル名。
    pub fn title(&self) -> String {
        format!(
            "{} ↔ {}",
            file_name(&self.pair.baseline),
            file_name(&self.pair.current)
        )
    }

    /// 保持している画像（元画像・補間結果・差分マップとその拡大結果）と容量。台帳とGPU画像の
    /// 再利用判定に使う。
    pub fn images(&self) -> impl Iterator<Item = (ImageId, u64)> + '_ {
        self.members
            .iter()
            .flat_map(|member| {
                std::iter::once(&member.image)
                    .chain(member.resampling.ready_images())
                    .chain(member.tiles.ready_images())
            })
            .chain(self.map.image())
            .chain(self.map.resampling.ready_images())
            .map(|image| (image.id, memory::image_bytes(image)))
    }

    /// 画像以外に保持している量（不一致度）。
    pub fn other_bytes(&self) -> u64 {
        self.field.bytes()
    }

    /// GPUのテクスチャの上限に収めて縮めて表示しているメンバーがあれば、その上限。差分マップは
    /// 上限に収まる寸法で作るので含めない。
    pub fn reduced(&self) -> Option<u32> {
        self.members
            .iter()
            .find_map(|member| member.resampling.reduced)
    }

    /// 元の画像を小片で描いているメンバーがある（最後の描画で小片を描いた）。
    pub fn tiled(&self) -> bool {
        self.members.iter().any(|member| member.tiles.shown())
    }

    /// 補間の集約した状態（上限によるGPU表示、エラー、補間待ち）。差分マップの拡大は、
    /// 差分マップを表示しているときだけ含める。
    pub fn resampling(&self) -> (bool, Option<&String>, bool) {
        let map = (self.layout == Layout::Difference).then_some(&self.map.resampling);
        let states = || {
            self.members
                .iter()
                .map(|member| &member.resampling)
                .chain(map)
        };
        (
            states().any(|state| state.fallback),
            states().find_map(|state| state.error.as_ref()),
            states().any(resample::State::pending),
        )
    }

    /// 各メンバーの補間結果を受け取る。状態が変わったらtrue。
    pub fn tick(&mut self, retired: &mut Vec<Arc<RenderImage>>) -> bool {
        let mut changed = false;
        for member in &mut self.members {
            changed |= member.resampling.tick(retired);
            changed |= member.tiles.tick(retired);
        }
        changed | self.map.resampling.tick(retired)
    }

    /// メモリー逼迫の段階2。補間結果と差分マップの拡大結果を捨て、GPU表示に戻す。GPUの
    /// テクスチャの上限に収めて縮めた画像は、描ける唯一の画像なので残す。小片は手放す。
    pub fn reduce(&mut self, retired: &mut Vec<Arc<RenderImage>>) {
        for member in &mut self.members {
            if member.resampling.reduced.is_none() {
                member.resampling.disable(true, retired);
            }
            member.tiles.clear(retired);
        }
        self.map.resampling.disable(true, retired);
    }

    /// スワイプの境界線の近く（xは表示領域の左端からの位置）を押したら、境界のドラッグを
    /// 始める。始めたらtrue。
    pub fn grab_split(&mut self, x: f32, width: f32) -> bool {
        self.split_drag =
            self.layout == Layout::Swipe && (x - self.split * width).abs() <= SPLIT_GRAB;
        self.split_drag
    }

    /// 境界のドラッグ中なら、境界をxへ動かす。ドラッグ中ならtrue。
    pub fn drag_split(&mut self, x: f32, width: f32) -> bool {
        if self.split_drag {
            self.split = (x / width.max(1.)).clamp(0., 1.);
        }
        self.split_drag
    }

    /// 比較バーのスライダーが示す、表示方法ごとの調整値の割合（0〜1）。スライダーの無い表示方法
    /// （切り替え・並べる）ではNone。
    pub fn slider(&self) -> Option<f32> {
        match self.layout {
            Layout::Toggle | Layout::SideBySide => None,
            Layout::Swipe => Some(self.split),
            Layout::Overlay => Some(self.opacity),
            Layout::Difference => Some(f32::from(self.threshold) / 255.),
        }
    }

    /// 比較バーのスライダーを割合（0〜1）の位置へ動かす。刻みは付けない（キーの刻みは `adjust`）。
    /// 境界と不透明度は0〜1、しきい値は0〜255にする。
    pub fn slide(&mut self, fraction: f32) {
        if !fraction.is_finite() {
            return;
        }
        let fraction = fraction.clamp(0., 1.);
        match self.layout {
            Layout::Toggle | Layout::SideBySide => {}
            Layout::Swipe => self.split = fraction,
            Layout::Overlay => self.opacity = fraction,
            Layout::Difference => self.threshold = (fraction * 255.).round() as u8,
        }
    }

    /// 前へ・次への操作による、表示方法ごとの調整。
    pub fn adjust(&mut self, direction: isize) {
        // 1%単位に丸めて、繰り返しても誤差をためない。
        let step = |value: f32, percent: f32| {
            (value * 100. + percent * direction.signum() as f32)
                .round()
                .clamp(0., 100.)
                / 100.
        };
        match self.layout {
            Layout::Toggle => {
                let count = self.members.len() as isize;
                self.shown = (self.shown as isize + direction.signum()).rem_euclid(count) as usize;
            }
            Layout::SideBySide => {}
            Layout::Swipe => self.split = step(self.split, 2.),
            Layout::Overlay => self.opacity = step(self.opacity, 5.),
            // 0と255で止まる（255は段の倍数）。
            Layout::Difference => {
                self.threshold = match direction.signum() {
                    1 => self.threshold.saturating_add(THRESHOLD_STEP),
                    -1 => self.threshold.saturating_sub(THRESHOLD_STEP),
                    _ => self.threshold,
                };
            }
        }
    }

    /// セッションを手放す。元画像・補間結果・差分マップを、GPUからの解放待ちへ移す。
    pub fn retire(mut self, retired: &mut Vec<Arc<RenderImage>>) {
        for member in &mut self.members {
            member.resampling.clear(retired);
            member.tiles.clear(retired);
        }
        retired.extend(self.members.drain(..).map(|member| member.image));
        self.map.retire(retired);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与えたパスだけがあるファイルシステムの一覧。
    fn lister(files: &[&str]) -> impl Fn(&Path) -> Vec<PathBuf> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        move |directory| {
            files
                .iter()
                .filter(|file| file.parent() == Some(directory))
                .cloned()
                .collect()
        }
    }

    fn pair(baseline: &str, current: &str, diff: Option<&str>) -> Option<Pair> {
        Some(Pair {
            baseline: baseline.into(),
            current: current.into(),
            diff: diff.map(Into::into),
        })
    }

    #[test]
    fn detects_partners_by_suffix_from_any_member() {
        // Playwrightの出力。
        let list = lister(&[
            "/r/login-1-actual.png",
            "/r/login-1-expected.png",
            "/r/login-1-diff.png",
            "/r/login-2-actual.png",
            "/r/other.png",
        ]);
        let expected = pair(
            "/r/login-1-expected.png",
            "/r/login-1-actual.png",
            Some("/r/login-1-diff.png"),
        );
        for member in ["actual", "expected", "diff"] {
            let path = format!("/r/login-1-{member}.png");
            assert_eq!(detect(Path::new(&path), &list), expected, "{member}");
        }
        // 相方が片方だけ（基準が無い）なら組にしない。役割の語が無い名前も同じ。
        assert_eq!(detect(Path::new("/r/login-2-actual.png"), &list), None);
        assert_eq!(detect(Path::new("/r/other.png"), &list), None);
    }

    #[test]
    fn suffix_rule_accepts_separators_case_and_other_words() {
        let list = lister(&[
            "/r/a_Baseline.png",
            "/r/a_CURRENT.png",
            "/r/b.before.png",
            "/r/b.after.png",
            // 区切りが違う名前と、本体が違う名前は組にしない。
            "/r/c-expected.png",
            "/r/c_actual.png",
            "/r/d-expected.png",
            "/r/dd-actual.png",
        ]);
        assert_eq!(
            detect(Path::new("/r/a_CURRENT.png"), &list),
            pair("/r/a_Baseline.png", "/r/a_CURRENT.png", None)
        );
        assert_eq!(
            detect(Path::new("/r/b.before.png"), &list),
            pair("/r/b.before.png", "/r/b.after.png", None)
        );
        assert_eq!(detect(Path::new("/r/c-expected.png"), &list), None);
        assert_eq!(detect(Path::new("/r/d-expected.png"), &list), None);
        // 語だけの名前（本体が無い）は接尾辞として扱わない。
        assert_eq!(detect(Path::new("/r/-actual.png"), &list), None);
    }

    #[test]
    fn suffix_rule_prefers_the_same_extension_then_the_word_order() {
        let list = lister(&[
            "/r/a-actual.png",
            "/r/a-previous.png",
            "/r/a-expected.webp",
            "/r/a-baseline.png",
            "/r/a-diff.webp",
        ]);
        // 同じ拡張子の候補（baseline、previous）のうち、語の順が先のもの。
        assert_eq!(
            detect(Path::new("/r/a-actual.png"), &list),
            pair(
                "/r/a-baseline.png",
                "/r/a-actual.png",
                Some("/r/a-diff.webp")
            )
        );
    }

    #[test]
    fn detects_partners_in_role_named_directories() {
        // reg-cliの出力。差分画像はWebPにもなる。
        let list = lister(&[
            "/w/.reg/expected/pages/top.png",
            "/w/.reg/actual/pages/top.png",
            "/w/.reg/diff/pages/top.webp",
            "/w/.reg/actual/pages/new.png",
            "/w/Expected/x.png",
            "/w/Actual/x.png",
        ]);
        let expected = pair(
            "/w/.reg/expected/pages/top.png",
            "/w/.reg/actual/pages/top.png",
            Some("/w/.reg/diff/pages/top.webp"),
        );
        for member in ["expected/pages/top.png", "diff/pages/top.webp"] {
            let path = format!("/w/.reg/{member}");
            assert_eq!(detect(Path::new(&path), &list), expected, "{member}");
        }
        // 新規の画像（基準が無い）は組にしない。
        assert_eq!(
            detect(Path::new("/w/.reg/actual/pages/new.png"), &list),
            None
        );
        // ディレクトリー名の大文字小文字の書き方を、相方にも使う。
        assert_eq!(
            detect(Path::new("/w/Actual/x.png"), &list),
            pair("/w/Expected/x.png", "/w/Actual/x.png", None)
        );
    }

    #[test]
    fn directory_rule_is_bounded_and_yields_to_the_suffix_rule() {
        let list = lister(&[
            "/expected/1/2/3/4/deep.png",
            "/actual/1/2/3/4/deep.png",
            "/expected/1/2/3/near.png",
            "/actual/1/2/3/near.png",
            "/actual/s-actual.png",
            "/actual/s-expected.png",
            "/expected/s-actual.png",
        ]);
        // さかのぼるのは4段まで。
        assert_eq!(detect(Path::new("/actual/1/2/3/4/deep.png"), &list), None);
        assert_eq!(
            detect(Path::new("/actual/1/2/3/near.png"), &list),
            pair("/expected/1/2/3/near.png", "/actual/1/2/3/near.png", None)
        );
        // 同じディレクトリーの接尾辞が、ディレクトリー名より優先する。
        assert_eq!(
            detect(Path::new("/actual/s-actual.png"), &list),
            pair("/actual/s-expected.png", "/actual/s-actual.png", None)
        );
        // 対応形式でないファイルは調べない。
        assert_eq!(detect(Path::new("/actual/1/2/3/near.txt"), &list), None);
    }

    #[test]
    fn explicit_paths_use_names_before_order() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        // 名前から役割が決まる（順序は逆）。
        assert_eq!(
            Pair::from_paths(&paths(&[
                "/r/a-actual.png",
                "/r/a-diff.png",
                "/r/a-expected.png"
            ])),
            pair(
                "/r/a-expected.png",
                "/r/a-actual.png",
                Some("/r/a-diff.png")
            )
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/w/actual/a.png", "/w/expected/a.png"])),
            pair("/w/expected/a.png", "/w/actual/a.png", None)
        );
        // 名前で決まった役割を先に埋め、残りは空いた役割へ（基準・現在・差分画像の順に）指定の順で
        // 入る。名前から何も決まらなければ指定の順。
        assert_eq!(
            Pair::from_paths(&paths(&["/r/shot-actual.png", "/r/ref.png"])),
            pair("/r/ref.png", "/r/shot-actual.png", None)
        );
        assert_eq!(
            Pair::from_paths(&paths(&[
                "/r/x.png",
                "/r/a-expected.png",
                "/r/a-actual.png"
            ])),
            pair("/r/a-expected.png", "/r/a-actual.png", Some("/r/x.png"))
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/r/x.png", "/r/a-diff.png", "/r/y.png"])),
            pair("/r/x.png", "/r/y.png", Some("/r/a-diff.png"))
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/r/old.png", "/r/new.png"])),
            pair("/r/old.png", "/r/new.png", None)
        );
        // 2個のときは差分画像の名前を役割に使わない。
        assert_eq!(
            Pair::from_paths(&paths(&["/r/a-diff.png", "/r/a-expected.png"])),
            pair("/r/a-expected.png", "/r/a-diff.png", None)
        );
        // 同じ役割の名前が重なれば、すべて指定の順。
        assert_eq!(
            Pair::from_paths(&paths(&["/r/b-actual.png", "/r/a-actual.png", "/r/x.png"])),
            pair("/r/b-actual.png", "/r/a-actual.png", Some("/r/x.png"))
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/r/x.png", "/w/actual/a.png", "/r/a-actual.png"])),
            pair("/r/x.png", "/w/actual/a.png", Some("/r/a-actual.png"))
        );
        // 1個、4個以上、対応形式でないパス（PDFを含む）は組にしない。
        assert_eq!(Pair::from_paths(&paths(&["/r/a.png"])), None);
        assert_eq!(
            Pair::from_paths(&paths(&["/a.png", "/b.png", "/c.png", "/d.png"])),
            None
        );
        assert_eq!(Pair::from_paths(&paths(&["/a.png", "/b.pdf"])), None);
        assert_eq!(
            pair("/a.png", "/b.png", Some("/d.png")).map(Pair::swapped),
            pair("/b.png", "/a.png", Some("/d.png"))
        );
    }

    #[test]
    fn launch_paths_compare_only_two_or_three_image_files() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        // 名前が画像に見えるフォルダ（/r/folder.png）がある。
        let is_file = |path: &Path| !path.ends_with("folder.png") && !path.ends_with("shots");
        let open = |names: &[&str]| opening(&paths(names), &is_file);
        let opened = |path: &str, request: Request| Some((PathBuf::from(path), request));
        // 2〜3個の画像は、組の基準を開いて比較に入る。役割は名前から決める。
        let three = pair(
            "/r/a-expected.png",
            "/r/a-actual.png",
            Some("/r/a-diff.png"),
        )
        .unwrap();
        assert_eq!(
            open(&["/r/a-actual.png", "/r/a-expected.png", "/r/a-diff.png"]),
            opened("/r/a-expected.png", Request::Explicit(three))
        );
        let two = pair("/r/old.png", "/r/new.png", None).unwrap();
        assert_eq!(
            open(&["/r/old.png", "/r/new.png"]),
            opened("/r/old.png", Request::Explicit(two))
        );
        // 1個は開いて組になる画像を探す（設定が有効な場合）。フォルダやPDFでも同じ。
        assert_eq!(open(&["/r/a.png"]), opened("/r/a.png", Request::Detect));
        assert_eq!(open(&["/r/shots"]), opened("/r/shots", Request::Detect));
        // 4個以上、PDF・フォルダを含む組は、1件目を開くだけにする。
        assert_eq!(
            open(&["/a.png", "/b.png", "/c.png", "/d.png"]),
            opened("/a.png", Request::None)
        );
        assert_eq!(
            open(&["/r/b.pdf", "/r/a.png"]),
            opened("/r/b.pdf", Request::None)
        );
        assert_eq!(
            open(&["/r/a.png", "/r/folder.png"]),
            opened("/r/a.png", Request::None)
        );
        assert_eq!(
            open(&["/r/shots", "/r/a.png"]),
            opened("/r/shots", Request::None)
        );
        assert_eq!(open(&[]), None);
    }

    /// 単色の合成PNGを書く。pointsの画素だけ白にする。
    fn png(path: &Path, size: [u32; 2], rgb: [u8; 3], points: &[(u32, u32)]) {
        let mut image = image::RgbImage::from_pixel(size[0], size[1], image::Rgb(rgb));
        for (x, y) in points {
            image.put_pixel(*x, *y, image::Rgb([255; 3]));
        }
        image.save(path).unwrap();
    }

    #[test]
    fn load_reads_every_member_and_measures_the_difference() {
        let helpers = crate::helpers::Helpers::new();
        let still = &helpers.still;
        let directory =
            std::env::temp_dir().join(format!("nagame-compare-load-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = |name: &str| directory.join(name);
        png(&file("a-expected.png"), [40, 30], [10, 20, 30], &[]);
        png(
            &file("a-actual.png"),
            [40, 30],
            [10, 20, 30],
            &[(3, 4), (39, 29)],
        );
        png(&file("a-diff.png"), [40, 30], [200, 0, 0], &[]);
        png(&file("tall-actual.png"), [40, 36], [10, 20, 30], &[]);
        let budget = memory::Budget::from_total(0);
        let pair = |current: &str, diff: Option<&str>| Pair {
            baseline: file("a-expected.png"),
            current: file(current),
            diff: diff.map(file),
        };

        let loaded = load(
            &pair("a-actual.png", Some("a-diff.png")),
            budget,
            still,
            || false,
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let roles: Vec<_> = loaded.members.iter().map(|m| (m.role, m.size)).collect();
        assert_eq!(
            roles,
            [
                (Role::Baseline, [40, 30]),
                (Role::Current, [40, 30]),
                (Role::Diff, [40, 30])
            ]
        );
        assert_eq!(loaded.members[1].path, file("a-actual.png"));
        // 表示用の画素はBGRAで、1フレーム。
        assert_eq!(loaded.members[0].image.frame_count(), 1);
        assert_eq!(
            &loaded.members[0].image.as_bytes(0).unwrap()[..4],
            [30, 20, 10, 255]
        );
        // 不一致度は基準と現在から求める（差分画像は使わない）。
        assert_eq!(loaded.field.total(), 40 * 30);
        assert_eq!(loaded.field.differing(0), 2);
        assert_eq!(loaded.field.magnitude[4 * 40 + 3], loaded.field.max());

        // 寸法が違う組は左上で揃え、どちらかの画像に無い範囲を差分にする。
        let taller = load(&pair("tall-actual.png", None), budget, still, || false)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(taller.members.len(), 2);
        assert_eq!(taller.members[1].size, [40, 36]);
        assert_eq!(
            [taller.field.width, taller.field.height],
            [40, 36],
            "the frame covers both images"
        );
        assert_eq!(taller.field.differing(0), 40 * 6);

        // 元画像（40×30×4が3枚）と、枠の1画素あたり5バイトが予算に収まらなければ読まない。
        let required = 3 * 40 * 30 * 4 + 40 * 30 * 5;
        let limited = |total| memory::Budget { total, ..budget };
        let three = pair("a-actual.png", Some("a-diff.png"));
        assert!(load(&three, limited(required), still, || false).is_ok());
        assert!(load(&three, limited(required - 1), still, || false).is_err());
        // 中止された読み込みと、読めないファイルは失敗にする。
        assert!(load(&three, budget, still, || true).is_err());
        std::fs::write(file("broken-actual.png"), b"not an image").unwrap();
        let broken = load(&pair("broken-actual.png", None), budget, still, || false).err();
        assert!(broken.is_some_and(|error| error.contains("broken-actual.png")));
        assert!(load(&pair("missing.png", None), budget, still, || false).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn load_rejects_documents_and_unsupported_files_without_reading_them() {
        // どれも拡張子で判定するので、ファイルが無くても同じ結果になる（読む前に断る）。拡張子の
        // ないファイルは、通常の表示では中身を見分けて開けるが、組にはしない。
        let budget = memory::Budget::from_total(0);
        let helpers = crate::helpers::Helpers::new();
        for (name, key) in [
            ("/r/a-actual.pdf", "compare-pdf"),
            ("/r/a-actual.txt", "compare-unsupported"),
            ("/r/a-actual", "compare-extensionless"),
        ] {
            let pair = Pair {
                baseline: name.into(),
                current: "/r/a-expected.png".into(),
                diff: None,
            };
            let filename = file_name(Path::new(name));
            let expected = match key {
                "compare-pdf" => tr!("compare-pdf"),
                "compare-unsupported" => tr!("compare-unsupported", filename = filename),
                _ => tr!("compare-extensionless", filename = filename),
            };
            assert_eq!(
                load(&pair, budget, &helpers.still, || false).err(),
                Some(expected),
                "{name}"
            );
        }
    }

    fn session(sizes: &[[u32; 2]]) -> Session {
        let roles = [Role::Baseline, Role::Current, Role::Diff];
        let members = sizes
            .iter()
            .zip(roles)
            .map(|(size, role)| Member {
                role,
                path: format!("/r/a-{role:?}.png").into(),
                image: Arc::new(RenderImage::new(vec![image::Frame::new(
                    image::RgbaImage::new(size[0], size[1]),
                )])),
                size: *size,
                resampling: resample::State::default(),
                tiles: Default::default(),
            })
            .collect::<Vec<_>>();
        let field = diff::compare(
            members[0].pixels().unwrap(),
            members[1].pixels().unwrap(),
            || false,
        )
        .unwrap();
        let pair = Pair {
            baseline: members[0].path.clone(),
            current: members[1].path.clone(),
            diff: members.get(2).map(|member| member.path.clone()),
        };
        Session::new(
            pair,
            Loaded { members, field },
            Layout::default(),
            Viewport::default(),
        )
    }

    #[test]
    fn layouts_cycle_in_both_directions() {
        let (first, last) = (Layout::ALL[0], Layout::ALL[Layout::ALL.len() - 1]);
        assert_eq!(last.next(1), first);
        assert_eq!(first.next(-1), last);
        let mut layout = first;
        for expected in Layout::ALL.iter().cycle().skip(1).take(Layout::ALL.len()) {
            layout = layout.next(1);
            assert_eq!(layout, *expected);
        }
        assert_eq!(layout, first);
        assert!(Layout::ALL.contains(&Layout::default()));
    }

    #[test]
    fn session_frames_every_member_and_tracks_what_it_holds() {
        let mut session = session(&[[40, 30], [48, 20], [8, 64]]);
        assert_eq!(session.frame(), [48., 64.]);
        assert_eq!(session.title(), "a-Baseline.png ↔ a-Current.png");
        // 元画像の3枚。不一致度は画像とは別に数える。
        let images: Vec<_> = session.images().collect();
        assert_eq!(images.len(), 3);
        assert_eq!(images[0], (session.members[0].image.id, 40 * 30 * 4));
        assert_eq!(session.other_bytes(), 48 * 30);
        assert_eq!(session.resampling(), (false, None, false));
        // 手放すと、元画像を解放待ちへ移す。
        let mut retired = Vec::new();
        assert!(!session.tick(&mut retired));
        session.reduce(&mut retired);
        assert!(session.resampling().0);
        let ids: Vec<_> = session.members.iter().map(|m| m.image.id).collect();
        session.retire(&mut retired);
        assert_eq!(retired.iter().map(|i| i.id).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn toggle_cycles_through_the_members() {
        let mut session = session(&[[4, 4], [4, 4], [4, 4]]);
        session.layout = Layout::Toggle;
        assert_eq!(session.pane([300., 200.]), [300., 200.]);
        let mut seen = vec![session.shown];
        for direction in [1, 1, 1, -1, -1] {
            session.adjust(direction);
            seen.push(session.shown);
        }
        assert_eq!(seen, [0, 1, 2, 0, 2, 1]);
        // 読み直した組に差分画像が無くなっていれば、見せる画像を範囲に収める。
        session.shown = 2;
        session.view.zoom = 3.;
        let mut reloaded = self::session(&[[4, 4], [4, 4]]);
        reloaded.inherit(&session);
        assert_eq!((reloaded.shown, reloaded.view.zoom), (1, 3.));
        let mut retired = Vec::new();
        session.retire(&mut retired);
        reloaded.retire(&mut retired);
        assert_eq!(retired.len(), 5);
    }

    #[test]
    fn swipe_and_overlay_adjust_within_their_range() {
        let mut session = session(&[[4, 4], [4, 4], [4, 4]]);
        assert_eq!((session.split, session.opacity), (0.5, 0.5));
        // スワイプは境界を2%ずつ、重ねる表示は不透明度を5%ずつ動かす。
        session.layout = Layout::Swipe;
        assert_eq!(session.pane([300., 200.]), [300., 200.]);
        session.adjust(1);
        assert_eq!(
            (session.split, session.opacity, session.shown),
            (0.52, 0.5, 0)
        );
        session.layout = Layout::Overlay;
        session.adjust(-1);
        assert_eq!((session.split, session.opacity), (0.52, 0.45));
        // どちらも0〜1に収まり、端で止まる。
        for (layout, direction, split, opacity) in [
            (Layout::Swipe, 1, 1., 0.45),
            (Layout::Overlay, 1, 1., 1.),
            (Layout::Swipe, -1, 0., 1.),
            (Layout::Overlay, -1, 0., 0.),
        ] {
            session.layout = layout;
            for _ in 0..60 {
                session.adjust(direction);
            }
            assert_eq!((session.split, session.opacity), (split, opacity));
        }
        // 読み直した組へ引き継ぐ。
        session.split = 0.3;
        let mut reloaded = self::session(&[[4, 4], [4, 4]]);
        reloaded.inherit(&session);
        assert_eq!((reloaded.split, reloaded.opacity), (0.3, 0.));
        let mut retired = Vec::new();
        session.retire(&mut retired);
        reloaded.retire(&mut retired);
    }

    #[test]
    fn the_swipe_divider_is_dragged_only_when_grabbed_near_it() {
        let mut session = session(&[[4, 4], [4, 4]]);
        // 境界線は幅400の領域の200にある。離れた位置を押してもつかまない（パンになる）。
        session.layout = Layout::Swipe;
        assert!(!session.grab_split(220., 400.));
        assert!(!session.drag_split(300., 400.));
        assert_eq!(session.split, 0.5);
        assert!(session.grab_split(207., 400.));
        assert!(session.drag_split(100., 400.));
        assert_eq!(session.split, 0.25);
        // 領域の外まで引いても、端で止まる。
        assert!(session.drag_split(-50., 400.));
        assert_eq!(session.split, 0.);
        assert!(session.drag_split(900., 400.));
        assert_eq!(session.split, 1.);
        // ほかの表示方法では、同じ位置を押してもつかまない。
        session.layout = Layout::Overlay;
        assert!(!session.grab_split(400., 400.));
        assert!(!session.split_drag);
        session.retire(&mut Vec::new());
    }

    #[test]
    fn slider_positions_map_to_each_adjustment_and_stop_at_the_ends() {
        // 帯（幅200）の上の位置を割合にする。帯の外は端で止まり、幅0でも落ちない。
        assert_eq!(slider_fraction(50., 200.), 0.25);
        assert_eq!(slider_fraction(-30., 200.), 0.);
        assert_eq!(slider_fraction(500., 200.), 1.);
        assert_eq!(slider_fraction(10., 0.), 0.);
        assert_eq!(slider_fraction(10., -5.), 0.);
        let mut session = session(&[[4, 4], [4, 4], [4, 4]]);
        // 切り替えと並べるにはスライダーが無く、動かしても値は変わらない。
        for layout in [Layout::Toggle, Layout::SideBySide] {
            session.layout = layout;
            assert_eq!(session.slider(), None);
            session.slide(0.8);
            assert_eq!(
                (
                    session.shown,
                    session.split,
                    session.opacity,
                    session.threshold
                ),
                (0, 0.5, 0.5, 0)
            );
        }
        // 境界と不透明度は0〜1を刻みなしで、しきい値は0〜255の段へ丸めて動かす。ほかの値は変えない。
        session.layout = Layout::Swipe;
        session.slide(0.333);
        assert_eq!((session.split, session.opacity), (0.333, 0.5));
        assert_eq!(session.slider(), Some(0.333));
        session.layout = Layout::Overlay;
        session.slide(1.7);
        assert_eq!((session.split, session.opacity), (0.333, 1.));
        session.layout = Layout::Difference;
        for (fraction, threshold) in [(0.1, 26), (1., 255), (-1., 0), (0.002, 1)] {
            session.slide(fraction);
            assert_eq!(session.threshold, threshold, "{fraction}");
        }
        session.slide(0.6);
        assert_eq!(session.slider(), Some(153. / 255.));
        // 有限でない値では動かさない。
        for value in [f32::NAN, f32::INFINITY] {
            session.slide(value);
            assert_eq!(session.threshold, 153);
        }
        assert_eq!((session.split, session.opacity), (0.333, 1.));
        // キーの刻みはスライダーで動かした値からも1%単位に揃う。
        session.layout = Layout::Swipe;
        session.adjust(1);
        assert_eq!(session.split, 0.35);
        session.retire(&mut Vec::new());
    }

    #[test]
    fn side_by_side_splits_the_area_and_shares_one_scale() {
        let mut retired = Vec::new();
        for (sizes, pane) in [
            (&[[400, 300], [400, 300]][..], [300., 300.]),
            (&[[400, 300], [400, 300], [400, 300]][..], [200., 300.]),
        ] {
            let mut session = session(sizes);
            session.layout = Layout::SideBySide;
            assert_eq!(session.pane([600., 300.]), pane);
            // フィットの倍率は1ペインに枠が収まる値で、全ペインが同じ表示（view）を使う。
            let scale = session
                .view
                .scale(session.frame(), session.pane([600., 300.]));
            assert_eq!(scale, pane[0] / 400.);
            // 並べる表示には、前へ・次へで変える値が無い。
            session.adjust(1);
            assert_eq!(session.shown, 0);
            session.retire(&mut retired);
        }
    }

    /// 64×32の不一致度。左上の塊（不一致度10と100）、右下の1画素（200）、離れた1画素（255）。
    fn graded_field() -> diff::Field {
        let (width, height) = (64u32, 32u32);
        let mut magnitude = vec![0u8; (width * height) as usize];
        for (x, y, m) in [(2, 2, 10), (3, 2, 100), (50, 28, 200), (30, 5, 255)] {
            magnitude[(y * width + x) as usize] = m;
        }
        let mut histogram = [0u64; 256];
        for &m in &magnitude {
            histogram[usize::from(m)] += 1;
        }
        diff::Field {
            width,
            height,
            magnitude,
            histogram,
        }
    }

    /// 置き換えられることのない、単独の差分マップの要求。
    fn request(field: &Arc<diff::Field>, key: MapKey, regions: bool) -> MapRequest {
        MapRequest {
            field: field.clone(),
            key,
            regions,
            generation: 0,
            latest: Arc::default(),
        }
    }

    fn opaque(image: &RenderImage) -> usize {
        let pixels = image.as_bytes(0).unwrap().as_chunks::<4>().0;
        pixels.iter().filter(|p| p[3] == 255).count()
    }

    #[test]
    fn difference_threshold_steps_within_its_range_and_is_inherited() {
        let mut session = session(&[[4, 4], [4, 4], [4, 4]]);
        session.layout = Layout::Difference;
        assert_eq!(session.pane([300., 200.]), [300., 200.]);
        assert_eq!(session.threshold, 0);
        // 既定の0より下には行かない。上げるときは5ずつで、255で止まる。
        session.adjust(-1);
        assert_eq!(session.threshold, 0);
        session.adjust(1);
        assert_eq!(session.threshold, 5);
        for _ in 0..60 {
            session.adjust(1);
        }
        assert_eq!(session.threshold, 255);
        session.adjust(-1);
        assert_eq!(session.threshold, 250);
        // ほかの調整値は変えない。
        assert_eq!(
            (session.shown, session.split, session.opacity),
            (0, 0.5, 0.5)
        );
        let mut reloaded = self::session(&[[4, 4], [4, 4]]);
        reloaded.inherit(&session);
        assert_eq!(reloaded.threshold, 250);
        let mut retired = Vec::new();
        session.retire(&mut retired);
        reloaded.retire(&mut retired);
    }

    #[test]
    fn raising_the_threshold_leaves_fewer_differences_and_outlines() {
        let mut session = session(&[[64, 32], [64, 32]]);
        session.field = Arc::new(graded_field());
        session.layout = Layout::Difference;
        let mut seen: Vec<(u8, u64, usize, usize)> = Vec::new();
        while seen.last().is_none_or(|(threshold, ..)| *threshold < 255) {
            let key = MapKey {
                size: [64, 32],
                threshold: session.threshold,
            };
            let drawn = draw_map(request(&session.field, key, true), || false).unwrap();
            let outlines = drawn.regions.clone().flatten().map_or(0, |r| r.len());
            seen.push((
                session.threshold,
                session.field.differing(session.threshold),
                opaque(&drawn.image),
                outlines,
            ));
            session.adjust(1);
        }
        // 段ごとの差分画素数・差分マップの不透明な画素・枠の数は、しきい値とともに減っていく。
        assert!(seen.windows(2).all(|pair| {
            let ((_, d0, o0, r0), (_, d1, o1, r1)) = (pair[0], pair[1]);
            d1 <= d0 && o1 <= o0 && r1 <= r0
        }));
        let at = |threshold: u8| *seen.iter().find(|s| s.0 == threshold).unwrap();
        assert_eq!(at(0), (0, 4, 4, 3));
        // 10の差は5を超えるが10を超えない。100の差が残るので、左上の枠は残る。
        assert_eq!(at(5), (5, 4, 4, 3));
        assert_eq!(at(10), (10, 3, 3, 3));
        assert_eq!(at(100), (100, 2, 2, 2));
        assert_eq!(at(200), (200, 1, 1, 1));
        assert_eq!(at(255), (255, 0, 0, 0));
        assert_eq!(session.field.max(), 255);
        session.retire(&mut Vec::new());
    }

    #[test]
    fn the_difference_map_is_redrawn_after_a_delay_and_ignores_stale_results() {
        let field = Arc::new(graded_field());
        let key = |size: [u32; 2], threshold| MapKey { size, threshold };
        let mut map = DiffMap::default();
        let mut retired = Vec::new();
        // 表示に必要なキーが無ければ作らない。最初の画像は待たずに作る。
        assert!(map.due(&field).is_none());
        map.want(key([64, 32], 0));
        let first = map.due(&field).unwrap();
        assert!(first.regions);
        assert!(map.due(&field).is_none(), "already sent");
        let drawn = draw_map(first, || false).unwrap();
        assert!(map.accept(drawn, &field, 0, &mut retired));
        let image = map.image().unwrap().clone();
        assert_eq!(u32::from(image.size(0).width), 64);
        assert_eq!(map.regions().flatten().map(<[_]>::len), Some(3));
        // 同じキーなら作り直さない。寸法が変わったら60ms待つ。しきい値が同じなら枠は求めない。
        map.want(key([64, 32], 0));
        assert!(map.due(&field).is_none());
        map.want(key([16, 8], 0));
        assert!(
            map.due(&field).is_none(),
            "waits while the size keeps changing"
        );
        map.since = Instant::now() - MAP_DELAY;
        let smaller = map.due(&field).unwrap();
        assert!(!smaller.regions);
        // 1/4に縮小しても、離れた1画素の差は残る（左上の隣り合う2画素は1画素にまとまる）。
        let smaller = draw_map(smaller, || false).unwrap();
        assert_eq!(opaque(&smaller.image), 3);
        // 届く前に表示が変わった結果と、別の組（読み直す前）の不一致度から作った結果は捨てる。
        map.want(key([32, 16], 0));
        assert!(!map.accept(smaller, &field, 0, &mut retired));
        let other = Arc::new(graded_field());
        let foreign = draw_map(request(&other, key([32, 16], 0), true), || false).unwrap();
        assert!(!map.accept(foreign, &field, 0, &mut retired));
        assert_eq!(map.image().unwrap().id, image.id);
        assert!(retired.is_empty());
        // 置き換えた画像は解放待ちへ移す。
        map.since = Instant::now() - MAP_DELAY;
        let wanted = map.due(&field).unwrap();
        assert_eq!((wanted.key, wanted.regions), (key([32, 16], 0), false));
        assert!(map.accept(draw_map(wanted, || false).unwrap(), &field, 0, &mut retired));
        assert_eq!(retired.iter().map(|i| i.id).collect::<Vec<_>>(), [image.id]);
        assert_eq!(u32::from(map.image().unwrap().size(0).width), 32);
        // 枠は今のしきい値で求めたものだけを使う。
        map.want(key([32, 16], 100));
        map.since = Instant::now() - MAP_DELAY;
        let raised = draw_map(map.due(&field).unwrap(), || false).unwrap();
        assert!(map.accept(raised, &field, 105, &mut retired));
        assert_eq!(map.regions().flatten().map(<[_]>::len), Some(3));
        map.want(key([32, 16], 105));
        map.since = Instant::now() - MAP_DELAY;
        let raised = draw_map(map.due(&field).unwrap(), || false).unwrap();
        assert!(map.accept(raised, &field, 105, &mut retired));
        assert_eq!(map.regions().flatten().map(<[_]>::len), Some(2));
    }

    #[test]
    fn replaced_or_cancelled_map_requests_stop_and_only_the_latest_is_sent_again() {
        let field = Arc::new(graded_field());
        let key = |size: [u32; 2]| MapKey { size, threshold: 0 };
        let mut map = DiffMap::default();
        let mut retired = Vec::new();
        map.want(key([64, 32]));
        let first = map.due(&field).unwrap();
        // 作り終える前に表示が変わって次の要求を送ると、前の要求は中止される。その中止では
        // 送り直さない（新しい要求が作る）。
        map.want(key([32, 16]));
        map.since = Instant::now() - MAP_DELAY;
        let second = map.due(&field).unwrap();
        let replaced = first.generation;
        assert!(draw_map(first, || false).is_none(), "replaced");
        map.retry(replaced);
        assert!(
            map.due(&field).is_none(),
            "a replaced request is not sent again"
        );
        // 比較の世代が進んで中止された最新の要求は、同じ不一致度を表示している間（読み直しの
        // 失敗を含む）は送り直す。
        let cancelled = second.generation;
        assert!(draw_map(second, || true).is_none());
        map.retry(cancelled);
        let again = map.due(&field).unwrap();
        assert_eq!(again.key, key([32, 16]));
        // 作り終えた結果は、比較の世代によらず、同じ不一致度とキーなら反映する。
        let drawn = draw_map(again, || false).unwrap();
        assert!(map.accept(drawn, &field, 0, &mut retired));
        assert_eq!(u32::from(map.image().unwrap().size(0).width), 32);
        // 差分マップを手放すと、背景で作っている要求も中止する。
        map.want(key([16, 8]));
        map.since = Instant::now() - MAP_DELAY;
        let pending = map.due(&field).unwrap();
        map.retire(&mut retired);
        assert!(draw_map(pending, || false).is_none());
        assert_eq!(retired.len(), 1);
    }

    #[test]
    fn the_session_holds_and_retires_the_difference_map() {
        let mut session = session(&[[64, 32], [64, 32]]);
        session.field = Arc::new(graded_field());
        let key = MapKey {
            size: [64, 32],
            threshold: 0,
        };
        session.map.want(key);
        let request = session.map.due(&session.field).unwrap();
        let field = session.field.clone();
        let drawn = draw_map(request, || false).unwrap();
        assert!(session.map.accept(drawn, &field, 0, &mut Vec::new()));
        // 差分マップも台帳とGPU画像の再利用判定に含める。
        let map = session.map.image().unwrap().id;
        let images: Vec<_> = session.images().collect();
        assert_eq!(images.len(), 3);
        assert_eq!(images[2], (map, 64 * 32 * 4));
        // 差分マップの拡大の状態は、差分マップを表示しているときだけステータスに出す。
        session.map.resampling.disable(true, &mut Vec::new());
        session.layout = Layout::SideBySide;
        assert!(!session.resampling().0);
        session.layout = Layout::Difference;
        assert!(session.resampling().0);
        let mut retired = Vec::new();
        session.retire(&mut retired);
        assert!(retired.iter().any(|image| image.id == map));
        assert_eq!(retired.len(), 3);
    }

    #[test]
    fn files_lists_supported_files_only() {
        let directory = std::env::temp_dir().join(format!("nagame-compare-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("sub.png")).unwrap();
        for name in ["a.png", "b.txt", "c.WEBP"] {
            std::fs::write(directory.join(name), b"").unwrap();
        }
        let mut listed = files(&directory);
        listed.sort();
        assert_eq!(listed, [directory.join("a.png"), directory.join("c.WEBP")]);
        assert!(files(&directory.join("missing")).is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
