//! 信頼できない画像ファイルの解釈（形式の判定・寸法・復号）。静止画とアニメーション（`gif`。GIFの
//! フレーム列）の補助プロセスの中だけで呼ぶ（このモジュールはcrateの外へ公開しない。本体は
//! クライアントからしか復号できない）。
//!
//! デコーダーは、本体が開いて渡したファイル（[`File`]）から読む。パスは持たず、拡張子は中身から
//! 判定できないときの手がかり（`hint`）として受け取る。結果は、向き（EXIF・HEIFの回転）を反映した
//! 8bitのRGBA（並べ替えは転送バッファーへ写すときに行う）。保護の最後の砦は補助プロセスの資源制限
//! で、ここで渡す上限（imageクレートの `Limits`、JPEG XLの `sample_limit`、ICNSのJPEG 2000の
//! ヘッダーの検査）は、きれいなエラーを早く返すための入力の検査。パニックは受け止めない（補助
//! プロセスが終わり、本体は異常終了として扱う）。

pub(crate) mod gif;
mod heif;
mod icon;
mod jxl;
#[cfg(test)]
mod tests;

/// 補助プロセスを通るテスト（`still::tests`）が使う合成データ。
#[cfg(test)]
pub(crate) mod icon_tests {
    pub(crate) use super::icon::tests::icns_file;
    pub(crate) use super::tests::jp2;
}

use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom},
};

pub(crate) use heif::Heif;

/// 幅と高さの上限（GPUIのテクスチャの上限）。
pub(crate) const MAX_SIDE: u32 = 16384;

/// JPEG 2000の復号が使う作業メモリーの、展開後のRGBAに対する倍率。hayro-jpeg2000 0.6.0で
/// 4096×4096の画像を復号すると、最大メモリー使用量が展開後の約11倍になる。
const JP2_WORK: u64 = 12;

/// 形式の判定に読む先頭のバイト数。各形式の識別子と、HEIF系のftypボックス（ブランドの一覧）が
/// 収まる。
const HEAD: u64 = 4096;

/// 補助プロセスが名乗れる失敗（入力に関するものだけ）。異常終了・時間切れ・中止は本体だけが
/// 決めるので、ここにはない（補助プロセスが名乗っても読めない応答になる）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Refused {
    /// ファイルを読めない（渡された記述子がない、読み取りの失敗、転送バッファーの問題）。
    Io,
    /// デコーダーがエラーを返した。デコーダーの詳細の文を添える（本体は切り詰めて表示できない
    /// 文字を除いてから使う）。
    Corrupt(String),
    /// 展開後の大きさが、要求の展開上限を超える。
    Limit,
    /// 幅か高さが [`MAX_SIDE`] を超える。
    Large,
    /// 幅か高さが0。
    Size,
    /// 表示できる画像がない（フレームがない、表示できるアイコンがない）。
    Empty,
}

impl Refused {
    /// デコーダーのエラーの文を添えた「壊れている」。
    fn corrupt(error: impl std::fmt::Display) -> Self {
        Self::Corrupt(error.to_string())
    }
}

