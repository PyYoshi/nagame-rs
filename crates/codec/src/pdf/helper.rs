//! 補助プロセスの処理。PDFiumを読み込み、本体から受け取った記述子のPDFを開いて、
//! ページをmemfdへBGRAで描く。PDFiumを呼ぶのはこのプロセスの1本のスレッドだけ。

use super::{
    BASE_DPI, HOMES_ENV, LIBRARY_ENV, MAX_SIDE, Mode, PAGE_SIDE, Refused, Request, Response,
    decode_paths,
};
use nagame_helper::{Connection, Ended, Identity, sandbox};
use pdfium_render::prelude::*;
use std::{
    collections::VecDeque,
    fs::File,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
};

/// 開いたままにする文書の数。見開きと前後のページで同じ文書を使い回す。
const DOCUMENTS: usize = 2;
/// 画像主体とみなす、1枚の画像がページを覆う割合。
const DOMINANT_COVERAGE: f32 = 0.9;
/// 文字・図形を含むページで、基準解像度に画像の解像度を反映する画像の覆う割合。
const LARGE_COVERAGE: f32 = 0.5;
/// 画像の解像度が極端に低い場合の下限（1ptあたりの画素数。36 DPI）。
const MIN_SCALE: f32 = 0.5;
/// 寸法を読めないページの仮の論理寸法（US Letter）。
const PLACEHOLDER: [f32; 2] = [612., 792.];

/// PDFiumとフォントを読み込み（準備の5）、権限を絞って（6・7）、準備完了を返す（8）。PDFiumと、
/// 読み取りを許したディレクトリー（フォント）、掛けた制限を返す。補助プロセスの本体と、テスト用の
/// 役割が同じ準備を通る。PDFiumを読み込めなければ本体へ知らせてNone、権限を絞れなければNone。
pub(super) fn prepare(
    connection: &Connection,
) -> Option<(&'static Pdfium, Vec<PathBuf>, sandbox::Report)> {
    let library = std::env::var_os(LIBRARY_ENV).map(PathBuf::from);
    let Some((pdfium, fonts)) = library.as_deref().and_then(load) else {
        connection.unavailable();
        return None;
    };
    // 以後はフォントのディレクトリーを読むだけ。PDFは記述子で受け取る。
    // ホームディレクトリーの候補は本体が求めて渡す（補助プロセスの中でNSSを呼ばず、自分の
    // $HOMEも見ない）。無いか読めなければ、/だけを除く。
    let homes = std::env::var(HOMES_ENV)
        .ok()
        .and_then(|text| decode_paths(&text))
        .unwrap_or_default();
    let fonts = readable_directories(fonts, &homes);
    let readable: Vec<&Path> = fonts.iter().map(PathBuf::as_path).collect();
    let restricted = connection.restrict(&readable, &rules()).ok()?;
    if std::env::var_os("NAGAME_PROFILE").is_some() {
        eprintln!("pdf helper restricted: {restricted:?}");
    }
    connection.ready(restricted).ok()?;
    Some((pdfium, fonts, restricted))
}

/// PDFの役割が基本の項目に足すseccompの項目。PDFiumとfontconfigは、権限を絞った後にスレッドを
/// 作らない（計測で確かめた）。乗っ取られた補助プロセスがスレッドを作り続けて、利用者のタスク数の
/// 上限を使い切ることを防ぐ（clone3は基本の項目がENOSYSにする）。
pub(super) fn rules() -> Vec<sandbox::Rule> {
    vec![sandbox::Rule::deny(libc::SYS_clone)]
}

/// 読み取りを許すフォントのディレクトリー。`/`・ホームディレクトリーそのもの・その祖先を除く
/// （fontconfigの設定の `<dir>~</dir>` 等で、利用者のファイル全体を読めるようにしない。
/// `~/.fonts` 等のホームディレクトリーの下は許す）。homesは本体が渡したホームディレクトリーの候補
/// （本体の `$HOME` とパスワードデータベースの `pw_dir`。違えば両方を基準にする）。同じかどうかは経路の文字列では
/// なく `(st_dev, st_ino)` で比べ、ホームディレクトリーから `..` を根までたどった列のどれかと同じ
/// ディレクトリーを除く（シンボリックリンクやbind mountの別名でも除ける）。根は常に除くので、
/// ホームディレクトリーが1つも分からなければ `/` だけを除く。存在しないものも除く。
/// シンボリックリンクのディレクトリーは、Landlockが実体で判定するため実体も許す。
pub(super) fn readable_directories(candidates: Vec<PathBuf>, homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut excluded: Vec<(u64, u64)> = Path::new("/")
        .metadata()
        .ok()
        .map(node)
        .into_iter()
        .collect();
    for home in homes {
        excluded.extend(ancestry(home));
    }
    let mut readable = Vec::new();
    for path in candidates {
        let (Ok(resolved), Ok(metadata)) = (path.canonicalize(), path.metadata()) else {
            continue;
        };
        if excluded.contains(&node(metadata)) {
            continue;
        }
        readable.push(path);
        readable.push(resolved);
    }
    readable.sort();
    readable.dedup();
    readable
}

