use super::synthetic::{Item, Page, pdf};
use super::*;
use nagame_helper::{Connection, Ended, sandbox};

/// テスト用の補助プロセスとして起動されたことを示す環境変数（値は役割の名前）。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
/// 制限を確かめるテスト用の役割の名前。
const PROBE_ROLE: &str = "pdf-probe";
/// 補助プロセスのメモリー上限。
const LIMIT: u64 = 2 << 30;

/// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
#[test]
fn helper_process() {
    if let Some(role) = std::env::var_os(ROLE_ENV) {
        std::process::exit(if role == PROBE_ROLE {
            probe_role()
        } else {
            crate::run_helper(&role)
        });
    }
}

/// 制限を確かめるテスト用の役割の要求と応答。準備はPDFの役割と同じ関数（`helper::prepare`）を通る。
#[derive(Debug, Serialize, Deserialize)]
enum ProbeRequest {
    Probe,
    Trim,
}

#[derive(Debug, Serialize, Deserialize)]
enum ProbeResponse {
    Ready,
    Failed,
    Probe {
        probe: sandbox::Probe,
        /// 読み取りを許したディレクトリーにフォントのファイルがあった（probe.read_allowedで確かめた）。
        font: bool,
        /// RLIMIT_DATAのソフトリミットとハードリミット。
        data_limit: [u64; 2],
    },
    Trimmed,
}

struct ProbeRole;
impl Protocol for ProbeRole {
    type Request = ProbeRequest;
    type Response = ProbeResponse;
    fn ready(response: &ProbeResponse) -> bool {
        matches!(response, ProbeResponse::Ready)
    }
    fn trim() -> ProbeRequest {
        ProbeRequest::Trim
    }
    fn trimmed(response: &ProbeResponse) -> bool {
        matches!(response, ProbeResponse::Trimmed)
    }
}

fn probe_role() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let Some((_, readable, report)) = helper::prepare() else {
        let _ = connection.reply(&ProbeResponse::Failed, &[]);
        return 1;
    };
    if connection.reply(&ProbeResponse::Ready, &[]).is_err() {
        return 1;
    }
    loop {
        let response = match connection.recv::<ProbeRequest>() {
            Ok((ProbeRequest::Probe, _)) => {
                let font = readable.iter().find_map(|directory| file_in(directory, 3));
                let probe = sandbox::probe(report, font.as_deref().unwrap_or(Path::new("")));
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: getrlimitはlimitへ書くだけ。
                unsafe {
                    libc::getrlimit(libc::RLIMIT_DATA, &mut limit);
                }
                ProbeResponse::Probe {
                    probe,
                    font: font.is_some(),
                    data_limit: [limit.rlim_cur, limit.rlim_max],
                }
            }
            Ok((ProbeRequest::Trim, _)) => ProbeResponse::Trimmed,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
    }
}

/// directoryの下（depth段まで）の最初の通常のファイル。
fn file_in(directory: &Path, depth: u8) -> Option<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(directory).ok()?.flatten().collect();
    if let Some(file) = entries
        .iter()
        .find(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
    {
        return Some(file.path());
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .find_map(|entry| file_in(&entry.path(), depth - 1))
}

/// テストバイナリーの `pdf::tests::helper_process` を補助プロセスとして動かす。
fn launch() -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, ROLE)
}

/// テストごとに別の補助プロセスを使う。
fn client() -> Client {
    Client::new(launch(), LIMIT)
}

fn write(name: &str, bytes: &[u8]) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("nagame-pdf-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn draw(client: &Client, path: &Path, page: u32, mode: Mode) -> Result<Rendered, Failure> {
    client.render(path, page, mode, Class::Open, || false)
}

fn pixel(rendered: &Rendered, x: u32, y: u32) -> [u8; 4] {
    rendered.pixels.get_pixel(x, y).0
}

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
/// BGRAで見た赤と白。
const RED_BGRA: [u8; 4] = [0, 0, 255, 255];
const WHITE_BGRA: [u8; 4] = [255, 255, 255, 255];

#[test]
fn page_sizes_reflect_rotation_and_crop_box() {
    let client = client();
    let path = write(
        "sizes.pdf",
        &pdf(
            &[
                Page {
                    size: [200., 100.],
                    ..Page::default()
                },
                Page {
                    size: [200., 100.],
                    rotate: 90,
                    ..Page::default()
                },
                Page {
                    size: [300., 400.],
                    crop: Some([0., 0., 150., 200.]),
                    ..Page::default()
                },
            ],
            false,
        ),
    );
    assert_eq!(
        client.open(&path).unwrap(),
        vec![[200., 100.], [100., 200.], [150., 200.]]
    );
}