impl From<std::io::Error> for Refused {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

/// imageクレートのエラー。上限に当たったものは上限、それ以外は詳細を添えた「壊れている」。
fn image_error(error: image::ImageError) -> Refused {
    use image::error::{ImageError, LimitErrorKind};
    match &error {
        ImageError::Limits(limit) => match limit.kind() {
            LimitErrorKind::DimensionError => Refused::Large,
            _ => Refused::Limit,
        },
        // 途中で終わるファイルは、読めないのではなく壊れている。
        ImageError::IoError(io) if io.kind() != std::io::ErrorKind::UnexpectedEof => Refused::Io,
        _ => Refused::corrupt(error),
    }
}

/// 中身から判定した、復号に使うライブラリと形式。
#[derive(Debug, PartialEq)]
enum Kind {
    /// libheifで復号する。値は情報画面に出す形式名。
    Heif(&'static str),
    /// `icon` が選んだ1枚を復号する。
    Icns,
    /// jxlクレートで復号する。
    Jxl,
    /// imageクレートで復号する。Noneは中身から判定できず、拡張子（hint）による形式を使う。
    Image(Option<ImageFormat>),
}

/// 拡張子ではなく中身から形式を判定する。ダウンロードした画像には、拡張子と中身が違うもの
/// （中身がWebPの `.avif` など）がある。中身から判定できない場合だけ拡張子（hint。小文字）を使う。
fn sniff(file: &mut File, hint: &str) -> Result<Kind, Refused> {
    let head = head(file)?;
    Ok(detect(&head).unwrap_or(match hint {
        "jxl" => Kind::Jxl,
        "avif" => Kind::Heif("AVIF"),
        "heic" => Kind::Heif("HEIC"),
        "heif" | "hif" => Kind::Heif("HEIF"),
        _ => Kind::Image(None),
    }))
}

/// 形式の判定に使う先頭（[`HEAD`] バイトまで）を読む。読む前と後にファイルの先頭へ戻す（本体は
/// 「調べる」と「書かせる」に同じファイルの記述（OFD）を渡すので、読む位置は前の要求が進めた
/// ところにある）。
fn head(file: &mut File) -> Result<Vec<u8>, Refused> {
    let mut head = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.by_ref().take(HEAD).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    #[cfg(feature = "fault-injection")]
    if head.starts_with(FAULT) {
        std::process::abort();
    }
    Ok(head)
}

/// 先頭のバイト列だけから判定した、対応形式の種類。判定できなければNone（拡張子は使わない）。
fn detect(head: &[u8]) -> Option<Kind> {
    if let Some(name) = heif::name(head) {
        return Some(Kind::Heif(name));
    }
    if head.starts_with(icon::ICNS) {
        return Some(Kind::Icns);
    }
    if jxl::signature(head) {
        return Some(Kind::Jxl);
    }
    // imageクレートが中身から判定した形式も、対応形式（[`IMAGE_FORMATS`]）の外なら判定できなかった
    // ものとして扱う（拡張子で決め、そこでも対応形式の外なら断る。[`image_format`]）。
    image::guess_format(head)
        .ok()
        .filter(|format| image_format_name(*format).is_some())
        .map(|format| Kind::Image(Some(format)))
}

/// 中身を見分けた結果（`identify`）。本体は拡張子のないファイルを、これで一覧に載せるか・PDFとして
/// 開くかを決める。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Content {
    /// 中身から判定できる対応形式の画像（壊れていても、先頭が対応形式の識別子なら画像）。
    Image,
    /// PDF（`%PDF` が位置0〜1,024から始まる。PDFiumがヘッダーを探す範囲）。
    Pdf,
    /// どちらでもない。
    Other,
}

/// PDFのヘッダー（`%PDF`）が始まってよい位置の最大。PDFiumも位置0からここまでを探す（前に余分な
/// バイトが付いたファイルも開ける。`CPDF_Parser::GetHeaderOffset`）。
const PDF_HEADER_WITHIN: usize = 1024;

/// 拡張子を使わず、先頭のバイト列だけから、対応形式の画像か、PDFか、どちらでもないかを見分ける
/// （寸法も画素も読まない）。画像の判定は、調べる・復号と同じ [`detect`]。拡張子のない画像を
/// 調べる・復号するときも拡張子の手がかりは空なので、ここで画像と見分けたものだけが中身の形式で
/// 読める。
pub(crate) fn identify(mut file: File) -> Result<Content, Refused> {
    let head = head(&mut file)?;
    Ok(if detect(&head).is_some() {
        Content::Image
    } else if head
        .windows(4)
        .take(PDF_HEADER_WITHIN + 1)
        .any(|window| window == b"%PDF")
    {
        Content::Pdf
    } else {
        Content::Other
    })
}

/// imageクレートで読む形式と、情報画面に出す形式名（対応形式の一覧はここだけ）。GIFは形式の判定だけ
/// imageクレートで行い、解釈は `gif`（gifクレート）で行う。imageクレートのfeatureの宣言は実際のビルドを
/// 絞らない（ワークスペースでgpuiが有効にする形式のfeatureと統合され、EXR・HDR・DDS・TGA・QOI・PNM・
/// Farbfeldのデコーダーも入る）ので、この表の外の形式は、中身から判定しても拡張子から決めても、
/// imageクレートへ渡さない。
const IMAGE_FORMATS: [(ImageFormat, &str); 7] = [
    (ImageFormat::Png, "PNG"),
    (ImageFormat::Jpeg, "JPEG"),
    (ImageFormat::Gif, GIF),
    (ImageFormat::WebP, "WebP"),
    (ImageFormat::Bmp, "BMP"),
    (ImageFormat::Tiff, "TIFF"),
    (ImageFormat::Ico, "ICO"),
];

/// 対応形式なら、その形式名。
fn image_format_name(format: ImageFormat) -> Option<&'static str> {
    IMAGE_FORMATS
        .iter()
        .find(|(known, _)| *known == format)
        .map(|(_, name)| *name)
}

