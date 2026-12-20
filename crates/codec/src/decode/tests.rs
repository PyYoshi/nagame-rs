//! デコーダーの単体テスト（関数を直接呼ぶ。補助プロセスを通る経路は `still::tests`）。合成データ
//! だけを使う。

use super::icon::tests::{bitmap, icns_file, ico_file, png};
use super::*;
use image::{Delay, Frame, Rgb, RgbImage, Rgba, RgbaImage};
use std::path::{Path, PathBuf};

/// テストごとの一時ディレクトリー。
fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("nagame-codec-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn context() -> Context {
    Context {
        heif: Heif::new(),
        threads: 4,
        tiles: 4,
    }
}

/// 拡張子の手がかり（クライアントと同じく小文字）。
fn hint(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// 1辺16,384ピクセルのRGBA。
const LIMIT: u64 = 16384 * 16384 * 4;

fn decode_with(path: &Path, limit: u64) -> Result<Image, Refused> {
    decode(File::open(path).unwrap(), &hint(path), limit, &context())
}

fn decoded(path: &Path) -> Image {
    decode_with(path, LIMIT).unwrap()
}

fn probed(path: &Path) -> Result<Probed, Refused> {
    probe(File::open(path).unwrap(), &hint(path), LIMIT, &context())
}

/// 画素(x, y)のRGBA。
fn pixel(image: &Image, x: u32, y: u32) -> [u8; 4] {
    let at = (y as usize * image.width as usize + x as usize) * 4;
    image.pixels[at..at + 4].try_into().unwrap()
}

fn gif(path: &Path, frames: &[([u8; 4], u32)], size: [u32; 2]) {
    let mut encoder = image::codecs::gif::GifEncoder::new(File::create(path).unwrap());
    for (color, ms) in frames {
        encoder
            .encode_frame(Frame::from_parts(
                RgbaImage::from_pixel(size[0], size[1], Rgba(*color)),
                0,
                0,
                Delay::from_numer_denom_ms(*ms, 1),
            ))
            .unwrap();
    }
}

/// 左半分が赤、右半分が青の16×8のベースラインのJPEG（メタデータなし）。
fn plain_jpeg() -> Vec<u8> {
    let image = RgbImage::from_fn(16, 8, |x, _| {
        if x < 8 {
            Rgb([250, 10, 20])
        } else {
            Rgb([10, 20, 250])
        }
    });
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image.write_to(&mut jpeg, ImageFormat::Jpeg).unwrap();
    jpeg.into_inner()
}

/// 向き（orientation）だけを持つEXIFのAPP1の中身。リトルエンディアンのTIFFの見出しと、向きの
/// 項目だけのIFD。
fn exif(orientation: u16) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&u32::from(orientation).to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    [b"Exif\0\0".as_slice(), &tiff].concat()
}

