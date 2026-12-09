//! ファイルを復号し、向きと回転を反映したBGRAフレームへ変換する。
//! GIFは `GifFrames` で1フレームずつ取り出し、アニメーションの逐次再生に使う。
//! ICNSと、ICOのPNGの要素は `icon` が選んだ1枚を復号する。

use crate::{i18n::tr, icon};
use image::{AnimationDecoder, Frame, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

/// 幅と高さの上限。
pub const MAX_SIDE: u32 = 16384;

/// JPEG 2000の復号が使う作業メモリーの、展開後のRGBAに対する倍率。hayro-jpeg2000 0.6.0で
/// 4096×4096の画像を復号すると、最大メモリー使用量が展開後の約11倍になる。
const JP2_WORK: u64 = 12;

/// 呼び出し側が上限を決めない場合（性能計測・テスト）の展開上限。1辺16,384ピクセルのRGBA。
pub const DEFAULT_LIMIT: u64 = 16384 * 16384 * 4;

/// 形式の判定に読む先頭のバイト数。各形式の識別子と、HEIF系のftypボックス（ブランドの一覧）が
/// 収まる。
const HEAD: u64 = 4096;

/// 中身から判定した、復号に使うライブラリと形式。
#[derive(Debug, PartialEq)]
enum Kind {
    /// libheifで復号する。値は情報画面に出す形式名。
    Heif(&'static str),
    /// `icon` が選んだ1枚を復号する。
    Icns,
    /// imageクレートで復号する。Noneは中身から判定できず、拡張子による形式を使う。
    Image(Option<ImageFormat>),
}

/// 拡張子ではなく中身から形式を判定する。ダウンロードした画像には、拡張子と中身が違うもの
/// （中身がWebPの `.avif` など）がある。中身から判定できない場合だけ拡張子を使う。
fn sniff(path: &Path) -> Result<Kind, String> {
    let mut head = Vec::new();
    File::open(path)
        .and_then(|file| file.take(HEAD).read_to_end(&mut head))
        .map_err(|e| e.to_string())?;
    if let Some(name) = heif_name(&head) {
        return Ok(Kind::Heif(name));
    }
    if head.starts_with(icon::ICNS) {
        return Ok(Kind::Icns);
    }
    if let Ok(format) = image::guess_format(&head) {
        return Ok(Kind::Image(Some(format)));
    }
    Ok(match extension(path).as_str() {
        "avif" => Kind::Heif("AVIF"),
        "heic" => Kind::Heif("HEIC"),
        "heif" | "hif" => Kind::Heif("HEIF"),
        _ => Kind::Image(None),
    })
}

/// 先頭のftypボックスがHEIF系のブランドを含めば、その形式名。HEIFの規格では、静止画は
/// `mif1`（または `mif2`）、画像列は `msf1` をブランドに含める。libheifは `1pic` だけの
/// ファイルも読む。
fn heif_name(head: &[u8]) -> Option<&'static str> {
    if head.len() < 16 || &head[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if size < 16 {
        return None;
    }
    // 主ブランド、マイナーバージョン（4バイト）、互換ブランドの並び。
    let major = head[8..].first_chunk::<4>()?;
    let brands: Vec<&[u8; 4]> = std::iter::once(major)
        .chain(head[16..size.min(head.len())].as_chunks::<4>().0)
        .collect();
    let has = |names: &[&[u8; 4]]| brands.iter().any(|brand| names.contains(brand));
    if has(&[b"avif", b"avis"]) {
        Some("AVIF")
    } else if has(&[
        b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs",
    ]) {
        Some("HEIC")
    } else if has(&[b"mif1", b"mif2", b"msf1", b"1pic"]) {
        Some("HEIF")
    } else {
        None
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// imageクレートの読み手。中身から判定した形式を、拡張子による形式より優先する。
fn image_reader(
    path: &Path,
    format: Option<ImageFormat>,
    limit: u64,
) -> Result<ImageReader<BufReader<File>>, String> {
    let mut reader = ImageReader::open(path).map_err(|e| e.to_string())?;
    if let Some(format) = format {
        reader.set_format(format);
    }
    reader.limits(limits(limit));
    Ok(reader)
}

/// 情報画面に出す形式名。中身から判定し、判定できなければ拡張子から決める（HEIF系以外は
/// 拡張子を大文字にする）。
#[allow(dead_code)] // decode-benchもこのモジュールを使うが、情報画面は持たない。
pub fn format_name(path: &Path) -> Result<String, String> {
    Ok(match sniff(path)? {
        Kind::Heif(name) => name.into(),
        Kind::Icns => "ICNS".into(),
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
        Kind::Image(None) => extension(path).to_uppercase(),
    })
}

/// 表示用BGRAフレームと、向き・追加回転を反映した寸法。
/// Frameのバッファ型はRgbaImageだが、色順はRGBAではない。
pub struct Decoded {
    pub frames: Vec<Frame>,
    pub dimensions: [f32; 2],
}

fn limits(max_alloc: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(max_alloc);
    limits
}

fn limit_error(limit: u64) -> String {
    let limit = limit / (1024 * 1024);
    tr!("image-limit", limit = limit)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| e.to_string())
}

/// ICNSを丸ごと読む。`limit` バイトより大きいファイルはエラーにする。
fn read_icns(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit.saturating_add(1)).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(limit_error(limit));
    }
    Ok(bytes)
}

/// ICOで選ばれる要素の中身を、先頭から `limit` バイトまで読む。ICOでなければNone。
fn ico_entry(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    File::open(path)
        .and_then(|file| icon::ico_entry(&mut BufReader::new(file), limit))
        .map_err(|e| e.to_string())
}

/// アイコンの入れ物（ICNS・ICO）から選んだ1枚をRGBAへ復号する。
fn icon_pixels(icon: icon::Icon<'_>, limit: u64) -> Result<image::RgbaImage, String> {
    let mut bytes = u64::from(icon.width) * u64::from(icon.height) * 4;
    // JPEG 2000は展開後の大きさではなく、復号中の作業メモリーを上限と照合する。
    if let icon::Source::Jp2(_) = icon.source {
        bytes = bytes.saturating_mul(JP2_WORK);
    }
    if icon.width > MAX_SIDE || icon.height > MAX_SIDE || bytes > limit {
        return Err(limit_error(limit));
    }
    let image = match icon.source {
        icon::Source::Png(data) => {
            image::codecs::png::PngDecoder::with_limits(std::io::Cursor::new(data), limits(limit))
                .and_then(image::DynamicImage::from_decoder)
        }
        // デコーダー（hayro-jpeg2000）は、壊れた入力でパニックすることがある。読み込みの
        // スレッドを止めないよう、エラーとして返す。
        icon::Source::Jp2(image) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            image::DynamicImage::from_decoder(*image)
        }))
        .map_err(|_| tr!("icon-data-corrupt"))?,
        icon::Source::Packed(packed) => return packed.unpack(),
    };
    Ok(image.map_err(|e| e.to_string())?.into_rgba8())
}

