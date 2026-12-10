use super::synthetic::{Item, Page, pdf};
use super::*;
use nagame_helper::{Connection, Ended, probe, sandbox};
use std::{fs::File, os::fd::AsFd};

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
        // libtestのメインスレッドが残るので、スレッドが1本であることの確認だけを緩める
        // （seccompはTSYNCで全スレッドへ掛かる。製品の入口は結合テストで確かめる）。
        sandbox::allow_threads();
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
    Probe {
        probe: Box<probe::Probe>,
        /// 読み取りを許したディレクトリーにフォントのファイルがあった（probe.read_allowedで確かめた）。
        font: bool,
    },
    Trimmed,
}

struct ProbeRole;
impl Protocol for ProbeRole {
    type Request = ProbeRequest;
    type Response = ProbeResponse;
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
    let Some((_, readable, report)) = helper::prepare(&connection) else {
        return 1;
    };
    loop {
        let response = match connection.recv::<ProbeRequest>() {
            Ok((ProbeRequest::Probe, fds)) => {
                let Some(received) = fds.first() else {
                    return 1;
                };
                let font = readable.iter().find_map(|directory| file_in(directory, 3));
                let allowed = font.clone().unwrap_or_default();
                ProbeResponse::Probe {
                    probe: Box::new(probe::probe(report, &allowed, received.as_fd())),
                    font: font.is_some(),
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
    // 補助プロセスを起動できなければ、PDFiumがないこととは分けて返す。
    let unstartable = Client::with_locator(Launch::new("/nonexistent/nagame"), LIMIT, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    assert_eq!(unstartable.open(&path), Err(Failure::Startup));
}

#[test]
fn clients_remember_that_the_helper_could_not_start_until_forgotten() {
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("unstartable.pdf", &pdf(&[page], false));
    // 起動のたびに1行を書いて、握手の前に終わる補助プロセス。
    let attempts = write("attempts.txt", b"");
    let launch =
        Launch::new("/bin/sh").args(["-c".into(), format!("echo >> '{}'", attempts.display())]);
    let client = Client::with_locator(launch, LIMIT, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    let tried = || std::fs::read_to_string(&attempts).unwrap().lines().count();
    assert_eq!(client.open(&path), Err(Failure::Startup));
    assert_eq!(tried(), 1);
    // 以後の要求は起動を試みない。
    assert_eq!(client.open(&path), Err(Failure::Startup));
    assert_eq!(
        draw(&client, &path, 0, Mode::Base { limit: 1 << 20 }).err(),
        Some(Failure::Startup)
    );
    assert_eq!(tried(), 1);
    // F5で消えて、次の要求でもう一度試す。
    client.forget(&path);
    assert_eq!(client.open(&path), Err(Failure::Startup));
    assert_eq!(tried(), 2);
}

#[test]
fn the_pdf_role_refuses_threads_on_top_of_the_base_rules() {
    sandbox::verify_rules(&helper::rules());
}

#[test]
fn font_directories_exclude_the_root_home_and_its_ancestors() {
    let base = std::env::temp_dir().join(format!("nagame-fonts-test-{}", std::process::id()));
    let home = base.join("home");
    let other = base.join("other-home");
    let fonts = home.join(".local/share/fonts");
    std::fs::create_dir_all(&fonts).unwrap();
    std::fs::create_dir_all(home.join(".fonts")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    // fontconfigの設定の<dir>~</dir>と同じディレクトリーを、別の経路で指すシンボリックリンク。
    let link = base.join("linked-home");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&home, &link).unwrap();
    let home = home.canonicalize().unwrap();
    let fonts = fonts.canonicalize().unwrap();
    let candidates = vec![
        PathBuf::from("/"),
        home.clone(),
        // 文字列では違うが、同じディレクトリー。
        home.join(".fonts/.."),
        link,
        home.parent().unwrap().to_path_buf(),
        PathBuf::from("/tmp/.."),
        base.join("missing"),
        fonts.clone(),
        home.join(".fonts"),
        other.clone(),
    ];
    let other = other.canonicalize().unwrap();
    assert_eq!(
        helper::readable_directories(candidates.clone(), std::slice::from_ref(&home)),
        vec![home.join(".fonts"), fonts.clone(), other.clone()]
    );
    // $HOMEとパスワードデータベースが違えば、両方を基準にする。
    assert_eq!(
        helper::readable_directories(candidates.clone(), &[home.clone(), other.clone()]),
        vec![home.join(".fonts"), fonts.clone()]
    );
    // ホームディレクトリーが分からなければ、/だけを除く。
    let without = helper::readable_directories(candidates, &[]);
    assert!(!without.contains(&PathBuf::from("/")), "{without:?}");
    assert!(!without.contains(&PathBuf::from("/tmp/..")), "{without:?}");
    assert!(without.contains(&home), "{without:?}");
    // 本体が求めるホームディレクトリーの候補は絶対パス。
    assert!(
        homes().iter().all(|home| home.is_absolute()),
        "{:?}",
        homes()
    );
}

#[test]
fn clients_pass_the_home_candidates_to_the_helper() {
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("homes.pdf", &pdf(&[page], false));
    let received = write("homes.txt", b"");
    let launch = Launch::new("/bin/sh").args([
        "-c".into(),
        format!("printf %s \"${HOMES_ENV}\" > '{}'", received.display()),
    ]);
    let client = Client::with_locator(launch, LIMIT, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    assert_eq!(client.open(&path), Err(Failure::Startup));
    let text = std::fs::read_to_string(&received).unwrap();
    assert_eq!(decode_paths(&text), Some(homes()));
}

#[test]
fn home_candidates_pass_through_the_environment_intact() {
    use std::os::unix::ffi::OsStringExt;
    let paths = vec![
        PathBuf::from("/home/a,b:c"),
        PathBuf::from("/home/line\nbreak\n"),
        PathBuf::from(std::ffi::OsString::from_vec(b"/home/\xff\x01=".to_vec())),
        PathBuf::from("/"),
    ];
    let text = encode_paths(&paths);
    assert!(
        text.bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b','),
        "{text}"
    );
    assert_eq!(decode_paths(&text), Some(paths));
    assert_eq!(decode_paths(""), Some(Vec::new()));
    assert_eq!(encode_paths(&[]), "");
    for bad in ["2", "2f,", "zz", ",2f", "2f\n"] {
        assert_eq!(decode_paths(bad), None, "{bad:?}");
    }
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
            |exchange| {
                exchange.call(
                    &ProbeRequest::Probe,
                    &[],
                    REQUEST_TIMEOUT,
                    SMALL_MESSAGE * 4,
                )
            },
            || false,
        )
        .unwrap();
    let Ok((ProbeResponse::Probe { probe, font }, _)) = reply else {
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
    // 製品と同じ準備を通った後の、PDFの役割の制限（項目の意味は基盤のテストを参照）。
    assert_eq!(probe.descriptors[..4], [0, 1, 2, 3], "{probe:?}");
    assert_eq!(probe.descriptors.len(), 5, "{probe:?}");
    assert!(probe.session_leader && probe.self_allowed, "{probe:?}");
    assert_eq!(probe.parent_denied, [true; 4], "{probe:?}");
    assert_eq!(probe.attributes_denied, [true; 4], "{probe:?}");
    assert!(
        probe.write_open_denied && probe.read_open_allowed,
        "{probe:?}"
    );
    assert_eq!(probe.terminal_denied, [true; 2], "{probe:?}");
    assert!(probe.pdeathsig_kept, "{probe:?}");
    assert_eq!(probe.shared_denied, [true; 2], "{probe:?}");
    assert_eq!(probe.kernel_denied, [true; 4], "{probe:?}");
    // PDFの役割はスレッドを作れない。
    assert!(probe.thread_denied, "{probe:?}");
    assert_eq!(probe.limits[0], [LIMIT, LIMIT], "{probe:?}");
    assert_eq!(probe.limits[1..4], [[0, 0]; 3], "{probe:?}");
}

#[test]
fn helpers_cannot_claim_failures_that_only_the_host_decides() {
    for claim in ["Cancelled", "Crashed", "Timeout", "Library"] {
        let json = format!(r#"{{"Failed":"{claim}"}}"#);
        assert!(serde_json::from_str::<Response>(&json).is_err(), "{claim}");
    }
    let page = serde_json::from_str::<Response>(r#"{"Failed":"Page"}"#).unwrap();
    assert_eq!(
        decode(page, vec![], &Request::Open).err(),
        Some(Failure::Page)
    );
}

#[test]
fn responses_with_bad_sizes_or_descriptors_are_refused() {
    let open = |pages: Vec<[f32; 2]>| decode(Response::Opened { pages }, vec![], &Request::Open);
    assert!(open(vec![[612., 792.]]).is_ok());
    for bad in [
        [f32::MAX, 792.],
        [1e-30, 792.],
        [612., f32::NAN],
        [-1., 792.],
    ] {
        assert_eq!(open(vec![bad]).err(), Some(Failure::Corrupt), "{bad:?}");
    }
    // 開く応答に記述子が付いていたら断る。
    let extra: OwnedFd = File::open("/proc/self/exe").unwrap().into();
    assert_eq!(
        decode(
            Response::Opened {
                pages: vec![[612., 792.]]
            },
            vec![extra],
            &Request::Open
        )
        .err(),
        Some(Failure::Corrupt)
    );
    // 描いたページの記述子は、memfdでなければ読まない（tmpfsにないファイルで確かめる）。
    let rendered = || Response::Rendered {
        width: 1,
        height: 1,
        scale: 1.,
        vector: true,
        limited: false,
    };
    let request = Request::Render {
        page: 0,
        mode: Mode::Size {
            width: 1,
            height: 1,
        },
    };
    let file: OwnedFd = File::open("/proc/self/exe").unwrap().into();
    assert_eq!(
        decode(rendered(), vec![file], &request).err(),
        Some(Failure::Page)
    );
    assert_eq!(
        decode(rendered(), vec![], &request).err(),
        Some(Failure::Corrupt)
    );
}

#[test]
fn fifos_are_not_opened_as_documents() {
    let fifo = std::env::temp_dir().join(format!("nagame-pdf-fifo-{}.pdf", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    let name = std::ffi::CString::new(fifo.clone().into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: 名前はNUL終端の文字列。
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // 書き手を待って止まらず、読めないファイルとして断る。
    assert_eq!(client().open(&fifo), Err(Failure::Io));
    let _ = std::fs::remove_file(&fifo);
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
