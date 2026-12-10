use super::synthetic::{Item, Page, pdf};
use super::*;
use nagame_helper::{Connection, Ended, Lane, Outgoing, probe, sandbox};
use std::{
    fs::File,
    os::fd::{AsFd, OwnedFd},
    time::Instant,
};

/// テスト用の補助プロセスとして起動されたことを示す環境変数（値は役割の名前）。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
/// 制限を確かめるテスト用の役割の名前。
const PROBE_ROLE: &str = "pdf-probe";
/// 寸法を偽るテスト用の役割の名前（PDFiumを使わずに、PDFの役割のやり取りに応える）。
const LIAR_ROLE: &str = "pdf-liar";
/// 寸法を偽る役割が、準備完了の前と、書かせる要求に応える前に待つ時間（ミリ秒。`start,render`）。
/// 設定したときは、上限を超える寸法を返さない。
const LIAR_DELAY_ENV: &str = "NAGAME_TEST_LIAR_DELAY";
/// 補助プロセスのメモリー上限。
const LIMIT: u64 = 2 << 30;
/// 転送バッファーを保持する上限。
const TRANSFER: u64 = 32 << 20;

/// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
#[test]
fn helper_process() {
    if let Some(role) = std::env::var_os(ROLE_ENV) {
        // libtestのメインスレッドが残るので、スレッドが1本であることの確認だけを緩める
        // （seccompはTSYNCで全スレッドへ掛かる。製品の入口は結合テストで確かめる）。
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

/// 制限を確かめるテスト用の役割の要求と応答。準備はPDFの役割と同じ関数（`helper::prepare`）を通る。
#[derive(Debug, Serialize, Deserialize)]
enum ProbeRequest {
    Probe,
}

#[derive(Debug, Serialize, Deserialize)]
enum ProbeResponse {
    Probe {
        probe: Box<probe::Probe>,
        /// 読み取りを許したディレクトリーにフォントのファイルがあった（probe.read_allowedで確かめた）。
        font: bool,
    },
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
    let Some((_, readable, report)) = helper::prepare(&connection) else {
        return 1;
    };
    loop {
        let response = match connection.recv::<ProbeRequest>() {
            Ok((ProbeRequest::Probe, fds)) => {
                let (Some(received), Some(memory)) = (fds.first(), fds.get(1)) else {
                    return 1;
                };
                let font = readable.iter().find_map(|directory| file_in(directory, 3));
                let allowed = font.clone().unwrap_or_default();
                ProbeResponse::Probe {
                    probe: Box::new(probe::probe(
                        report,
                        &allowed,
                        received.as_fd(),
                        memory.as_fd(),
                    )),
                    font: font.is_some(),
                }
            }
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
    }
}

/// 寸法を偽る補助プロセス。最初の調べる要求には上限を超える寸法を返し（[`LIAR_DELAY_ENV`] を
/// 設定したときを除く）、以後は2×2を返す。
/// ページ7を書かせる要求には、書いた寸法を偽る。開く要求には、受けた書かせる要求の数＋1ページを
/// 返す（本体が検査で断った後に、書かせる要求を送らなかったことを確かめる）。
fn liar_role() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let delay = |index: usize| {
        let delays = std::env::var(LIAR_DELAY_ENV).unwrap_or_default();
        let milliseconds = delays.split(',').nth(index).and_then(|ms| ms.parse().ok());
        std::thread::sleep(Duration::from_millis(milliseconds.unwrap_or(0)));
    };
    delay(0);
    let Ok(report) = connection.restrict(&[], &helper::rules()) else {
        return 1;
    };
    if connection.ready(report).is_err() {
        return 1;
    }
    let mut outgoing = Outgoing::default();
    let (mut lie, mut renders) = (std::env::var_os(LIAR_DELAY_ENV).is_none(), 0);
    loop {
        let response = match connection.recv::<Request>() {
            Ok((Request::Open, _)) => Response::Opened {
                pages: vec![[100., 100.]; renders + 1],
            },
            Ok((Request::Measure { .. }, _)) => Response::Measured {
                width: if std::mem::take(&mut lie) {
                    MAX_SIDE + 1
                } else {
                    2
                },
                height: 2,
                scale: 1.,
                vector: true,
                limited: false,
            },
            Ok((
                Request::Render {
                    page,
                    width,
                    height,
                    band,
                },
                fds,
            )) => {
                renders += usize::from(band.offset == 0);
                delay(1);
                let total = u64::from(width) * u64::from(height) * 4;
                let fill = |target: &mut [u8]| {
                    target.fill(0xab);
                    Ok::<(), ()>(())
                };
                let Ok(Ok(())) = outgoing.write(band, fds.into_iter().next(), total, fill) else {
                    return 1;
                };
                Response::Rendered {
                    width: if page == 7 { width + 1 } else { width },
                    height,
                }
            }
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
    Client::new(launch(), LIMIT, TRANSFER)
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

/// カーネルが作る擬似的なファイルへのシンボリックリンクは、補助プロセスへ渡さずに「読めない」に
/// する（本体の `/proc/self/mem` を渡すと、乗っ取られた補助プロセスが本体のメモリーを読める）。
#[test]
fn links_to_pseudo_files_are_not_passed_to_the_helper() {
    let client = client();
    let link = write("mem-target.pdf", b"").with_file_name("mem.pdf");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("/proc/self/mem", &link).unwrap();
    assert_eq!(client.open(&link), Err(Failure::Io));
    assert_eq!(
        draw(&client, &link, 0, Mode::Base { limit: LIMIT }).err(),
        Some(Failure::Io)
    );
}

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
    assert_eq!(client.open(&corrupt), Err(Failure::Corrupt(None)));
    let empty = write("empty.pdf", &pdf(&[], false));
    assert!(matches!(
        client.open(&empty),
        Err(Failure::Empty | Failure::Corrupt(None))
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
    let missing = Client::with_locator(launch(), LIMIT, TRANSFER, || None);
    assert_eq!(missing.open(&path), Err(Failure::Library));
    assert!(!missing.role.has_lane());
    // 補助プロセスがPDFiumを読み込めなければ、準備完了の代わりにLibraryを返す。
    let broken = Client::with_locator(launch(), LIMIT, TRANSFER, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    assert_eq!(broken.open(&path), Err(Failure::Library));
    // 補助プロセスを起動できなければ、PDFiumがないこととは分けて返す。
    let unstartable =
        Client::with_locator(Launch::new("/nonexistent/nagame"), LIMIT, TRANSFER, || {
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
    let client = Client::with_locator(launch, LIMIT, TRANSFER, || {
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
    client.forget(&crate::Target::of(&path));
    assert_eq!(client.open(&path), Err(Failure::Startup));
    assert_eq!(tried(), 2);
}

#[test]
fn the_pdf_role_refuses_threads_on_top_of_the_base_rules() {
    sandbox::verify_rules(&helper::rules());
}

/// フォントのディレクトリーの候補（fontconfigの設定が挙げるもの）から、カーネルが作る擬似的なファイル
/// システム（procfs・sysfsなど。`open_input` と同じ表）の上のディレクトリーを除く（`<dir>/proc</dir>`
/// 等で、本体の `/proc/<pid>/environ` などを読めるようにしない）。
#[test]
fn font_directories_exclude_pseudo_file_systems() {
    let base = std::env::temp_dir().join(format!("nagame-fonts-pseudo-{}", std::process::id()));
    let fonts = base.join("fonts");
    std::fs::create_dir_all(&fonts).unwrap();
    let fonts = fonts.canonicalize().unwrap();
    // /procを指すシンボリックリンク（Landlockは実体で判定する）。
    let link = base.join("proc-link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("/proc", &link).unwrap();
    let candidates = vec![
        PathBuf::from("/proc"),
        PathBuf::from("/proc/self"),
        PathBuf::from("/sys"),
        PathBuf::from("/sys/kernel"),
        link,
        fonts.clone(),
    ];
    assert_eq!(helper::readable_directories(candidates, &[]), vec![fonts]);
    std::fs::remove_dir_all(base).unwrap();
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
    let client = Client::with_locator(launch, LIMIT, TRANSFER, || {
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
    let lane = Lane::<ProbeRole>::new("pdf-probe", launch, settings(LIMIT, TRANSFER));
    let page = Page {
        size: [100., 100.],
        ..Page::default()
    };
    let path = write("probe.pdf", &pdf(&[page], false));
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
    assert_eq!(probe.descriptors.len(), 6, "{probe:?}");
    assert!(probe.session_leader && probe.self_allowed, "{probe:?}");
    assert_eq!(probe.limits_kept, [true; 2], "{probe:?}");
    assert_eq!(probe.parent_denied, [true; 4], "{probe:?}");
    assert!(probe.continue_denied, "{probe:?}");
    assert_eq!(probe.wakeup_denied, [true; 2], "{probe:?}");
    assert_eq!(probe.attributes_denied, [true; 4], "{probe:?}");
    assert!(
        probe.write_open_denied && probe.read_open_allowed,
        "{probe:?}"
    );
    assert_eq!(probe.terminal_denied, [true; 2], "{probe:?}");
    assert!(probe.pdeathsig_kept, "{probe:?}");
    assert_eq!(probe.shared_denied, [true; 2], "{probe:?}");
    // 転送バッファーは本体が作るので、memfdを作ること・大きさを変えることは拒否する。
    assert_eq!(probe.memfd_denied, [true; 3], "{probe:?}");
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
    let page = || serde_json::from_str::<Response>(r#"{"Failed":"Page"}"#).unwrap();
    assert_eq!(opened(page(), vec![]).err(), Some(Failure::Page));
    let size = Mode::Size {
        width: 1,
        height: 1,
    };
    assert_eq!(measured(page(), vec![], size).err(), Some(Failure::Page));
}

#[test]
fn responses_with_bad_sizes_or_descriptors_are_refused() {
    let open = |pages: Vec<[f32; 2]>| opened(Response::Opened { pages }, vec![]);
    assert!(open(vec![[612., 792.]]).is_ok());
    for bad in [
        [f32::MAX, 792.],
        [1e-30, 792.],
        [612., f32::NAN],
        [-1., 792.],
    ] {
        assert_eq!(
            open(vec![bad]).err(),
            Some(Failure::Corrupt(None)),
            "{bad:?}"
        );
    }
    // どの応答にも記述子は付かない（画素は本体が渡した転送バッファーにある）。
    let extra = || -> Vec<OwnedFd> { vec![File::open("/proc/self/exe").unwrap().into()] };
    assert_eq!(
        opened(
            Response::Opened {
                pages: vec![[612., 792.]]
            },
            extra(),
        )
        .err(),
        Some(Failure::Corrupt(None))
    );
    let size = |width, height, scale| Response::Measured {
        width,
        height,
        scale,
        vector: true,
        limited: false,
    };
    let base = Mode::Base { limit: 400 };
    let fine = measured(size(10, 10, 1.), vec![], base).unwrap();
    assert_eq!(fine.bytes(), 400);
    assert_eq!(
        measured(size(10, 10, 1.), extra(), base).err(),
        Some(Failure::Corrupt(None))
    );
    // 寸法の範囲、展開上限、倍率、指定寸法の描き直しは要求と同じ寸法。
    for (response, mode) in [
        (size(0, 10, 1.), base),
        (size(10, 11, 1.), base),
        (size(10, 10, f32::NAN), base),
        (size(10, 10, 0.), base),
        (
            size(10, 10, 1.),
            Mode::Size {
                width: 10,
                height: 9,
            },
        ),
    ] {
        assert_eq!(
            measured(response, vec![], mode).err(),
            Some(Failure::Page),
            "{mode:?}"
        );
    }
    // 1辺の上限を超える寸法は、画像と同じ種類にする。
    assert_eq!(
        measured(
            size(MAX_SIDE + 1, 1, 1.),
            vec![],
            Mode::Base { limit: u64::MAX }
        )
        .err(),
        Some(Failure::Oversize)
    );
    // 書いた寸法は、検査した寸法と同じでなければ読まない。
    let rendered = |width, height| Response::Rendered { width, height };
    assert!(written(rendered(10, 10), vec![], &fine).is_ok());
    assert_eq!(
        written(rendered(10, 11), vec![], &fine).err(),
        Some(Failure::Page)
    );
    assert_eq!(
        written(rendered(10, 10), extra(), &fine).err(),
        Some(Failure::Corrupt(None))
    );
    assert_eq!(
        written(Response::Opened { pages: vec![] }, vec![], &fine).err(),
        Some(Failure::Corrupt(None))
    );
}

#[test]
fn refused_measurements_end_the_conversation_and_the_next_job_proceeds() {
    let launch = Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, LIAR_ROLE);
    let client = Client::with_locator(launch, LIMIT, TRANSFER, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    let path = write("liar.pdf", b"%PDF-1.7");
    let draw = |page| draw(&client, &path, page, Mode::Base { limit: 1 << 30 });
    // 1辺の上限を超える寸法を断り、書かせる要求は送らない。
    assert_eq!(draw(0).err(), Some(Failure::Oversize));
    assert_eq!(client.open(&path).unwrap().len(), 1);
    assert_eq!(client.transfer_bytes(), 0);
    // 補助プロセスは次の調べる要求を新しい仕事として受け、断った対象も失敗には数えない。
    let page = draw(0).unwrap();
    assert_eq!(page.pixels.dimensions(), (2, 2));
    assert!(page.pixels.pixels().all(|pixel| pixel.0 == [0xab; 4]));
    assert_eq!(client.open(&path).unwrap().len(), 2);
    // 台帳に数えるのは確保されたページ（16バイトでも1ページ）。
    assert_eq!(client.transfer_bytes(), 4096);
    // 書いた寸法を偽れば、読まずに断る。
    assert_eq!(draw(7).err(), Some(Failure::Page));
    assert!(draw(0).is_ok());
}

#[test]
fn pages_beyond_the_transfer_buffer_arrive_in_bands_and_trim_releases_it() {
    let path = write(
        "transfer.pdf",
        &pdf(
            &[Page {
                size: [100., 50.],
                items: vec![
                    Item::Rect {
                        rgb: RED,
                        rect: [0., 0., 50., 25.],
                    },
                    Item::Rect {
                        rgb: BLUE,
                        rect: [50., 25., 100., 50.],
                    },
                ],
                ..Page::default()
            }],
            false,
        ),
    );
    let size = |width, height| Mode::Size { width, height };
    // 1回で運んだページを基準にする。
    let reference = client();
    let whole = |width, height| {
        draw(&reference, &path, 0, size(width, height))
            .unwrap()
            .pixels
    };
    // 転送バッファー（256×64のページちょうど。大きさはページの倍数）より大きいページは帯に分けて
    // 運ぶ。
    let retain = 256 * 64 * 4;
    let client = Client::new(launch(), LIMIT, retain);
    assert_eq!(client.transfer_bytes(), 0);
    for (width, height) in [(256, 64), (257, 64), (400, 200), (333, 177)] {
        let page = draw(&client, &path, 0, size(width, height)).unwrap();
        assert_eq!(page.pixels, whole(width, height), "{width}×{height}");
        assert_eq!(pixel(&page, width / 4, height * 3 / 4), RED_BGRA);
        // 確保されたページは、転送バッファーの大きさまで。
        assert_eq!(client.transfer_bytes(), retain);
    }
    // メモリー逼迫で手放し、補助プロセスも止める。次のページは起動し直して描く。
    client.trim();
    let start = Instant::now();
    while (client.transfer_bytes() != 0 || client.helper_rss() != 0)
        && start.elapsed() < REQUEST_TIMEOUT
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.transfer_bytes(), 0);
    assert_eq!(client.helper_rss(), 0);
    let small = draw(&client, &path, 0, size(20, 10)).unwrap();
    assert_eq!(small.pixels, whole(20, 10));
    assert_eq!(client.transfer_bytes(), 4096);
    // 保持の上限を下げても手放す（1ページの小さいバッファーで帯に分けて運ぶ）。
    client.set_transfer_limit(1000);
    let start = Instant::now();
    while client.transfer_bytes() != 0 && start.elapsed() < REQUEST_TIMEOUT {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.transfer_bytes(), 0);
    let banded = draw(&client, &path, 0, size(400, 200)).unwrap();
    assert_eq!(banded.pixels, whole(400, 200));
    assert_eq!(client.transfer_bytes(), 4096);
}

#[test]
fn slow_starts_leave_the_whole_time_limit_for_drawing() {
    // 準備完了まで1.5秒、書かせる要求に1秒掛かる補助プロセス。時間制限（2秒）を仕事の開始から
    // 数えると超えるが、最初の要求を送った時点から数えるので収まる。
    let launch = Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, LIAR_ROLE)
        .env(LIAR_DELAY_ENV, "1500,1000");
    let mut client = Client::with_locator(launch, LIMIT, TRANSFER, || {
        Some(PathBuf::from("/nonexistent/libpdfium.so"))
    });
    client.timeout = Duration::from_secs(2);
    let path = write("slow.pdf", b"%PDF-1.7");
    let start = Instant::now();
    let page = draw(&client, &path, 0, Mode::Base { limit: 1 << 30 }).unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(2400),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(page.pixels.dimensions(), (2, 2));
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

/// PDFの補助プロセスへ届く環境変数は、共通の表（`LD_LIBRARY_PATH`、診断の出力のときだけ
/// `NAGAME_PROFILE`・`RUST_BACKTRACE`）、フォントとfontconfigの設定・既定の言語（診断の出力のときだけ
/// `FC_DEBUG` も）だけ（PDFiumの場所とホームディレクトリーの候補は、起動のたびに明示的に付ける）。
#[test]
fn the_pdf_helper_gets_only_the_font_environment() {
    use crate::environment_tests::{expected, names, source};
    for profiling in [true, false] {
        let client = Client::new(
            launch().environment_for_tests(source(profiling)),
            LIMIT,
            TRANSFER,
        );
        assert_eq!(
            names(&client.launch),
            expected(
                &[
                    "FC_LANG",
                    "FONTCONFIG_FILE",
                    "FONTCONFIG_PATH",
                    "FONTCONFIG_SYSROOT",
                    "HOME",
                    "LANG",
                    "LC_ALL",
                    "LC_CTYPE",
                    "LD_LIBRARY_PATH",
                    "NAGAME_TEST_HELPER",
                    "XDG_CACHE_HOME",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_DIRS",
                    "XDG_DATA_HOME",
                ],
                &["FC_DEBUG", "NAGAME_PROFILE", "RUST_BACKTRACE"],
                profiling,
            ),
            "profiling: {profiling}"
        );
    }
}
