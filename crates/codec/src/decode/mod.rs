//! 信頼できない画像ファイルの解釈（形式の判定・寸法・復号）。静止画の補助プロセスの中だけで呼ぶ
//! （このモジュールはcrateの外へ公開しない。本体はクライアントからしか復号できない）。
//!
//! デコーダーは、本体が開いて渡したファイル（[`File`]）から読む。パスは持たず、拡張子は中身から
//! 判定できないときの手がかり（`hint`）として受け取る。結果は、向き（EXIF・HEIFの回転）を反映した
//! 8bitのRGBA（並べ替えは転送バッファーへ写すときに行う）。保護の最後の砦は補助プロセスの資源制限
//! で、ここで渡す上限（imageクレートの `Limits`、JPEG XLの `sample_limit`、ICNSのJPEG 2000の
//! ヘッダーの検査）は、きれいなエラーを早く返すための入力の検査。パニックは受け止めない（補助
//! プロセスが終わり、本体は異常終了として扱う）。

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
    io::{BufReader, Read, Seek, SeekFrom},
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
/// 読む前と後にファイルの先頭へ戻す（本体は「調べる」と「書かせる」に同じファイルの記述（OFD）を
/// 渡すので、読む位置は前の要求が進めたところにある）。
fn sniff(file: &mut File, hint: &str) -> Result<Kind, Refused> {
    let mut head = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.by_ref().take(HEAD).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    if let Some(name) = heif::name(&head) {
        return Ok(Kind::Heif(name));
    }
    if head.starts_with(icon::ICNS) {
        return Ok(Kind::Icns);
    }
    if jxl::signature(&head) {
        return Ok(Kind::Jxl);
    }
    if let Ok(format) = image::guess_format(&head) {
        return Ok(Kind::Image(Some(format)));
    }
    Ok(match hint {
        "jxl" => Kind::Jxl,
        "avif" => Kind::Heif("AVIF"),
        "heic" => Kind::Heif("HEIC"),
        "heif" | "hif" => Kind::Heif("HEIF"),
        _ => Kind::Image(None),
    })
}

/// imageクレートの読み手。中身から判定した形式を、拡張子による形式より優先する。
fn image_reader(
    file: File,
    format: Option<ImageFormat>,
    hint: &str,
    limit: u64,
) -> Result<ImageReader<BufReader<File>>, Refused> {
    let format = format
        .or_else(|| ImageFormat::from_extension(hint))
        .ok_or_else(|| Refused::corrupt("unsupported image format"))?;
    let mut reader = ImageReader::with_format(BufReader::new(file), format);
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

/// 情報画面に出す形式名。判定できなければ拡張子を大文字にする（HEIF系以外）。
fn format_name(kind: &Kind, hint: &str) -> String {
    match kind {
        Kind::Heif(name) => (*name).into(),
        Kind::Icns => "ICNS".into(),
        Kind::Jxl => "JPEG XL".into(),
        Kind::Image(Some(format)) => match format {
            ImageFormat::Png => "PNG".into(),
            ImageFormat::Jpeg => "JPEG".into(),
            ImageFormat::Gif => "GIF".into(),
            ImageFormat::WebP => "WebP".into(),
            ImageFormat::Bmp => "BMP".into(),
            ImageFormat::Tiff => "TIFF".into(),
            ImageFormat::Ico => "ICO".into(),
            other => format!("{other:?}").to_uppercase(),
        },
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
    let format = format.or_else(|| ImageFormat::from_extension(hint));
    if format == Some(ImageFormat::Ico) {
        // 寸法はPNGの先頭（IHDR）だけで分かる。BMPはimageクレートで読む。
        let entry = ico_entry(&mut file, 64)?;
        if let Some(icon) = entry.as_deref().and_then(icon::ico) {
            return Ok([icon.width, icon.height]);
        }
        file.seek(SeekFrom::Start(0))?;
    }
    let mut decoder = image_reader(file, format, hint, limit)?
        .into_decoder()
        .map_err(image_error)?;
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

/// imageクレートの形式を復号する。ICOは、選ばれる要素がPNGならその1枚を、BMPならimageクレートの
/// 結果に要素のアルファを使う。GIFは先頭フレームだけ。
fn decode_image(
    mut file: File,
    format: Option<ImageFormat>,
    hint: &str,
    limit: u64,
) -> Result<Image, Refused> {
    let format = format.or_else(|| ImageFormat::from_extension(hint));
    let ico = match format {
        Some(ImageFormat::Ico) => {
            let entry = ico_entry(&mut file, limit)?;
            file.seek(SeekFrom::Start(0))?;
            entry
        }
        _ => None,
    };
    if let Some(icon) = ico.as_deref().and_then(icon::ico) {
        return Ok(Image::from_rgba(icon_pixels(icon, limit)?));
    }
    if format == Some(ImageFormat::Gif) {
        return gif_first_frame(file, limit);
    }
    let mut decoder = image_reader(file, format, hint, limit)?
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

/// GIFの先頭フレーム（キャンバス全体の大きさ）。デコーダー内部ではキャンバスと作業用に約3枚分を
/// 確保する。
fn gif_first_frame(file: File, limit: u64) -> Result<Image, Refused> {
    use image::AnimationDecoder;
    let mut decoder =
        image::codecs::gif::GifDecoder::new(BufReader::new(file)).map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    check_bytes(width, height, limit)?;
    decoder
        .set_limits(limits(limit.saturating_mul(3)))
        .map_err(image_error)?;
    let frame = decoder
        .into_frames()
        .next()
        .ok_or(Refused::Empty)?
        .map_err(image_error)?;
    Ok(Image::from_rgba(frame.into_buffer()))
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