/// 中身から判定したGIFか。中身から判定できない場合だけ拡張子を見る（`decode_limited` と同じ）。
#[allow(dead_code)] // decode-benchもこのモジュールを使うが、アニメーションは開かない。
pub fn is_gif(path: &Path) -> bool {
    matches!(sniff(path), Ok(Kind::Image(format))
        if format.or_else(|| ImageFormat::from_path(path).ok()) == Some(ImageFormat::Gif))
}

/// 全フレームを返す。GIFの合計とその他の画像は `DEFAULT_LIMIT` まで。
/// decode-benchとテストが使う。
#[allow(dead_code)]
pub fn decode(path: &Path, turns: u8) -> Result<Decoded, String> {
    decode_limited(path, turns, DEFAULT_LIMIT, true, || false)
}

/// 静止画、またはGIFの先頭フレーム（all_framesがfalseの場合）を返す。
/// limitは1枚の展開上限。all_framesのGIFは全フレームの合計にも適用する。
/// cancelledはGIFのフレーム間で確認し、静止画像の復号途中は中断しない。
pub fn decode_limited(
    path: &Path,
    turns: u8,
    limit: u64,
    all_frames: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Decoded, String> {
    let format = match sniff(path)? {
        Kind::Heif(_) => return finish(vec![Frame::new(decode_heif(path, limit)?)], turns),
        Kind::Icns => {
            let bytes = read_icns(path, limit)?;
            let pixels = icon_pixels(icon::icns(&bytes)?, limit)?;
            return finish(vec![Frame::new(pixels)], turns);
        }
        Kind::Image(format) => format,
    };
    let reader = image_reader(path, format, limit)?;
    let ico = match reader.format() {
        Some(ImageFormat::Ico) => ico_entry(path, limit)?,
        _ => None,
    };
    if let Some(icon) = ico.as_deref().and_then(icon::ico) {
        return finish(vec![Frame::new(icon_pixels(icon, limit)?)], turns);
    }
    if reader.format() == Some(ImageFormat::Gif) {
        let mut frames = Vec::new();
        let mut bytes = 0u64;
        for frame in gif_frames(path, turns, limit)? {
            if cancelled() {
                return Err("cancelled".into());
            }
            let frame = frame?;
            bytes += frame.buffer().len() as u64;
            if bytes > limit {
                return Err(limit_error(limit));
            }
            frames.push(frame);
            if !all_frames {
                break;
            }
        }
        return dimensions_of(frames);
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) * 4 > limit {
        return Err(limit_error(limit));
    }
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    let mut pixels = image.into_rgba8();
    if let Some(alpha) = ico.as_deref().and_then(icon::ico_alpha)
        && alpha.len() == pixels.pixels().len()
    {
        for (pixel, alpha) in pixels.pixels_mut().zip(alpha) {
            pixel[3] = alpha;
        }
    }
    finish(vec![Frame::new(pixels)], turns)
}

/// GIFのフレームを先頭から順に、回転済みBGRAで返す。各フレームはキャンバス全体の大きさ。
/// GIFの差分描画と「前の状態に戻す」処理は前のフレームに依存するため、途中から読めない。
pub struct GifFrames {
    frames: image::Frames<'static>,
    turns: u8,
    limit: u64,
    done: bool,
}
impl Iterator for GifFrames {
    type Item = Result<Frame, String>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = match self.frames.next()? {
            Ok(frame) => {
                let (width, height) = frame.buffer().dimensions();
                check_size(width, height)
                    .and_then(|()| {
                        if u64::from(width) * u64::from(height) * 4 > self.limit {
                            Err(limit_error(self.limit))
                        } else {
                            Ok(())
                        }
                    })
                    .map(|()| convert(frame, self.turns))
            }
            Err(error) => Err(error.to_string()),
        };
        self.done = result.is_err();
        Some(result)
    }
}

