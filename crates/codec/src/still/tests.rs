//! 静止画の役割を通るテスト。テストバイナリー自身を補助プロセスとして起動し直す（PDFのテストと
//! 同じ方式）。合成データだけを使う。

use super::*;
use image::ImageFormat;
use nagame_helper::{Connection, Lane, probe, sandbox};
use std::{
    fs::File,
    os::fd::AsFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// テスト用の補助プロセスとして起動されたことを示す環境変数（値は役割の名前）。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
/// 制限を確かめるテスト用の役割の名前（準備は静止画の役割と同じ関数を通る）。
const PROBE_ROLE: &str = "still-probe";
/// 調べるたびに違う寸法を申告し、書かせた寸法のとおりに書く、うそをつく役割の名前。
const LIAR_ROLE: &str = "still-liar";
/// 1辺16,384ピクセルのRGBA。
const LIMIT: u64 = 16384 * 16384 * 4;
/// 転送バッファーを保持する上限。
const TRANSFER: u64 = 32 << 20;

/// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
#[test]
fn helper_process() {
    if let Some(role) = std::env::var_os(ROLE_ENV) {
        // libtestのメインスレッドが残るので、スレッドが1本であることの確認だけを緩める
        // （seccompはTSYNCで全スレッドへ掛かる）。
        sandbox::allow_threads();
        std::process::exit(if role == PROBE_ROLE {
            probe_role()
        } else if role == LIAR_ROLE {
            liar_role()
        } else {
            crate::run_helper(&role)
        });
    }
}

/// 制限を確かめるテスト用の役割の要求と応答。
#[derive(Debug, Serialize, Deserialize)]
enum ProbeRequest {
    Probe,
}

#[derive(Debug, Serialize, Deserialize)]
enum ProbeResponse {
    Probe(Box<probe::Probe>),
}

struct ProbeRole;
impl Protocol for ProbeRole {
    type Request = ProbeRequest;
    type Response = ProbeResponse;
}

fn probe_role() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let Some((_, report)) = helper::prepare(&connection) else {
        return 1;
    };
    loop {
        let response = match connection.recv::<ProbeRequest>() {
            Ok((ProbeRequest::Probe, fds)) => {
                let (Some(received), Some(memory)) = (fds.first(), fds.get(1)) else {
                    return 1;
                };
                // 読み取りを許したディレクトリーはない。
                ProbeResponse::Probe(Box::new(probe::probe(
                    report,
                    Path::new("/etc/hostname"),
                    received.as_fd(),
                    memory.as_fd(),
                )))
            }
            Err(nagame_helper::Ended::Closed) => return 0,
            Err(nagame_helper::Ended::Invalid) => return 1,
        };
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
    }
}

/// うそをつく補助プロセス（乗っ取られたものの代わり）。n回目の「調べる」に(1＋n)×1と答え、書かせる
/// 要求には、頼まれた寸法の白い画素を書く。見分ける要求には、調べる要求の応答で答える。
fn liar_role() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    if helper::prepare(&connection).is_none() {
        return 1;
    }
    let mut outgoing = nagame_helper::Outgoing::with_places(1);
    let mut probes = 0;
    connection.serve(|request, fds| {
        let response = match (request, fds) {
            (Request::Probe { .. }, _) => {
                probes += 1;
                Response::Probed {
                    format: "PNG".into(),
                    width: 1 + probes,
                    height: 1,
                }
            }
            // 見分ける要求には、調べる要求の応答で答える。
            (Request::Identify, _) => Response::Probed {
                format: "PNG".into(),
                width: 1,
                height: 1,
            },
            (
                Request::Decode {
                    width,
                    height,
                    band,
                    ..
                },
                fds,
            ) => {
                let total = u64::from(width) * u64::from(height) * 4;
                let mut fds = fds.into_iter();
                if band.offset == 0 {
                    fds.next();
                }
                let white = || Ok::<_, Refused>(vec![255; total as usize]);
                let copy = |from: &[u8], to: &mut [u8]| to.copy_from_slice(from);
                match outgoing.write_owned(band, fds.next(), total, white, copy) {
                    Ok(Ok(())) => Response::Decoded {
                        width,
                        height,
                        micros: 0,
                    },
                    _ => Response::Failed(Refused::Io),
                }
            }
        };
        (response, nagame_helper::Afterwards::Nothing)
    })
}

/// テストバイナリーの `still::tests::helper_process` を、roleの補助プロセスとして動かす。
fn launch_role(role: &str) -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "still::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, role)
}

/// テストごとに別の補助プロセスを使う。
fn client_with(transfer: u64, threads: usize) -> Client {
    Client::new(launch_role(ROLE), LIMIT, transfer, threads)
}

fn client() -> Client {
    client_with(TRANSFER, 4)
}

/// テストごとの一時ディレクトリー。
fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("nagame-still-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn decode(client: &Client, path: &Path) -> Result<Decoded, Failure> {
    client.decode(path, LIMIT, Class::Open, || false)
}

/// 画素(x, y)のBGRA。
fn bgra(decoded: &Decoded, x: u32, y: u32) -> [u8; 4] {
    decoded.pixels.get_pixel(x, y).0
}

/// 左半分が赤（アルファ200）、右半分が青の画像。
fn halves(width: u32, height: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(width, height, |x, _| {
        if x < width / 2 {
            image::Rgba([250, 10, 20, 200])
        } else {
            image::Rgba([10, 20, 250, 255])
        }
    })
}