/// ファイルの同一性（デバイスとiノード）。
fn node(metadata: std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

/// directoryと、その `..` を根（`..` が自分と同じ）までたどった各ディレクトリーの同一性。
fn ancestry(directory: &Path) -> Vec<(u64, u64)> {
    let mut nodes = Vec::new();
    let mut current = directory.to_path_buf();
    // 深さの上限は、壊れたファイルシステムでの無限の繰り返しを防ぐため。
    while let Ok(metadata) = current.metadata()
        && nodes.len() < 4096
    {
        let here = node(metadata);
        if nodes.contains(&here) {
            break;
        }
        nodes.push(here);
        current.push("..");
    }
    nodes
}

/// 補助プロセスの本体。本体がソケットを閉じたら終了する。
pub fn run() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let Some((pdfium, _, _)) = prepare(&connection) else {
        return 1;
    };
    let mut documents: VecDeque<(Identity, PdfDocument<'static>)> = VecDeque::new();
    loop {
        let (request, fds) = match connection.recv::<Request>() {
            Ok(received) => received,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        let file = fds.into_iter().next().map(File::from);
        let (response, memory) = match request {
            Request::Open => match file.map(|file| document(pdfium, &mut documents, file)) {
                Some(Ok(document)) => (pages(document), None),
                Some(Err(failure)) => (Response::Failed(failure), None),
                None => (Response::Failed(Refused::Io), None),
            },
            Request::Render { page, mode } => {
                match file.map(|file| document(pdfium, &mut documents, file)) {
                    Some(Ok(document)) => match render(document, page, mode) {
                        Ok((response, memory)) => (response, Some(memory)),
                        Err(failure) => (Response::Failed(failure), None),
                    },
                    Some(Err(failure)) => (Response::Failed(failure), None),
                    None => (Response::Failed(Refused::Io), None),
                }
            }
            Request::Trim => {
                documents.clear();
                nagame_helper::release_free_memory();
                (Response::Trimmed, None)
            }
        };
        let fds: Vec<&OwnedFd> = memory.iter().collect();
        if connection.reply(&response, &fds).is_err() {
            return 0;
        }
    }
}

/// PDFiumを読み込む。フォントの探索先は既定の代わりに使われるため、既定の4つに
/// 利用者のフォントディレクトリーを加えて、存在するものだけを渡す。
/// PDFiumを読み込み、補助プロセスが読み取るフォントのディレクトリーと一緒に返す。
fn load(library: &Path) -> Option<(&'static Pdfium, Vec<PathBuf>)> {
    let bindings = Pdfium::bind_to_library(library).ok()?;
    let mut directories: Vec<PathBuf> = [
        "/usr/share/fonts",
        "/usr/share/X11/fonts/Type1",
        "/usr/share/X11/fonts/TTF",
        "/usr/local/share/fonts",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".local/share")));
    directories.extend(data.map(|data| data.join("fonts")));
    directories.extend(home.map(|home| home.join(".fonts")));
    let mut directories: Vec<PathBuf> = directories
        .into_iter()
        .filter(|path| path.is_dir())
        .collect();
    let names: Vec<String> = directories
        .iter()
        .filter_map(|path| path.to_str().map(str::to_owned))
        .collect();
    let paths: Vec<&str> = names.iter().map(String::as_str).collect();
    let config = PdfiumLibraryConfig::new()
        .set_user_font_paths(&paths)
        .ok()?;
    // 補助プロセスの終了までPDFiumを使い続けるため、所有者を持たせず保持する。
    let pdfium: &'static Pdfium = Box::leak(Box::new(Pdfium::new_with_config(bindings, config)));
    // fontconfigを使えれば、埋め込みのないフォントはfontconfigで選ぶ（使えなければ上の探索先）。
    directories.extend(super::fonts::install(pdfium).unwrap_or_default());
    Some((pdfium, directories))
}

