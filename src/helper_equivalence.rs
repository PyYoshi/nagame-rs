//! 静止画の補助プロセス経由の復号（`nagame_codec::still`）が、移行前の本体内の復号と同じ寸法・
//! 形式名・BGRAの画素を返すこと。段階3の間だけ置くテストで、段階3cで移行前の `decoder` と一緒に
//! 消す。補助プロセスはテストバイナリーの `pdf::tests::helper_process` を静止画の役割で動かす。

use crate::decoder::{DEFAULT_LIMIT, decode_limited, dimensions, format_name};
use crate::icon::tests::{bitmap, icns_file, ico_file, png};
use image::{Frame, ImageFormat};
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use nagame_codec::{Class, Launch, still};
use std::path::Path;
use std::path::PathBuf;

fn client() -> still::Client {
    client_with(32 << 20)
}

/// 転送バッファーの大きさがtransferのクライアント（並列度4）。
fn client_with(transfer: u64) -> still::Client {
    let launch = Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(crate::pdf::tests::ROLE_ENV, still::ROLE);
    still::Client::new(launch, DEFAULT_LIMIT, transfer, 4)
}

/// EXIFの向き（orientation）を持つJPEG。左半分が赤、右半分が青の16×8。
fn oriented_jpeg(orientation: u16) -> Vec<u8> {
    let mut jpeg = std::io::Cursor::new(Vec::new());
    halves().write_to(&mut jpeg, ImageFormat::Jpeg).unwrap();
    let jpeg = jpeg.into_inner();
    let body = [b"Exif\0\0".as_slice(), &exif(orientation)].concat();
    [
        &jpeg[..2],
        &[0xff, 0xe1],
        &(body.len() as u16 + 2).to_be_bytes(),
        &body,
        &jpeg[2..],
    ]
    .concat()
}

/// libheifで符号化したAVIF・HEIC（アルファ付き、四隅で色が違う48×20）。bitsは1サンプルのビット数
/// （8か10）、orientationはコンテナーに書く向き（irot・imir）。
fn heif(
    format: libheif_rs::CompressionFormat,
    bits: u8,
    orientation: libheif_rs::ImageOrientation,
) -> Vec<u8> {
    use libheif_rs::{
        Channel, ColorSpace, EncoderQuality, EncodingOptions, HeifContext, Image, LibHeif,
        RgbChroma,
    };
    let lib = LibHeif::new();
    let (width, height) = (48, 20);
    let mut image = Image::new(width, height, ColorSpace::Rgb(RgbChroma::C444)).unwrap();
    for channel in [Channel::R, Channel::G, Channel::B, Channel::Alpha] {
        image.create_plane(channel, width, height, bits).unwrap();
    }
    let mut planes = image.planes_mut();
    // 色は四隅で違う（[`CORNERS`]）。アルファは左半分が128。
    for (channel, plane) in [
        planes.r.as_mut().unwrap(),
        planes.g.as_mut().unwrap(),
        planes.b.as_mut().unwrap(),
        planes.a.as_mut().unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = if bits > 8 { 2 } else { 1 };
        for (y, row) in plane
            .data
            .chunks_mut(plane.stride)
            .take(height as usize)
            .enumerate()
        {
            for (x, sample) in row.chunks_mut(bytes).take(width as usize).enumerate() {
                let value = match channel {
                    3 if (x as u32) < width / 2 => 128,
                    3 => 255,
                    _ => quadrant(x as u32, y as u32, width, height)[channel],
                };
                if bits > 8 {
                    let wide = (u32::from(value) * ((1 << bits) - 1) / 255) as u16;
                    sample.copy_from_slice(&wide.to_le_bytes());
                } else {
                    sample[0] = value;
                }
            }
        }
    }
    let mut context = HeifContext::new().unwrap();
    let mut encoder = lib.encoder_for_format(format).unwrap();
    encoder.set_quality(EncoderQuality::Lossy(90)).unwrap();
    let mut options = EncodingOptions::new().unwrap();
    options.set_image_orientation(orientation);
    context
        .encode_image(&image, &mut encoder, Some(options))
        .unwrap();
    context.write_to_bytes().unwrap()
}

/// EXIFの向きの項目だけを持つ、リトルエンディアンのTIFFの見出しとIFD（PNGの `eXIf`・WebPの
/// `EXIF` の中身）。
fn exif(orientation: u16) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&u32::from(orientation).to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff
}