#[test]
fn renders_bgra_on_white_with_page_rotation() {
    let client = client();
    let half = Item::Rect {
        rgb: RED,
        rect: [0., 0., 50., 50.],
    };
    let path = write(
        "colors.pdf",
        &pdf(
            &[
                Page {
                    size: [100., 50.],
                    items: vec![half.clone()],
                    ..Page::default()
                },
                Page {
                    size: [100., 50.],
                    rotate: 90,
                    items: vec![half],
                    ..Page::default()
                },
            ],
            false,
        ),
    );
    let flat = draw(
        &client,
        &path,
        0,
        Mode::Size {
            width: 200,
            height: 100,
        },
    )
    .unwrap();
    assert_eq!(flat.pixels.dimensions(), (200, 100));
    assert_eq!(pixel(&flat, 50, 50), RED_BGRA);
    assert_eq!(pixel(&flat, 150, 50), WHITE_BGRA);
    assert!(flat.vector);
    // 時計回りに90°回すと、ページの左側が上になる。
    let rotated = draw(
        &client,
        &path,
        1,
        Mode::Size {
            width: 50,
            height: 100,
        },
    )
    .unwrap();
    assert_eq!(pixel(&rotated, 25, 25), RED_BGRA);
    assert_eq!(pixel(&rotated, 25, 75), WHITE_BGRA);
}

#[test]
fn image_pages_use_the_embedded_resolution_and_text_pages_use_the_base_dpi() {
    let client = client();
    // 144×192 pt（2×2.67インチ）に600×800画素の画像を敷く。300 DPIのスキャンに相当する。
    let scan = Item::Image {
        pixels: [600, 800],
        left: RED,
        right: BLUE,
        rect: [0., 0., 144., 192.],
    };
    let text = |invisible| Item::Text {
        text: "Nagame".into(),
        position: [10., 10.],
        size: 12.,
        invisible,
    };
    let path = write(
        "kinds.pdf",
        &pdf(
            &[
                Page {
                    size: [144., 192.],
                    items: vec![scan.clone(), text(true)],
                    ..Page::default()
                },
                Page {
                    size: [144., 192.],
                    items: vec![scan, text(false)],
                    ..Page::default()
                },
                Page {
                    size: [72., 144.],
                    items: vec![Item::Rect {
                        rgb: BLUE,
                        rect: [0., 0., 10., 10.],
                    }],
                    ..Page::default()
                },
            ],
            false,
        ),
    );
    let limit = Mode::Base { limit: 1 << 30 };
    // OCRの不可視テキストだけを重ねたページは画像主体。
    let scanned = draw(&client, &path, 0, limit).unwrap();
    assert_eq!(scanned.pixels.dimensions(), (600, 800));
    assert!(!scanned.vector && !scanned.limited);
    assert_eq!(pixel(&scanned, 100, 400), RED_BGRA);
    assert_eq!(pixel(&scanned, 500, 400), [255, 0, 0, 255]);
    // 見える文字を重ねたページは文字・図形を含むページで、画像の解像度も反映する。
    let annotated = draw(&client, &path, 1, limit).unwrap();
    assert!(annotated.vector);
    assert_eq!(annotated.pixels.dimensions(), (600, 800));
    // 図形だけのページは150 DPI。
    let vector = draw(&client, &path, 2, limit).unwrap();
    assert!(vector.vector);
    assert_eq!(vector.pixels.dimensions(), (150, 300));
    // 上限を超えるなら縮め、縮めたことを返す。
    let small = draw(&client, &path, 0, Mode::Base { limit: 100_000 }).unwrap();
    assert!(small.limited);
    let (width, height) = small.pixels.dimensions();
    assert!(u64::from(width) * u64::from(height) * 4 <= 100_000);
    assert!((width as f32 / height as f32 - 0.75).abs() < 0.02);
    // 見開きで倍率を揃えるときは指定の倍率で描く。
    let scaled = draw(
        &client,
        &path,
        2,
        Mode::Scale {
            scale: 2.,
            limit: 1 << 30,
        },
    )
    .unwrap();
    assert_eq!(scaled.pixels.dimensions(), (144, 288));
}

#[test]
fn scans_wrapped_in_form_xobjects_are_image_pages() {
    let client = client();
    let path = write(
        "form.pdf",
        &pdf(
            &[Page {
                size: [144., 192.],
                items: vec![Item::FormImage {
                    pixels: [600, 800],
                    color: RED,
                    rect: [0., 0., 144., 192.],
                }],
                ..Page::default()
            }],
            false,
        ),
    );
    let page = draw(&client, &path, 0, Mode::Base { limit: 1 << 30 }).unwrap();
    assert!(!page.vector);
    assert_eq!(page.pixels.dimensions(), (600, 800));
    assert_eq!(pixel(&page, 300, 400), RED_BGRA);
}