/// libheifで符号化したAVIF・HEIC（左半分が赤、右半分が青）。
fn heif(path: &Path, format: libheif_rs::CompressionFormat, width: u32, height: u32) {
    use libheif_rs::{Channel, ColorSpace, EncoderQuality, HeifContext, Image, LibHeif, RgbChroma};
    let lib = LibHeif::new();
    let mut image = Image::new(width, height, ColorSpace::Rgb(RgbChroma::C444)).unwrap();
    for channel in [Channel::R, Channel::G, Channel::B] {
        image.create_plane(channel, width, height, 8).unwrap();
    }
    let mut planes = image.planes_mut();
    for (plane, [left, right]) in [
        (planes.r.as_mut().unwrap(), [250u8, 10]),
        (planes.g.as_mut().unwrap(), [10, 20]),
        (planes.b.as_mut().unwrap(), [20, 250]),
    ] {
        for (index, row) in plane.data.chunks_mut(plane.stride).enumerate() {
            if index < height as usize {
                for (x, value) in row.iter_mut().take(width as usize).enumerate() {
                    *value = if (x as u32) < width / 2 { left } else { right };
                }
            }
        }
    }
    let mut context = HeifContext::new().unwrap();
    let mut encoder = lib.encoder_for_format(format).unwrap();
    encoder.set_quality(EncoderQuality::Lossy(95)).unwrap();
    context.encode_image(&image, &mut encoder, None).unwrap();
    context.write_to_file(path.to_str().unwrap()).unwrap();
}

/// 色が近い（非可逆の形式の比較）。
fn near(actual: [u8; 4], expected: [u8; 4], tolerance: u8) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(actual, expected)| actual.abs_diff(expected) <= tolerance)
}