/// 左半分が赤、右半分が青の16×8（向きの確認用）。
fn halves() -> RgbImage {
    RgbImage::from_fn(16, 8, |x, _| {
        if x < 8 {
            Rgb([250, 10, 20])
        } else {
            Rgb([10, 20, 250])
        }
    })
}

/// 四隅（左上・右上・左下・右下）の色。向きの確認に使う画像は、この4色で4つに塗り分ける。
const CORNERS: [[u8; 3]; 4] = [[250, 10, 20], [10, 20, 250], [20, 200, 30], [240, 240, 240]];

/// width×heightを4つに塗り分けた画像の、(x, y)の色。
fn quadrant(x: u32, y: u32, width: u32, height: u32) -> [u8; 3] {
    CORNERS[usize::from(y >= height / 2) * 2 + usize::from(x >= width / 2)]
}

/// 四隅で色が違う16×8（向きの確認用）。
fn quadrants() -> RgbImage {
    RgbImage::from_fn(16, 8, |x, y| Rgb(quadrant(x, y, 16, 8)))
}

/// EXIFの向きorientation（1〜8）で表示したときの、左上・右上・左下・右下に来る元の隅
/// （[`CORNERS`] の番号）。2は左右反転、3は180°、4は上下反転、5は転置、6は時計回りに90°、7は
/// 反転した転置、8は反時計回りに90°。
fn turned_corners(orientation: u8) -> [usize; 4] {
    match orientation {
        1 => [0, 1, 2, 3],
        2 => [1, 0, 3, 2],
        3 => [3, 2, 1, 0],
        4 => [2, 3, 0, 1],
        5 => [0, 2, 1, 3],
        6 => [2, 0, 3, 1],
        7 => [3, 1, 2, 0],
        8 => [1, 3, 0, 2],
        _ => unreachable!("orientation {orientation}"),
    }
}

/// 補助プロセスが返したBGRAの四隅が、向きorientationで表示した [`CORNERS`] の色（toleranceまでの
/// 違い。非可逆の形式）であること。
fn assert_corners(name: &str, pixels: &RgbaImage, orientation: u8, tolerance: u8) {
    let (width, height) = pixels.dimensions();
    let corners = [
        (0, 0),
        (width - 1, 0),
        (0, height - 1),
        (width - 1, height - 1),
    ];
    for ((x, y), corner) in corners.into_iter().zip(turned_corners(orientation)) {
        let [b, g, r, _] = pixels.get_pixel(x, y).0;
        let near = [r, g, b]
            .iter()
            .zip(CORNERS[corner])
            .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance);
        assert!(
            near,
            "{name}: ({x}, {y}) is {:?}, expected {:?}",
            [r, g, b],
            CORNERS[corner]
        );
    }
}

/// PNGのCRC-32。
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// 圧縮しないzlibのストリーム（PNGのIDAT）。
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = data.chunks(65535).collect();
    for (index, block) in blocks.iter().enumerate() {
        out.push(u8::from(index + 1 == blocks.len()));
        out.extend_from_slice(&(block.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        out.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

/// 手で組み立てたPNG。rowsは各行の画素のバイト列（フィルターの種類は付けない）、chunksはIHDRと
/// IDATの間に置くチャンク。
fn png_file(
    size: [u32; 2],
    depth: u8,
    colour: u8,
    chunks: &[(&[u8; 4], Vec<u8>)],
    rows: &[Vec<u8>],
) -> Vec<u8> {
    let chunk = |kind: &[u8; 4], data: &[u8]| {
        let body = [kind.as_slice(), data].concat();
        [
            (data.len() as u32).to_be_bytes().as_slice(),
            &body,
            &crc32(&body).to_be_bytes(),
        ]
        .concat()
    };
    let mut header = Vec::new();
    header.extend_from_slice(&size[0].to_be_bytes());
    header.extend_from_slice(&size[1].to_be_bytes());
    header.extend_from_slice(&[depth, colour, 0, 0, 0]);
    let scanlines: Vec<u8> = rows
        .iter()
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &header));
    for (kind, data) in chunks {
        png.extend(chunk(kind, data));
    }
    png.extend(chunk(b"IDAT", &zlib_stored(&scanlines)));
    png.extend(chunk(b"IEND", &[]));
    png
}

/// RIFFのWebP。chunksは（種類、中身）の並び。
fn webp_file(chunks: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for (kind, data) in chunks {
        body.extend_from_slice(kind);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    [
        b"RIFF".as_slice(),
        &(body.len() as u32).to_le_bytes(),
        &body,
    ]
    .concat()
}

/// imageクレートが符号化した可逆のWebPの、画像のチャンク（`VP8L`）。
fn vp8l(image: image::DynamicImage) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::WebP).unwrap();
    let bytes = bytes.into_inner();
    assert_eq!(&bytes[12..16], b"VP8L");
    let length = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
    bytes[20..20 + length].to_vec()
}