/// limitは1フレームの展開上限。デコーダー内部ではキャンバスと作業用に約3枚分を確保する。
pub fn gif_frames(path: &Path, turns: u8, limit: u64) -> Result<GifFrames, String> {
    let mut decoder = image::codecs::gif::GifDecoder::new(BufReader::new(
        File::open(path).map_err(|e| e.to_string())?,
    ))
    .map_err(|e| e.to_string())?;
    decoder
        .set_limits(limits(limit.saturating_mul(3)))
        .map_err(|e| e.to_string())?;
    Ok(GifFrames {
        frames: decoder.into_frames(),
        turns,
        limit,
        done: false,
    })
}

/// 時計回りにturns×90°回転し、RGBAをBGRAへ並べ替える。遅延は元の値を保つ。
fn convert(frame: Frame, turns: u8) -> Frame {
    let delay = frame.delay();
    let pixels = frame.into_buffer();
    let mut pixels = match turns % 4 {
        1 => image::imageops::rotate90(&pixels),
        2 => image::imageops::rotate180(&pixels),
        3 => image::imageops::rotate270(&pixels),
        _ => pixels,
    };
    for pixel in pixels.as_flat_samples_mut().samples.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Frame::from_parts(pixels, 0, 0, delay)
}

/// 幅か高さが0の画像は、行単位の処理（見開き合成など）で扱えないため拒否する。
fn check_size(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(tr!("image-size-invalid"));
    }
    Ok(())
}

fn finish(frames: Vec<Frame>, turns: u8) -> Result<Decoded, String> {
    dimensions_of(frames.into_iter().map(|f| convert(f, turns)).collect())
}

