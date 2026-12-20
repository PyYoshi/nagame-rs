//! 画像一覧・並び順・フォルダ探索と、表示倍率・パンの計算。
//! デコードやWindow操作を持たず、AlbumとViewportの状態を扱う。PDFはページを持つ入れ物として
//! 扱い、開くとアルバムがそのページ列になる（docs/pdf-support.md）。拡張子のないファイルは、
//! 静止画の補助プロセスに中身を見分けさせて一覧に載せるかを決める（本体は中身を読まない）。

use crate::helpers::Helpers;
use crate::i18n::tr;
use crate::settings::{Settings, SortOrder};
use crate::still::{Class, Content};
use std::{
    cmp::Ordering,
    fs,
    path::{Path, PathBuf},
};

/// 一覧に含める画像の拡張子。増やしたら `packaging/linux/nagame.desktop` の `MimeType` にも
/// その形式の型を足す（テストが照合する）。
const EXTENSIONS: [&str; 16] = [
    "png", "jpg", "jpeg", "jpe", "gif", "bmp", "webp", "tif", "tiff", "ico", "icns", "jxl", "avif",
    "heif", "heic", "hif",
];

/// 拡張子から、一覧に含める対応形式か判定する。
pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| EXTENSIONS.contains(&s.to_ascii_lowercase().as_str()))
}

/// 拡張子がない（`photo`、ドットで始まる `.hidden`、ドットで終わる `photo.`）。一覧に載せるか、
/// PDFとして開くかは、静止画の補助プロセスに中身を見分けさせて決める。拡張子が対応形式でない
/// ファイル（`.txt`・`.dat` 等）は、中身によらず載せない。
pub fn extensionless(path: &Path) -> bool {
    path.extension()
        .is_none_or(|extension| extension.is_empty())
}

/// 一覧を作る途中で、結果を待つ人がいなくなった（`resolve` が捨てる）。
const CANCELLED: &str = "cancelled";

/// ファイル名の自然順に並べる（同順ならパスの順）。画像の一覧と入れ物の一覧で共用する。
fn sort_naturally(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        natural_cmp(
            &a.file_name().unwrap().to_string_lossy(),
            &b.file_name().unwrap().to_string_lossy(),
        )
        .then_with(|| a.cmp(b))
    });
}

/// 自然順の比較。大文字小文字を区別せず、数字の並びは先頭の0を除いた桁数と文字で比べる
/// （整数に変換しないので桁あふれしない）。同順なら元の文字列で決める。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a_lower = a.to_lowercase();
    let b_lower = b.to_lowercase();
    let (a_bytes, b_bytes) = (a_lower.as_bytes(), b_lower.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a_bytes.len() && j < b_bytes.len() {
        if a_bytes[i].is_ascii_digit() && b_bytes[j].is_ascii_digit() {
            let (start_i, start_j) = (i, j);
            while i < a_bytes.len() && a_bytes[i].is_ascii_digit() {
                i += 1;
            }
            while j < b_bytes.len() && b_bytes[j].is_ascii_digit() {
                j += 1;
            }
            let x = a_lower[start_i..i].trim_start_matches('0');
            let y = b_lower[start_j..j].trim_start_matches('0');
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
        } else {
            let order = a_bytes[i].cmp(&b_bytes[j]);
            if order != Ordering::Equal {
                return order;
            }
            i += 1;
            j += 1;
        }
    }
    (a_bytes.len() - i)
        .cmp(&(b_bytes.len() - j))
        .then_with(|| a.cmp(b))
}

/// アルバムの1項目。画像ファイル、またはPDFの1ページ。
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    /// PDFのページ。画像ファイルではNone。
    pub page: Option<Page>,
}
impl Entry {
    pub fn file(path: PathBuf) -> Self {
        Self { path, page: None }
    }
    /// 画素を展開せずに得る縦横の大きさ（向き情報を反映、利用者の追加回転は含まない）。
    /// 比率だけを使う（見開きで横長のページを単独表示するかの判定）。PDFは論理寸法。画像は静止画の
    /// 補助プロセスで、classの要求として調べる（ワーカーとバックグラウンドのタスクから呼ぶ）。
    /// cancelledがtrueになったら待つのをやめる（待つ人がいなくなった仕事は、補助プロセスの規則で
    /// 止まる）。それまでは「調べる」の時間制限まで待つ。
    pub fn proportions(
        &self,
        still: &crate::still::Client,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<[f32; 2], String> {
        match self.page {
            Some(page) => Ok(page.size),
            None => still
                .probe(
                    &self.path,
                    crate::memory::current(0).still,
                    class,
                    cancelled,
                )
                .map(|probed| [probed.width as f32, probed.height as f32])
                .map_err(crate::failure::message),
        }
    }
}

/// PDFのページ。indexは0から、sizeは論理寸法（pt。回転とCropBoxを反映）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Page {
    pub index: u32,
    pub size: [f32; 2],
}