/// 拡張形式のWebPの見出し（`VP8X`）。
fn vp8x(flags: u8, size: [u32; 2]) -> ([u8; 4], Vec<u8>) {
    let mut data = vec![flags, 0, 0, 0];
    data.extend_from_slice(&(size[0] - 1).to_le_bytes()[..3]);
    data.extend_from_slice(&(size[1] - 1).to_le_bytes()[..3]);
    (*b"VP8X", data)
}

/// 3バイトのリトルエンディアン。
fn u24(value: u32) -> [u8; 3] {
    value.to_le_bytes()[..3].try_into().unwrap()
}

/// 向きの項目を持つ、圧縮しないRGBのTIFF（imageクレートの符号化器は向きを書かない）。
fn oriented_tiff(image: &RgbImage, orientation: u16) -> Vec<u8> {
    let (width, height) = image.dimensions();
    let pixels = image.as_raw();
    let entries: [(u16, u16, u32, u32); 11] = [
        (256, 4, 1, width),
        (257, 4, 1, height),
        (258, 3, 3, 146),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (273, 4, 1, 152),
        (274, 3, 1, u32::from(orientation)),
        (277, 3, 1, 3),
        (278, 4, 1, height),
        (279, 4, 1, pixels.len() as u32),
        (284, 3, 1, 1),
    ];
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (tag, kind, count, value) in entries {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&kind.to_le_bytes());
        tiff.extend_from_slice(&count.to_le_bytes());
        tiff.extend_from_slice(&value.to_le_bytes());
    }
    tiff.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(tiff.len(), 146);
    for _ in 0..3 {
        tiff.extend_from_slice(&8u16.to_le_bytes());
    }
    tiff.extend_from_slice(pixels);
    tiff
}

/// pathを本体内の復号と補助プロセス経由の復号の両方で読み、寸法・形式名・BGRAの画素が同じこと。
/// 本体内の復号が失敗するファイルは、補助プロセス経由でも失敗すること。読めたら補助プロセス経由の
/// 画素（BGRA）を返す。
fn assert_same(client: &still::Client, path: &Path) -> Option<RgbaImage> {
    let name = path.file_name().unwrap().to_string_lossy();
    let helper = client.decode(path, DEFAULT_LIMIT, Class::Open, || false);
    let host = match decode_limited(path, 0, DEFAULT_LIMIT, false, || false) {
        Ok(host) => host,
        Err(error) => {
            assert!(
                helper.is_err(),
                "{name}: the host failed ({error}) but the helper did not"
            );
            return None;
        }
    };
    let helper = helper.unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
    let frame = host.frames[0].buffer();
    assert_eq!(helper.pixels.dimensions(), frame.dimensions(), "{name}");
    assert!(
        helper.pixels.as_raw() == frame.as_raw(),
        "{name}: pixels differ"
    );
    assert_eq!(helper.format, format_name(path).unwrap(), "{name}");
    let probed = client
        .probe(path, DEFAULT_LIMIT, Class::Open, || false)
        .unwrap();
    assert_eq!(
        [probed.width, probed.height],
        dimensions(path).unwrap(),
        "{name}"
    );
    assert_eq!(probed.format, helper.format, "{name}");
    Some(helper.pixels)
}