#[test]
fn unreadable_documents_report_the_reason() {
    let client = client();
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let encrypted = write("encrypted.pdf", &pdf(std::slice::from_ref(&page), true));
    assert_eq!(client.open(&encrypted), Err(Failure::Encrypted));
    let corrupt = write("corrupt.pdf", b"%PDF-1.7\nnot a document");
    assert_eq!(client.open(&corrupt), Err(Failure::Corrupt));
    let empty = write("empty.pdf", &pdf(&[], false));
    assert!(matches!(
        client.open(&empty),
        Err(Failure::Empty | Failure::Corrupt)
    ));
    let valid = write("valid.pdf", &pdf(&[page], false));
    assert_eq!(
        draw(&client, &valid, 5, Mode::Base { limit: 1 << 30 }).err(),
        Some(Failure::Page)
    );
    assert_eq!(
        client.open(Path::new("/nonexistent/nagame.pdf")),
        Err(Failure::Io)
    );
}

#[test]
fn callers_can_stop_waiting() {
    let client = client();
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("cancel.pdf", &pdf(&[page], false));
    assert_eq!(
        client
            .render(
                &path,
                0,
                Mode::Base { limit: 1 << 30 },
                Class::Prefetch,
                || true
            )
            .err(),
        Some(Failure::Cancelled)
    );
}

#[test]
fn helpers_report_a_missing_library() {
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("library.pdf", &pdf(&[page], false));
    // 見つからなければ、補助プロセスを起動せずにLibraryにする。
    let missing = Client::with_locator(launch(), LIMIT, || None);
    assert_eq!(missing.open(&path), Err(Failure::Library));
    assert!(missing.lane.get().is_none());
    // 補助プロセスがPDFiumを読み込めなければ、準備完了の代わりにLibraryを返す。
    let broken = Client::with_locator(launch(), LIMIT, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    assert_eq!(broken.open(&path), Err(Failure::Library));
}

#[test]
fn helpers_cannot_read_outside_fonts_start_processes_or_open_sockets() {
    let launch = Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, PROBE_ROLE)
        .env(LIBRARY_ENV, library().expect("PDFium (just pdfium)"));
    let lane = Lane::<ProbeRole>::new("pdf-probe", launch, settings(LIMIT));
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("probe.pdf", &pdf(&[page], false));
    let reply = lane
        .call(
            File::open(&path).unwrap(),
            None,
            Class::Open,
            |exchange| exchange.call(&ProbeRequest::Probe, &[], REQUEST_TIMEOUT),
            || false,
        )
        .unwrap();
    let Ok((
        ProbeResponse::Probe {
            probe,
            font,
            data_limit,
        },
        _,
    )) = reply
    else {
        panic!("no probe reply: {reply:?}");
    };
    assert!(probe.report.seccomp, "{probe:?}");
    assert!(
        probe.fork_denied && probe.socket_denied && probe.pidfd_denied,
        "{probe:?}"
    );
    // Landlockはカーネルの対応に依存する。使えた場合は、フォント以外を読めないこと。
    if probe.report.landlock.is_some() {
        assert!(probe.read_denied, "{probe:?}");
    }
    if font {
        assert!(probe.read_allowed, "{probe:?}");
    }
    assert_eq!(data_limit, [LIMIT, LIMIT]);
}

#[test]
fn jpeg_scans_render_at_their_embedded_resolution() {
    let client = client();
    let pixels = image::RgbImage::from_fn(300, 400, |x, _| {
        if x < 150 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 255])
        }
    });
    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 95)
        .encode_image(&pixels)
        .unwrap();
    // 72×96 pt（1×1.33インチ）に300×400画素。300 DPIのスキャン。
    let path = write(
        "jpeg.pdf",
        &pdf(
            &[Page {
                size: [72., 96.],
                items: vec![Item::Jpeg {
                    data,
                    pixels: [300, 400],
                    rect: [0., 0., 72., 96.],
                }],
                ..Page::default()
            }],
            false,
        ),
    );
    let page = draw(&client, &path, 0, Mode::Base { limit: 1 << 30 }).unwrap();
    assert!(!page.vector);
    assert_eq!(page.pixels.dimensions(), (300, 400));
    // JPEGの誤差を許して、左が赤・右が青（BGRA）。
    let [b, g, r, a] = pixel(&page, 50, 200);
    assert!(
        r > 200 && g < 60 && b < 60 && a == 255,
        "{:?}",
        [b, g, r, a]
    );
    let [b, g, r, _] = pixel(&page, 250, 200);
    assert!(b > 200 && g < 60 && r < 60, "{:?}", [b, g, r]);
}