/// 1つのフォルダにある対応画像、または1つのPDFのページの一覧と、表示中の位置。
#[derive(Default, Clone)]
pub struct Album {
    /// フォルダ。PDFのアルバムではPDFのパス。
    pub directory: PathBuf,
    pub entries: Vec<Entry>,
    pub index: usize,
    /// PDFのページ列。並べ替えず、常に文書順。
    pub document: bool,
    /// 開けなかったPDF（同階層の隣接移動で、空の一覧として移った）の理由。
    pub failure: Option<String>,
}

impl Album {
    /// ファイルならそのフォルダを開いてそのファイルを選び、フォルダなら先頭を選ぶ。並びは自然順。
    /// PDFならそのページ列を開いて先頭のページを選ぶ。拡張子のないファイルは、静止画の補助プロセスが
    /// 画像と見分けたものだけを一覧に載せ、直接開いたものがPDFならページ列として開く（フォルダの
    /// 探索の入れ物にはしない）。cancelledがtrueになったら、見分けるのをやめて失敗する。
    pub fn open(
        path: &Path,
        helpers: &Helpers,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        let folder = path.is_dir();
        if !folder && crate::pdf::is_pdf(&path) {
            return Self::open_document(&path, &helpers.pdf);
        }
        if !folder && !supported(&path) {
            // 通常のファイルでないもの（デバイス等）は、見分けるために開くこともしない。
            if !extensionless(&path) || !path.is_file() {
                return Err(tr!("supported-formats"));
            }
            match helpers
                .still
                .identify(&path, Class::Open, cancelled)
                .map_err(crate::failure::message)?
            {
                Content::Image => {}
                Content::Pdf => return Self::open_document(&path, &helpers.pdf),
                Content::Other => return Err(tr!("supported-formats")),
            }
        }
        let directory = if folder {
            path.as_path()
        } else {
            path.parent().ok_or(tr!("parent-missing"))?
        };
        let mut paths = Vec::new();
        for entry in fs::read_dir(directory).map_err(|e| e.to_string())? {
            let candidate = entry.map_err(|e| e.to_string())?.path();
            // 直接開いたファイルは、上で見分けてある。
            if candidate.is_file() && (candidate == path || listed(&candidate, helpers, cancelled)?)
            {
                paths.push(candidate);
            }
        }
        sort_naturally(&mut paths);

        let index = paths.iter().position(|p| p == &path).unwrap_or(0);
        Ok(Self {
            entries: paths.into_iter().map(Entry::file).collect(),
            index,
            directory: directory.to_path_buf(),
            document: false,
            failure: None,
        })
    }

    /// PDFのページ列。ページ数と寸法は補助プロセスで一度に取得する。
    fn open_document(path: &Path, pdf: &crate::pdf::Client) -> Result<Self, String> {
        let pages = pdf.open(path).map_err(crate::failure::message)?;
        Ok(Self {
            directory: path.to_path_buf(),
            entries: pages
                .into_iter()
                .enumerate()
                .map(|(index, size)| Entry {
                    path: path.to_path_buf(),
                    page: Some(Page {
                        index: index as u32,
                        size,
                    }),
                })
                .collect(),
            index: 0,
            document: true,
            failure: None,
        })
    }

    /// 利用者が選んだファイル・フォルダを開く。画像がなくPDFだけがあるフォルダなら、
    /// 先頭のPDFを開く（親フォルダへの移動では使わない。直前のPDFへ戻ってしまうため）。
    pub fn open_selected(
        path: &Path,
        helpers: &Helpers,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let album = Self::open(path, helpers, cancelled)?;
        if !album.document
            && album.entries.is_empty()
            && let Some(first) = directories(&album.directory)
                .into_iter()
                .find(|path| crate::pdf::is_pdf(path))
        {
            // 最後の見分けが中止されても、一覧は空で返る。PDFを開く（中止できない）前に確かめる。
            if cancelled() {
                return Err(CANCELLED.into());
            }
            return Self::open(&first, helpers, cancelled);
        }
        Ok(album)
    }