#[test]
fn the_still_helper_decodes_every_format_like_the_host_decoder() {
    let folder = std::env::temp_dir().join(format!("nagame-equivalence-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut add = |name: &str, bytes: &[u8]| {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        files.push(path);
    };
    let colours = RgbaImage::from_fn(37, 23, |x, y| {
        Rgba([
            (x * 7) as u8,
            (y * 11) as u8,
            (x * y) as u8,
            255 - (x * 3) as u8,
        ])
    });
    let encode = |image: image::DynamicImage, format: ImageFormat| {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    };
    // アルファのある画像（PNG・WebP・TIFF・BMP）、16bit、RGB、GIF（先頭フレーム）。
    for (name, format) in [
        ("alpha.png", ImageFormat::Png),
        ("alpha.webp", ImageFormat::WebP),
        ("alpha.tiff", ImageFormat::Tiff),
        ("alpha.bmp", ImageFormat::Bmp),
    ] {
        add(name, &encode(colours.clone().into(), format));
    }
    let deep = image::ImageBuffer::<Rgba<u16>, Vec<u16>>::from_fn(9, 5, |x, y| {
        image::Rgba([
            x as u16 * 7000,
            y as u16 * 13000,
            40000,
            30000 + x as u16 * 100,
        ])
    });
    add("deep.png", &encode(deep.into(), ImageFormat::Png));
    let opaque = image::DynamicImage::ImageRgba8(colours.clone()).to_rgb8();
    add(
        "plain.jpg",
        &encode(opaque.clone().into(), ImageFormat::Jpeg),
    );
    add("plain.gif", &encode(opaque.into(), ImageFormat::Gif));
    let mut frames = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut frames);
        for color in [[0, 255, 0, 255], [0, 0, 255, 255]] {
            encoder
                .encode_frame(Frame::from_parts(
                    RgbaImage::from_pixel(3, 2, Rgba(color)),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                ))
                .unwrap();
        }
    }
    add("frames.gif", &frames);
    // 向き（EXIFの1〜8）。
    for orientation in 1..=8 {
        add(
            &format!("turned-{orientation}.jpg"),
            &oriented_jpeg(orientation),
        );
    }
    // アイコン（ICOのPNG・32bitのBMPのアルファ・24bitのマスク、ICNSのPNG・JPEG 2000・旧形式）。
    let pixels = [1, 2, 3, 10, 1, 2, 3, 20, 4, 5, 6, 30, 4, 5, 6, 255];
    add(
        "rgb.ico",
        &ico_file(&[(
            5,
            3,
            24,
            &png(RgbImage::from_pixel(5, 3, Rgb([250, 10, 20]))),
        )]),
    );
    add("alpha.ico", &ico_file(&[(2, 2, 32, &bitmap(32, &pixels))]));
    add("mask.ico", &ico_file(&[(2, 2, 24, &bitmap(24, &pixels))]));
    let red = png(RgbaImage::from_pixel(20, 18, Rgba([250, 10, 20, 128])));
    let rle = [10, 20, 30]
        .map(|value| [0xff, value, 0xfb, value])
        .concat();
    add("png.icns", &icns_file(&[(b"ic07", &red)]));
    add(
        "jp2.icns",
        &icns_file(&[(b"ic08", &crate::decoder::icon_tests::jp2())]),
    );
    add(
        "packed.icns",
        &icns_file(&[(b"s8mk", &[200; 256]), (b"is32", &rle)]),
    );
    // JPEG XL（tools/make_jxl_fixtures.py の合成画像。向き・アルファ・16bit・先頭フレーム）。
    for (name, bytes) in [
        (
            "grid.jxl",
            include_bytes!("../tests/fixtures/jxl/grid.jxl").as_slice(),
        ),
        (
            "alpha.jxl",
            include_bytes!("../tests/fixtures/jxl/alpha.jxl"),
        ),
        (
            "lossy.jxl",
            include_bytes!("../tests/fixtures/jxl/lossy.jxl"),
        ),
        (
            "turned.jxl",
            include_bytes!("../tests/fixtures/jxl/turned.jxl"),
        ),
        (
            "animated.jxl",
            include_bytes!("../tests/fixtures/jxl/animated.jxl"),
        ),
        (
            "grey16.jxl",
            include_bytes!("../tests/fixtures/jxl/grey16.jxl"),
        ),
    ] {
        add(name, bytes);
    }
    // AVIF・HEIC（実コーデック）。8bitと10bit、コンテナーの向き（irot・imir）。
    {
        use libheif_rs::{CompressionFormat, ImageOrientation};
        for (format, extension) in [
            (CompressionFormat::Av1, "avif"),
            (CompressionFormat::Hevc, "heic"),
        ] {
            for bits in [8, 10] {
                add(
                    &format!("alpha-{bits}.{extension}"),
                    &heif(format, bits, ImageOrientation::Normal),
                );
            }
            for (index, orientation) in [
                ImageOrientation::FlipHorizontally,
                ImageOrientation::Rotate180,
                ImageOrientation::FlipVertically,
                ImageOrientation::Rotate90CwThenFlipHorizontally,
                ImageOrientation::Rotate90Cw,
                ImageOrientation::Rotate90CwThenFlipVertically,
                ImageOrientation::Rotate270Cw,
            ]
            .into_iter()
            .enumerate()
            {
                add(
                    &format!("turned-{}.{extension}", index + 2),
                    &heif(format, 8, orientation),
                );
            }
        }
    }
    // 拡張子と中身が違うファイル、中身から判定できず拡張子に頼るファイル（imageクレートの形式、
    // ftypのブランドが分からないHEIC）。
    let mut unknown = std::fs::read(folder.join("alpha-8.heic")).unwrap();
    let ftyp = u32::from_be_bytes(unknown[..4].try_into().unwrap()) as usize;
    for brand in unknown[8..ftyp].chunks_mut(4) {
        if brand != [0; 4] {
            brand.copy_from_slice(b"xxxx");
        }
    }
    add("unknown-brand.heic", &unknown);
    add("garbage.png", b"not an image at all");
    add("garbage.heic", b"not an image at all");
    // EXIFの向き（JPEG以外）: PNGの `eXIf`、WebPの `EXIF`、TIFFの向きの項目。
    let rows: Vec<Vec<u8>> = quadrants()
        .rows()
        .map(|row| row.flat_map(|p| p.0).collect())
        .collect();
    for orientation in 1..=8 {
        add(
            &format!("turned-{orientation}.png"),
            &png_file([16, 8], 8, 2, &[(b"eXIf", exif(orientation))], &rows),
        );
        add(
            &format!("turned-{orientation}.webp"),
            &webp_file(&[
                vp8x(0x08, [16, 8]),
                (*b"VP8L", vp8l(quadrants().into())),
                (*b"EXIF", exif(orientation)),
            ]),
        );
        add(
            &format!("turned-{orientation}.tiff"),
            &oriented_tiff(&quadrants(), orientation),
        );
    }
    // パレット（8bit・2bit、透過あり）とグレースケール（8bit・16bit、アルファあり・なし）のPNG。
    let palette = [
        [250, 10, 20],
        [10, 20, 250],
        [0, 0, 0],
        [255, 255, 255],
        [9, 99, 199],
    ];
    let plte: Vec<u8> = palette.concat();
    let trns = vec![255, 128, 0, 200, 64];
    let indexed: Vec<Vec<u8>> = (0..7)
        .map(|y| (0..13).map(|x| ((x + y) % 5) as u8).collect())
        .collect();
    add(
        "palette-8.png",
        &png_file(
            [13, 7],
            8,
            3,
            &[(b"PLTE", plte.clone()), (b"tRNS", trns.clone())],
            &indexed,
        ),
    );
    let packed: Vec<Vec<u8>> = (0..5u32)
        .map(|y| {
            (0..3u32)
                .map(|byte| {
                    (0..4u32).fold(0u8, |packed, at| {
                        let x = byte * 4 + at;
                        packed << 2 | (((x * y) % 4) as u8)
                    })
                })
                .collect()
        })
        .collect();
    add(
        "palette-2.png",
        &png_file(
            [11, 5],
            2,
            3,
            &[
                (b"PLTE", plte[..12].to_vec()),
                (b"tRNS", trns[..4].to_vec()),
            ],
            &packed,
        ),
    );
    let grey = |x: u32, y: u32| (x * 23 + y * 41) as u8;
    add(
        "grey.png",
        &encode(
            image::GrayImage::from_fn(9, 6, |x, y| image::Luma([grey(x, y)])).into(),
            ImageFormat::Png,
        ),
    );
    add(
        "grey-alpha.png",
        &encode(
            image::GrayAlphaImage::from_fn(9, 6, |x, y| image::LumaA([grey(x, y), (x * 30) as u8]))
                .into(),
            ImageFormat::Png,
        ),
    );
    add(
        "grey-16.png",
        &encode(
            image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::from_fn(9, 6, |x, y| {
                image::Luma([u16::from(grey(x, y)) * 257 + 3])
            })
            .into(),
            ImageFormat::Png,
        ),
    );
    add(
        "grey-alpha-16.png",
        &encode(
            image::ImageBuffer::<image::LumaA<u16>, Vec<u16>>::from_fn(9, 6, |x, y| {
                image::LumaA([u16::from(grey(x, y)) * 257, 60000 - x as u16 * 999])
            })
            .into(),
            ImageFormat::Png,
        ),
    );
    // アニメーションのWebP（先頭フレーム）。
    let frame = |colour: [u8; 4]| {
        let mut data = Vec::new();
        data.extend_from_slice(&u24(0));
        data.extend_from_slice(&u24(0));
        data.extend_from_slice(&u24(5 - 1));
        data.extend_from_slice(&u24(4 - 1));
        data.extend_from_slice(&u24(100));
        data.push(0);
        let image = vp8l(RgbaImage::from_pixel(5, 4, Rgba(colour)).into());
        data.extend_from_slice(b"VP8L");
        data.extend_from_slice(&(image.len() as u32).to_le_bytes());
        data.extend_from_slice(&image);
        if image.len() % 2 == 1 {
            data.push(0);
        }
        (*b"ANMF", data)
    };
    add(
        "frames.webp",
        &webp_file(&[
            vp8x(0x02 | 0x10, [5, 4]),
            (*b"ANIM", vec![0, 0, 0, 0, 0, 0]),
            frame([0, 255, 0, 128]),
            frame([0, 0, 255, 255]),
        ]),
    );
    let renamed = folder.join("webp.heic");
    std::fs::copy(folder.join("alpha.webp"), &renamed).unwrap();
    files.push(renamed);

    let client = client();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy();
        let pixels = assert_same(&client, path);
        // 拡張子に頼るファイルは、どちらの経路でも読めない（中身から判定できない画像は、imageクレート
        // も libheif も読まない）。ほかは読める。
        let unreadable = ["garbage.png", "garbage.heic", "unknown-brand.heic"];
        assert_eq!(pixels.is_none(), unreadable.contains(&&*name), "{name}");
        let Some(pixels) = pixels else {
            continue;
        };
        // 向きを読んだこと: 5〜8は縦横が入れ替わり、四隅の色が向きのとおりに並ぶ（EXIFのPNG・WebP・
        // TIFFと、HEIFのirot・imir。向きのないHEIFは1。JPEGは塗り分けていない）。
        let (width, height) = pixels.dimensions();
        let orientation = match name.strip_prefix("turned-") {
            Some(turn) => turn[..1].parse::<u8>().ok(),
            None => name.starts_with("alpha-").then_some(1),
        };
        if let Some(orientation) = orientation {
            assert_eq!(orientation >= 5, width < height, "{name}");
            match path.extension().and_then(|extension| extension.to_str()) {
                Some("png" | "webp" | "tiff") => assert_corners(&name, &pixels, orientation, 0),
                Some("avif" | "heic") => assert_corners(&name, &pixels, orientation, 40),
                _ => {}
            }
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 転送バッファーより大きく、8 MiB以上の帯に分けて運ぶ出力（本体の分割読み取り、補助プロセスの
/// 分割書き込み、RGBから4バイトへの展開を通る）も、本体内の復号と同じ画素になる。
#[test]
fn large_outputs_in_several_bands_match_the_host_decoder() {
    let folder =
        std::env::temp_dir().join(format!("nagame-equivalence-large-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    // 2600×2100のRGBA（21,840,000バイト）は、9 MiBの転送バッファーで9 MiB・9 MiB（どちらも8 MiB
    // 以上で、分けて読み書きする）・2,965,632バイト（8 MiB未満で、1本で読む）の3帯になる。
    let (width, height) = (2600u32, 2100u32);
    let (bytes, transfer) = (u64::from(width * height * 4), 9u64 << 20);
    let bands: Vec<u64> = (0..bytes)
        .step_by(transfer as usize)
        .map(|offset| (bytes - offset).min(transfer))
        .collect();
    assert_eq!(bands, [transfer, transfer, 2_965_632]);
    assert!(bands[..2].iter().all(|band| *band >= 8 << 20) && bands[2] < 8 << 20);
    let rgba = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([
            (x ^ y) as u8,
            (x.wrapping_mul(7) + y) as u8,
            (y.wrapping_mul(13) ^ x >> 3) as u8,
            (255 - (x + y) % 251) as u8,
        ])
    });
    let png = folder.join("large.png");
    rgba.save(&png).unwrap();
    let jpeg = folder.join("large.jpg");
    image::DynamicImage::ImageRgba8(rgba)
        .to_rgb8()
        .save(&jpeg)
        .unwrap();
    let client = client_with(transfer);
    for path in [&png, &jpeg] {
        assert_same(&client, path);
    }
    assert_eq!(client.transfer_bytes(), transfer);
    std::fs::remove_dir_all(folder).unwrap();
}
