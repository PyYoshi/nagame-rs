//! 補助プロセスの処理。PDFiumを読み込み、本体から受け取った記述子のPDFを開いて、
//! ページをBGRAで描いて、本体が頼んだ帯を転送バッファーへ書く。PDFiumを呼ぶのはこのプロセスの1本の
//! スレッドだけ。

use super::{
    BASE_DPI, HOMES_ENV, LIBRARY_ENV, MAX_SIDE, Mode, PAGE_SIDE, Refused, Request, Response,
    decode_paths,
};
use nagame_helper::{Afterwards, Connection, Identity, Outgoing, sandbox};
use pdfium_render::prelude::*;
use std::{
    collections::VecDeque,
    fs::File,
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
/// シンボリックリンクのディレクトリーは、Landlockが実体で判定するため実体も許す。カーネルが作る擬似的な
/// ファイルシステム（procfs・sysfsなど。`open_input` が断るものと同じ表）の上のディレクトリーも除く
/// （fontconfigの設定の `<dir>/proc</dir>` 等で、本体の `/proc/<pid>/environ` などを読めるように
/// しない）。調べられないものも除く。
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
        if excluded.contains(&node(metadata))
            || nagame_helper::on_pseudo_file_system(&path).unwrap_or(true)
        {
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
    let mut outgoing = Outgoing::default();
    // PDFiumの使用量は出力の大きさに比例せず、メモリー上限も仕事ごとに変えない（`Exchange::set_data_limit`
    // を使わない）ので、応答の後に空きを返さない。
    connection.serve(|request, fds| {
        let response = match request {
            Request::Open | Request::Measure { .. } => {
                let file = fds.into_iter().next().map(File::from);
                match file.map(|file| document(pdfium, &mut documents, file)) {
                    Some(Ok(document)) => match request {
                        Request::Measure { page, mode } => {
                            measure(document, page, mode).unwrap_or_else(Response::Failed)
                        }
                        _ => pages(document),
                    },
                    Some(Err(failure)) => Response::Failed(failure),
                    None => Response::Failed(Refused::Io),
                }
            }
            // 調べる要求で開いた文書は、先頭にある（document()が先頭へ移す）。描くのは最初の帯
            // だけで、続きの帯は描いた出力から写す。
            Request::Render {
                page,
                width,
                height,
                band,
            } => {
                let total = u64::from(width) * u64::from(height) * 4;
                let draw = |target: &mut [u8]| match documents.front() {
                    Some((_, document)) => write(document, page, width, height, target),
                    None => Err(Refused::Io),
                };
                match outgoing.write(band, fds.into_iter().next(), total, draw) {
                    Ok(Ok(())) => Response::Rendered { width, height },
                    Ok(Err(failure)) => Response::Failed(failure),
                    Err(_) => Response::Failed(Refused::Page),
                }
            }
        };
        (response, Afterwards::Nothing)
    })
}

/// PDFiumを読み込み、補助プロセスが読み取るフォントのディレクトリーと一緒に返す。フォントの探索先は
/// 既定の代わりに使われるため、既定の4つに利用者のフォントディレクトリーを加えて、存在するものだけを
/// 渡す。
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
    // HOMEもXDG_DATA_HOMEと同じく、絶対パスのときだけ使う（相対パスは、補助プロセスのカレント
    // ディレクトリーからの場所になってしまう）。
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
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

/// indexのページをmodeで描く寸法と倍率・分類を調べる。
fn measure(document: &PdfDocument, index: u32, mode: Mode) -> Result<Response, Refused> {
    let page = page(document, index)?;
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
    Ok(Response::Measured {
        width,
        height,
        scale,
        vector: kind.vector,
        limited,
    })
}

fn page<'a>(document: &'a PdfDocument, index: u32) -> Result<PdfPage<'a>, Refused> {
    let index = i32::try_from(index).map_err(|_| Refused::Page)?;
    document.pages().get(index).map_err(|_| Refused::Page)
}

/// indexのページをwidth×heightでtarget（幅×高さ×4バイト。転送バッファーの先頭か、帯に分けて運ぶ
/// 出力）へ描く。
fn write(
    document: &PdfDocument,
    index: u32,
    width: u32,
    height: u32,
    target: &mut [u8],
) -> Result<(), Refused> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err(Refused::Page);
    }
    let page = page(document, index)?;
    // BGRAは1画素4バイトなので、PDFiumの行の長さ（4バイト単位へ切り上げ）は幅×4と一致し、
    // 本体は行の詰め物なしで読める。
    let mut bitmap =
        PdfBitmap::from_bytes(width as i32, height as i32, PdfBitmapFormat::BGRA, target)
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
        .map_err(|_| Refused::Page)
}