fn dimensions_of(frames: Vec<Frame>) -> Result<Decoded, String> {
    let first = frames.first().ok_or(tr!("no-frames"))?;
    let (width, height) = first.buffer().dimensions();
    check_size(width, height)?;
    let dimensions = [width as f32, height as f32];
    Ok(Decoded { frames, dimensions })
}

/// 画素を展開せずに、画像の向き情報を反映した幅と高さを読む（利用者の追加回転は含まない）。
/// 見開きで横長のページを単独表示するかの判定と、情報画面に使う。
pub fn dimensions(path: &Path) -> Result<[u32; 2], String> {
    let format = match sniff(path)? {
        Kind::Heif(_) => {
            let bytes = read(path)?;
            let _lib = libheif_rs::LibHeif::new();
            let context =
                libheif_rs::HeifContext::read_from_bytes(&bytes).map_err(|e| e.to_string())?;
            let handle = context.primary_image_handle().map_err(|e| e.to_string())?;
            return Ok([handle.width(), handle.height()]);
        }
        Kind::Icns => {
            let bytes = read_icns(path, DEFAULT_LIMIT)?;
            let icon = icon::icns(&bytes)?;
            return Ok([icon.width, icon.height]);
        }
        Kind::Image(format) => format,
    };
    let reader = image_reader(path, format, DEFAULT_LIMIT)?;
    if reader.format() == Some(ImageFormat::Ico)
        // 寸法はPNGの先頭（IHDR）だけで分かる。
        && let Some(entry) = ico_entry(path, 64)?
        && let Some(icon) = icon::ico(&entry)
    {
        return Ok([icon.width, icon.height]);
    }
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    use image::metadata::Orientation::*;
    let swapped = matches!(
        decoder.orientation().map_err(|e| e.to_string())?,
        Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH
    );
    Ok(if swapped { [h, w] } else { [w, h] })
}