/// 記述子のPDFを開く。同じファイル（デバイス・iノード・大きさ・更新日時）なら使い回す。
fn document<'a>(
    pdfium: &'static Pdfium,
    documents: &'a mut VecDeque<(Identity, PdfDocument<'static>)>,
    file: File,
) -> Result<&'a PdfDocument<'static>, Refused> {
    let identity = Identity::of(&file).ok_or(Refused::Io)?;
    if let Some(index) = documents.iter().position(|(id, _)| *id == identity) {
        let entry = documents.remove(index).expect("index is in range");
        documents.push_front(entry);
    } else {
        let document = pdfium
            .load_pdf_from_reader(file, None)
            .map_err(|error| match error {
                PdfiumError::PdfiumLibraryInternalError(
                    PdfiumInternalError::PasswordError | PdfiumInternalError::SecurityError,
                ) => Refused::Encrypted,
                PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FileError) => {
                    Refused::Io
                }
                _ => Refused::Corrupt,
            })?;
        documents.push_front((identity, document));
        documents.truncate(DOCUMENTS);
    }
    Ok(&documents.front().expect("pushed above").1)
}

fn pages(document: &PdfDocument) -> Response {
    let pages = document.pages();
    if pages.is_empty() {
        return Response::Failed(Refused::Empty);
    }
    // 寸法を読めない（または範囲外の）ページは仮の寸法（US Letter）にし、そのページの描画だけを
    // 失敗させる。有限でない値はJSONへ書けず、範囲外の値は本体が応答全体を断るため、必ず置き換える。
    let sizes = pages
        .as_range()
        .map(|index| {
            pages
                .page_size(index)
                .ok()
                .map(|rect| [rect.width().value, rect.height().value])
                .filter(|size| size.iter().all(|value| PAGE_SIDE.contains(value)))
                .unwrap_or(PLACEHOLDER)
        })
        .collect();
    Response::Opened { pages: sizes }
}

/// ページの内容から決めた基準解像度。
struct Kind {
    /// 文字・図形を含む（画像主体でない）。
    vector: bool,
    /// 1ptあたりの画素数。
    scale: f32,
}

/// 画像主体（1枚の画像がページの90%以上を覆い、見える文字・図形がない）なら、ページを覆う
/// 画像の解像度の最大値。それ以外は基準DPIと、ページの半分以上を覆う画像の解像度の大きい方。
fn classify(page: &PdfPage, area: f32) -> Kind {
    let mut coverage: f32 = 0.;
    let mut large: f32 = 0.;
    let mut other = false;
    visit(
        page.objects().iter(),
        area,
        1.,
        &mut coverage,
        &mut large,
        &mut other,
        0,
    );
    let base = BASE_DPI / 72.;
    if !other && coverage >= DOMINANT_COVERAGE && large > 0. {
        Kind {
            vector: false,
            scale: large.max(MIN_SCALE),
        }
    } else {
        Kind {
            vector: true,
            scale: base.max(large),
        }
    }
}

/// objectsを調べる。stretchは、objectsの座標の面積をページの面積へ直す倍率（フォームXObjectの
/// 中ではフォームの行列の行列式。PDFiumはフォーム内のオブジェクトの範囲をフォームの座標で返す）。
fn visit<'a>(
    objects: impl Iterator<Item = PdfPageObject<'a>>,
    area: f32,
    stretch: f32,
    coverage: &mut f32,
    large: &mut f32,
    other: &mut bool,
    depth: u8,
) {
    for object in objects {
        match &object {
            PdfPageObject::Image(image) => {
                let (Ok(bounds), Ok(width), Ok(height)) =
                    (object.bounds(), image.width(), image.height())
                else {
                    continue;
                };
                let rect = bounds.to_rect();
                let placed = rect.width().value.abs() * rect.height().value.abs() * stretch;
                if placed <= 0. || width <= 0 || height <= 0 {
                    continue;
                }
                let covered = (placed / area).min(1.);
                *coverage = coverage.max(covered);
                if covered >= LARGE_COVERAGE {
                    // 回転していても面積で比べれば向きに依存しない。
                    let scale = ((width as f32 * height as f32) / placed).sqrt();
                    *large = large.max(scale);
                }
            }
            PdfPageObject::Text(text) => {
                if text.is_visible() {
                    *other = true;
                }
            }
            // スキャン画像をフォームXObjectで包むPDFがあるため、中身も調べる。
            PdfPageObject::XObjectForm(form) if depth < 4 => {
                let inner = form
                    .matrix()
                    .map_or(1., |matrix| matrix.determinant().abs());
                visit(
                    form.iter(),
                    area,
                    stretch * inner,
                    coverage,
                    large,
                    other,
                    depth + 1,
                );
            }
            _ => *other = true,
        }
    }
}