#[test]
fn every_format_decodes_to_bgra_through_the_helper() {
    let client = client();
    let folder = folder("formats");
    let source = halves(64, 32);
    let opaque = image::DynamicImage::ImageRgba8(source.clone()).to_rgb8();
    let mut files: Vec<(PathBuf, &str, u8, bool)> = Vec::new();
    for (name, format, alpha, tolerance) in [
        ("a.png", ImageFormat::Png, true, 0),
        ("a.webp", ImageFormat::WebP, true, 0),
        ("a.tiff", ImageFormat::Tiff, true, 0),
        ("a.bmp", ImageFormat::Bmp, true, 0),
        ("a.jpg", ImageFormat::Jpeg, false, 24),
        ("a.gif", ImageFormat::Gif, false, 0),
    ] {
        let path = folder.join(name);
        if alpha {
            source.save_with_format(&path, format).unwrap();
        } else {
            opaque.save_with_format(&path, format).unwrap();
        }
        files.push((path, name, tolerance, alpha));
    }
    let ico = folder.join("a.ico");
    image::RgbaImage::from_fn(32, 32, |x, _| *source.get_pixel(x * 2, 0))
        .save_with_format(&ico, ImageFormat::Ico)
        .unwrap();
    for (format, name) in [
        (libheif_rs::CompressionFormat::Av1, "a.avif"),
        (libheif_rs::CompressionFormat::Hevc, "a.heic"),
    ] {
        let path = folder.join(name);
        heif(&path, format, 64, 32);
        files.push((path, name, 24, false));
    }
    for (path, name, tolerance, alpha) in &files {
        let decoded = decode(&client, path).unwrap();
        assert_eq!(decoded.pixels.dimensions(), (64, 32), "{name}");
        let red = [20, 10, 250, if *alpha { 200 } else { 255 }];
        let blue = [250, 20, 10, 255];
        assert!(
            near(bgra(&decoded, 4, 16), red, *tolerance),
            "{name} {:?}",
            bgra(&decoded, 4, 16)
        );
        assert!(
            near(bgra(&decoded, 60, 16), blue, *tolerance),
            "{name} {:?}",
            bgra(&decoded, 60, 16)
        );
        let probed = client.probe(path, LIMIT, Class::Open, || false).unwrap();
        assert_eq!([probed.width, probed.height], [64, 32], "{name}");
        assert_eq!(probed.format, decoded.format, "{name}");
    }
    let decoded = decode(&client, &ico).unwrap();
    assert_eq!(decoded.format, "ICO");
    assert_eq!(bgra(&decoded, 0, 0), [20, 10, 250, 200]);
    // JPEG XL（tools/make_jxl_fixtures.py の合成画像。上の行が赤・緑・青）とICNS。
    let jxl = folder.join("grid.jxl");
    std::fs::write(
        &jxl,
        include_bytes!("../../../../tests/fixtures/jxl/grid.jxl"),
    )
    .unwrap();
    let decoded = decode(&client, &jxl).unwrap();
    assert_eq!(decoded.format, "JPEG XL");
    assert_eq!(bgra(&decoded, 0, 0), [0, 0, 255, 255]);
    assert_eq!(bgra(&decoded, 2, 0), [255, 0, 0, 255]);
    let icns = folder.join("a.icns");
    std::fs::write(
        &icns,
        crate::decode::icon_tests::icns_file(&[(b"ic08", &crate::decode::icon_tests::jp2())]),
    )
    .unwrap();
    let decoded = decode(&client, &icns).unwrap();
    assert_eq!(decoded.format, "ICNS");
    assert_eq!(decoded.pixels.dimensions(), (5, 3));
    assert_eq!(bgra(&decoded, 4, 2), [250, 20, 10, 96]);
    // 補助プロセスが測った復号の時間は、計測のログにだけ使う（0でもよい）。
    assert!(decoded.micros < 60_000_000);
    // 拡張子のない写し: 見分ける要求で画像になり、拡張子の手がかりなしでも、拡張子のあるファイルと
    // 同じ形式名・画素に復号される（対応形式はどれも中身で判定できる）。
    let named = files
        .iter()
        .map(|(path, ..)| path.clone())
        .chain([ico, jxl, icns]);
    for path in named {
        let extension = path.extension().unwrap().to_str().unwrap();
        let bare = folder.join(format!("bare-{extension}"));
        std::fs::copy(&path, &bare).unwrap();
        assert_eq!(
            client.identify(&bare, Class::Open, || false),
            Ok(Content::Image),
            "{extension}"
        );
        let (named, bare) = (
            decode(&client, &path).unwrap(),
            decode(&client, &bare).unwrap(),
        );
        assert_eq!(bare.format, named.format, "{extension}");
        assert_eq!(bare.pixels, named.pixels, "{extension}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 見分ける要求は、拡張子によらず中身だけで決める。先頭が対応形式の識別子なら、壊れていても画像
/// （開くと「壊れている」になる。拡張子のあるファイルと同じ）。
#[test]
fn identify_tells_images_pdfs_and_other_files_apart_by_contents() {
    let client = client();
    let folder = folder("identify");
    for (name, contents, expected) in [
        (
            "broken",
            b"\x89PNG\r\n\x1a\nnot really".as_slice(),
            Content::Image,
        ),
        (
            "document",
            b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".as_slice(),
            Content::Pdf,
        ),
        ("notes", b"just text".as_slice(), Content::Other),
        ("empty", b"".as_slice(), Content::Other),
        // 拡張子があっても使わない。
        ("text.png", b"just text".as_slice(), Content::Other),
        ("image.txt", b"\x89PNG\r\n\x1a\n".as_slice(), Content::Image),
    ] {
        let path = folder.join(name);
        std::fs::write(&path, contents).unwrap();
        assert_eq!(
            client.identify(&path, Class::Open, || false),
            Ok(expected),
            "{name}"
        );
    }
    // 待つのをやめれば、答えを待たずに失敗する。
    assert!(
        client
            .identify(&folder.join("notes"), Class::Open, || true)
            .is_err()
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// カーネルが作る擬似的なファイルへのシンボリックリンクは、補助プロセスへ渡さずに「読めない」に
/// する（本体の `/proc/self/mem` を渡すと、乗っ取られた補助プロセスが本体のメモリーを読める）。
#[test]
fn links_to_pseudo_files_are_not_passed_to_the_helper() {
    let client = client();
    let folder = folder("pseudo");
    let link = folder.join("mem.png");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("/proc/self/mem", &link).unwrap();
    assert_eq!(decode(&client, &link).err(), Some(Failure::Io));
    assert_eq!(
        client.probe(&link, LIMIT, Class::Open, || false).err(),
        Some(Failure::Io)
    );
    assert_eq!(
        client.identify(&link, Class::Open, || false),
        Err(Failure::Io)
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn broken_files_are_corrupt_with_a_printable_detail() {
    let client = client();
    let folder = folder("broken");
    let path = folder.join("broken.png");
    std::fs::write(&path, b"\x89PNG\r\n\x1a\nnot really").unwrap();
    let Err(Failure::Corrupt(Some(detail))) = decode(&client, &path) else {
        panic!("expected a corrupt image");
    };
    assert!(
        !detail.is_empty() && !detail.chars().any(char::is_control),
        "{detail}"
    );
    // 読めない形式も、補助プロセスの詳細を添えた「壊れている」。
    let other = folder.join("note.txt");
    std::fs::write(&other, b"plain text").unwrap();
    assert!(matches!(
        client.probe(&other, LIMIT, Class::Open, || false),
        Err(Failure::Corrupt(Some(_)))
    ));
    // ファイルがなければ、補助プロセスへ送らずに「読めない」。
    assert_eq!(
        decode(&client, &folder.join("missing.png")).err(),
        Some(Failure::Io)
    );
    // 中身のないアイコン。
    let empty = folder.join("empty.icns");
    std::fs::write(
        &empty,
        crate::decode::icon_tests::icns_file(&[(b"TOC ", &[0; 8])]),
    )
    .unwrap();
    assert_eq!(decode(&client, &empty).err(), Some(Failure::Empty));
    // 壊れた入力の後も、同じ補助プロセスで次の画像を読める。
    let good = folder.join("good.png");
    halves(4, 2).save(&good).unwrap();
    assert!(decode(&client, &good).is_ok());
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn images_over_the_limit_are_refused_before_decoding() {
    let client = client();
    let folder = folder("limit");
    // IHDRは正しく、画素のデータが壊れたPNG（復号させれば壊れている）。寸法は1000×1000。
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(1000, 1000, image::Rgba([1, 2, 3, 4]))
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    let mut bytes = bytes.into_inner();
    let length = bytes.len();
    bytes.truncate(length / 2);
    let path = folder.join("large.png");
    std::fs::write(&path, &bytes).unwrap();
    let limit = 1000 * 1000 * 4 - 1;
    assert_eq!(
        client.decode(&path, limit, Class::Open, || false).err(),
        Some(Failure::Limit(limit))
    );
    // 上限に収まれば復号させ、データが壊れているので「壊れている」になる。
    assert!(matches!(
        client.decode(&path, limit + 1, Class::Open, || false),
        Err(Failure::Corrupt(_))
    ));
    // 寸法だけの呼び出しは、展開上限を超えても寸法を返す。
    let probed = client.probe(&path, limit, Class::Open, || false).unwrap();
    assert_eq!([probed.width, probed.height], [1000, 1000]);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn responses_are_checked_and_helpers_cannot_claim_host_failures() {
    for claim in ["Cancelled", "Crashed", "Timeout", "Startup", "Library"] {
        let json = format!(r#"{{"Failed":"{claim}"}}"#);
        assert!(serde_json::from_str::<Response>(&json).is_err(), "{claim}");
    }
    let probe = |width, height, format: &str| {
        probed(
            Response::Probed {
                format: format.into(),
                width,
                height,
            },
            vec![],
            LIMIT,
        )
    };
    assert_eq!(probe(0, 10, "PNG").err(), Some(Failure::Size));
    assert_eq!(probe(10, 0, "PNG").err(), Some(Failure::Size));
    assert_eq!(
        probe(MAX_SIDE + 1, 10, "PNG").err(),
        Some(Failure::Oversize)
    );
    assert_eq!(probe(MAX_SIDE, MAX_SIDE, "PNG").unwrap().width, MAX_SIDE);
    // 形式名は切り詰めて、制御文字と双方向の制御文字を除く。
    let long = format!("P\u{202e}N\nG{}", "x".repeat(100));
    let format = probe(1, 1, &long).unwrap().format;
    assert!(format.starts_with("PNG") && format.chars().count() == FORMAT_CHARS);
    // 補助プロセスが名乗った失敗。上限は本体が送った値を添える。
    let failed = |refused| probed(Response::Failed(refused), vec![], 1234);
    assert_eq!(failed(Refused::Limit).err(), Some(Failure::Limit(1234)));
    assert_eq!(failed(Refused::Large).err(), Some(Failure::Oversize));
    assert_eq!(failed(Refused::Io).err(), Some(Failure::Io));
    assert_eq!(failed(Refused::Empty).err(), Some(Failure::Empty));
    let detail = "\u{1b}[31mbad\u{7}".to_owned() + &"y".repeat(1000);
    let Some(Failure::Corrupt(Some(detail))) = failed(Refused::Corrupt(detail)).err() else {
        panic!("expected a corrupt image");
    };
    assert!(!detail.chars().any(char::is_control) && detail.chars().count() <= 256);
    // 応答に記述子は付かない。違う種類の応答は壊れている。
    let extra = || -> Vec<OwnedFd> { vec![File::open("/proc/self/exe").unwrap().into()] };
    let reply = Response::Probed {
        format: "PNG".into(),
        width: 1,
        height: 1,
    };
    assert_eq!(
        probed(reply, extra(), LIMIT).err(),
        Some(Failure::Corrupt(None))
    );
    let written = |response, fds| decoded(response, fds, [2, 3], LIMIT, &mut 0);
    let reply = |width, height| Response::Decoded {
        width,
        height,
        micros: 7,
    };
    assert!(written(reply(2, 3), vec![]).is_ok());
    assert_eq!(
        written(reply(2, 4), vec![]).err(),
        Some(Failure::Corrupt(None))
    );
    assert_eq!(
        written(reply(2, 3), extra()).err(),
        Some(Failure::Corrupt(None))
    );
    let mut micros = 5;
    decoded(reply(2, 3), vec![], [2, 3], LIMIT, &mut micros).unwrap();
    assert_eq!(micros, 12);
}

/// 本体の検査を通さずに、補助プロセスへ寸法を指定して書かせる（寸法の食い違いの確認用）。
fn decode_as(lane: &Lane<Still>, path: &Path, size: [u32; 2]) -> Result<Vec<u8>, Failure> {
    let hint = hint(path);
    lane.call(
        nagame_helper::open_input(path).unwrap(),
        None,
        Class::Open,
        move |exchange| {
            let (response, fds) = exchange.call(
                &Request::Probe {
                    limit: LIMIT,
                    hint: hint.clone(),
                },
                PROBE_TIMEOUT,
                SMALL_MESSAGE,
            )?;
            probed(response, fds, LIMIT)?;
            exchange.attach_input();
            let deadline = Instant::now() + DECODE_TIMEOUT;
            exchange.receive(
                u64::from(size[0]) * u64::from(size[1]) * 4,
                deadline,
                SMALL_MESSAGE,
                |band| Request::Decode {
                    limit: LIMIT,
                    hint: hint.clone(),
                    width: size[0],
                    height: size[1],
                    band,
                },
                |response, fds| decoded(response, fds, size, LIMIT, &mut 0),
            )
        },
        || false,
    )
    .map_err(Failure::from)
    .and_then(|reply| reply)
}

#[test]
fn decoded_sizes_must_match_the_request() {
    let lane = Lane::<Still>::new(
        "still-test",
        launch_role(ROLE).parallelism(2),
        settings(data_limit(LIMIT), TRANSFER, 2),
    );
    let folder = folder("mismatch");
    let path = folder.join("small.png");
    halves(4, 2).save(&path).unwrap();
    // 補助プロセスは、復号した寸法が要求と違えば書かずに「壊れている」を返す。
    let Err(Failure::Corrupt(Some(detail))) = decode_as(&lane, &path, [5, 2]) else {
        panic!("expected a mismatch");
    };
    assert!(detail.contains("4×2"), "{detail}");
    // 同じ補助プロセスで、正しい寸法なら書ける。
    let pixels = decode_as(&lane, &path, [4, 2]).unwrap();
    assert_eq!(pixels[..4], [20, 10, 250, 200]);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn decoding_with_an_earlier_probe_returns_exactly_the_probed_size() {
    // うそをつく補助プロセス: 別の仕事で調べた寸法（2×1）で予算を決めても、調べ直す復号は別の
    // 寸法（3×1）を返せる。調べた結果を渡す復号は、その寸法だけを読む。
    let folder = folder("probed");
    let path = folder.join("any.png");
    std::fs::write(&path, b"liar").unwrap();
    let liar = Client::new(launch_role(LIAR_ROLE), LIMIT, TRANSFER, 2);
    let probed = liar.probe(&path, LIMIT, Class::Open, || false).unwrap();
    assert_eq!([probed.width, probed.height], [2, 1]);
    let decoded = liar.decode(&path, LIMIT, Class::Open, || false).unwrap();
    assert_eq!(decoded.pixels.dimensions(), (3, 1));
    // 見分ける要求に別の種類の応答を返す補助プロセスは「壊れている」。
    assert_eq!(
        liar.identify(&path, Class::Open, || false),
        Err(Failure::Corrupt(None))
    );
    let decoded = liar
        .decode_probed(&path, LIMIT, Class::Open, || false, &probed)
        .unwrap();
    assert_eq!(decoded.pixels.dimensions(), (2, 1));
    assert_eq!(decoded.format, "PNG");
    // 正直な補助プロセス: 調べた後にファイルが別の寸法に変わったら、書かせずに「壊れている」。
    let client = client();
    halves(4, 2).save(&path).unwrap();
    let probed = client.probe(&path, LIMIT, Class::Open, || false).unwrap();
    let decoded = client
        .decode_probed(&path, LIMIT, Class::Open, || false, &probed)
        .unwrap();
    assert_eq!(decoded.pixels.dimensions(), (4, 2));
    assert_eq!(decoded.pixels, decode(&client, &path).unwrap().pixels);
    halves(5, 2).save(&path).unwrap();
    let Err(Failure::Corrupt(Some(detail))) =
        client.decode_probed(&path, LIMIT, Class::Open, || false, &probed)
    else {
        panic!("expected a mismatch");
    };
    assert!(detail.contains("5×2"), "{detail}");
    // 調べた寸法が展開上限を超えれば、書かせずに上限のエラーにする。
    assert_eq!(
        client
            .decode_probed(&path, 4 * 2 * 4 - 1, Class::Open, || false, &probed)
            .err(),
        Some(Failure::Limit(4 * 2 * 4 - 1))
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn probed_sizes_out_of_range_fail_before_any_request() {
    // 起動できない補助プロセス: 検査を通らない寸法なら、起動も要求もせずに失敗する。
    let folder = folder("probed-range");
    let path = folder.join("any.png");
    halves(4, 2).save(&path).unwrap();
    let client = Client::new(Launch::new("/nonexistent/nagame"), LIMIT, TRANSFER, 2);
    let sized = |width, height| Probed {
        format: "PNG".into(),
        width,
        height,
    };
    let decode = |probed: Probed, limit| {
        client
            .decode_probed(&path, limit, Class::Open, || false, &probed)
            .err()
    };
    assert_eq!(decode(sized(0, 2), LIMIT), Some(Failure::Size));
    assert_eq!(decode(sized(4, 0), LIMIT), Some(Failure::Size));
    assert_eq!(
        decode(sized(MAX_SIDE + 1, 1), LIMIT),
        Some(Failure::Oversize)
    );
    assert_eq!(
        decode(sized(1, MAX_SIDE + 1), LIMIT),
        Some(Failure::Oversize)
    );
    assert_eq!(decode(sized(4, 2), 31), Some(Failure::Limit(31)));
    // 範囲内なら、起動しようとして起動の失敗になる（上の失敗は起動の前だった）。
    assert_eq!(decode(sized(4, 2), LIMIT), Some(Failure::Startup));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn gifs_are_returned_probed_and_other_formats_decoded() {
    let folder = folder("unless");
    let client = client();
    let gif = folder.join("moving.gif");
    image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]))
        .save_with_format(&gif, ImageFormat::Gif)
        .unwrap();
    // GIFは書かせずに、調べた結果を返す。
    let Ok(Err(probed)) = client.decode_unless(&gif, LIMIT, Class::Open, || false, Probed::is_gif)
    else {
        panic!("a GIF must be returned probed");
    };
    assert_eq!(
        (probed.format.as_str(), probed.width, probed.height),
        ("GIF", 3, 2)
    );
    // 名前が `.gif` でも中身がPNGなら、復号する（判定は中身による）。
    let named = folder.join("named.gif");
    halves(4, 2)
        .save_with_format(&named, ImageFormat::Png)
        .unwrap();
    let Ok(Ok(decoded)) =
        client.decode_unless(&named, LIMIT, Class::Open, || false, Probed::is_gif)
    else {
        panic!("a PNG named .gif must be decoded");
    };
    assert_eq!(
        (decoded.format.as_str(), decoded.pixels.dimensions()),
        ("PNG", (4, 2))
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn recorded_timeouts_are_retried_after_forgetting_the_target() {
    let folder = folder("forget");
    let path = folder.join("slow.png");
    halves(4, 2).save(&path).unwrap();
    // 書かせる仕事の制限時間を0にして、時間切れを記録させる。
    let mut client = client();
    client.decode_timeout = Duration::ZERO;
    for _ in 0..CRASH_LIMIT {
        assert_eq!(decode(&client, &path).err(), Some(Failure::Timeout));
    }
    // 記録が上限に達したファイルは、制限時間を戻しても試さない。
    client.decode_timeout = DECODE_TIMEOUT;
    assert_eq!(decode(&client, &path).err(), Some(Failure::Timeout));
    // F5（同一性を1回だけ求めて渡す）で記録を消すと、もう一度試して読める。
    client.forget(&crate::Target::of(&path));
    assert_eq!(decode(&client, &path).unwrap().pixels.dimensions(), (4, 2));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_still_role_does_not_start_without_a_parallelism() {
    // 並列度を渡さない起動（`Client::new` は必ず渡す）では、準備を続けない。
    let lane = Lane::<Still>::new(
        "still-test",
        launch_role(ROLE),
        settings(data_limit(LIMIT), TRANSFER, 2),
    );
    let folder = folder("no-parallelism");
    let path = folder.join("small.png");
    halves(4, 2).save(&path).unwrap();
    assert_eq!(
        decode_as(&lane, &path, [4, 2]).err(),
        Some(Failure::Startup)
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn outputs_beyond_the_transfer_buffer_arrive_in_bands() {
    let folder = folder("bands");
    let reference = client();
    // 1ページ（4096バイト）の転送バッファー。どの画像も帯に分けて運ぶ。
    let client = client_with(4096, 4);
    for (width, height) in [(32, 32), (33, 31), (333, 177)] {
        let path = folder.join(format!("{width}x{height}.png"));
        image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([x as u8, y as u8, (x * y) as u8, 255 - x as u8])
        })
        .save(&path)
        .unwrap();
        let whole = decode(&reference, &path).unwrap().pixels;
        let banded = decode(&client, &path).unwrap();
        assert_eq!(banded.pixels, whole, "{width}×{height}");
        assert_eq!(client.transfer_bytes(), 4096);
    }
    // 逼迫で転送バッファーを手放し、補助プロセスも止める。次の画像は起動し直して読む。
    client.trim();
    let start = Instant::now();
    while (client.transfer_bytes() != 0 || client.helper_rss() != 0)
        && start.elapsed() < Duration::from_secs(10)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.transfer_bytes(), 0);
    let path = folder.join("33x31.png");
    assert_eq!(
        decode(&client, &path).unwrap().pixels,
        decode(&reference, &path).unwrap().pixels
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// 8 MiB以上の帯（本体が分けて読み、補助プロセスが分けて写す）と端数の帯に分けて運んだ出力が、
/// imageクレートで復号してBGRAへ並べ替えた画素と全バイト一致する（RGBAと、RGBから4バイトへの
/// 展開）。
#[test]
fn wide_bands_are_read_and_written_in_parts_without_changing_a_pixel() {
    let folder = folder("wide-bands");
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
    let rgba = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([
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
    let client = client_with(transfer, 4);
    for path in [&png, &jpeg] {
        let mut expected = image::open(path).unwrap().to_rgba8();
        for pixel in expected.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        let decoded = decode(&client, path).unwrap();
        assert!(decoded.pixels == expected, "{}", path.display());
    }
    assert_eq!(client.transfer_bytes(), transfer);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn helpers_out_of_memory_crash_and_the_lane_carries_on() {
    let lane = Lane::<Still>::new(
        "still-test",
        launch_role(ROLE).parallelism(2),
        settings(data_limit(LIMIT), TRANSFER, 2),
    );
    let folder = folder("memory");
    let path = folder.join("square.png");
    image::RgbaImage::from_pixel(1024, 1024, image::Rgba([9, 8, 7, 255]))
        .save(&path)
        .unwrap();
    // RLIMIT_DATAのソフトリミットを、補助プロセスが既に使っている量より小さくすると、復号の確保が
    // 失敗して補助プロセスが終わる（Rustの確保の失敗は中止）。
    let starve = |lane: &Lane<Still>| {
        let hint = hint(&path);
        lane.call(
            nagame_helper::open_input(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                exchange.set_data_limit(1 << 20);
                let (response, fds) = exchange.call(
                    &Request::Probe { limit: LIMIT, hint },
                    PROBE_TIMEOUT,
                    SMALL_MESSAGE,
                )?;
                probed(response, fds, LIMIT)
            },
            || false,
        )
        .map_err(Failure::from)
        .and_then(|reply| reply)
    };
    assert_eq!(starve(&lane).err(), Some(Failure::Crashed));
    // 別のファイルは、起動し直した補助プロセスで読める（レーンは動き続ける）。
    let other = folder.join("other.png");
    halves(4, 2).save(&other).unwrap();
    assert_eq!(decode_as(&lane, &other, [4, 2]).unwrap().len(), 32);
    // 同じファイルで2回異常終了したら、補助プロセスへ送らない。
    assert_eq!(starve(&lane).err(), Some(Failure::Crashed));
    assert_eq!(
        decode_as(&lane, &path, [1024, 1024]).err(),
        Some(Failure::Crashed)
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn callers_can_stop_waiting() {
    let client = client();
    let folder = folder("cancel");
    let path = folder.join("large.jxl");
    std::fs::write(
        &path,
        include_bytes!("../../../../tests/fixtures/jxl/large.jxl"),
    )
    .unwrap();
    assert_eq!(
        client.decode(&path, LIMIT, Class::Open, || true).err(),
        Some(Failure::Cancelled)
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        flag.store(true, Ordering::Relaxed);
    });
    let start = Instant::now();
    let result = client.decode(&path, LIMIT, Class::Open, || {
        cancelled.load(Ordering::Relaxed)
    });
    stopper.join().unwrap();
    assert_eq!(result.err(), Some(Failure::Cancelled));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    // 待つのをやめた後も、次の要求は通る。
    let small = folder.join("small.png");
    halves(4, 2).save(&small).unwrap();
    assert!(decode(&client, &small).is_ok());
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn paused_helpers_resume_for_the_next_image() {
    let client = client();
    let folder = folder("pause");
    let path = folder.join("a.png");
    halves(8, 4).save(&path).unwrap();
    let first = decode(&client, &path).unwrap().pixels;
    // 待機（100 ms）で止め、止めている間の確かめ（1秒ごと）をはさんでも、同じ補助プロセスで読める。
    for wait in [300, 1300] {
        std::thread::sleep(Duration::from_millis(wait));
        let rss = client.helper_rss();
        assert_ne!(rss, 0);
        assert_eq!(decode(&client, &path).unwrap().pixels, first);
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// このテストプロセスの子のうち、コマンドラインにmarkerを含む補助プロセス。
fn helper_pid(marker: &str) -> Option<u32> {
    std::fs::read_dir("/proc/self/task")
        .ok()?
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
        .find(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
                line.split(|byte| *byte == 0)
                    .any(|arg| arg == marker.as_bytes())
            })
        })
}

/// pidのスレッドの数と状態（/proc/PID/status）。
fn thread_state(pid: u32) -> Option<(usize, String)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_owned())
    };
    Some((field("Threads:")?.parse().ok()?, field("State:")?))
}

/// 式 1＋max(W, T×(D＋1))＋8 の最大はグリッドのAVIF（1＋T×(D＋1)）だが、グリッドの画像は配布物が
/// 同梱するlibheif 1.17のAPI（`v1_17`）では作れない（`heif_context_encode_grid` は1.18から）ので、
/// ここでは単一のAVIF（1＋D）・HEIC・JPEG XL（W）を通す。4×4のグリッドのAVIF・HEIC（3840×2160）は
/// 2026-12-10にRyzen 16スレッドの機械で、libheif 1.23のAPIで作って外から数えた（AVIFはT＝4で
/// 69本＝1＋4×17、HEICは1＋T×2。[`max_threads`] のコメント）。
#[test]
fn thread_counts_stay_within_the_formula_and_none_remain_while_paused() {
    let folder = folder("threads");
    let jxl = folder.join("large.jxl");
    std::fs::write(
        &jxl,
        include_bytes!("../../../../tests/fixtures/jxl/large.jxl"),
    )
    .unwrap();
    let avif = folder.join("a.avif");
    heif(&avif, libheif_rs::CompressionFormat::Av1, 512, 256);
    let heic = folder.join("a.heic");
    heif(&heic, libheif_rs::CompressionFormat::Hevc, 512, 256);
    for threads in [1, 4, 16] {
        let tiles = tiles(threads);
        let limit = max_threads(threads);
        // 抜き取りの検査では止めない（数えるのはこのテスト）。
        let lane = Lane::<Still>::new(
            "still-test",
            launch_role(ROLE)
                .args(["--skip", &format!("thread-marker-{threads}-{tiles}")])
                .parallelism(threads),
            Settings {
                max_threads: None,
                ..settings(data_limit(LIMIT), TRANSFER, threads)
            },
        );
        let marker = format!("thread-marker-{threads}-{tiles}");
        let done = Arc::new(AtomicBool::new(false));
        let sampler = {
            let (done, marker) = (done.clone(), marker.clone());
            std::thread::spawn(move || {
                let (mut pid, mut peak) = (None, 0);
                while !done.load(Ordering::Relaxed) {
                    pid = pid.or_else(|| helper_pid(&marker));
                    if let Some((count, _)) = pid.and_then(thread_state) {
                        peak = peak.max(count);
                    }
                    std::thread::sleep(Duration::from_micros(500));
                }
                (pid, peak)
            })
        };
        for (path, size) in [
            (&jxl, [4096, 4096]),
            (&avif, [512, 256]),
            (&heic, [512, 256]),
        ] {
            decode_as(&lane, path, size).unwrap_or_else(|failure| {
                panic!("{} with W={threads} T={tiles}: {failure:?}", path.display())
            });
        }
        done.store(true, Ordering::Relaxed);
        let (pid, peak) = sampler.join().unwrap();
        let pid = pid.expect("found the helper");
        assert!(
            (1..=limit).contains(&peak),
            "W={threads} T={tiles}: {peak} threads > {limit}"
        );
        // 待機に入って止めた後は、仕事の後に残るスレッドがない（スレッドを残すライブラリーへ
        // 変わったら気付けるように）。
        let start = Instant::now();
        let mut state = thread_state(pid);
        while state
            .as_ref()
            .is_none_or(|(_, state)| !state.starts_with('T'))
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(10));
            state = thread_state(pid);
        }
        let (count, state) = state.expect("the helper is still there");
        assert!(state.starts_with('T'), "W={threads} T={tiles}: {state}");
        // テストバイナリーを補助プロセスとして起動し直すと、libtestのメインスレッドが1本残る
        // （製品の補助プロセスでは1本。decode-benchで外から数えた）。
        assert_eq!(count, 2, "W={threads} T={tiles}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_still_role_cannot_open_files_but_can_start_threads() {
    // 役割が足す項目も、基本の項目と同じ検査に乗る。
    sandbox::verify_rules(&helper::rules());
    let lane = Lane::<ProbeRole>::new(
        "still-probe",
        launch_role(PROBE_ROLE).parallelism(2),
        settings(data_limit(LIMIT), TRANSFER, 2),
    );
    let folder = folder("probe");
    let path = folder.join("input.png");
    halves(4, 2).save(&path).unwrap();
    let reply = lane
        .call(
            nagame_helper::open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                // 本体が作った転送バッファーも渡す。
                let slot = exchange.transfer().unwrap();
                exchange.call_with_descriptors_for_tests(
                    &ProbeRequest::Probe,
                    &[slot.as_fd()],
                    PROBE_TIMEOUT,
                    SMALL_MESSAGE * 4,
                )
            },
            || false,
        )
        .unwrap();
    let Ok((ProbeResponse::Probe(probe), _)) = reply else {
        panic!("no probe reply: {reply:?}");
    };
    assert!(probe.report.seccomp, "{probe:?}");
    // 開くこと自体をseccompで拒否する（Landlockがなくても読めない）。
    assert!(probe.read_denied && !probe.read_allowed, "{probe:?}");
    assert!(
        probe.write_open_denied && !probe.read_open_allowed,
        "{probe:?}"
    );
    assert!(
        probe.fork_denied && probe.socket_denied && probe.pidfd_denied,
        "{probe:?}"
    );
    assert_eq!(probe.descriptors[..4], [0, 1, 2, 3], "{probe:?}");
    assert_eq!(probe.descriptors.len(), 6, "{probe:?}");
    assert!(probe.session_leader && probe.self_allowed, "{probe:?}");
    assert_eq!(probe.limits_kept, [true; 2], "{probe:?}");
    assert_eq!(probe.parent_denied, [true; 4], "{probe:?}");
    assert!(probe.continue_denied, "{probe:?}");
    assert_eq!(probe.wakeup_denied, [true; 2], "{probe:?}");
    assert_eq!(probe.attributes_denied, [true; 4], "{probe:?}");
    assert_eq!(probe.terminal_denied, [true; 2], "{probe:?}");
    assert!(probe.pdeathsig_kept, "{probe:?}");
    assert_eq!(probe.shared_denied, [true; 2], "{probe:?}");
    assert_eq!(probe.memfd_denied, [true; 3], "{probe:?}");
    assert_eq!(probe.kernel_denied, [true; 4], "{probe:?}");
    // 静止画の役割はスレッドを作れる（JPEG XLの並列実行、libheifとコーデック）。
    assert!(!probe.thread_denied, "{probe:?}");
    assert_eq!(
        probe.limits[0],
        [data_limit(LIMIT), data_limit(LIMIT)],
        "{probe:?}"
    );
    assert_eq!(probe.limits[1..4], [[0, 0]; 3], "{probe:?}");
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn hints_are_short_lowercase_ascii_extensions() {
    assert_eq!(hint(Path::new("/a/b.JPE")), "jpe");
    assert_eq!(hint(Path::new("/a/b")), "");
    assert_eq!(hint(Path::new("/a/b.\u{e9}")), "");
    assert_eq!(hint(Path::new("/a/b.abcdefghijklmnopq")), "");
    assert_eq!(data_limit(1 << 30), (4 << 30) + (256 << 20));
    assert_eq!(data_limit(u64::MAX), u64::MAX);
    assert_eq!(tiles(16), 4);
    assert_eq!(tiles(1), 1);
    // W＝D＝P、T＝min(P, 4)。P＝1は1本の経路（1＋1×2＋8）。
    assert_eq!(max_threads(1), 1 + 2 + 8);
    assert_eq!(max_threads(2), 1 + 2 * 3 + 8);
    assert_eq!(max_threads(16), 1 + 4 * 17 + 8);
    assert_eq!(max_threads(32), 1 + 4 * 33 + 8);
}

/// 静止画の補助プロセスへ届く環境変数は、共通の表（`LD_LIBRARY_PATH`、診断の出力のときだけ
/// `NAGAME_PROFILE`・`RUST_BACKTRACE`）、`LIBHEIF_PLUGIN_PATH`（AppImageの同梱のプラグイン）と、
/// 明示的に付ける並列度（本体の環境の値ではなく、指定した値）だけ。
#[test]
fn the_still_helper_gets_only_its_environment() {
    use crate::environment_tests::{expected, names, source, value};
    for profiling in [true, false] {
        let client = Client::new(
            launch_role(ROLE).environment_for_tests(source(profiling)),
            LIMIT,
            TRANSFER,
            2,
        );
        assert_eq!(
            names(&client.launch),
            expected(
                &[
                    "LD_LIBRARY_PATH",
                    "LIBHEIF_PLUGIN_PATH",
                    "NAGAME_HELPER_PARALLELISM",
                    "NAGAME_TEST_HELPER",
                ],
                &["NAGAME_PROFILE", "RUST_BACKTRACE"],
                profiling,
            ),
            "profiling: {profiling}"
        );
        assert_eq!(
            value(&client.launch, "NAGAME_HELPER_PARALLELISM").as_deref(),
            Some("2")
        );
    }
}

/// 展開上限Lちょうどのキャンバス（4096×8192）に、許す最大の範囲（前の状態＋範囲の索引＝1.5L。
/// 8192×8192）の先頭フレームを持つGIF。rowsは範囲の行数（8192を超えれば上限を超える）。
fn widest_first_frame_gif(path: &Path, rows: u16) -> u64 {
    const FRAME: u64 = 4096 * 8192 * 4;
    let palette = [0, 0, 0, 255, 255, 255];
    let mut bytes = Vec::new();
    let mut encoder = ::gif::Encoder::new(&mut bytes, 4096, 8192, &palette).unwrap();
    let mut frame = ::gif::Frame {
        width: 8192,
        height: rows,
        ..::gif::Frame::default()
    };
    frame.buffer = vec![1; 8192 * usize::from(rows)].into();
    encoder.write_frame(&frame).unwrap();
    drop(encoder);
    std::fs::write(path, bytes).unwrap();
    FRAME
}

/// 静止画の役割のGIFの先頭フレームは、アニメーションの役割と同じ合成で、同じ範囲の検査（前の状態＋
/// 範囲の索引が展開上限Lの1.5倍まで）を通る。Lちょうどのキャンバスに最大の範囲を持つ先頭フレームも、
/// 製品のメモリー上限（L×4＋256 MiB。Lは予算の下限の128 MiB）の中で復号でき（補助プロセスが持つのは
/// 前の状態・範囲の索引・出力の2.5Lまで）、範囲が1行大きければ上限のエラーになる。
#[test]
fn gif_first_frames_with_the_widest_range_fit_within_the_data_limit() {
    let folder = folder("widest");
    let path = folder.join("widest.gif");
    let frame = widest_first_frame_gif(&path, 8192);
    let client = Client::new(launch_role(ROLE), frame, TRANSFER, 4);
    let decoded = client
        .decode(&path, frame, Class::Open, || false)
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    assert_eq!(decoded.pixels.dimensions(), (4096, 8192));
    // 範囲の中は白（BGRA）。
    assert_eq!(decoded.pixels.as_raw()[..4], [255, 255, 255, 255]);
    let over = folder.join("over.gif");
    widest_first_frame_gif(&over, 8193);
    assert_eq!(
        client.decode(&over, frame, Class::Open, || false).err(),
        Some(Failure::Limit(frame))
    );
    std::fs::remove_dir_all(folder).unwrap();
}