/// imageクレートの形式で読むときの形式。中身から判定した形式（対応形式だけ。[`sniff`]）を、拡張子
/// （hint）による形式より優先する。拡張子による形式も対応形式の外なら、形式が分からないものとして断る。
fn image_format(format: Option<ImageFormat>, hint: &str) -> Result<ImageFormat, Refused> {
    format
        .or_else(|| ImageFormat::from_extension(hint))
        .filter(|format| image_format_name(*format).is_some())
        .ok_or_else(|| Refused::corrupt("unsupported image format"))
}

/// imageクレートの読み手（formatは [`image_format`] で決めたもの）。
fn image_reader<R: BufRead + Seek>(
    input: R,
    format: ImageFormat,
    limit: u64,
) -> Result<ImageReader<R>, Refused> {
    let mut reader = ImageReader::with_format(input, format);
    reader.limits(limits(limit));
    Ok(reader)
}

fn limits(max_alloc: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(max_alloc);
    limits
}

/// GIFの形式名（本体はこの形式をアニメーションとして開く）。
pub(crate) const GIF: &str = "GIF";

/// 情報画面に出す形式名。判定できなければ拡張子を大文字にする（HEIF系以外）。
fn format_name(kind: &Kind, hint: &str) -> String {
    match kind {
        Kind::Heif(name) => (*name).into(),
        Kind::Icns => "ICNS".into(),
        Kind::Jxl => "JPEG XL".into(),
        // sniffは対応形式だけをSomeにする。
        Kind::Image(Some(format)) => image_format_name(*format)
            .map_or_else(|| format!("{format:?}").to_uppercase(), Into::into),
        Kind::Image(None) => hint.to_uppercase(),
    }
}

/// 調べた形式と、向きを反映した寸法。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Probed {
    /// 情報画面に出す形式名。
    pub(crate) format: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// 復号した画像。pixelsは向きを反映した8bitのRGBA（幅×高さ×4バイト）。
pub(crate) struct Image {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<u8>,
}

impl Image {
    fn from_rgba(image: image::RgbaImage) -> Self {
        let (width, height) = image.dimensions();
        Self {
            width,
            height,
            pixels: image.into_raw(),
        }
    }
}

/// 復号に使う、補助プロセスが持ち続けるもの。
pub(crate) struct Context {
    /// 準備で作って持ち続けるlibheif（プラグインは作るときに読み込む）。
    pub(crate) heif: Heif,
    /// 並列度（本体が決めて渡す）。JPEG XLの並列実行に使う。
    pub(crate) threads: usize,
    /// libheifのタイルの並列度（本体が決めて渡す）。
    pub(crate) tiles: usize,
}

/// 画素を展開せずに、形式と、画像の向きを反映した幅と高さを読む（利用者の回転は含まない）。
/// limitは展開上限で、ヘッダーを読むために確保する量（ICNSは丸ごと読む）の上限にも使う。
pub(crate) fn probe(
    mut file: File,
    hint: &str,
    limit: u64,
    context: &Context,
) -> Result<Probed, Refused> {
    let kind = sniff(&mut file, hint)?;
    let format = format_name(&kind, hint);
    let [width, height] = match kind {
        Kind::Heif(_) => context.heif.dimensions(&read(file, limit)?)?,
        Kind::Icns => {
            let bytes = read(file, limit)?;
            let icon = icon::icns(&bytes)?;
            [icon.width, icon.height]
        }
        Kind::Jxl => jxl::dimensions(file)?,
        Kind::Image(format) => image_dimensions(file, format, hint, limit)?,
    };
    Ok(Probed {
        format,
        width,
        height,
    })
}

/// imageクレートの形式の寸法。ICOは、選ばれる要素がPNGならそのIHDRから読む。
fn image_dimensions(
    mut file: File,
    format: Option<ImageFormat>,
    hint: &str,
    limit: u64,
) -> Result<[u32; 2], Refused> {
    let format = image_format(format, hint)?;
    if format == ImageFormat::Ico {
        // 寸法はPNGの先頭（IHDR）だけで分かる。BMPはimageクレートで読む。
        let entry = ico_entry(&mut file, 64)?;
        if let Some(icon) = entry.as_deref().and_then(icon::ico) {
            return Ok([icon.width, icon.height]);
        }
        file.seek(SeekFrom::Start(0))?;
    }
    if format == ImageFormat::Jpeg {
        return jpeg_dimensions(file, limit);
    }
    // GIFは、復号（先頭フレーム）・アニメーションと同じgifクレートの読み方で、キャンバスの寸法を読む
    // （1辺の上限と0の検査は、ほかの形式と同じく本体が行う）。
    if format == ImageFormat::Gif {
        let (width, height) = gif::canvas(file)?;
        return Ok([width, height]);
    }
    oriented_dimensions(image_reader(BufReader::new(file), format, limit)?)
}