    /// 見開きで現在の項目と並べる項目（mangaのとき次の項目）。読み込みの要求と、F5で失敗の記録を
    /// 消す対象が同じ規則で使う（表示できたページ数には依らない）。
    pub fn second(&self, manga: bool) -> Option<&Entry> {
        if manga {
            self.entries.get(self.index + 1)
        } else {
            None
        }
    }

    /// 画像の一覧があるフォルダ。PDFのアルバムではPDFのあるフォルダ。
    pub fn location(&self) -> Option<&Path> {
        if self.directory.as_os_str().is_empty() {
            None
        } else if self.document {
            self.directory.parent()
        } else {
            Some(&self.directory)
        }
    }

    /// 設定の並び順に並べ替える。表示中の画像は選んだままにする。PDFのページ列は並べ替えない。
    pub fn sort(&mut self, settings: &Settings) {
        if self.document {
            return;
        }
        let selected = self.current_path().map(PathBuf::from);
        let mut items: Vec<_> = std::mem::take(&mut self.entries)
            .into_iter()
            .map(|entry| entry.path)
            .map(|path| {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let extension = path
                    .extension()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase();
                let metadata = if matches!(settings.sort, SortOrder::Modified | SortOrder::Size) {
                    fs::metadata(&path).ok()
                } else {
                    None
                };
                let modified = metadata.as_ref().and_then(|m| m.modified().ok());
                let size = metadata.map(|m| m.len()).unwrap_or(0);
                (path, name, extension, modified, size)
            })
            .collect();
        items.sort_by(|a, b| {
            let names = if settings.natural_sort {
                natural_cmp(&a.1, &b.1)
            } else {
                a.1.to_lowercase().cmp(&b.1.to_lowercase())
            };
            let order = match settings.sort {
                SortOrder::Modified => a.3.cmp(&b.3),
                SortOrder::Size => a.4.cmp(&b.4),
                SortOrder::Extension => a.2.cmp(&b.2),
                _ => Ordering::Equal,
            };
            order.then(names).then_with(|| a.0.cmp(&b.0))
        });
        if settings.sort == SortOrder::Random {
            let mut seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64
                | 1;
            for i in (1..items.len()).rev() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                items.swap(i, seed as usize % (i + 1));
            }
        }
        if settings.reverse {
            items.reverse();
        }
        self.entries = items.into_iter().map(|item| Entry::file(item.0)).collect();
        self.index = selected
            .and_then(|path| self.entries.iter().position(|e| e.path == path))
            .unwrap_or(0);
    }

    /// 先読みする前後の項目。見開き（spread）では次の見開き（2ページ先から2枚）と前の2枚。
    /// 端では反対側へ回り込む。表示中の項目と重複は除く。
    pub fn neighbours(&self, spread: bool) -> Vec<Entry> {
        let length = self.entries.len() as isize;
        if length < 2 {
            return vec![];
        }
        let steps: &[isize] = if spread { &[2, 3, -2, -1] } else { &[1, -1] };
        let mut indices = Vec::new();
        for step in steps {
            let index = (self.index as isize + step).rem_euclid(length) as usize;
            if index != self.index && !indices.contains(&index) {
                indices.push(index);
            }
        }
        indices
            .into_iter()
            .map(|index| self.entries[index].clone())
            .collect()
    }

    /// 前後のフォルダを開く。adjacentなら同じ階層の隣のフォルダ（画像がなくてもよい）、
    /// そうでなければサブフォルダを含む深さ優先の順で、次に画像があるフォルダ。
    /// 並べ替えと選択位置は呼び出し側が決め直す。cancelledがtrueになったら探すのをやめる。
    pub fn folder(
        &self,
        direction: isize,
        adjacent: bool,
        helpers: &Helpers,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let mut directory = self.directory.clone();
        for _ in 0..4096 {
            // 開けなかったフォルダは飛ばすので、中止の失敗もここで確かめる。
            if cancelled() {
                return Err(CANCELLED.into());
            }
            directory = next_directory(&directory, direction, adjacent)
                .ok_or(tr!("destination-missing"))?;
            match Self::open(&directory, helpers, cancelled) {
                Ok(mut album) if adjacent || !album.entries.is_empty() => {
                    if direction < 0 {
                        album.index = album.entries.len().saturating_sub(1);
                    }
                    return Ok(album);
                }
                // 開けないPDFは、画像がある前後のフォルダを探す移動では飛ばす。同階層の隣接移動
                // では空の一覧として移って理由を示す（次の移動でその先へ進めるように）。
                Err(error) if adjacent && crate::pdf::is_pdf(&directory) => {
                    return Ok(Self {
                        directory,
                        document: true,
                        failure: Some(error),
                        ..Self::default()
                    });
                }
                _ => {}
            }
        }
        Err(tr!("search-limit"))
    }

    pub fn parent(&self, helpers: &Helpers, cancelled: &dyn Fn() -> bool) -> Result<Self, String> {
        let parent = self.directory.parent().ok_or(tr!("parent-missing"))?;
        let mut album = Self::open(parent, helpers, cancelled)?;
        album.index = album.entries.len().saturating_sub(1);
        Ok(album)
    }

    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.index)
    }

    pub fn current_path(&self) -> Option<&Path> {
        self.current().map(|entry| entry.path.as_path())
    }

    pub fn step(&mut self, delta: isize) {
        if !self.entries.is_empty() {
            self.index =
                (self.index as isize + delta).rem_euclid(self.entries.len() as isize) as usize;
        }
    }
}