fn decode_heif(path: &Path, limit: u64) -> Result<image::RgbaImage, String> {
    use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};
    let bytes = read(path)?;
    let lib = LibHeif::new();
    let context = HeifContext::read_from_bytes(&bytes).map_err(|e| e.to_string())?;
    let handle = context.primary_image_handle().map_err(|e| e.to_string())?;
    let (w, h) = (handle.width(), handle.height());
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) * 4 > limit {
        return Err(tr!("heif-limit"));
    }
    // libheifはコンテナのirot/imir（回転・反転）を適用し、高ビット深度もここで要求した
    // 8bitのRGBAへ変換する。HDRのトーンマッピングは行わない。
    let image = lib
        .decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)
        .map_err(|e| e.to_string())?;
    let plane = image
        .planes()
        .interleaved
        .ok_or(tr!("rgba-plane-missing"))?;
    let (w, h) = (image.width(), image.height());
    check_size(w, h)?;
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) * 4 > limit {
        return Err(tr!("image-too-large"));
    }
    let mut pixels = image::RgbaImage::new(w, h);
    for (destination, source) in pixels
        .as_flat_samples_mut()
        .samples
        .chunks_exact_mut(w as usize * 4)
        .zip(plane.data.chunks(plane.stride))
    {
        destination.copy_from_slice(&source[..w as usize * 4]);
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_bgra_and_rotates_without_modifying_source() {
        let path = std::env::temp_dir().join(format!("nagame-colour-{}.png", std::process::id()));
        let original = image::RgbaImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        original.save(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let decoded = decode(&path, 1).unwrap();
        assert_eq!(decoded.dimensions, [1., 2.]);
        assert_eq!(
            decoded.frames[0].buffer().get_pixel(0, 0).0,
            [0, 0, 255, 255]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn jpe_extension_decodes_as_jpeg() {
        let folder = std::env::temp_dir().join(format!("nagame-jpe-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("test.JPE");
        image::RgbImage::from_pixel(8, 6, image::Rgb([250, 10, 20]))
            .save_with_format(&path, ImageFormat::Jpeg)
            .unwrap();
        let decoded = decode(&path, 0).unwrap();
        assert_eq!(decoded.dimensions, [8., 6.]);
        let pixel = decoded.frames[0].buffer().get_pixel(0, 0).0;
        assert!(pixel[2] > 240 && pixel[0] < 30);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn contents_decide_the_format_not_the_extension() {
        let folder =
            std::env::temp_dir().join(format!("nagame-mislabelled-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // ダウンロードした画像に多い、拡張子と中身が違うファイル。
        let webp = folder.join("webp.avif");
        image::RgbaImage::from_pixel(6, 4, image::Rgba([250, 10, 20, 255]))
            .save_with_format(&webp, ImageFormat::WebP)
            .unwrap();
        let png = folder.join("png.heic");
        image::RgbaImage::from_pixel(3, 5, image::Rgba([10, 20, 250, 255]))
            .save_with_format(&png, ImageFormat::Png)
            .unwrap();
        // 2フレームのGIF。静止画として復号すると1フレームしか得られない。
        let gif = folder.join("gif.avif");
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&gif).unwrap());
            for color in [[0, 255, 0, 255], [0, 0, 255, 255]] {
                encoder
                    .encode_frame(Frame::from_parts(
                        image::RgbaImage::from_pixel(2, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(100, 1),
                    ))
                    .unwrap();
            }
        }
        for (path, size, bgra, name) in [
            (&webp, [6, 4], [20, 10, 250, 255], "WebP"),
            (&png, [3, 5], [250, 20, 10, 255], "PNG"),
        ] {
            let decoded = decode(path, 0).unwrap();
            assert_eq!(decoded.dimensions, [size[0] as f32, size[1] as f32]);
            assert_eq!(decoded.frames[0].buffer().get_pixel(0, 0).0, bgra);
            assert_eq!(dimensions(path).unwrap(), size);
            assert_eq!(format_name(path).unwrap(), name);
            assert!(!is_gif(path));
        }
        assert!(is_gif(&gif));
        assert_eq!(format_name(&gif).unwrap(), "GIF");
        assert_eq!(decode(&gif, 0).unwrap().frames.len(), 2);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn heif_brands_are_read_from_the_ftyp_box() {
        let ftyp = |major: &[u8; 4], compatible: &[&[u8; 4]]| {
            let mut bytes = ((16 + 4 * compatible.len()) as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(b"ftyp");
            bytes.extend_from_slice(major);
            bytes.extend_from_slice(&[0; 4]);
            for brand in compatible {
                bytes.extend_from_slice(*brand);
            }
            bytes
        };
        assert_eq!(heif_name(&ftyp(b"avif", &[b"mif1"])), Some("AVIF"));
        assert_eq!(heif_name(&ftyp(b"mif1", &[b"avif", b"miaf"])), Some("AVIF"));
        assert_eq!(heif_name(&ftyp(b"msf1", &[b"avis"])), Some("AVIF"));
        assert_eq!(heif_name(&ftyp(b"heic", &[b"mif1"])), Some("HEIC"));
        assert_eq!(heif_name(&ftyp(b"mif1", &[b"jpeg"])), Some("HEIF"));
        assert_eq!(heif_name(&ftyp(b"1pic", &[])), Some("HEIF"));
        // MP4の動画はHEIF系ではない。ボックスの外にあるバイト列はブランドとして読まない。
        assert_eq!(heif_name(&ftyp(b"isom", &[b"mp41"])), None);
        let mut outside = ftyp(b"isom", &[]);
        outside.extend_from_slice(b"avif");
        assert_eq!(heif_name(&outside), None);
        assert_eq!(heif_name(b"RIFF\0\0\0\0WEBPVP8 "), None);
        assert_eq!(heif_name(b"\0\0\0\x08ftypavif"), None);
    }
    #[test]
    fn corrupt_file_returns_error() {
        let path = std::env::temp_dir().join(format!("nagame-corrupt-{}.png", std::process::id()));
        std::fs::write(&path, b"not an image").unwrap();
        assert!(decode(&path, 0).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gif_keeps_frames_and_timing() {
        let path =
            std::env::temp_dir().join(format!("nagame-animation-{}.gif", std::process::id()));
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
            for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
                encoder
                    .encode_frame(Frame::from_parts(
                        image::RgbaImage::from_pixel(2, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(100, 1),
                    ))
                    .unwrap();
            }
        }
        let decoded = decode(&path, 0).unwrap();
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.frames[1].delay().numer_denom_ms(), (100, 1));
        assert_eq!(
            decoded.frames[1].buffer().get_pixel(0, 0).0,
            [0, 255, 0, 255]
        );
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod modern_format_tests {
    use super::*;
    #[test]
    fn avif_and_heic_decode_real_encoded_images() {
        use libheif_rs::{
            Channel, ColorSpace, CompressionFormat, EncoderQuality, HeifContext, Image, LibHeif,
            RgbChroma,
        };
        let lib = LibHeif::new();
        for (format, extension, bits) in [
            (CompressionFormat::Av1, "avif", 8),
            (CompressionFormat::Av1, "avif", 10),
            (CompressionFormat::Hevc, "heic", 8),
            (CompressionFormat::Hevc, "heic", 10),
        ] {
            let mut image = Image::new(32, 24, ColorSpace::Rgb(RgbChroma::C444)).unwrap();
            for (channel, value) in [
                (Channel::R, 220u8),
                (Channel::G, 20),
                (Channel::B, 10),
                (Channel::Alpha, 96),
            ] {
                image.create_plane(channel, 32, 24, bits).unwrap();
                let mut planes = image.planes_mut();
                let plane = match channel {
                    Channel::R => planes.r.take(),
                    Channel::G => planes.g.take(),
                    Channel::B => planes.b.take(),
                    _ => planes.a.take(),
                }
                .unwrap();
                if bits == 8 {
                    plane.data.fill(value);
                } else {
                    for sample in plane.data.as_chunks_mut::<2>().0 {
                        *sample = (((u32::from(value) * 1023) / 255) as u16).to_le_bytes();
                    }
                }
            }
            let mut context = HeifContext::new().unwrap();
            let mut encoder = lib.encoder_for_format(format).unwrap();
            encoder.set_quality(EncoderQuality::Lossy(90)).unwrap();
            context.encode_image(&image, &mut encoder, None).unwrap();
            let path = std::env::temp_dir().join(format!(
                "nagame-modern-{}.{}",
                std::process::id(),
                extension
            ));
            context.write_to_file(path.to_str().unwrap()).unwrap();
            let encoded_context = HeifContext::read_from_file(path.to_str().unwrap()).unwrap();
            assert_eq!(
                encoded_context
                    .primary_image_handle()
                    .unwrap()
                    .luma_bits_per_pixel(),
                bits
            );
            let decoded = decode(&path, 0).unwrap();
            assert_eq!(decoded.dimensions, [32., 24.]);
            let color = decoded.frames[0].buffer().get_pixel(16, 12).0;
            assert!(
                color[2] > 180 && color[0] < 50,
                "expected red BGRA, got {color:?}"
            );
            assert!(color[3].abs_diff(96) <= 4, "alpha={}", color[3]);
            // 拡張子が別の形式でも、中身からlibheifで復号する。
            let renamed = path.with_extension("png");
            std::fs::copy(&path, &renamed).unwrap();
            assert_eq!(decode(&renamed, 0).unwrap().dimensions, [32., 24.]);
            assert_eq!(dimensions(&renamed).unwrap(), [32, 24]);
            let name = if extension == "avif" { "AVIF" } else { "HEIC" };
            assert_eq!(format_name(&renamed).unwrap(), name);
            assert!(!is_gif(&renamed));
            std::fs::remove_file(renamed).unwrap();
            if let Some(directory) = std::env::var_os("NAGAME_CODEC_FIXTURE_DIR") {
                let directory = std::path::PathBuf::from(directory);
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::copy(&path, directory.join(format!("red-{bits}.{extension}"))).unwrap();
            }
            std::fs::remove_file(path).unwrap();
        }
    }
    #[test]
    fn gif_frames_stream_rotated_bgra_and_limits_apply_per_frame() {
        let path =
            std::env::temp_dir().join(format!("nagame-gif-stream-{}.gif", std::process::id()));
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
            for (color, ms) in [([255, 0, 0, 255], 0), ([0, 0, 255, 255], 70)] {
                encoder
                    .encode_frame(Frame::from_parts(
                        image::RgbaImage::from_pixel(3, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(ms, 1),
                    ))
                    .unwrap();
            }
        }
        assert!(is_gif(&path));
        let frames: Vec<_> = gif_frames(&path, 1, DEFAULT_LIMIT)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].buffer().dimensions(), (2, 3));
        assert_eq!(frames[0].buffer().get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(frames[1].buffer().get_pixel(1, 2).0, [255, 0, 0, 255]);
        assert_eq!(frames[0].delay().numer_denom_ms(), (0, 1));
        assert_eq!(frames[1].delay().numer_denom_ms(), (70, 1));
        // 1フレームは24バイト。先頭フレームだけなら上限に収まるが、GIF全体は収まらない。
        let first = decode_limited(&path, 0, 24, false, || false).unwrap();
        assert_eq!(first.frames.len(), 1);
        assert_eq!(first.dimensions, [3., 2.]);
        assert!(decode_limited(&path, 0, 24, true, || false).is_err());
        let mut tiny = gif_frames(&path, 0, 23).unwrap();
        assert!(tiny.next().unwrap().is_err());
        assert!(tiny.next().is_none());
        let cancelled = decode_limited(&path, 0, DEFAULT_LIMIT, true, || true);
        assert_eq!(cancelled.err().as_deref(), Some("cancelled"));
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;
    use crate::icon::tests::{bitmap, icns_file, ico_file, png};
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    /// Pillow（OpenJPEG）で作った5×3の可逆JPEG 2000。左の2列が不透明の赤（250, 10, 20）、
    /// 残りがアルファ96の青（10, 20, 250）。
    const JP2: &str = concat!(
        "0000000c6a5020200d0a870a00000014667479706a703220",
        "000000006a7032200000004f6a7032680000001669686472",
        "00000003000000050004070700000000000f636f6c720100",
        "000000001000000022636465660004000000000001000100",
        "000002000200000003000300010000000000c76a703263ff",
        "4fff51003200000000000500000003000000000000000000",
        "000005000000030000000000000000000407010107010107",
        "0101070101ff52000c00000001000004040001ff5c000440",
        "40ff640025000143726561746564206279204f70656e4a50",
        "45472076657273696f6e20322e352e34ff90000a00000000",
        "004c0001ff93cfb43002310676f2e0060064a629c3cfb430",
        "08ec808a03829ad1fa29c23fcfb43008e91a49edb914b607",
        "93729fcfb438022f21d5958fed3237d3b8e522fdffd9",
    );

    fn jp2() -> Vec<u8> {
        (JP2.as_bytes().as_chunks::<2>().0.iter())
            .map(|pair| u8::from_str_radix(str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn icns_decodes_png_jpeg_2000_and_packed_icons() {
        let folder = std::env::temp_dir().join(format!("nagame-icns-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let red = png(RgbaImage::from_pixel(20, 18, Rgba([250, 10, 20, 128])));
        let tiny = png(RgbaImage::new(2, 2));
        // 16×16の旧形式。赤10、緑20、青30で、アルファは別要素のマスク。
        let rle = [10, 20, 30]
            .map(|value| [0xff, value, 0xfb, value])
            .concat();
        let mask = [200; 256];
        for (name, elements, size, first, last) in [
            (
                "png.icns",
                vec![(b"is32", rle.as_slice()), (b"ic07", &red), (b"s8mk", &mask)],
                [20, 18],
                [20, 10, 250, 128],
                [20, 10, 250, 128],
            ),
            (
                "jp2.icns",
                vec![(b"icp4", tiny.as_slice()), (b"ic08", &jp2())],
                [5, 3],
                [20, 10, 250, 255],
                [250, 20, 10, 96],
            ),
            (
                "packed.icns",
                vec![(b"s8mk", mask.as_slice()), (b"is32", &rle)],
                [16, 16],
                [30, 20, 10, 200],
                [30, 20, 10, 200],
            ),
        ] {
            let path = folder.join(name);
            std::fs::write(&path, icns_file(&elements)).unwrap();
            let decoded = decode(&path, 0).unwrap();
            assert_eq!(decoded.frames.len(), 1, "{name}");
            assert_eq!(decoded.dimensions, size.map(|side| side as f32), "{name}");
            let pixels = decoded.frames[0].buffer();
            assert_eq!(pixels.get_pixel(0, 0).0, first, "{name}");
            assert_eq!(pixels.get_pixel(size[0] - 1, size[1] - 1).0, last, "{name}");
            assert_eq!(dimensions(&path).unwrap(), size, "{name}");
            assert_eq!(format_name(&path).unwrap(), "ICNS");
            assert!(!is_gif(&path));
        }
        let path = folder.join("png.icns");
        assert_eq!(decode(&path, 1).unwrap().dimensions, [18., 20.]);
        // 展開の上限は、選んだ1枚の大きさで判定する。
        assert!(decode_limited(&path, 0, 20 * 18 * 4, false, || false).is_ok());
        assert!(decode_limited(&path, 0, 20 * 18 * 4 - 1, false, || false).is_err());
        // JPEG 2000は、復号中の作業メモリー（展開後の12倍）を上限と照合する。
        let jp2 = folder.join("jp2.icns");
        assert!(decode_limited(&jp2, 0, 5 * 3 * 4 * 12, false, || false).is_ok());
        assert!(decode_limited(&jp2, 0, 5 * 3 * 4 * 12 - 1, false, || false).is_err());
        // 拡張子が別の形式でも、中身からICNSとして読む。
        let renamed = folder.join("icns.png");
        std::fs::copy(&path, &renamed).unwrap();
        assert_eq!(decode(&renamed, 0).unwrap().dimensions, [20., 18.]);
        assert_eq!(format_name(&renamed).unwrap(), "ICNS");
        // 表示できる画像のないICNSと、壊れた画像。
        let empty = folder.join("empty.icns");
        std::fs::write(&empty, icns_file(&[(b"TOC ", &[0; 8])])).unwrap();
        assert!(decode(&empty, 0).is_err() && dimensions(&empty).is_err());
        let broken = folder.join("broken.icns");
        std::fs::write(&broken, icns_file(&[(b"ic07", &red[..red.len() / 2])])).unwrap();
        assert!(decode(&broken, 0).is_err());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn ico_accepts_any_png_and_prefers_bitmap_alpha_to_the_mask() {
        let folder = std::env::temp_dir().join(format!("nagame-ico-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // RGBのPNGを入れたICO。imageクレートのICOデコーダーは拒否する。
        let rgb = ico_file(&[(
            5,
            3,
            24,
            &png(RgbImage::from_pixel(5, 3, Rgb([250, 10, 20]))),
        )]);
        assert!(image::load_from_memory_with_format(&rgb, ImageFormat::Ico).is_err());
        let path = folder.join("rgb.ico");
        std::fs::write(&path, &rgb).unwrap();
        let decoded = decode(&path, 0).unwrap();
        assert_eq!(decoded.dimensions, [5., 3.]);
        assert_eq!(
            decoded.frames[0].buffer().get_pixel(4, 2).0,
            [20, 10, 250, 255]
        );
        assert_eq!(dimensions(&path).unwrap(), [5, 3]);
        assert_eq!(format_name(&path).unwrap(), "ICO");
        // 32bitのBMP。マスクは下の行を透明にするが、アルファがあるのでマスクを使わない。
        // 画素は下の行から、青・緑・赤・アルファの順。
        let pixels = [1, 2, 3, 10, 1, 2, 3, 20, 4, 5, 6, 30, 4, 5, 6, 255];
        let alpha = |name: &str, depth: u16| {
            let path = folder.join(name);
            std::fs::write(&path, ico_file(&[(2, 2, depth, &bitmap(depth, &pixels))])).unwrap();
            assert_eq!(dimensions(&path).unwrap(), [2, 2]);
            let decoded = decode(&path, 0).unwrap();
            let pixels = decoded.frames[0].buffer();
            assert_eq!(&pixels.get_pixel(0, 0).0[..3], &[4, 5, 6], "{name}");
            pixels.pixels().map(|pixel| pixel[3]).collect::<Vec<_>>()
        };
        assert_eq!(alpha("alpha.ico", 32), [30, 255, 10, 20]);
        // 24bitはアルファを持たないので、マスクで透明にする。
        assert_eq!(alpha("mask.ico", 24), [255, 255, 0, 0]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