/// imageクレートの読み手から、向きを反映した寸法を読む（画素は展開しない）。
fn oriented_dimensions<R: BufRead + Seek>(reader: ImageReader<R>) -> Result<[u32; 2], Refused> {
    let mut decoder = reader.into_decoder().map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    use image::metadata::Orientation::*;
    let swapped = matches!(
        decoder.orientation().map_err(image_error)?,
        Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH
    );
    Ok(if swapped {
        [height, width]
    } else {
        [width, height]
    })
}

/// JPEGの寸法を求めるときに、全体より先に試す先頭の長さ。普通のファイルのヘッダー（SOFと、向きに
/// 要るEXIF）は64 KiBに収まる。大きいEXIF（サムネイル・メーカーの情報）やICCプロファイルを持つ
/// ものも、ほとんどは2 MiBに収まる。どちらでも読めなければ全体を1回読む。倍々に読み直さないのは、
/// ヘッダーの無い大きいファイルで、読む量と解釈する量が全体の数倍にならないようにするため（最悪で
/// 全体＋約2 MiB）。
const JPEG_HEADERS: [u64; 2] = [64 * 1024, 2 * 1024 * 1024];

/// JPEGの向きを反映した寸法を、なるべくファイル全体を読まずに求める（imageクレートのJPEGデコーダーは
/// 渡したものを全部読んでからヘッダーを解釈するので、全体を渡すと寸法だけでも数MiBを読む）。
/// [`JPEG_HEADERS`] の長さの先頭を順に渡し、読めなければ全体を渡す。ヘッダーの解釈は先頭から順に
/// 進み、スキャンの開始（SOS）まで読めたときだけ成功するので、先頭の一部で成功した結果は全体を
/// 渡したときと同じ（解釈も、復号と同じimageクレートの読み手で行う）。
fn jpeg_dimensions<R: Read + Seek>(mut input: R, limit: u64) -> Result<[u32; 2], Refused> {
    for length in JPEG_HEADERS {
        let mut head = Vec::new();
        input.seek(SeekFrom::Start(0))?;
        input.by_ref().take(length).read_to_end(&mut head)?;
        let whole = (head.len() as u64) < length;
        let reader = image_reader(Cursor::new(head), ImageFormat::Jpeg, limit)?;
        match oriented_dimensions(reader) {
            // 途中で切れたヘッダーは壊れたファイルと同じ失敗になる。上限・寸法の失敗は、ヘッダーを
            // 読み終えた後の判定なので、全体を渡しても同じ。
            Err(Refused::Corrupt(_)) if !whole => {}
            result => return result,
        }
        // 読んだ先頭の写しは、ここで手放している（全体を読む間に写しを2つ持たない）。
    }
    // 全体は、ファイルから直接渡す（写しはデコーダーの中の1つだけ）。
    input.seek(SeekFrom::Start(0))?;
    oriented_dimensions(image_reader(
        BufReader::new(input),
        ImageFormat::Jpeg,
        limit,
    )?)
}

/// 静止画、またはGIFの先頭フレームを、向きを反映したRGBAへ復号する。limitは展開上限。
pub(crate) fn decode(
    mut file: File,
    hint: &str,
    limit: u64,
    context: &Context,
) -> Result<Image, Refused> {
    let image = match sniff(&mut file, hint)? {
        Kind::Heif(_) => context
            .heif
            .decode(&read(file, limit)?, limit, context.tiles)?,
        Kind::Icns => {
            let bytes = read(file, limit)?;
            Image::from_rgba(icon_pixels(icon::icns(&bytes)?, limit)?)
        }
        Kind::Jxl => jxl::decode(file, limit, context.threads)?,
        Kind::Image(format) => decode_image(file, format, hint, limit)?,
    };
    check_size(image.width, image.height)?;
    Ok(image)
}