/// 通常のファイルcandidateを、フォルダの画像一覧に載せるか。拡張子が対応形式ならそのまま載せる。
/// 拡張子がなければ、静止画の補助プロセスが画像と見分けたものだけを載せる（見分けられなかったもの
/// （読めない・異常終了等）とPDFは載せない）。拡張子が対応形式でなければ、見分けずに載せない。
fn listed(
    candidate: &Path,
    helpers: &Helpers,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    if supported(candidate) {
        return Ok(true);
    }
    if !extensionless(candidate) {
        return Ok(false);
    }
    if cancelled() {
        return Err(CANCELLED.into());
    }
    Ok(helpers.still.identify(candidate, Class::Open, cancelled) == Ok(Content::Image))
}

/// parent直下の入れ物（サブフォルダとPDF）を自然順に並べる。PDFは子を持たない入れ物。
fn directories(parent: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                || (crate::pdf::is_pdf(&entry.path()) && entry.path().is_file())
        })
        .map(|entry| entry.path())
        .collect();
    sort_naturally(&mut paths);
    paths
}

fn next_directory(directory: &Path, direction: isize, adjacent: bool) -> Option<PathBuf> {
    if direction > 0
        && !adjacent
        && let Some(child) = directories(directory).into_iter().next()
    {
        return Some(child);
    }
    let mut cursor = directory.to_path_buf();
    loop {
        let parent = cursor.parent()?;
        let mut siblings = directories(parent);
        // 直接開いた拡張子のないPDFは、入れ物の一覧（拡張子で決める）に無い。そこから出発する
        // ときは、同じ並びの位置に入れて前後を決める。ファイルの出発点に限る（消えたフォルダから
        // 出発したときは、今までどおり移動先がない）。
        if cursor.is_file() && !siblings.contains(&cursor) {
            siblings.push(cursor.clone());
            sort_naturally(&mut siblings);
        }
        let index = siblings.iter().position(|p| p == &cursor)?;
        let next = index as isize + direction;
        if next >= 0 && next < (siblings.len() as isize) {
            let mut target = siblings[next as usize].clone();
            if direction < 0 && !adjacent {
                while let Some(child) = directories(&target).into_iter().last() {
                    target = child;
                }
            }
            return Some(target);
        }
        if adjacent {
            return None;
        }
        if direction < 0 {
            return Some(parent.to_path_buf());
        }
        cursor = parent.to_path_buf();
    }
}

/// 表示倍率とパン。fitならウィンドウに合わせ、そうでなければzoomを使う。
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub fit: bool,
    pub zoom: f32,
    /// fitのとき、元の大きさより拡大するか。
    pub fit_upscale: bool,
    /// 画面中央からの画像のずれ（論理ピクセル）。
    pub pan: [f32; 2],
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            fit: true,
            zoom: 1.0,
            fit_upscale: false,
            pan: [0.0; 2],
        }
    }
}

impl Viewport {
    /// 表示倍率。fitならareaに収まる倍率（fit_upscaleでなければ等倍まで）。
    pub fn scale(&self, image: [f32; 2], area: [f32; 2]) -> f32 {
        if self.fit {
            (area[0] / image[0].max(1.0))
                .min(area[1] / image[1].max(1.0))
                .clamp(0.001, if self.fit_upscale { 32.0 } else { 1.0 })
        } else {
            self.zoom
        }
    }