/// 1辺と出力の上限に収まる寸法。limitedは出力の上限で縮めたか。
fn fit(size: [f32; 2], scale: f32, limit: u64) -> (u32, u32, f32, bool) {
    let longest = size[0].max(size[1]);
    let mut scale = scale.min(MAX_SIDE as f32 / longest);
    let mut limited = false;
    let bytes = |scale: f32| {
        let w = (size[0] * scale).round().max(1.) as u64;
        let h = (size[1] * scale).round().max(1.) as u64;
        w * h * 4
    };
    if bytes(scale) > limit {
        limited = true;
        scale *= (limit as f64 / bytes(scale) as f64).sqrt() as f32;
        while bytes(scale) > limit && scale > 0. {
            scale *= 0.99;
        }
    }
    let width = ((size[0] * scale).round().max(1.) as u32).min(MAX_SIDE);
    let height = ((size[1] * scale).round().max(1.) as u32).min(MAX_SIDE);
    (width, height, scale, limited)
}

fn render(document: &PdfDocument, index: u32, mode: Mode) -> Result<(Response, OwnedFd), Refused> {
    let pages = document.pages();
    let index = i32::try_from(index).map_err(|_| Refused::Page)?;
    let page = pages.get(index).map_err(|_| Refused::Page)?;
    let size = [page.width().value, page.height().value];
    if !size.iter().all(|value| value.is_finite() && *value > 0.) {
        return Err(Refused::Page);
    }
    let kind = classify(&page, size[0] * size[1]);
    let (width, height, scale, limited) = match mode {
        Mode::Base { limit } => fit(size, kind.scale, limit),
        Mode::Scale { scale, limit } => fit(size, scale, limit),
        Mode::Size { width, height } => {
            if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
                return Err(Refused::Page);
            }
            (width, height, width as f32 / size[0], false)
        }
    };
    let bytes = width as usize * height as usize * 4;
    let memory = memfd(bytes).map_err(|_| Refused::Page)?;
    {
        let mut mapping = Mapping::new(&memory, bytes).map_err(|_| Refused::Page)?;
        // BGRAは1画素4バイトなので、PDFiumの行の長さ（4バイト単位へ切り上げ）は幅×4と一致し、
        // 本体は行の詰め物なしで読める。
        let mut bitmap = PdfBitmap::from_bytes(
            width as i32,
            height as i32,
            PdfBitmapFormat::BGRA,
            mapping.as_mut(),
        )
        .map_err(|_| Refused::Page)?;
        let config = PdfRenderConfig::new()
            .set_fixed_size(width as i32, height as i32)
            .set_format(PdfBitmapFormat::BGRA)
            .set_reverse_byte_order(false)
            .set_clear_color(PdfColor::WHITE)
            .render_annotations(true)
            .render_form_data(true)
            .limit_render_image_cache_size(true);
        page.render_into_bitmap_with_config(&mut bitmap, &config)
            .map_err(|_| Refused::Page)?;
    }
    Ok((
        Response::Rendered {
            width,
            height,
            scale,
            vector: kind.vector,
            limited,
        },
        memory,
    ))
}

fn memfd(bytes: usize) -> std::io::Result<OwnedFd> {
    // SAFETY: 名前はNUL終端の定数。成功時は新しい記述子を返す。
    let fd = unsafe { libc::memfd_create(c"nagame-pdf".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: memfd_createが返した記述子の所有者になる。
    let memory = unsafe { OwnedFd::from_raw_fd(fd) };
    File::from(memory.try_clone()?).set_len(bytes as u64)?;
    Ok(memory)
}

/// memfdを読み書きできるように割り当てた領域。破棄すると割り当てを外す。
struct Mapping {
    pointer: *mut u8,
    length: usize,
}
impl Mapping {
    fn new(memory: &OwnedFd, length: usize) -> std::io::Result<Self> {
        // SAFETY: lengthはset_lenした大きさ以下で、共有の読み書き可能な割り当てを作る。
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memory.as_raw_fd(),
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            pointer: pointer.cast(),
            length,
        })
    }
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: mmapが返したlengthバイトの領域で、このMappingだけが参照する。
        unsafe { std::slice::from_raw_parts_mut(self.pointer, self.length) }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: newで割り当てた領域を一度だけ外す。
        unsafe {
            libc::munmap(self.pointer.cast(), self.length);
        }
    }
}