/// 試験用の異常終了を起こすファイルの先頭（featureの `fault-injection` のときだけ）。形式を
/// 判定するときに、補助プロセスを中止する（パニックではなく、デコーダーの不具合で落ちた補助
/// プロセスと同じく、受け止められずに終わる）。
#[cfg(feature = "fault-injection")]
const FAULT: &[u8] = b"NAGAME-FAULT-INJECTION";

/// imageクレートの形式を復号する。ICOは、選ばれる要素がPNGならその1枚を、BMPならimageクレートの
/// 結果に要素のアルファを使う。GIFは先頭フレームだけ。
fn decode_image(
    mut file: File,
    format: Option<ImageFormat>,
    hint: &str,
    limit: u64,
) -> Result<Image, Refused> {
    let format = image_format(format, hint)?;
    let ico = match format {
        ImageFormat::Ico => {
            let entry = ico_entry(&mut file, limit)?;
            file.seek(SeekFrom::Start(0))?;
            entry
        }
        _ => None,
    };
    if let Some(icon) = ico.as_deref().and_then(icon::ico) {
        return Ok(Image::from_rgba(icon_pixels(icon, limit)?));
    }
    if format == ImageFormat::Gif {
        return gif::first_frame(file, limit);
    }
    let mut decoder = image_reader(BufReader::new(file), format, limit)?
        .into_decoder()
        .map_err(image_error)?;
    let orientation = decoder.orientation().map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    check_bytes(width, height, limit)?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(image_error)?;
    image.apply_orientation(orientation);
    let mut pixels = image.into_rgba8();
    if let Some(alpha) = ico.as_deref().and_then(icon::ico_alpha)
        && alpha.len() == pixels.pixels().len()
    {
        for (pixel, alpha) in pixels.pixels_mut().zip(alpha) {
            pixel[3] = alpha;
        }
    }
    Ok(Image::from_rgba(pixels))
}

/// ファイルを丸ごと読む。`limit` バイトより大きいファイルは上限のエラーにする。
fn read(file: File, limit: u64) -> Result<Vec<u8>, Refused> {
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Refused::Limit);
    }
    Ok(bytes)
}

/// ICOで選ばれる要素の中身を、先頭から `limit` バイトまで読む。ICOでなければNone。
fn ico_entry(file: &mut File, limit: u64) -> Result<Option<Vec<u8>>, Refused> {
    Ok(icon::ico_entry(&mut BufReader::new(file), limit)?)
}

/// アイコンの入れ物（ICNS・ICO）から選んだ1枚をRGBAへ復号する。
fn icon_pixels(icon: icon::Icon<'_>, limit: u64) -> Result<image::RgbaImage, Refused> {
    let mut bytes = u64::from(icon.width) * u64::from(icon.height) * 4;
    // JPEG 2000は展開後の大きさではなく、復号中の作業メモリーを上限と照合する。
    if let icon::Source::Jp2(_) = icon.source {
        bytes = bytes.saturating_mul(JP2_WORK);
    }
    if icon.width > MAX_SIDE || icon.height > MAX_SIDE {
        return Err(Refused::Large);
    }
    if bytes > limit {
        return Err(Refused::Limit);
    }
    let image = match icon.source {
        icon::Source::Png(data) => {
            image::codecs::png::PngDecoder::with_limits(std::io::Cursor::new(data), limits(limit))
                .and_then(image::DynamicImage::from_decoder)
        }
        // デコーダー（hayro-jpeg2000）は壊れた入力でパニックすることがある。補助プロセスでは
        // 受け止めない（補助プロセスが終わり、本体は異常終了として扱う）。
        icon::Source::Jp2(image) => image::DynamicImage::from_decoder(*image),
        icon::Source::Packed(packed) => return packed.unpack(),
    };
    Ok(image.map_err(image_error)?.into_rgba8())
}

/// 幅か高さが0の画像は、行単位の処理（見開き合成など）で扱えないため拒否する。
fn check_size(width: u32, height: u32) -> Result<(), Refused> {
    if width == 0 || height == 0 {
        return Err(Refused::Size);
    }
    Ok(())
}

/// 1辺の上限と、展開後の大きさ（幅×高さ×4）が展開上限limit以下であることを確かめる。
fn check_bytes(width: u32, height: u32, limit: u64) -> Result<(), Refused> {
    check_size(width, height)?;
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(Refused::Large);
    }
    if u64::from(width) * u64::from(height) * 4 > limit {
        return Err(Refused::Limit);
    }
    Ok(())
}