    /// 現在の倍率にfactorを掛けて手動倍率にする（0.01〜32倍）。画面中央の位置を保つ。
    pub fn zoom_by(&mut self, factor: f32, image: [f32; 2], area: [f32; 2]) {
        let old = self.scale(image, area);
        self.zoom = (old * factor).clamp(0.01, 32.0);
        self.fit = false;
        for p in &mut self.pan {
            *p *= self.zoom / old;
        }
        self.clamp(image, area);
    }

    /// 画像が画面からはみ出す分だけパンできるよう制限する。収まる向きは中央に置く。
    pub fn clamp(&mut self, image: [f32; 2], area: [f32; 2]) {
        let scale = self.scale(image, area);
        for i in 0..2 {
            let limit = ((image[i] * scale - area[i]) / 2.0).max(0.0);
            self.pan[i] = self.pan[i].clamp(-limit, limit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_registers_every_supported_extension() {
        let desktop = include_str!("../packaging/linux/nagame.desktop");
        let registered: Vec<&str> = desktop
            .lines()
            .find_map(|line| line.strip_prefix("MimeType="))
            .unwrap()
            .split_terminator(';')
            .collect();
        // shared-mime-infoが拡張子に割り当てる正式な型。ファイルマネージャーはこの型で
        // アプリを探すので、別名（ICOの `image/x-icon` など）だけでは関連付かない環境がある。
        let mime = |extension: &str| match extension {
            "png" => "image/png",
            "jpg" | "jpeg" | "jpe" => "image/jpeg",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            "webp" => "image/webp",
            "tif" | "tiff" => "image/tiff",
            "ico" => "image/vnd.microsoft.icon",
            "icns" => "image/x-icns",
            "jxl" => "image/jxl",
            "avif" => "image/avif",
            "heif" | "heic" | "hif" => "image/heif",
            other => panic!("{other} has no MIME type in this test"),
        };
        for extension in EXTENSIONS {
            assert!(supported(Path::new(&format!(
                "a.{}",
                extension.to_uppercase()
            ))));
            assert!(registered.contains(&mime(extension)), "{extension}");
        }
        assert!(registered.contains(&"application/pdf"));
        assert!(!supported(Path::new("a.txt")) && !supported(Path::new("png")));
    }

    #[test]
    fn natural_order_handles_large_numbers_and_japanese() {
        let mut names = [
            "画像10.PNG",
            "画像2.png",
            "画像1.png",
            "画像9999999999999999999999.png",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names[0], "画像1.png");
        assert_eq!(names[1], "画像2.png");
        assert_eq!(names[2], "画像10.PNG");
        assert_ne!(natural_cmp("a01.png", "a1.png"), Ordering::Equal);
    }

    #[test]
    fn navigation_wraps_both_ends_and_empty_is_safe() {
        let mut album = Album {
            entries: vec![Entry::file("1.png".into()), Entry::file("2.png".into())],
            ..Album::default()
        };
        album.step(-1);
        assert_eq!(album.index, 1);
        album.step(1);
        assert_eq!(album.index, 0);
        Album::default().step(-1);
    }

    #[test]
    fn fit_does_not_enlarge_and_pan_stays_in_bounds() {
        let mut view = Viewport::default();
        assert_eq!(view.scale([100., 50.], [800., 600.]), 1.);
        assert_eq!(view.scale([1600., 800.], [800., 600.]), 0.5);
        view.zoom_by(4., [1600., 800.], [800., 600.]);
        view.pan = [9999., -9999.];
        view.clamp([1600., 800.], [800., 600.]);
        assert_eq!(view.pan, [1200., -500.]);
        view.zoom_by(0.00001, [1600., 800.], [800., 600.]);
        assert_eq!(view.pan, [0., 0.]);
        assert_eq!(view.zoom, 0.01);
    }

    #[test]
    fn spreads_pair_the_next_entry_whatever_was_shown() {
        let album = Album {
            entries: ["/r/1.png", "/r/2.png", "/r/3.png"]
                .map(|path| Entry::file(path.into()))
                .to_vec(),
            index: 1,
            ..Album::default()
        };
        // 見開きでは次の項目。読み込みが失敗して1ページも表示できていなくても同じ（F5で消す対象）。
        assert_eq!(
            album.second(true).map(|entry| entry.path.as_path()),
            Some(Path::new("/r/3.png"))
        );
        assert_eq!(album.second(false), None);
        let last = Album { index: 2, ..album };
        assert_eq!(last.second(true), None);
    }

    #[test]
    fn proportions_stop_waiting_when_cancelled() {
        let helpers = crate::helpers::Helpers::new();
        let path =
            std::env::temp_dir().join(format!("nagame-proportions-{}.png", std::process::id()));
        image::RgbaImage::new(6, 3).save(&path).unwrap();
        let entry = Entry::file(path.clone());
        let class = crate::still::Class::Current;
        assert_eq!(
            entry.proportions(&helpers.still, class, || false),
            Ok([6., 3.])
        );
        // 待つのをやめれば、補助プロセスの答えを待たずに失敗する。
        let start = std::time::Instant::now();
        assert!(entry.proportions(&helpers.still, class, || true).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn album_filters_directories_and_preserves_selected_file() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-album-{}", std::process::id()));
        fs::create_dir_all(root.join("folder.png")).unwrap();
        for name in ["10.png", "2.PNG", "20.JPE", "notes.txt"] {
            fs::write(root.join(name), []).unwrap();
        }
        let album = Album::open(&root.join("10.png"), &helpers, &|| false).unwrap();
        assert_eq!(album.entries.len(), 3);
        assert_eq!(album.index, 1);
        assert_eq!(
            Album::open(&root.join("20.JPE"), &helpers, &|| false)
                .unwrap()
                .index,
            2
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;
    #[test]
    fn folder_navigation_distinguishes_tree_siblings_and_parent() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-folders-{}", std::process::id()));
        for name in ["01/child", "02-empty", "03"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        for name in ["01/1.png", "01/2.png", "01/child/1.avif", "03/1.heic"] {
            fs::write(root.join(name), []).unwrap();
        }
        let album = Album::open(&root.join("01"), &helpers, &|| false).unwrap();
        let child = album.folder(1, false, &helpers, &|| false).unwrap();
        assert!(child.directory.ends_with("01/child"));
        let sibling = album.folder(1, true, &helpers, &|| false).unwrap();
        assert!(sibling.directory.ends_with("02-empty"));
        assert!(sibling.entries.is_empty());
        let next = child.folder(1, false, &helpers, &|| false).unwrap();
        assert!(next.directory.ends_with("03"));
        let previous = next.folder(-1, false, &helpers, &|| false).unwrap();
        assert_eq!(previous.directory, child.directory);
        let parent = child.parent(&helpers, &|| false).unwrap();
        assert_eq!(parent.index, 1);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod sort_tests {
    use super::*;
    #[test]
    fn sorting_preserves_selection_and_supports_size_reverse_and_lexical_names() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-sort-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        for (name, size) in [("1.png", 3), ("2.png", 1), ("10.png", 2)] {
            fs::write(root.join(name), vec![0; size]).unwrap();
        }
        let mut album = Album::open(&root.join("2.png"), &helpers, &|| false).unwrap();
        album.sort(&Settings {
            sort: SortOrder::Size,
            ..Settings::default()
        });
        assert!(album.entries[0].path.ends_with("2.png"));
        assert!(album.entries[2].path.ends_with("1.png"));
        assert_eq!(album.index, 0);
        album.sort(&Settings {
            natural_sort: false,
            ..Settings::default()
        });
        assert!(album.entries[1].path.ends_with("10.png"));
        assert_eq!(album.index, 2);
        album.sort(&Settings {
            reverse: true,
            ..Settings::default()
        });
        assert!(album.entries[0].path.ends_with("10.png"));
        assert!(album.current_path().unwrap().ends_with("2.png"));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod document_tests {
    use super::*;
    use crate::pdf::synthetic::{Page as SyntheticPage, pdf};

    fn pages(count: usize) -> Vec<u8> {
        let page = SyntheticPage {
            size: [100., 150.],
            ..SyntheticPage::default()
        };
        pdf(&vec![page; count], false)
    }

    #[test]
    fn documents_open_as_page_lists_that_keep_document_order() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-document-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("book.pdf"), pages(3)).unwrap();
        let mut album = Album::open(&root.join("book.pdf"), &helpers, &|| false).unwrap();
        assert!(album.document);
        assert_eq!(album.entries.len(), 3);
        assert_eq!(album.index, 0);
        assert_eq!(
            album.entries[2].page,
            Some(Page {
                index: 2,
                size: [100., 150.]
            })
        );
        assert_eq!(
            album.location(),
            Some(root.canonicalize().unwrap().as_path())
        );
        album.index = 1;
        album.sort(&Settings {
            reverse: true,
            ..Settings::default()
        });
        assert_eq!(album.entries[0].page.unwrap().index, 0);
        assert_eq!(album.index, 1);
        // 見開きでは次の見開き（2ページ先から）と前の2ページを先読みする。
        let spread: Vec<_> = album
            .neighbours(true)
            .iter()
            .map(|entry| entry.page.unwrap().index)
            .collect();
        assert_eq!(spread, [0, 2]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folder_moves_treat_documents_as_containers_and_skip_unreadable_ones() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-shelf-{}", std::process::id()));
        fs::create_dir_all(root.join("shelf")).unwrap();
        fs::write(root.join("shelf/vol1.pdf"), pages(2)).unwrap();
        fs::write(root.join("shelf/vol2-broken.pdf"), b"%PDF-1.7\nbroken").unwrap();
        fs::write(root.join("shelf/vol3.pdf"), pages(1)).unwrap();
        fs::write(root.join("cover.png"), []).unwrap();
        // PDFだけのフォルダを選んだら先頭のPDFを開く。親フォルダへの移動では開かない。
        let first = Album::open_selected(&root.join("shelf"), &helpers, &|| false).unwrap();
        assert!(first.document && first.directory.ends_with("vol1.pdf"));
        let parent = first.parent(&helpers, &|| false).unwrap();
        assert!(!parent.document && parent.entries.is_empty());
        // 画像がある前後のフォルダを探す移動では、開けないPDFを飛ばす。
        let next = first.folder(1, false, &helpers, &|| false).unwrap();
        assert!(next.directory.ends_with("vol3.pdf"));
        let back = next.folder(-1, false, &helpers, &|| false).unwrap();
        assert!(back.directory.ends_with("vol1.pdf"));
        assert_eq!(back.index, 1);
        // 同階層の隣接移動では、空の一覧として移って理由を示し、次の移動でその先へ進める。
        let broken = first.folder(1, true, &helpers, &|| false).unwrap();
        assert!(broken.directory.ends_with("vol2-broken.pdf") && broken.entries.is_empty());
        assert_eq!(
            broken.failure,
            Some(crate::failure::message(nagame_codec::Failure::Corrupt(
                None
            )))
        );
        assert!(
            broken
                .folder(1, true, &helpers, &|| false)
                .unwrap()
                .directory
                .ends_with("vol3.pdf")
        );
        // 画像のフォルダからは、子の入れ物としてPDFへ入る。
        let images = Album::open(&root.join("cover.png"), &helpers, &|| false).unwrap();
        assert!(
            images
                .folder(1, false, &helpers, &|| false)
                .unwrap()
                .directory
                .ends_with("vol1.pdf")
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod extensionless_tests {
    use super::*;
    use crate::pdf::synthetic::{Page as SyntheticPage, pdf};

    /// 2×2のPNG（拡張子によらずPNGで書く）。
    fn png(path: &Path) {
        image::RgbaImage::new(2, 2)
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    fn names(album: &Album) -> Vec<String> {
        album
            .entries
            .iter()
            .map(|entry| {
                entry
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn extensionless_images_are_listed_and_opened_by_their_contents() {
        let helpers = crate::helpers::Helpers::new();
        let root =
            std::env::temp_dir().join(format!("nagame-extensionless-{}", std::process::id()));
        fs::create_dir_all(root.join("06")).unwrap();
        // 拡張子のない画像（ドットで始まる・終わる名前も、中身が画像なら載る）。
        for name in ["02", "10.", ".hidden", "03.png"] {
            png(&root.join(name));
        }
        // 中身が画像でない拡張子のないファイルと、PDFは載らない。拡張子が対応形式でなければ、
        // 中身が画像でも載らない（見分けない）。
        fs::write(root.join("01"), b"plain text").unwrap();
        fs::write(root.join(".DS_Store"), b"\0\0\0\x01Bud1").unwrap();
        fs::write(root.join("05"), b"%PDF-1.7\n").unwrap();
        fs::copy(root.join("02"), root.join("04.txt")).unwrap();
        // 補助プロセスへ渡さない擬似ファイルへのリンクは、見分けられないので載らない。
        std::os::unix::fs::symlink("/proc/self/mem", root.join("mem")).unwrap();
        let mut album = Album::open(&root, &helpers, &|| false).unwrap();
        assert_eq!(names(&album), [".hidden", "02", "03.png", "10."]);
        // 拡張子順では、拡張子のないファイル（空の拡張子）が先に並ぶ。
        album.sort(&Settings {
            sort: SortOrder::Extension,
            ..Settings::default()
        });
        assert_eq!(names(&album), [".hidden", "02", "10.", "03.png"]);
        // 直接開いた拡張子のない画像を選ぶ。
        let opened = Album::open(&root.join("02"), &helpers, &|| false).unwrap();
        assert_eq!(names(&opened), [".hidden", "02", "03.png", "10."]);
        assert!(opened.current_path().unwrap().ends_with("02"));
        for name in ["01", "04.txt"] {
            assert_eq!(
                Album::open(&root.join(name), &helpers, &|| false).err(),
                Some(tr!("supported-formats")),
                "{name}"
            );
        }
        // 通常のファイルでないものは、見分けるために開くこともしない（開けば「読めない」になる）。
        assert_eq!(
            Album::open(Path::new("/dev/null"), &helpers, &|| false).err(),
            Some(tr!("supported-formats"))
        );
        // 見分けられなかったものは、その理由のエラー。
        assert_eq!(
            Album::open(&root.join("mem"), &helpers, &|| false).err(),
            Some(crate::failure::message(nagame_codec::Failure::Io))
        );
        // 結果を待つ人がいなくなれば、見分けるのをやめる。
        assert_eq!(
            Album::open(&root, &helpers, &|| true).err().as_deref(),
            Some(CANCELLED)
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// 前後のフォルダの探索は、開けないフォルダを飛ばして探し続けるので、中止の失敗を飛ばす理由と
    /// 取り違えないよう、繰り返しのたびに中止を確かめる（拡張子のないファイルが無くても止まる）。
    #[test]
    fn folder_search_stops_when_cancelled() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-search-{}", std::process::id()));
        for name in ["01", "02-empty", "03"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        png(&root.join("01/1.png"));
        png(&root.join("03/1.png"));
        let album = Album::open(&root.join("01"), &helpers, &|| false).unwrap();
        assert!(
            album
                .folder(1, false, &helpers, &|| false)
                .unwrap()
                .directory
                .ends_with("03")
        );
        for adjacent in [false, true] {
            assert_eq!(
                album
                    .folder(1, adjacent, &helpers, &|| true)
                    .err()
                    .as_deref(),
                Some(CANCELLED)
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extensionless_pdfs_open_as_documents_only_when_opened_directly() {
        let helpers = crate::helpers::Helpers::new();
        let root = std::env::temp_dir().join(format!("nagame-bare-pdf-{}", std::process::id()));
        for name in ["shelf/a", "shelf/c"] {
            fs::create_dir_all(root.join(name)).unwrap();
            png(&root.join(name).join("1.png"));
        }
        let page = SyntheticPage {
            size: [100., 150.],
            ..SyntheticPage::default()
        };
        fs::write(root.join("shelf/book"), pdf(&vec![page; 2], false)).unwrap();
        let never = || false;
        let book = Album::open(&root.join("shelf/book"), &helpers, &never).unwrap();
        assert!(book.document && book.directory.ends_with("book"));
        assert_eq!(book.entries.len(), 2);
        // 入れ物の一覧（拡張子で決める）に無い出発点からも、同じ並びで前後のフォルダへ移れる。
        for (direction, adjacent, expected) in [
            (1, false, "c"),
            (-1, false, "a"),
            (1, true, "c"),
            (-1, true, "a"),
        ] {
            let target = book.folder(direction, adjacent, &helpers, &never).unwrap();
            assert!(
                target.directory.ends_with(expected),
                "{direction} {adjacent}: {:?}",
                target.directory
            );
        }
        // 開き直し（F5）でもページ列。親フォルダへ移ると、PDFを含まない一覧になる。
        let reloaded = Album::open(&book.directory, &helpers, &never).unwrap();
        assert!(reloaded.document && reloaded.entries.len() == 2);
        let parent = book.parent(&helpers, &never).unwrap();
        assert!(!parent.document && parent.directory.ends_with("shelf"));
        // フォルダの探索では入れ物にせず、フォルダの一覧にも載せない。
        let a = Album::open(&root.join("shelf/a"), &helpers, &never).unwrap();
        assert!(
            a.folder(1, true, &helpers, &never)
                .unwrap()
                .directory
                .ends_with("c")
        );
        let shelf = Album::open_selected(&root.join("shelf"), &helpers, &never).unwrap();
        assert!(!shelf.document && shelf.entries.is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