/// jpegのSOIの直後に、区画（マーカーの2バイト目と中身）を順に入れる。
fn with_segments(jpeg: &[u8], segments: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = jpeg[..2].to_vec();
    for (marker, body) in segments {
        out.extend_from_slice(&[0xff, *marker]);
        out.extend_from_slice(&(u16::try_from(body.len() + 2).unwrap()).to_be_bytes());
        out.extend_from_slice(body);
    }
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// EXIFの向き（orientation）を持つJPEG。左半分が赤、右半分が青の16×8。
fn oriented_jpeg(orientation: u16) -> Vec<u8> {
    with_segments(&plain_jpeg(), &[(0xe1, exif(orientation))])
}

#[test]
fn decodes_rgba_without_modifying_the_source() {
    let folder = folder("colour");
    let path = folder.join("colour.png");
    let original = RgbaImage::from_fn(2, 1, |x, _| {
        if x == 0 {
            Rgba([255, 0, 0, 255])
        } else {
            Rgba([0, 0, 255, 128])
        }
    });
    original.save(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    let image = decoded(&path);
    assert_eq!([image.width, image.height], [2, 1]);
    assert_eq!(image.pixels, original.into_raw());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let probed = probed(&path).unwrap();
    assert_eq!(
        probed,
        Probed {
            format: "PNG".into(),
            width: 2,
            height: 1
        }
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn exif_orientation_is_applied_to_the_pixels_and_the_probed_size() {
    let folder = folder("orientation");
    // 6は時計回りに90°回して表示する。左の列が上の行になる。
    let path = folder.join("turned.jpg");
    std::fs::write(&path, oriented_jpeg(6)).unwrap();
    let probed = probed(&path).unwrap();
    assert_eq!([probed.width, probed.height], [8, 16]);
    let image = decoded(&path);
    assert_eq!([image.width, image.height], [8, 16]);
    let (top, bottom) = (pixel(&image, 4, 3), pixel(&image, 4, 12));
    assert!(top[0] > 200 && top[2] < 60, "{top:?}");
    assert!(bottom[2] > 200 && bottom[0] < 60, "{bottom:?}");
    std::fs::remove_dir_all(folder).unwrap();
}

/// ImageMagickで作った16×8のプログレッシブJPEG（SOF2、メタデータなし）。左半分が赤
/// （250, 10, 20）、右半分が青（10, 20, 250）。
const PROGRESSIVE_JPEG: &str = concat!(
    "ffd8ffe000104a46494600010100000100010000ffdb0043",
    "000302020302020303030304030304050805050404050a07",
    "0706080c0a0c0c0b0a0b0b0d0e12100d0e110e0b0b101610",
    "1113141515150c0f171816141812141514ffdb0043010304",
    "0405040509050509140d0b0d141414141414141414141414",
    "141414141414141414141414141414141414141414141414",
    "1414141414141414141414141414ffc20011080008001003",
    "011100021101031101ffc400140001000000000000000000",
    "00000000000006ffc4001501010100000000000000000000",
    "000000000806ffda000c0301000210031000000107209e12",
    "cb20ff00ffc4001410010000000000000000000000000000",
    "0010ffda00080101000105023fffc4001411010000000000",
    "0000000000000000000010ffda0008010301013f013fffc4",
    "0014110100000000000000000000000000000010ffda0008",
    "010201013f013fffc4001410010000000000000000000000",
    "0000000010ffda0008010100063f023fffc4001410010000",
    "0000000000000000000000000010ffda0008010100013f21",
    "3fffda000c0301000200030000001073ffc4001411010000",
    "0000000000000000000000000010ffda0008010301013f10",
    "3fffc40014110100000000000000000000000000000010ff",
    "da0008010201013f103fffc4001410010000000000000000",
    "0000000000000010ffda0008010100013f103fffd9",
);

fn hex(text: &str) -> Vec<u8> {
    (text.as_bytes().as_chunks::<2>().0.iter())
        .map(|pair| u8::from_str_radix(str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// 大きいAPPの区画（ICCのAPP2を約0.5 MiB、APP15を約1.5 MiB）。SOFとEXIFを、寸法の取得が最初に
/// 読む長さより後ろへ押し出す。
fn large_app_segments() -> Vec<(u8, Vec<u8>)> {
    let chunk = 65533 - 14;
    let icc = (1..=8u8).map(|index| {
        let mut body = b"ICC_PROFILE\0".to_vec();
        body.extend_from_slice(&[index, 8]);
        body.extend(std::iter::repeat_n(index, chunk));
        (0xe2, body)
    });
    let filler = (0..24u8).map(|index| (0xef, vec![index; 65533]));
    icc.chain(filler).collect()
}

/// 寸法の取得の前の形（ファイル全体をimageクレートのJPEGデコーダーへ渡す）。
fn whole_jpeg_dimensions(path: &Path) -> Result<[u32; 2], Refused> {
    let reader = image_reader(
        BufReader::new(File::open(path).unwrap()),
        ImageFormat::Jpeg,
        LIMIT,
    )?;
    oriented_dimensions(reader)
}

#[test]
fn jpeg_probes_read_the_header_only_and_agree_with_the_whole_file() {
    let folder = folder("jpeg-header");
    let probe_size = |path: &Path| probed(path).map(|probed| [probed.width, probed.height]);
    let large = large_app_segments();
    let pushed: usize = large.iter().map(|(_, body)| body.len() + 4).sum();
    assert!(pushed as u64 > JPEG_HEADERS[1]);
    // 向き1〜8。EXIFは大きい区画の後ろ（最初に読む長さの外）。5〜8は縦横が入れ替わる。
    for orientation in 1..=8u16 {
        let path = folder.join(format!("oriented-{orientation}.jpg"));
        let mut segments = large.clone();
        segments.push((0xe1, exif(orientation)));
        std::fs::write(&path, with_segments(&plain_jpeg(), &segments)).unwrap();
        let expected = if orientation >= 5 { [8, 16] } else { [16, 8] };
        assert_eq!(probe_size(&path), Ok(expected), "{orientation}");
        assert_eq!(whole_jpeg_dimensions(&path), Ok(expected), "{orientation}");
        let image = decoded(&path);
        assert_eq!([image.width, image.height], expected, "{orientation}");
    }
    // プログレッシブ（SOF2）も、大きい区画の後ろのヘッダーから読み、復号と同じ寸法になる。
    let progressive = folder.join("progressive.jpg");
    std::fs::write(&progressive, with_segments(&hex(PROGRESSIVE_JPEG), &large)).unwrap();
    assert_eq!(probe_size(&progressive), Ok([16, 8]));
    assert_eq!(whole_jpeg_dimensions(&progressive), Ok([16, 8]));
    let image = decoded(&progressive);
    assert_eq!([image.width, image.height], [16, 8]);
    let (left, right) = (pixel(&image, 3, 4), pixel(&image, 12, 4));
    assert!(left[0] > 200 && left[2] < 60, "{left:?}");
    assert!(right[2] > 200 && right[0] < 60, "{right:?}");
    // 途中で切れたファイル（最初に読む長さの中、大きい区画の途中、SOFの直前）と、JPEGではない
    // 中身（拡張子だけがJPEG）は、全体を渡したときと同じ失敗になる。
    let whole = with_segments(&plain_jpeg(), &large);
    let sof = pushed
        + 2
        + (plain_jpeg()[2..].windows(2))
            .position(|pair| pair == [0xff, 0xc0])
            .unwrap();
    let mut broken = vec![
        ("cut-early.jpg", whole[..1000].to_vec()),
        ("cut-in-app.jpg", whole[..pushed / 2].to_vec()),
        ("cut-before-sof.jpg", whole[..sof].to_vec()),
        ("not-jpeg.jpg", b"not a jpeg ".repeat(20_000)),
    ];
    broken.push(("empty.jpg", Vec::new()));
    for (name, bytes) in broken {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        let result = probe_size(&path);
        assert!(
            matches!(result, Err(Refused::Corrupt(_))),
            "{name}: {result:?}"
        );
        assert_eq!(result, whole_jpeg_dimensions(&path), "{name}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 読んだバイト数と、先頭へ戻した回数（デコーダーへ渡した回数）を数える読み手。
struct Counted<R> {
    inner: R,
    read: u64,
    passes: u32,
}
impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.read += read as u64;
        Ok(read)
    }
}
impl<R: Seek> Seek for Counted<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        if position == SeekFrom::Start(0) {
            self.passes += 1;
        }
        self.inner.seek(position)
    }
}

#[test]
fn jpeg_probes_read_at_most_two_heads_and_then_the_whole_file_once() {
    let measure = |bytes: Vec<u8>| {
        let length = bytes.len() as u64;
        let mut counted = Counted {
            inner: Cursor::new(bytes),
            read: 0,
            passes: 0,
        };
        let result = jpeg_dimensions(&mut counted, LIMIT);
        (result, counted.passes, counted.read, length)
    };
    let [first, second] = JPEG_HEADERS;
    // ヘッダーが先頭の64 KiBにある（普通のファイル）: 1回、ファイルの長さだけ。
    let (result, passes, read, length) = measure(oriented_jpeg(6));
    assert_eq!((result, passes, read), (Ok([8, 16]), 1, length));
    // 64 KiBの外、2 MiBの中: 2回目でファイル全体（2 MiBより短い）。
    let icc: Vec<_> = large_app_segments().into_iter().take(8).collect();
    let (result, passes, read, length) = measure(with_segments(&oriented_jpeg(6), &icc));
    assert!(length > first && length < second);
    assert_eq!((result, passes, read), (Ok([8, 16]), 2, first + length));
    // 2 MiBの外: 3回目で全体を1回。
    let (result, passes, read, length) =
        measure(with_segments(&oriented_jpeg(6), &large_app_segments()));
    assert_eq!(
        (result, passes, read),
        (Ok([8, 16]), 3, first + second + length)
    );
    // ヘッダーの無い大きいファイル: 読むのは全体＋約2 MiBで、壊れたファイルの失敗。
    let mut headless = vec![0xff, 0xd8];
    headless.resize(8 << 20, 0);
    let (result, passes, read, length) = measure(headless);
    assert!(matches!(result, Err(Refused::Corrupt(_))), "{result:?}");
    assert_eq!((passes, read), (3, first + second + length));
}

#[test]
fn jpe_extension_decodes_as_jpeg() {
    let folder = folder("jpe");
    let path = folder.join("test.JPE");
    RgbImage::from_pixel(8, 6, Rgb([250, 10, 20]))
        .save_with_format(&path, ImageFormat::Jpeg)
        .unwrap();
    let image = decoded(&path);
    assert_eq!([image.width, image.height], [8, 6]);
    let rgba = pixel(&image, 0, 0);
    assert!(rgba[0] > 240 && rgba[2] < 30, "{rgba:?}");
    assert_eq!(probed(&path).unwrap().format, "JPEG");
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn contents_decide_the_format_not_the_extension() {
    let folder = folder("mislabelled");
    // ダウンロードした画像に多い、拡張子と中身が違うファイル。
    let webp = folder.join("webp.avif");
    RgbaImage::from_pixel(6, 4, Rgba([250, 10, 20, 255]))
        .save_with_format(&webp, ImageFormat::WebP)
        .unwrap();
    let png = folder.join("png.heic");
    RgbaImage::from_pixel(3, 5, Rgba([10, 20, 250, 255]))
        .save_with_format(&png, ImageFormat::Png)
        .unwrap();
    // 2フレームのGIF。静止画としては先頭フレームだけを返す。
    let gif_path = folder.join("gif.avif");
    gif(
        &gif_path,
        &[([0, 255, 0, 255], 100), ([0, 0, 255, 255], 100)],
        [2, 2],
    );
    for (path, size, rgba, name) in [
        (&webp, [6, 4], [250, 10, 20, 255], "WebP"),
        (&png, [3, 5], [10, 20, 250, 255], "PNG"),
        (&gif_path, [2, 2], [0, 255, 0, 255], "GIF"),
    ] {
        let image = decoded(path);
        assert_eq!([image.width, image.height], size, "{name}");
        assert_eq!(pixel(&image, 0, 0), rgba, "{name}");
        let probed = probed(path).unwrap();
        assert_eq!([probed.width, probed.height], size, "{name}");
        assert_eq!(probed.format, name);
    }
    // 中身から判定できないファイルは、拡張子を形式名にする（読めなければ壊れている）。
    let unknown = folder.join("note.xyz");
    std::fs::write(&unknown, b"not an image").unwrap();
    assert!(matches!(
        decode_with(&unknown, LIMIT),
        Err(Refused::Corrupt(_))
    ));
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
    assert_eq!(heif::name(&ftyp(b"avif", &[b"mif1"])), Some("AVIF"));
    assert_eq!(
        heif::name(&ftyp(b"mif1", &[b"avif", b"miaf"])),
        Some("AVIF")
    );
    assert_eq!(heif::name(&ftyp(b"msf1", &[b"avis"])), Some("AVIF"));
    assert_eq!(heif::name(&ftyp(b"heic", &[b"mif1"])), Some("HEIC"));
    assert_eq!(heif::name(&ftyp(b"mif1", &[b"jpeg"])), Some("HEIF"));
    assert_eq!(heif::name(&ftyp(b"1pic", &[])), Some("HEIF"));
    // MP4の動画はHEIF系ではない。ボックスの外にあるバイト列はブランドとして読まない。
    assert_eq!(heif::name(&ftyp(b"isom", &[b"mp41"])), None);
    let mut outside = ftyp(b"isom", &[]);
    outside.extend_from_slice(b"avif");
    assert_eq!(heif::name(&outside), None);
    assert_eq!(heif::name(b"RIFF\0\0\0\0WEBPVP8 "), None);
    assert_eq!(heif::name(b"\0\0\0\x08ftypavif"), None);
}

#[test]
fn corrupt_and_empty_files_are_refused() {
    let folder = folder("corrupt");
    let path = folder.join("corrupt.png");
    std::fs::write(&path, b"not an image").unwrap();
    assert!(matches!(
        decode_with(&path, LIMIT),
        Err(Refused::Corrupt(_))
    ));
    assert!(matches!(probed(&path), Err(Refused::Corrupt(_))));
    // 途中で切れたPNG。
    let mut bytes = std::io::Cursor::new(Vec::new());
    RgbaImage::from_pixel(64, 64, Rgba([1, 2, 3, 4]))
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    let bytes = bytes.into_inner();
    let cut = folder.join("cut.png");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    assert!(matches!(decode_with(&cut, LIMIT), Err(Refused::Corrupt(_))));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn limits_refuse_before_decoding() {
    let folder = folder("limits");
    let path = folder.join("wide.png");
    RgbaImage::from_pixel(20, 10, Rgba([1, 2, 3, 255]))
        .save(&path)
        .unwrap();
    assert!(decode_with(&path, 20 * 10 * 4).is_ok());
    assert_eq!(
        decode_with(&path, 20 * 10 * 4 - 1).err(),
        Some(Refused::Limit)
    );
    // GIFの先頭フレーム（24バイト）は、2フレーム目があっても上限ちょうどで読める。
    let gif_path = folder.join("frames.gif");
    gif(
        &gif_path,
        &[([255, 0, 0, 255], 0), ([0, 0, 255, 255], 70)],
        [3, 2],
    );
    let first = decode_with(&gif_path, 24).unwrap();
    assert_eq!([first.width, first.height], [3, 2]);
    assert_eq!(pixel(&first, 2, 1), [255, 0, 0, 255]);
    assert_eq!(decode_with(&gif_path, 23).err(), Some(Refused::Limit));
    // 1辺が16,384を超えるPNG（IHDRだけを書き換える。CRCは検査させない前に止まる）。
    let mut header = std::fs::read(&path).unwrap();
    header[16..20].copy_from_slice(&(MAX_SIDE + 1).to_be_bytes());
    let large = folder.join("large.png");
    std::fs::write(&large, &header).unwrap();
    assert!(matches!(
        decode_with(&large, LIMIT),
        Err(Refused::Large | Refused::Corrupt(_))
    ));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn avif_and_heic_decode_real_encoded_images() {
    use libheif_rs::{
        Channel, ColorSpace, CompressionFormat, EncoderQuality, EncodingOptions, HeifContext,
        Image, ImageOrientation, LibHeif, RgbChroma,
    };
    let lib = LibHeif::new();
    let folder = folder("modern");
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
        let path = folder.join(format!("red-{bits}.{extension}"));
        context.write_to_file(path.to_str().unwrap()).unwrap();
        let encoded = HeifContext::read_from_file(path.to_str().unwrap()).unwrap();
        assert_eq!(
            encoded
                .primary_image_handle()
                .unwrap()
                .luma_bits_per_pixel(),
            bits
        );
        let red = decoded(&path);
        assert_eq!([red.width, red.height], [32, 24]);
        let color = pixel(&red, 16, 12);
        assert!(
            color[0] > 180 && color[2] < 50,
            "expected red RGBA, got {color:?}"
        );
        assert!(color[3].abs_diff(96) <= 4, "alpha={}", color[3]);
        // 末尾まで動かした記述子でも先頭から読む（読み取り位置の共有）。
        assert_eq!(sizes_from_the_end(&path), [32, 24]);
        // コンテナーの向き（irot・imir）を反映した寸法で調べ、復号する。libheif 1.18までは、AV1で
        // 符号化した寸法が入力と同じとき向きを書かない（`encode_image_as_av1` の中で `clap` を足す
        // 分岐の内側にある。1.19.0から全形式の共通の経路で書く）。配布物が同梱するのは1.17なので、
        // そのときだけ向きのないAVIFを認め、回さない寸法を期待する。向きがあってもなくても、調べた
        // 寸法と復号した寸法は一致する。
        if bits == 8 {
            let mut options = EncodingOptions::new().unwrap();
            options.set_image_orientation(ImageOrientation::Rotate90Cw);
            let mut context = HeifContext::new().unwrap();
            context
                .encode_image(&image, &mut encoder, Some(options))
                .unwrap();
            let turned = folder.join(format!("turned.{extension}"));
            context.write_to_file(turned.to_str().unwrap()).unwrap();
            let rotated = std::fs::read(&turned)
                .unwrap()
                .windows(4)
                .any(|window| window == b"irot");
            let unwritten = extension == "avif" && lib.version() < [1, 19, 0];
            assert!(
                rotated || unwritten,
                "{extension} without irot (libheif {:?})",
                lib.version()
            );
            let expected = if rotated { [24, 32] } else { [32, 24] };
            let probed = probed(&turned).unwrap();
            assert_eq!([probed.width, probed.height], expected, "{extension}");
            let red = decoded(&turned);
            assert_eq!([red.width, red.height], expected, "{extension}");
            assert!(pixel(&red, 3, 20)[0] > 180);
        }
        // 拡張子が別の形式でも、中身からlibheifで復号する。
        let renamed = path.with_extension("png");
        std::fs::copy(&path, &renamed).unwrap();
        assert_eq!(decoded(&renamed).width, 32);
        let probed = probed(&renamed).unwrap();
        assert_eq!([probed.width, probed.height], [32, 24]);
        let name = if extension == "avif" { "AVIF" } else { "HEIC" };
        assert_eq!(probed.format, name);
        // 展開上限は復号の前に照合する。
        assert_eq!(
            decode_with(&renamed, 32 * 24 * 4 - 1).err(),
            Some(Refused::Limit)
        );
        if let Some(directory) = std::env::var_os("NAGAME_CODEC_FIXTURE_DIR") {
            let directory = PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::copy(&path, directory.join(format!("red-{bits}.{extension}"))).unwrap();
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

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

pub(crate) fn jp2() -> Vec<u8> {
    (JP2.as_bytes().as_chunks::<2>().0.iter())
        .map(|pair| u8::from_str_radix(str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn icns_decodes_png_jpeg_2000_and_packed_icons() {
    let folder = folder("icns");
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
            [250, 10, 20, 128],
            [250, 10, 20, 128],
        ),
        (
            "jp2.icns",
            vec![(b"icp4", tiny.as_slice()), (b"ic08", &jp2())],
            [5, 3],
            [250, 10, 20, 255],
            [10, 20, 250, 96],
        ),
        (
            "packed.icns",
            vec![(b"s8mk", mask.as_slice()), (b"is32", &rle)],
            [16, 16],
            [10, 20, 30, 200],
            [10, 20, 30, 200],
        ),
    ] {
        let path = folder.join(name);
        std::fs::write(&path, icns_file(&elements)).unwrap();
        let image = decoded(&path);
        assert_eq!([image.width, image.height], size, "{name}");
        assert_eq!(pixel(&image, 0, 0), first, "{name}");
        assert_eq!(pixel(&image, size[0] - 1, size[1] - 1), last, "{name}");
        let probed = probed(&path).unwrap();
        assert_eq!([probed.width, probed.height], size, "{name}");
        assert_eq!(probed.format, "ICNS");
    }
    let path = folder.join("png.icns");
    // 展開の上限は、選んだ1枚の大きさで判定する。
    assert!(decode_with(&path, 20 * 18 * 4).is_ok());
    assert_eq!(
        decode_with(&path, 20 * 18 * 4 - 1).err(),
        Some(Refused::Limit)
    );
    // JPEG 2000は、復号中の作業メモリー（展開後の12倍）を上限と照合する。
    let jp2 = folder.join("jp2.icns");
    assert!(decode_with(&jp2, 5 * 3 * 4 * 12).is_ok());
    assert_eq!(
        decode_with(&jp2, 5 * 3 * 4 * 12 - 1).err(),
        Some(Refused::Limit)
    );
    // 拡張子が別の形式でも、中身からICNSとして読む。
    let renamed = folder.join("icns.png");
    std::fs::copy(&path, &renamed).unwrap();
    assert_eq!(decoded(&renamed).width, 20);
    assert_eq!(probed(&renamed).unwrap().format, "ICNS");
    // 表示できる画像のないICNSと、壊れた画像。
    let empty = folder.join("empty.icns");
    std::fs::write(&empty, icns_file(&[(b"TOC ", &[0; 8])])).unwrap();
    assert_eq!(decode_with(&empty, LIMIT).err(), Some(Refused::Empty));
    assert_eq!(probed(&empty).err(), Some(Refused::Empty));
    let broken = folder.join("broken.icns");
    std::fs::write(&broken, icns_file(&[(b"ic07", &red[..red.len() / 2])])).unwrap();
    assert!(matches!(
        decode_with(&broken, LIMIT),
        Err(Refused::Corrupt(_))
    ));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn ico_accepts_any_png_and_prefers_bitmap_alpha_to_the_mask() {
    let folder = folder("ico");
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
    let image = decoded(&path);
    assert_eq!([image.width, image.height], [5, 3]);
    assert_eq!(pixel(&image, 4, 2), [250, 10, 20, 255]);
    let probed_rgb = probed(&path).unwrap();
    assert_eq!([probed_rgb.width, probed_rgb.height], [5, 3]);
    assert_eq!(probed_rgb.format, "ICO");
    // 32bitのBMP。マスクは下の行を透明にするが、アルファがあるのでマスクを使わない。
    // 画素は下の行から、青・緑・赤・アルファの順。
    let pixels = [1, 2, 3, 10, 1, 2, 3, 20, 4, 5, 6, 30, 4, 5, 6, 255];
    let alpha = |name: &str, depth: u16| {
        let path = folder.join(name);
        std::fs::write(&path, ico_file(&[(2, 2, depth, &bitmap(depth, &pixels))])).unwrap();
        let probed = probed(&path).unwrap();
        assert_eq!([probed.width, probed.height], [2, 2]);
        let image = decoded(&path);
        assert_eq!(&pixel(&image, 0, 0)[..3], &[6, 5, 4], "{name}");
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect::<Vec<_>>()
    };
    assert_eq!(alpha("alpha.ico", 32), [30, 255, 10, 20]);
    // 24bitはアルファを持たないので、マスクで透明にする。
    assert_eq!(alpha("mask.ico", 24), [255, 255, 0, 0]);
    std::fs::remove_dir_all(folder).unwrap();
}

/// tools/make_jxl_fixtures.py が作る合成画像。
macro_rules! fixture {
    ($folder:expr, $name:literal) => {{
        let path = $folder.join($name);
        std::fs::write(
            &path,
            include_bytes!(concat!("../../../../tests/fixtures/jxl/", $name)),
        )
        .unwrap();
        path
    }};
}

#[test]
fn jxl_decodes_colour_alpha_orientation_and_the_first_frame() {
    let folder = folder("jxl");
    // コンテナーなしの可逆。上の行が赤・緑・青、下の行が白・黒・灰。
    let grid = fixture!(folder, "grid.jxl");
    let image = decoded(&grid);
    assert_eq!([image.width, image.height], [3, 2]);
    for (x, y, colour) in [
        (0, 0, [255, 0, 0, 255]),
        (1, 0, [0, 255, 0, 255]),
        (2, 0, [0, 0, 255, 255]),
        (0, 1, [255, 255, 255, 255]),
        (1, 1, [0, 0, 0, 255]),
        (2, 1, [128, 128, 128, 255]),
    ] {
        assert_eq!(pixel(&image, x, y), colour, "({x}, {y})");
    }
    let probed_grid = probed(&grid).unwrap();
    assert_eq!([probed_grid.width, probed_grid.height], [3, 2]);
    assert_eq!(probed_grid.format, "JPEG XL");
    // コンテナーに入った画像。アルファは乗算せずに返す。
    let alpha = fixture!(folder, "alpha.jxl");
    let image = decoded(&alpha);
    assert_eq!([image.width, image.height], [2, 1]);
    assert_eq!(pixel(&image, 0, 0), [255, 0, 0, 64]);
    assert_eq!(pixel(&image, 1, 0), [0, 0, 255, 255]);
    // 非可逆（XYB）。左半分が赤、右半分が青。
    let image = decoded(&fixture!(folder, "lossy.jxl"));
    assert_eq!([image.width, image.height], [32, 16]);
    let (left, right) = (pixel(&image, 4, 8), pixel(&image, 27, 8));
    assert!(left[0] > 215 && left[2] < 40 && left[3] == 255, "{left:?}");
    assert!(
        right[2] > 215 && right[0] < 40 && right[3] == 255,
        "{right:?}"
    );
    // ヘッダーの向き（時計回りに90°）を反映する。
    let turned = fixture!(folder, "turned.jxl");
    let image = decoded(&turned);
    assert_eq!([image.width, image.height], [2, 3]);
    let probed_turned = probed(&turned).unwrap();
    assert_eq!([probed_turned.width, probed_turned.height], [2, 3]);
    for (x, y, colour) in [
        (1, 0, [255, 0, 0, 255]),
        (1, 1, [0, 255, 0, 255]),
        (1, 2, [0, 0, 255, 255]),
        (0, 0, [255, 255, 255, 255]),
        (0, 2, [128, 128, 128, 255]),
    ] {
        assert_eq!(pixel(&image, x, y), colour, "({x}, {y})");
    }
    // アニメーションは最初のフレーム（赤）だけを静止画として返す。
    let image = decoded(&fixture!(folder, "animated.jxl"));
    assert_eq!(pixel(&image, 1, 1), [255, 0, 0, 255]);
    // 16bitのグレースケールは8bitのRGBAにする。
    let image = decoded(&fixture!(folder, "grey16.jxl"));
    assert_eq!(pixel(&image, 0, 0), [64, 64, 64, 255]);
    assert_eq!(pixel(&image, 1, 0), [255, 255, 255, 255]);
    // 拡張子が別の形式でも、中身からJPEG XLとして読む。
    let renamed = folder.join("jxl.png");
    std::fs::copy(&grid, &renamed).unwrap();
    assert_eq!(decoded(&renamed).width, 3);
    assert_eq!(probed(&renamed).unwrap().format, "JPEG XL");
    // 途中で切れたファイルと、拡張子だけがJPEG XLのファイルはエラーにする。
    let bytes = std::fs::read(&grid).unwrap();
    let cut = folder.join("cut.jxl");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    assert!(matches!(decode_with(&cut, LIMIT), Err(Refused::Corrupt(_))));
    let other = folder.join("other.jxl");
    std::fs::write(&other, b"not an image").unwrap();
    assert!(matches!(
        decode_with(&other, LIMIT),
        Err(Refused::Corrupt(_))
    ));
    assert!(matches!(probed(&other), Err(Refused::Corrupt(_))));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn jxl_limits_the_output_before_decoding() {
    let folder = folder("jxl-limit");
    const MIB: u64 = 1024 * 1024;
    // どちらも1024×1024（展開後は4 MiB）の同じ絵で、どちらも2 KiBに満たない。
    let flat = fixture!(folder, "flat.jxl");
    let layers = fixture!(folder, "layers.jxl");
    let limit = 4 * MIB;
    let image = decode_with(&flat, limit).unwrap();
    assert_eq!([image.width, image.height], [1024, 1024]);
    assert_eq!(pixel(&image, 1023, 1023), [40, 80, 160, 255]);
    // 展開後の大きさが上限を超える画像は、復号を始めない。ずっと大きい画像は、デコーダーが
    // ヘッダーを読んだ時点で断る（`sample_limit`）。どちらも上限にする。
    for limit in [limit - 1, MIB] {
        assert_eq!(decode_with(&flat, limit).err(), Some(Refused::Limit));
    }
    // 参照フレームを4枚残すファイルは、復号中に展開後の何倍も確保する。補助プロセスでは、確保の
    // 量は資源制限（RLIMIT_DATA）が抑える（ここでは制限していないので読める）。
    let image = decode_with(&layers, limit).unwrap();
    assert_eq!(pixel(&image, 1023, 1023), [40, 80, 160, 255]);
    // 非可逆の4096×4096（展開後は64 MiB）は、展開上限ちょうどで読める。
    let large = fixture!(folder, "large.jxl");
    let image = decode_with(&large, 64 * MIB).unwrap();
    assert_eq!([image.width, image.height], [4096, 4096]);
    for (value, expected) in pixel(&image, 4095, 4095)
        .into_iter()
        .zip([40, 80, 160, 255])
    {
        assert!(value.abs_diff(expected) <= 3, "{value} {expected}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn jxl_parallel_work_runs_every_task_once_within_the_parallelism() {
    use ::jxl::api::JxlParallelRunner;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let done: Vec<_> = (0..8).map(|_| AtomicUsize::new(0)).collect();
    let count = |i: usize| {
        done[i].fetch_add(1, Ordering::Relaxed);
        if i == 5 {
            return Err(::jxl::error::Error::IccTooLarge);
        }
        Ok(())
    };
    assert!(jxl::Threads(4).run(5, &count).is_ok());
    assert!(jxl::Threads(4).run(8, &count).is_err());
    let done: Vec<_> = done
        .iter()
        .map(|done| done.load(Ordering::Relaxed))
        .collect();
    assert_eq!(done, [2, 2, 2, 2, 2, 1, 1, 1]);
    // 仕事の数が並列度より多くても、働くスレッドは（呼び出したスレッドを含めて）並列度まで。
    let workers = std::sync::Mutex::new(std::collections::HashSet::new());
    let done = AtomicUsize::new(0);
    let record = |_: usize| {
        workers.lock().unwrap().insert(std::thread::current().id());
        done.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_micros(200));
        Ok(())
    };
    assert!(jxl::Threads(3).run(100, &record).is_ok());
    assert_eq!(done.load(Ordering::Relaxed), 100);
    assert!((1..=3).contains(&workers.lock().unwrap().len()));
}

/// 末尾まで動かした記述子から調べ、もう一度末尾まで動かしてから復号した寸法（調べた寸法と同じ
/// こと）。本体は「調べる」と「書かせる」に同じファイルの記述（OFD）を渡すので、読む位置は前の要求が
/// 進めたところにある。
fn sizes_from_the_end(path: &Path) -> [u32; 2] {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    let probed = probe(file.try_clone().unwrap(), &hint(path), LIMIT, &context())
        .unwrap_or_else(|refused| panic!("{}: {refused:?}", path.display()));
    file.seek(SeekFrom::End(0)).unwrap();
    let image = decode(file, &hint(path), LIMIT, &context())
        .unwrap_or_else(|refused| panic!("{}: {refused:?}", path.display()));
    assert_eq!(
        [probed.width, probed.height],
        [image.width, image.height],
        "{}",
        path.display()
    );
    [image.width, image.height]
}

#[test]
fn decoding_does_not_depend_on_the_position_of_the_shared_description() {
    // 末尾まで動かした記述子でも、どの形式も先頭から読む（AVIF・HEICは
    // avif_and_heic_decode_real_encoded_images で確かめる）。
    let folder = folder("position");
    let colours = RgbaImage::from_fn(7, 5, |x, y| Rgba([x as u8 * 30, y as u8 * 40, 3, 200]));
    let mut files = Vec::new();
    for (name, format) in [
        ("a.png", ImageFormat::Png),
        ("a.webp", ImageFormat::WebP),
        ("a.bmp", ImageFormat::Bmp),
        ("a.tiff", ImageFormat::Tiff),
    ] {
        let path = folder.join(name);
        colours.save_with_format(&path, format).unwrap();
        files.push((path, [7, 5]));
    }
    let jpeg = folder.join("a.jpg");
    image::DynamicImage::ImageRgba8(colours.clone())
        .to_rgb8()
        .save(&jpeg)
        .unwrap();
    files.push((jpeg, [7, 5]));
    let animated = folder.join("a.gif");
    gif(
        &animated,
        &[([0, 255, 0, 255], 100), ([0, 0, 255, 255], 100)],
        [7, 5],
    );
    files.push((animated, [7, 5]));
    let pixels = [1, 2, 3, 10, 1, 2, 3, 20, 4, 5, 6, 30, 4, 5, 6, 255];
    for (name, bytes, size) in [
        (
            "png.ico",
            ico_file(&[(
                5,
                3,
                32,
                &png(RgbImage::from_pixel(5, 3, Rgb([250, 10, 20]))),
            )]),
            [5, 3],
        ),
        (
            "bmp.ico",
            ico_file(&[(2, 2, 32, &bitmap(32, &pixels))]),
            [2, 2],
        ),
        ("jp2.icns", icns_file(&[(b"ic08", &jp2())]), [5, 3]),
        (
            "png.icns",
            icns_file(&[(
                b"ic07",
                &png(RgbaImage::from_pixel(20, 18, Rgba([1, 2, 3, 4]))),
            )]),
            [20, 18],
        ),
    ] {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        files.push((path, size));
    }
    files.push((fixture!(folder, "grid.jxl"), [3, 2]));
    files.push((fixture!(folder, "animated.jxl"), [2, 2]));
    for (path, size) in &files {
        assert_eq!(sizes_from_the_end(path), *size, "{}", path.display());
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// GIFのフレームを先頭から全部読む（BGRAと遅延）。
fn gif_all(frames: &mut super::gif::GifFrames, file: File) -> Vec<Result<(Vec<u8>, u32), Refused>> {
    let bytes = frames.frame_bytes();
    frames.lend(file, |frames| {
        std::iter::from_fn(|| {
            let mut out = vec![0; bytes];
            frames
                .next_frame(Some(&mut out))
                .map(|delay| delay.map(|delay| (out, delay)))
        })
        .collect()
    })
}

#[test]
fn gif_frames_stream_canvas_sized_bgra_with_timing_and_only_read_while_lent() {
    use super::gif::{GifFrames, canvas};
    let folder = folder("gif-frames");
    let path = folder.join("frames.gif");
    gif(
        &path,
        &[([255, 0, 0, 255], 0), ([0, 0, 255, 255], 70)],
        [3, 2],
    );
    let open = |path: &Path, limit| GifFrames::open(File::open(path).unwrap(), limit);
    assert_eq!(canvas(File::open(&path).unwrap()).unwrap(), (3, 2));
    let (mut frames, file) = open(&path, LIMIT).unwrap();
    assert_eq!(frames.dimensions(), (3, 2));
    let read: Vec<_> = gif_all(&mut frames, file)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(read.len(), 2);
    assert_eq!(frames.position(), 2);
    // 回転はせず、BGRAで書く。遅延はミリ秒。
    assert_eq!(read[0].0.len(), 3 * 2 * 4);
    assert_eq!(read[0].0[..4], [0, 0, 255, 255]);
    assert_eq!(read[1].0[..4], [255, 0, 0, 255]);
    assert_eq!((read[0].1, read[1].1), (0, 70));
    // 記述子を貸している間だけ読む（返した後は、読み込み済みのバイト列の先を読めない。その後は
    // 何も返さない）。
    let noisy = folder.join("noisy.gif");
    {
        let mut bytes = Vec::new();
        let palette: Vec<u8> = (0..=255u8).flat_map(|i| [i, i ^ 0x5a, 255 - i]).collect();
        let mut encoder = ::gif::Encoder::new(&mut bytes, 200, 200, &palette).unwrap();
        let mut frame = ::gif::Frame {
            width: 200,
            height: 200,
            ..::gif::Frame::default()
        };
        let mut state = 0x9e37_79b9u32;
        frame.buffer = (0..40_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>()
            .into();
        encoder.write_frame(&frame).unwrap();
        drop(encoder);
        assert!(bytes.len() > 32 << 10);
        std::fs::write(&noisy, bytes).unwrap();
    }
    let (mut unlent, _) = open(&noisy, LIMIT).unwrap();
    assert!(matches!(unlent.next_frame(None), Some(Err(Refused::Io))));
    assert!(
        unlent.next_frame(None).is_none(),
        "nothing after the first failure"
    );
    // 読み飛ばしても、続きは同じ画素になる。
    let (mut skipping, file) = open(&path, LIMIT).unwrap();
    let mut out = vec![0; 24];
    skipping.lend(file, |frames| {
        frames.next_frame(None).unwrap().unwrap();
        assert_eq!(frames.next_frame(Some(&mut out)).unwrap().unwrap(), 70);
    });
    assert_eq!(out, read[1].0);
    // 上限は1フレーム（キャンバス）ごと（24バイト）。超えたら開くときに上限の失敗。
    assert!(open(&path, 24).is_ok());
    assert_eq!(open(&path, 23).err(), Some(Refused::Limit));
    // 途中で終わるGIFは、読めたフレームの後に失敗を返す（本体はそこでループを終える）。
    let bytes = std::fs::read(&path).unwrap();
    let truncated = folder.join("truncated.gif");
    std::fs::write(&truncated, &bytes[..bytes.len() - 8]).unwrap();
    let (mut frames, file) = open(&truncated, LIMIT).unwrap();
    let results = gif_all(&mut frames, file);
    assert!(results[0].is_ok());
    assert!(results.last().unwrap().is_err());
    // GIFでないファイルは開くときに失敗する。
    let png = folder.join("not.gif");
    RgbaImage::new(2, 2)
        .save_with_format(&png, ImageFormat::Png)
        .unwrap();
    assert!(matches!(open(&png, LIMIT).err(), Some(Refused::Corrupt(_))));
    std::fs::remove_dir_all(folder).unwrap();
}

/// 合成の規則がimageクレート（`GifDecoder::into_frames`）と同じであること。処分の方法（指定なし・残す・
/// 背景・前の状態）、透明色、キャンバスの途中の範囲、インターレース、キャンバスからはみ出す範囲、
/// フレームごとの局所的なパレットを含むGIFを、gifクレートで作って比べる。
#[test]
fn gif_frames_compose_like_the_image_crate() {
    use ::gif::{DisposalMethod, Encoder, Frame as GifFrame, Repeat};
    use image::AnimationDecoder;
    let folder = folder("gif-compose");
    let (width, height) = (13u16, 9u16);
    let palette: Vec<u8> = (0..16u8)
        .flat_map(|i| [i * 16, 255 - i * 16, i * 7])
        .collect();
    let mut bytes = Vec::new();
    {
        let mut encoder = Encoder::new(&mut bytes, width, height, &palette).unwrap();
        encoder.set_repeat(Repeat::Infinite).unwrap();
        let frame = |left, top, w: u16, h: u16, dispose, transparent, seed: u8| {
            let mut frame = GifFrame {
                left,
                top,
                width: w,
                height: h,
                dispose,
                transparent,
                delay: u16::from(seed) * 3,
                ..GifFrame::default()
            };
            frame.buffer = (0..u32::from(w) * u32::from(h))
                .map(|i| ((i * 7 + u32::from(seed) * 5) % 16) as u8)
                .collect::<Vec<_>>()
                .into();
            frame
        };
        let mut frames = vec![
            frame(0, 0, width, height, DisposalMethod::Keep, None, 1),
            frame(2, 1, 5, 4, DisposalMethod::Any, Some(3), 2),
            frame(6, 3, 6, 5, DisposalMethod::Background, Some(0), 3),
            frame(1, 2, 4, 6, DisposalMethod::Previous, None, 4),
            frame(9, 6, 8, 7, DisposalMethod::Keep, Some(5), 5),
            frame(0, 0, 3, 3, DisposalMethod::Previous, Some(1), 6),
            frame(4, 4, 5, 5, DisposalMethod::Background, None, 7),
        ];
        frames[3].interlaced = true;
        frames[4].palette = Some((0..16u8).flat_map(|i| [255 - i * 9, i * 3, 200]).collect());
        frames.push(frame(3, 0, 7, 9, DisposalMethod::Keep, Some(2), 8));
        for frame in &frames {
            encoder.write_frame(frame).unwrap();
        }
    }
    let path = folder.join("compose.gif");
    std::fs::write(&path, &bytes).unwrap();
    let expected: Vec<_> = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes))
        .unwrap()
        .into_frames()
        .collect::<Result<_, _>>()
        .unwrap();
    let (mut frames, file) =
        super::gif::GifFrames::open(File::open(&path).unwrap(), LIMIT).unwrap();
    let actual: Vec<_> = gif_all(&mut frames, file)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(actual.len(), expected.len());
    for (index, ((pixels, delay), expected)) in actual.iter().zip(&expected).enumerate() {
        let mut rgba = pixels.clone();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        assert!(rgba == expected.buffer().as_raw()[..], "frame {index}");
        assert_eq!(
            (*delay, 1),
            expected.delay().numer_denom_ms(),
            "frame {index}"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 合成の規則がimageクレートと同じであることを、種を固定した乱数で作る多数の小さいGIFで確かめる。
/// キャンバスは1〜40 px、フレームは1〜12枚。範囲はキャンバスの内・またぐ・完全に外・幅か高さが0、
/// 処分の方法4種、透明色の有無、局所パレットの有無と大きさ、パレットの外の番号、インターレース、
/// 遅延0を含む。imageクレートがエラーにする入力は、こちらもエラーで、読めた枚数が同じであること。
#[test]
fn gif_frames_compose_like_the_image_crate_on_random_gifs() {
    use ::gif::{DisposalMethod, Encoder, Frame as GifFrame};
    use image::AnimationDecoder;
    let mut state = 0x1234_5678_9abc_def1u64;
    let mut next = move |bound: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % u64::from(bound.max(1))) as u32
    };
    let folder = folder("gif-random");
    let path = folder.join("random.gif");
    let (mut compared, mut errors, mut stripped, mut unpaletted) = (0, 0, 0, 0);
    for case in 0..300 {
        let (width, height) = (1 + next(40) as u16, 1 + next(40) as u16);
        let palette = |colors: u32, next: &mut dyn FnMut(u32) -> u32| -> Vec<u8> {
            (0..colors * 3).map(|_| next(256) as u8).collect()
        };
        // ときどき大域パレットを取り除く（2色で作ってから、ヘッダーのフラグと表を消す）。局所パレットの
        // ないフレームは、パレットが1つもないフレームになる。
        let strip = next(6) == 0;
        let global = palette(if strip { 2 } else { 2 + next(255) }, &mut next);
        let mut bytes = Vec::new();
        {
            let mut encoder = Encoder::new(&mut bytes, width, height, &global).unwrap();
            for _ in 0..1 + next(12) {
                let (w, h) = match next(40) {
                    0 => (0, 1 + next(20) as u16),
                    1 => (1 + next(20) as u16, 0),
                    _ => (1 + next(30) as u16, 1 + next(30) as u16),
                };
                let (left, top) = match next(4) {
                    // キャンバスの完全に外。
                    0 => (width + next(10) as u16, height + next(10) as u16),
                    // キャンバスをまたぐ、または内。
                    _ => (
                        next(u32::from(width)) as u16,
                        next(u32::from(height)) as u16,
                    ),
                };
                let colors = match next(3) {
                    0 => None,
                    _ => Some(2 + next(255)),
                };
                let size = colors.unwrap_or(global.len() as u32 / 3);
                let mut frame = GifFrame {
                    left,
                    top,
                    width: w,
                    height: h,
                    dispose: [
                        DisposalMethod::Any,
                        DisposalMethod::Keep,
                        DisposalMethod::Background,
                        DisposalMethod::Previous,
                    ][next(4) as usize],
                    transparent: (next(2) == 0).then(|| next(size) as u8),
                    delay: if next(3) == 0 { 0 } else { next(500) as u16 },
                    interlaced: next(3) == 0,
                    palette: colors.map(|colors| palette(colors, &mut next)),
                    ..GifFrame::default()
                };
                // ときどきパレットの外の番号も使う。
                let range = if next(40) == 0 { 256 } else { size };
                frame.buffer = (0..u32::from(w) * u32::from(h))
                    .map(|_| next(range) as u8)
                    .collect::<Vec<_>>()
                    .into();
                if encoder.write_frame(&frame).is_err() {
                    break;
                }
            }
        }
        if strip {
            bytes[10] &= 0x7f;
            bytes.drain(13..19);
        }
        std::fs::write(&path, &bytes).unwrap();
        let mut expected = Vec::new();
        let mut expected_error = false;
        match image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes)) {
            Ok(decoder) => {
                for frame in decoder.into_frames() {
                    match frame {
                        Ok(frame) => expected.push(frame),
                        Err(_) => {
                            expected_error = true;
                            break;
                        }
                    }
                }
            }
            Err(_) => expected_error = true,
        }
        // 静止画の役割の先頭フレーム（RGBA）も、imageクレートの先頭フレームと同じ。フレームがなければ
        // 「中身がない」、先頭フレームの前で壊れていれば失敗。
        match (
            super::gif::first_frame(File::open(&path).unwrap(), LIMIT),
            expected.first(),
        ) {
            (Ok(first), Some(expected)) => assert!(
                first.pixels == expected.buffer().as_raw()[..],
                "case {case}: first frame"
            ),
            (Err(refused), None) => assert_eq!(
                refused == Refused::Empty,
                !expected_error,
                "case {case}: first frame failure"
            ),
            (first, expected) => panic!(
                "case {case}: first frame {:?} against {:?}",
                first.err(),
                expected.map(|_| "a frame")
            ),
        }
        let actual = match super::gif::GifFrames::open(File::open(&path).unwrap(), LIMIT) {
            Ok((mut frames, file)) => gif_all(&mut frames, file),
            Err(refused) => vec![Err(refused)],
        };
        let actual_error = actual.last().is_some_and(Result::is_err);
        let actual: Vec<_> = actual.into_iter().filter_map(Result::ok).collect();
        assert_eq!(
            (actual.len(), actual_error),
            (expected.len(), expected_error),
            "case {case}: frames and failure"
        );
        for (index, ((pixels, delay), expected)) in actual.iter().zip(&expected).enumerate() {
            let mut rgba = pixels.clone();
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            assert!(
                rgba == expected.buffer().as_raw()[..],
                "case {case} frame {index}"
            );
            assert_eq!(
                (*delay, 1),
                expected.delay().numer_denom_ms(),
                "case {case}"
            );
            compared += 1;
        }
        errors += usize::from(expected_error);
        stripped += usize::from(strip);
        unpaletted += usize::from(strip && expected_error);
    }
    // 比べたフレームの数と、エラーになった入力の数（作った入力の偏りの確認用）。
    eprintln!(
        "compared {compared} frames, {errors} gifs failed on both sides, \
         {unpaletted} of {stripped} without a global palette failed"
    );
    assert!(compared > 1000 && unpaletted > 0 && unpaletted < stripped);
    std::fs::remove_dir_all(folder).unwrap();
}

/// imageクレートが読める形式でも、対応形式（PNG・JPEG・GIF・WebP・BMP・TIFF・ICO）の外は、中身から
/// 判定しても拡張子から決めても、調べる・復号のどちらでも断る（「壊れている」。形式が分からない入力と
/// 同じ）。imageクレートのfeatureの宣言は実際のビルドを絞らない（ワークスペースでgpuiが有効にする形式の
/// featureと統合される）ので、通す形式はコードで決める。中身はPNM・QOI・Farbfeldの1×1の画像。
#[test]
fn image_crate_formats_outside_the_supported_ones_are_refused() {
    let pnm = b"P1\n1 1\n0\n".to_vec();
    let mut qoi = b"qoif".to_vec();
    qoi.extend_from_slice(&1u32.to_be_bytes());
    qoi.extend_from_slice(&1u32.to_be_bytes());
    qoi.extend_from_slice(&[4, 0, 0xfe, 10, 20, 30, 0, 0, 0, 0, 0, 0, 0, 1]);
    let mut farbfeld = b"farbfeld".to_vec();
    farbfeld.extend_from_slice(&1u32.to_be_bytes());
    farbfeld.extend_from_slice(&1u32.to_be_bytes());
    farbfeld.extend_from_slice(&[0xff; 8]);
    let folder = folder("unsupported");
    let cases = [
        ("pnm.png", &pnm),
        ("qoi.png", &qoi),
        ("farbfeld.png", &farbfeld),
        ("image.pbm", &pnm),
        ("image.qoi", &qoi),
        ("image.ff", &farbfeld),
        ("farbfeld.exr", &farbfeld),
        ("qoi.tga", &qoi),
    ];
    for (name, bytes) in cases {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(
            matches!(probed(&path), Err(Refused::Corrupt(_))),
            "{name}: probe {:?}",
            probed(&path)
        );
        assert!(
            matches!(decode_with(&path, LIMIT), Err(Refused::Corrupt(_))),
            "{name}: decode"
        );
        // 拡張子のないファイルの一覧にも載せない。
        assert_eq!(
            identify(File::open(&path).unwrap()),
            Ok(Content::Other),
            "{name}: identify"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 見分ける判定は、調べる・復号と同じ中身の判定（[`detect`]）で画像を決め、拡張子の手がかりを使わない。
/// PDFは、PDFiumと同じく `%PDF` が位置0〜1,024から始まるもの。
#[test]
fn identify_uses_the_contents_only_and_finds_pdf_headers_where_pdfium_looks() {
    let folder = folder("identify");
    let ftyp = |major: &[u8; 4]| {
        let mut bytes = 16u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(major);
        bytes.extend_from_slice(&[0; 4]);
        bytes
    };
    let pdf_at = |offset: usize| {
        let mut bytes = vec![b' '; offset];
        bytes.extend_from_slice(b"%PDF-1.7\n");
        bytes
    };
    let mut png = std::io::Cursor::new(Vec::new());
    RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 4]))
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let cases = [
        ("png", png.into_inner(), Content::Image),
        ("heic", ftyp(b"heic"), Content::Image),
        ("avif", ftyp(b"avif"), Content::Image),
        ("jxl", vec![0xff, 0x0a, 0, 0], Content::Image),
        ("icns", icns_file(&[(b"ic08", &jp2())]), Content::Image),
        // MP4の動画はHEIF系ではない。
        ("mp4", ftyp(b"isom"), Content::Other),
        ("pdf-0", pdf_at(0), Content::Pdf),
        ("pdf-1024", pdf_at(1024), Content::Pdf),
        ("pdf-1025", pdf_at(1025), Content::Other),
        ("text", b"plain text".to_vec(), Content::Other),
        ("empty", Vec::new(), Content::Other),
    ];
    for (name, bytes, expected) in cases {
        let path = folder.join(name);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(identify(File::open(&path).unwrap()), Ok(expected), "{name}");
        // 先頭から判定できないものは、拡張子の手がかりが空なら形式が分からない（拡張子のない画像は、
        // 見分ける判定で画像と見分けたものだけが読める）。
        if expected != Content::Image {
            assert!(
                matches!(
                    probe(File::open(&path).unwrap(), "", LIMIT, &context()),
                    Err(Refused::Corrupt(_))
                ),
                "{name}"
            );
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}
