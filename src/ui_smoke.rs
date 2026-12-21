//! 実ウィンドウでのUI回帰テスト。`ui-smoke` featureでビルドしたときだけ含まれ、
//! 通常のビルドでは無効。
//! 環境変数 `NAGAME_UI_*` でシナリオを選ぶ。失敗はパニックとして終了コードに表れる。
use crate::{
    Command, Viewer,
    bindings::Shortcut,
    i18n::{Language, tr},
    settings::{BoundaryAction, Settings},
    settings_ui::Tab,
};
use gpui::*;
use std::time::Duration;

async fn wait_for_folder_image(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    directory: &std::path::Path,
    index: usize,
) {
    for _ in 0..200 {
        executor.timer(Duration::from_millis(10)).await;
        if handle
            .read_with(cx, |v, _| {
                v.album.directory == directory && v.album.index == index && !v.loading
            })
            .unwrap()
        {
            handle
                .read_with(cx, |v, _| {
                    assert!(v.error.is_none(), "{:?}", v.error);
                    assert!(v.image.is_some());
                    let filename = if (index == 0) != v.settings.reverse {
                        "01.png"
                    } else {
                        "03.png"
                    };
                    assert_eq!(v.album.entries[index].path.file_name().unwrap(), filename);
                })
                .unwrap();
            // 次の操作の前に、デコードした画像をウィンドウに描画させる。
            executor.timer(Duration::from_millis(100)).await;
            return;
        }
    }
    panic!("Timed out waiting for {directory:?}, image {index}");
}

/// 周期の描画が始まったことを、キーを送らずに確かめる（退行の検出）。`on_next_frame` の
/// コールバックは、GPUI 0.3.0ではプラットフォームのフレームの要求からだけ呼ばれる。X11では
/// 周期のタイマーとExposeの後の描画（どちらも窓の写像の通知を処理した後）、Waylandでは
/// configureの後のフレームからで、キーの配送の前の描画では呼ばれない。GPUI 0.2.2では起動の
/// 約1.7%で、写像の通知が処理されないまま周期の描画が始まらなかった。始まらないと、描画に頼る
/// 待ちが原因の分からない時間切れになる。
async fn frame_loop(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    let started = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = started.clone();
    handle
        .update(cx, |_, window, _| {
            window.on_next_frame(move |_, _| flag.set(true))
        })
        .unwrap();
    for _ in 0..400 {
        if started.get() {
            return;
        }
        executor.timer(Duration::from_millis(10)).await;
    }
    let compositor = handle.update(cx, |_, _, cx| cx.compositor_name()).unwrap();
    timed_out(
        handle,
        cx,
        executor,
        &format!(
            "the frame loop to start on {compositor} within 4 s (the window is not visible, or GPUI has not processed its map events)"
        ),
    )
    .await;
}

/// アプリ内でキー入力を発行する。デスクトップ全体には入力を送らない。
fn key(handle: WindowHandle<Viewer>, cx: &mut AsyncApp, value: &str) {
    let handle: AnyWindowHandle = handle.into();
    handle
        .update(cx, |_, window, cx| {
            window.dispatch_keystroke(
                Keystroke::parse_with_os(value, crate::bindings::KEY_OS).unwrap(),
                cx,
            );
        })
        .unwrap();
}

async fn wait_for_window_state(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    predicate: impl Fn(&Viewer, &Window) -> bool,
) {
    for _ in 0..300 {
        executor.timer(Duration::from_millis(10)).await;
        if handle
            .update(cx, |viewer, window, _| predicate(viewer, window))
            .unwrap()
        {
            executor.timer(Duration::from_millis(100)).await;
            return;
        }
    }
    panic!("Timed out waiting for window state");
}

/// 96×64で、フレームごとに色が変わるGIFを書く（30ms間隔）。
fn write_gif(path: &std::path::Path, frames: usize, offset: u8) {
    let mut encoder = image::codecs::gif::GifEncoder::new(std::fs::File::create(path).unwrap());
    for i in 0..frames {
        encoder
            .encode_frame(image::Frame::from_parts(
                image::RgbaImage::from_pixel(
                    96,
                    64,
                    image::Rgba([offset.wrapping_add(i as u8 * 9), 90, 200, 255]),
                ),
                0,
                0,
                image::Delay::from_numer_denom_ms(30, 1),
            ))
            .unwrap();
    }
}

/// 時間切れのときに、何が起きなかったかを切り分けるためのViewerの状態。
fn describe(v: &Viewer) -> String {
    format!(
        "frames={} last_frame_age={:?} loading={} image={} compare={} pending_compare={:?} generation={} compare_generation={} notice={:?} error={:?} path={:?} info_visible={} menu_open={} settings_open={} selector_open={} pressure_level={} still_helper={}MiB",
        v.frames,
        v.last_frame.elapsed(),
        v.loading,
        v.image.is_some(),
        v.compare.as_ref().map_or("none".into(), |session| format!(
            "(layout={:?} zoom={} fit={} threshold={} map=({}))",
            session.layout,
            session.view.zoom,
            session.view.fit,
            session.threshold,
            session.map.describe()
        )),
        v.pending_compare,
        v.generation,
        v.compare_generation
            .load(std::sync::atomic::Ordering::Relaxed),
        v.notice,
        v.error,
        v.album.entries.get(v.album.index).map(|entry| &entry.path),
        v.info_visible,
        v.active_menu.is_some(),
        v.settings_draft.is_some(),
        v.settings_selector.is_some(),
        v.pressure_level,
        v.helpers.still.helper_rss() / crate::memory::MIB,
    )
}

/// 待ちの時間切れ。状態を先に出して少し待ってから止まる（check_ui.pyが、窓があるうちにXの窓の
/// 状態を出す）。
async fn timed_out(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    what: &str,
) {
    let state = handle.read_with(cx, |v, _| describe(v)).unwrap();
    eprintln!("Timed out waiting for {what}: {state}");
    executor.timer(Duration::from_secs(3)).await;
    panic!("Timed out waiting for {what}: {state}");
}

/// 再描画を要求し、その後に描画が実際に行われるまで最大5秒待つ。`probes` はその描画で記録し直される
/// ので、返ったあとに読めば前のフレームの古い記録ではない。
async fn next_frame(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    let before = handle
        .update(cx, |v, window, cx| {
            cx.notify();
            window.refresh();
            v.frames
        })
        .unwrap();
    for _ in 0..500 {
        executor.timer(Duration::from_millis(10)).await;
        if handle.read_with(cx, |v, _| v.frames > before).unwrap() {
            return;
        }
    }
    timed_out(handle, cx, executor, "a frame to be drawn").await;
}

/// predicateが成り立つまで最大5秒待つ。whatはタイムアウト時のメッセージに使う。
async fn wait_for(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    what: &str,
    predicate: impl Fn(&Viewer) -> bool,
) {
    for _ in 0..500 {
        executor.timer(Duration::from_millis(10)).await;
        if handle.read_with(cx, |v, _| predicate(v)).unwrap() {
            return;
        }
    }
    timed_out(handle, cx, executor, what).await;
}

/// 画面に出ているフレームをdurationの間調べ、表示された異なるフレームの数を返す。
async fn shown_frames(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    duration: Duration,
) -> usize {
    let mut seen = std::collections::HashSet::new();
    let end = std::time::Instant::now() + duration;
    while std::time::Instant::now() < end {
        executor.timer(Duration::from_millis(10)).await;
        handle
            .read_with(cx, |v, _| {
                assert!(v.error.is_none(), "{:?}", v.error);
                let (_, image, frame) = v.player.as_ref().expect("animation player").current();
                seen.insert((image.id, frame));
            })
            .unwrap();
    }
    seen.len()
}

/// GIFの全フレーム保持・表示補間・逐次デコード・高速な画像送り・メモリー逼迫への対応を確かめる。
async fn animation_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::memory::{self, Budget};
    let root = std::env::temp_dir().join(format!("nagame-ui-animation-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    write_gif(&root.join("a.gif"), 24, 0);
    image::RgbaImage::from_pixel(96, 64, image::Rgba([20, 160, 40, 255]))
        .save(root.join("b.png"))
        .unwrap();
    write_gif(&root.join("c.gif"), 12, 100);
    let open = |cx: &mut AsyncApp, name: &str| {
        let path = root.join(name);
        handle.update(cx, |v, _, cx| v.open(path, cx)).unwrap();
    };

    open(cx, "a.gif");
    wait_for(handle, cx, executor, "resident animation", |v| {
        !v.loading && v.player.as_ref().is_some_and(|p| p.clip().is_some())
    })
    .await;
    let shown = shown_frames(handle, cx, executor, Duration::from_millis(700)).await;
    assert!(
        shown >= 8,
        "only {shown} frames were shown in 700 ms at 30 ms per frame"
    );
    handle
        .read_with(cx, |v, _| {
            let player = v.player.as_ref().unwrap();
            assert_eq!(player.frames(), Some(24));
            assert!(!player.streaming());
            assert!(v.ledger.held() >= 96 * 64 * 4 * 24);
        })
        .unwrap();
    eprintln!("PASS: resident GIF plays every frame from chunked images");

    handle
        .update(cx, |v, _, cx| {
            v.settings.enlarge_algorithm = crate::resample::Algorithm::Nearest;
            v.settings.shrink_algorithm = crate::resample::Algorithm::Nearest;
            v.view.fit = false;
            v.view.zoom = 3.;
            cx.notify();
        })
        .unwrap();
    wait_for(handle, cx, executor, "resampled animation", |v| {
        let chunks = v
            .player
            .as_ref()
            .and_then(|p| p.clip())
            .map(|c| c.images.len());
        chunks.is_some() && v.resampling.ready_images().count() == chunks.unwrap()
    })
    .await;
    handle
        .update(cx, |v, window, _| {
            let image = v.resampling.ready_image().unwrap();
            let expected = (96. * 3. * window.scale_factor()).round() as u32;
            assert_eq!(u32::from(image.size(0).width), expected);
            assert!(!v.resampling.fallback);
        })
        .unwrap();
    assert!(shown_frames(handle, cx, executor, Duration::from_millis(300)).await >= 4);
    eprintln!("PASS: nearest-neighbour resampling covers every chunk of a resident GIF");

    let frame = 96 * 64 * 4;
    memory::override_budget(Some(Budget {
        resident: frame * 4,
        ahead: frame * 6,
        ..Budget::from_total(0)
    }));
    key(handle, cx, "f5");
    wait_for(handle, cx, executor, "streaming animation", |v| {
        !v.loading && v.player.as_ref().is_some_and(|p| p.streaming())
    })
    .await;
    let mut most = 0;
    for _ in 0..3 {
        assert!(shown_frames(handle, cx, executor, Duration::from_millis(500)).await >= 6);
        handle
            .read_with(cx, |v, _| {
                let held: u64 = v.player.as_ref().unwrap().chunks().map(|c| c.bytes).sum();
                most = most.max(held);
                assert!(v.resampling.fallback, "streaming frames use GPU scaling");
            })
            .unwrap();
    }
    assert!(most <= frame * (6 + 1 + 16), "streaming held {most} bytes");
    eprintln!(
        "PASS: over-budget GIF streams across loops, releasing played chunks ({most} bytes held at most)"
    );

    for (budget, label) in [(None, "resident"), (Some(frame * 4), "streaming")] {
        memory::override_budget(budget.map(|resident| Budget {
            resident,
            ahead: frame * 6,
            ..Budget::from_total(0)
        }));
        open(cx, "a.gif");
        wait_for(handle, cx, executor, "album", |v| {
            !v.loading && v.album.entries.len() == 3
        })
        .await;
        let started = std::time::Instant::now();
        crate::pipeline::LOAD_TIMES.lock().unwrap().clear();
        for direction in ["right", "left"] {
            for _ in 0..120 {
                key(handle, cx, direction);
                executor.timer(Duration::from_millis(8)).await;
            }
        }
        wait_for(handle, cx, executor, "settled navigation", |v| {
            !v.loading && v.image.is_some()
        })
        .await;
        executor.timer(Duration::from_millis(300)).await;
        handle
            .read_with(cx, |v, _| assert!(v.error.is_none(), "{:?}", v.error))
            .unwrap();
        eprintln!("PASS: {label}: 240 navigation events across GIF and PNG with chunk retirement");
        let loads = load_summary();
        eprintln!(
            "TIME: {label}: 240 navigation events across GIF and PNG in {:?}; {loads}",
            started.elapsed()
        );
    }

    // 全フレームを保持できる（24フレームが収まる）が、先読みの上限より大きいため、
    // 逼迫の段階2で逐次デコードへ移る。
    memory::override_budget(Some(Budget {
        ahead: frame * 6,
        ..Budget::from_total(0)
    }));
    open(cx, "a.gif");
    wait_for(handle, cx, executor, "resident animation", |v| {
        !v.loading && v.player.as_ref().is_some_and(|p| p.clip().is_some())
    })
    .await;
    // 開き直して、全フレームのClipをキャッシュにも入れる。
    key(handle, cx, "f5");
    wait_for(handle, cx, executor, "cached resident animation", |v| {
        !v.loading && v.player.as_ref().is_some_and(|p| p.clip().is_some())
    })
    .await;
    let clip_bytes = frame * 24;
    assert!(handle.read_with(cx, |v, _| v.ledger.held()).unwrap() >= clip_bytes);
    memory::signal_pressure();
    executor.timer(Duration::from_millis(50)).await;
    memory::signal_pressure();
    wait_for(handle, cx, executor, "pressure response", |v| {
        v.pressure_level == 2 && v.player.as_ref().is_some_and(|p| p.streaming())
    })
    .await;
    // キャッシュもClipを手放すので、GIFのフレームが実際に解放される。
    wait_for(handle, cx, executor, "released clip", |v| {
        v.ledger.held() < clip_bytes
    })
    .await;
    assert!(shown_frames(handle, cx, executor, Duration::from_millis(500)).await >= 6);
    handle
        .read_with(cx, |v, _| {
            assert_eq!(v.notice.as_deref(), Some(tr!("memory-reduced").as_str()));
            assert!(v.resampling.ready_images().next().is_none());
            assert!(v.resampling.fallback);
        })
        .unwrap();
    eprintln!(
        "PASS: memory pressure trims caches, drops resampling and streams the resident GIF ({} of {clip_bytes} bytes held)",
        handle.read_with(cx, |v, _| v.ledger.held()).unwrap()
    );
    memory::override_budget(None);
    animation_fault_check(handle, cx, executor, &root).await;
    std::fs::remove_dir_all(root).unwrap();
}

/// アニメーションの補助プロセスの異常終了（`fault-injection`。GIFの終わりの後に置いた目印）。
/// 01は、持っているデコーダーで位置1を続きから引くときに1回だけ落ちる（起動し直した補助プロセスは
/// 先頭から読み飛ばすので落ちない）。再生は位置1から戻り、全フレームを保持する。02は、位置1以降を
/// 引くたびに落ちる。先頭のフレームは表示し、2回目の異常終了でそのGIFのエラーになる。03（PNG）は
/// 表示できる。
async fn animation_fault_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    root: &std::path::Path,
) {
    let faults = root.join("faults");
    std::fs::create_dir_all(&faults).unwrap();
    for (name, marker) in [
        ("01.gif", &b"NAGAME-FAULT-INJECTION-ONCE"[..]),
        ("02.gif", &b"NAGAME-FAULT-INJECTION"[..]),
    ] {
        let path = faults.join(name);
        write_gif(&path, 24, 0);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(marker);
        std::fs::write(&path, bytes).unwrap();
    }
    image::RgbaImage::from_pixel(96, 64, image::Rgba([20, 160, 40, 255]))
        .save(faults.join("03.png"))
        .unwrap();
    let shown = |name: &'static str| {
        move |v: &Viewer| {
            !v.loading
                && v.album
                    .current_path()
                    .is_some_and(|path| path.ends_with(name))
        }
    };
    let path = faults.join("01.gif");
    handle.update(cx, |v, _, cx| v.open(path, cx)).unwrap();
    wait_for(handle, cx, executor, "the GIF that recovers", |v| {
        shown("01.gif")(v) && v.player.as_ref().is_some_and(|p| p.clip().is_some())
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert_eq!(v.player.as_ref().unwrap().frames(), Some(24));
        })
        .unwrap();
    // 全フレームを保持したら復号スレッドは終わり、使うものがなくなった補助プロセスは手放す。
    wait_for(handle, cx, executor, "the animation helper released", |v| {
        v.helpers.animation.helper_rss() == 0
    })
    .await;
    assert!(shown_frames(handle, cx, executor, Duration::from_millis(500)).await >= 8);
    eprintln!("PASS: a crash of the animation helper while playing recovers at the same position");
    key(handle, cx, "right");
    wait_for(handle, cx, executor, "the GIF that keeps crashing", |v| {
        shown("02.gif")(v) && v.error.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert_eq!(
                v.error.as_deref(),
                Some(crate::failure::message(nagame_codec::Failure::Crashed).as_str())
            );
            assert!(v.image.is_some(), "the first frame stays shown");
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(
        handle,
        cx,
        executor,
        "the image after the crashing GIF",
        |v| shown("03.png")(v) && v.image.is_some(),
    )
    .await;
    wait_for(
        handle,
        cx,
        executor,
        "no animation helper for the PNG",
        |v| v.helpers.animation.helper_rss() == 0,
    )
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert!(v.player.is_none());
        })
        .unwrap();
    eprintln!(
        "PASS: a GIF whose animation helper keeps crashing fails alone and the next image is shown"
    );
}

/// 静止画の補助プロセス。フォルダーの01〜06は、正常・壊れた画像・展開上限を超える画像・補助プロセスを
/// 異常終了させる画像（`fault-injection`）・正常・正常の順。失敗はその画像のエラーだけで、次の画像は
/// 表示できること、情報画面が補助プロセスの調べた形式と寸法を出すこと、転送バッファーを台帳に
/// 数えること、メモリー逼迫で補助プロセスを止めて次の画像で起動し直すことを確かめる。
async fn still_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::memory::{self, Budget};
    let helpers = handle.read_with(cx, |v, _| v.helpers.clone()).unwrap();
    let still = &helpers.still;
    // 展開上限を1 MiBにする（03の800×800は2.4 MiB。正常な画像は64×64）。
    memory::override_budget(Some(Budget {
        still: memory::MIB,
        ..Budget::from_total(0)
    }));
    let shown = |name: &'static str| {
        move |v: &Viewer| {
            !v.loading
                && v.album
                    .current_path()
                    .is_some_and(|path| path.ends_with(name))
        }
    };
    let failed = |v: &Viewer, expected: String| {
        assert!(v.image.is_none());
        assert_eq!(v.error.as_deref(), Some(expected.as_str()));
    };
    // 起動時に開いた01。上書きした予算を反映してから（転送バッファーの大きさが下がり、補助
    // プロセスを止める）、再読み込みで読み直す。
    handle.update(cx, |v, _, _| v.publish_live()).unwrap();
    key(handle, cx, "f5");
    wait_for(handle, cx, executor, "the first image", shown("01.png")).await;
    handle
        .update(cx, |v, _, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert!(v.image.is_some());
            assert_eq!(
                v.source,
                Some(crate::pipeline::Source {
                    format: "PNG".into(),
                    size: [64, 48],
                })
            );
            assert!(still.helper_rss() > 0);
            v.publish_live();
            let transfer = still.transfer_bytes();
            assert!(transfer > 0 && transfer <= v.budget.transfer);
            assert_eq!(v.ledger.other(), transfer);
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(handle, cx, executor, "the broken image", shown("02.png")).await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.image.is_none());
            let error = v.error.as_deref().unwrap();
            assert!(
                error.starts_with(&crate::failure::message(nagame_codec::Failure::Corrupt(
                    None
                ))),
                "{error}"
            );
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(
        handle,
        cx,
        executor,
        "the image over the limit",
        shown("03.png"),
    )
    .await;
    handle
        .read_with(cx, |v, _| {
            failed(
                v,
                crate::failure::message(nagame_codec::Failure::Limit(memory::MIB)),
            )
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(handle, cx, executor, "the crashing image", shown("04.png")).await;
    handle
        .read_with(cx, |v, _| {
            failed(v, crate::failure::message(nagame_codec::Failure::Crashed))
        })
        .unwrap();
    // 再読み込みは記録を消して試し直す（また異常終了する）。
    key(handle, cx, "f5");
    wait_for(
        handle,
        cx,
        executor,
        "the reloaded crashing image",
        shown("04.png"),
    )
    .await;
    handle
        .read_with(cx, |v, _| {
            failed(v, crate::failure::message(nagame_codec::Failure::Crashed))
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(
        handle,
        cx,
        executor,
        "the image after the crash",
        shown("05.png"),
    )
    .await;
    handle
        .update(cx, |v, window, cx| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert!(v.image.is_some());
            v.command(Command::Info, window, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "the image information", |v| {
        v.info_text
            .as_deref()
            .is_some_and(|text| text.contains("PNG") && text.contains("64"))
    })
    .await;
    handle
        .update(cx, |v, window, cx| v.command(Command::Info, window, cx))
        .unwrap();
    eprintln!(
        "PASS: broken, over-limit and crashing images fail alone and the next image is shown"
    );
    // 逼迫の段階1で転送バッファーを手放し、補助プロセスも止める。次の画像で起動し直す。
    memory::signal_pressure();
    wait_for(handle, cx, executor, "the stopped still helper", |v| {
        v.pressure_level == 1 && still.transfer_bytes() == 0 && still.helper_rss() == 0
    })
    .await;
    key(handle, cx, "right");
    wait_for(
        handle,
        cx,
        executor,
        "the image from the restarted helper",
        |v| shown("06.png")(v) && v.image.is_some(),
    )
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
        })
        .unwrap();
    assert!(still.transfer_bytes() > 0);
    eprintln!(
        "PASS: still helper {} MiB, transfer {} MiB; memory pressure stops the still helper and the next image restarts it",
        still.helper_rss() / memory::MIB,
        still.transfer_bytes() / memory::MIB
    );
    // 拡張子のない画像は、補助プロセスが中身を見分けて一覧に載せる（中身が画像でない `notes` は
    // 載らない）。形式名も中身から決まる。
    handle
        .read_with(cx, |v, _| {
            let names: Vec<_> = v
                .album
                .entries
                .iter()
                .map(|entry| entry.path.file_name().unwrap().to_string_lossy())
                .collect();
            assert_eq!(
                names,
                [
                    "01.png", "02.png", "03.png", "04.png", "05.png", "06.png", "07"
                ]
            );
        })
        .unwrap();
    key(handle, cx, "right");
    wait_for(handle, cx, executor, "the extensionless image", |v| {
        shown("07")(v) && v.image.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert_eq!(
                v.source,
                Some(crate::pipeline::Source {
                    format: "PNG".into(),
                    size: [40, 30],
                })
            );
        })
        .unwrap();
    // 拡張子のない画像は組にしないので、比較を始めようとしても相方を選ばせずに通知する。
    key(handle, cx, "c");
    handle
        .read_with(cx, |v, _| {
            assert!(v.compare.is_none());
            assert_eq!(
                v.notice,
                Some(tr!("compare-extensionless", filename = "07"))
            );
        })
        .unwrap();
    eprintln!(
        "PASS: an extensionless image is listed and shown by its contents, and is not compared"
    );
    memory::override_budget(None);
}

/// GPUのテクスチャの上限。`NAGAME_UI_TEXTURE_LIMIT=64` で起動し、上限を超える画像（200×120）を、
/// 上限に収めて縮めた画像（64×38）で描くこと（元の画像を描かない。倍率を変えても作り直さない）を
/// 確かめる。続けてNagameの判定を外し、実際のGPUの上限を超える画像をGPUIに描かせて、異常終了
/// せずにステータスバーに文言が出ることと、描かなくなれば消えることを確かめる。
async fn texture_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::{gpu_limit, i18n};
    use std::sync::Arc;
    let side = handle.read_with(cx, |v, _| v.texture_side).unwrap();
    assert_eq!(side, 64, "NAGAME_UI_TEXTURE_LIMIT");
    wait_for(handle, cx, executor, "the reduced image", |v| {
        !v.loading && v.image.is_some() && v.resampling.ready_id().is_some()
    })
    .await;
    let reduced = handle
        .read_with(cx, |v, _| v.resampling.ready_id().unwrap())
        .unwrap();
    // 表示の倍率（物理の画素で元の画像の何倍か）を決める。パンは画面の中央からのずれ（大きい値は
    // 端へ寄せる）。
    let show = |cx: &mut AsyncApp, scale: f32, pan: [f32; 2]| {
        handle
            .update(cx, |v, window, cx| {
                v.view.fit = false;
                v.view.zoom = scale / window.scale_factor();
                v.view.pan = pan;
                cx.notify();
            })
            .unwrap();
    };
    let drawn = |v: &Viewer| v.unshown.drawn.borrow().clone();
    // 縮めた画像（64×38）以下の大きさで表示するときは、どの倍率でも同じ縮めた画像（作り直さない）
    // だけを描き、小片は作らない。
    for scale in [0.3, 0.25, 0.31] {
        show(cx, scale, [0., 0.]);
        next_frame(handle, cx, executor).await;
        next_frame(handle, cx, executor).await;
        handle
            .read_with(cx, |v, _| {
                assert_eq!(v.resampling.reduced, Some(64), "{scale}");
                assert_eq!(v.resampling.ready_id(), Some(reduced), "{scale}");
                assert!(!v.resampling.pending(), "{scale}");
                assert_eq!(drawn(v), [reduced], "{scale}");
                assert!(!v.tiles.active(), "{scale}");
                assert_ne!(v.image.as_ref().unwrap().id, reduced);
                let size = v.resampling.ready_image().unwrap().size(0);
                let size = [u32::from(size.width), u32::from(size.height)];
                assert_eq!(size, [64, 38], "{scale}");
                assert!(v.unshown_shown.is_none(), "{scale}");
                assert!(v.unshown.get().is_none(), "{scale}");
            })
            .unwrap();
    }
    eprintln!(
        "PASS: images larger than the GPU texture limit are drawn reduced to fit, once for any small zoom"
    );
    // 縮めた画像より大きく表示するときは、元の画像の小片（中身62画素の4×2枚。重なりを含めて
    // 64以下）で描く。等倍では全部が見える。縮めた画像は保ったまま（縮めて表示するときに使う）。
    show(cx, 1., [0., 0.]);
    wait_for(handle, cx, executor, "all tiles at 100%", |v| {
        let tiles = v.tiles.ready_ids();
        let mut shown = drawn(v);
        shown.sort();
        let mut ids: Vec<_> = tiles.values().copied().collect();
        ids.sort();
        tiles.len() == 8 && shown == ids && v.tiles.shown()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            for image in v.tiles.ready_images() {
                let size = image.size(0);
                assert!(u32::from(size.width) <= 64 && u32::from(size.height) <= 64);
            }
            assert_eq!(v.resampling.ready_id(), Some(reduced));
            assert!(v.unshown_shown.is_none() && v.unshown.get().is_none());
        })
        .unwrap();
    eprintln!("PASS: at 100% the image is drawn from tiles of the original pixels");
    // 物理の画素で32倍に拡大して角へ寄せると、見える小片だけを描く。窓の大きさによらないよう、
    // 寄せた角の小片を描き、反対の角の小片を描かず、描いたのは小片だけで全部ではないことを確かめる
    // （3,840×2,160の画面いっぱいの窓でも、見えるのは元の画像の120×68画素まで）。
    for (pan, near, far) in [([1e6, 1e6], [0, 0], [3, 1]), ([-1e6, -1e6], [3, 1], [0, 0])] {
        show(cx, 32., pan);
        wait_for(handle, cx, executor, "the visible tiles at 32x", move |v| {
            let tiles = v.tiles.ready_ids();
            let shown = drawn(v);
            let ids: std::collections::HashSet<_> = tiles.values().copied().collect();
            tiles.get(&near).is_some_and(|id| shown.contains(id))
                && tiles.get(&far).is_none_or(|id| !shown.contains(id))
                && !shown.is_empty()
                && shown.len() < 8
                && shown.iter().all(|id| ids.contains(id))
        })
        .await;
    }
    eprintln!("PASS: zoomed in, only the visible tiles are drawn and panning changes them");
    // 縮めた画像以下の大きさへ戻すと、小片を手放して縮めた画像を描く。
    let tile_ids: Vec<_> = handle
        .read_with(cx, |v, _| v.tiles.ready_ids().into_values().collect())
        .unwrap();
    show(cx, 0.25, [0., 0.]);
    wait_for(handle, cx, executor, "the reduced image again", move |v| {
        !v.tiles.active() && drawn(v) == [reduced]
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            let live = v.live_ids();
            assert!(tile_ids.iter().all(|id| !live.contains(id)));
        })
        .unwrap();
    eprintln!("PASS: zooming out releases the tiles and draws the reduced image");

    // 実際の上限を超える画像。Nagameの判定を外し（縮めない）、GPUIに描かせる。
    let real = handle
        .read_with(cx, |v, _| v.gpu_texture_side)
        .unwrap()
        .unwrap_or(gpu_limit::UNKNOWN);
    let width = real + 1;
    let previous = handle
        .update(cx, |v, _, cx| {
            v.texture_side = u32::MAX;
            let pixels = image::RgbaImage::from_pixel(width, 1, image::Rgba([40, 40, 200, 255]));
            let large = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
            let previous = v.image.replace(large);
            v.dimensions = [width as f32, 1.];
            cx.notify();
            previous
        })
        .unwrap();
    let expected = i18n::image_unshown([width, 1]);
    wait_for(
        handle,
        cx,
        executor,
        "the status for an image the GPU cannot draw",
        move |v| {
            v.unshown_shown
                .is_some_and(|failure| i18n::image_unshown(failure.size) == expected)
        },
    )
    .await;
    // 描き続けて失敗する間は出し続ける。
    next_frame(handle, cx, executor).await;
    next_frame(handle, cx, executor).await;
    assert!(
        handle
            .read_with(cx, |v, _| v.unshown_shown.is_some())
            .unwrap()
    );
    eprintln!(
        "PASS: an image larger than the real GPU texture limit ({real}) is reported instead of vanishing"
    );
    // 描ける画像へ戻すと、文言は消える。
    handle
        .update(cx, |v, _, cx| {
            v.texture_side = 64;
            v.image = previous;
            v.dimensions = [200., 120.];
            cx.notify();
        })
        .unwrap();
    wait_for(
        handle,
        cx,
        executor,
        "the status to drop the failure",
        |v| v.unshown_shown.is_none() && v.unshown.get().is_none(),
    )
    .await;
    eprintln!("PASS: the failure leaves the status bar once the image is no longer drawn");
}

/// 記録したキャッシュにない読み込み（`pipeline::LOAD_TIMES`）の、表示する画像と先読みそれぞれの
/// 件数・中央値・95パーセンタイル。記録は空にする。
fn load_summary() -> String {
    let times = std::mem::take(&mut *crate::pipeline::LOAD_TIMES.lock().unwrap());
    let summary = |prefetch: bool| {
        let mut times: Vec<_> = times
            .iter()
            .filter(|(_, kind)| *kind == prefetch)
            .map(|(time, _)| *time)
            .collect();
        times.sort();
        let at = |fraction: f64| {
            times
                .get(((times.len() as f64 * fraction).ceil() as usize).saturating_sub(1))
                .map_or(0., |time| time.as_secs_f64() * 1000.)
        };
        format!(
            "{} (median {:.2} ms, p95 {:.2} ms)",
            times.len(),
            at(0.5),
            at(0.95)
        )
    };
    format!(
        "uncached loads: shown {}, prefetched {}",
        summary(false),
        summary(true)
    )
}

/// 現在のRSS（MiB）。
fn rss_mib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .map_or(0, |kib| kib / 1024)
}

/// プロセスのCPU時間（ユーザー＋システム）を秒で返す。クロック刻みは100Hzとみなす。
fn cpu_seconds() -> f64 {
    std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
            Some(
                (fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?)
                    / 100.,
            )
        })
        .unwrap_or(0.)
}

/// パスを順に開き、RSS・CPU・台帳の保持量・アニメーションの状態を1秒ごとに報告する。
/// `NAGAME_UI_MEMORY_PROFILE=path[:path...][@秒数]`（既定は6秒）。`pressure` を並べると、
/// その位置でメモリー逼迫を通知する。
async fn memory_profile(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
    spec: &str,
) {
    let (paths, seconds) = spec
        .rsplit_once('@')
        .map_or((spec, 6), |(p, s)| (p, s.parse().unwrap()));
    eprintln!("PROFILE: start rss {} MiB", rss_mib());
    for path in paths.split(':') {
        let path = std::path::PathBuf::from(path);
        if path.as_os_str() == "pressure" {
            // 表示中の画像はそのままにして、逼迫への対応でどれだけ解放されるかを報告する。
            crate::memory::signal_pressure();
            executor.timer(Duration::from_millis(100)).await;
            crate::memory::signal_pressure();
        } else {
            handle
                .update(cx, |v, _, cx| v.open(path.clone(), cx))
                .unwrap();
        }
        let mut peak = 0;
        let mut cpu = cpu_seconds();
        for tick in 0..seconds * 4 {
            executor.timer(Duration::from_millis(250)).await;
            peak = peak.max(rss_mib());
            if tick % 4 == 3 {
                handle
                    .read_with(cx, |v, _| {
                        let mode = match &v.player {
                            Some(p) if p.streaming() => "streaming",
                            Some(p) if p.clip().is_some() => "resident",
                            Some(_) => "decoding",
                            None => "still",
                        };
                        eprintln!(
                            "PROFILE: {} t={}s rss {} MiB (peak {peak}) cpu {:.0}% held {} MiB budget {} MiB {mode} error={:?}",
                            path.file_name().unwrap().to_string_lossy(),
                            (tick + 1) / 4,
                            rss_mib(),
                            (cpu_seconds() - std::mem::replace(&mut cpu, cpu_seconds())) * 100.,
                            v.ledger.held() / crate::memory::MIB,
                            v.budget.total / crate::memory::MIB,
                            v.error,
                        );
                    })
                    .unwrap();
            }
        }
    }
}

/// 比較モード。合成した組（基準・現在・差分画像）のうち現在を開いた状態から始める。
async fn compare_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::compare::Layout;
    use std::sync::atomic::Ordering;
    // 目視用の停止点。NAGAME_UI_COMPARE_SNAPSHOTがあれば、名前を出して数秒止まる。
    let snapshot = async |name: &str| {
        if std::env::var_os("NAGAME_UI_COMPARE_SNAPSHOT").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            eprintln!("SNAPSHOT: {name}");
            executor.timer(Duration::from_secs(3)).await;
        }
    };
    let state = |cx: &mut AsyncApp| {
        handle
            .read_with(cx, |v, _| {
                let session = v.compare.as_ref().expect("comparing");
                (
                    session.layout,
                    session.shown,
                    session.split,
                    session.opacity,
                    v.album.index,
                    session.threshold,
                )
            })
            .unwrap()
    };
    wait_for(handle, cx, executor, "the current image", |v| {
        v.image.is_some() && !v.loading
    })
    .await;
    let (path, index, original) = handle
        .read_with(cx, |v, _| {
            (
                v.album.current_path().unwrap().to_path_buf(),
                v.album.index,
                v.settings.clone(),
            )
        })
        .unwrap();
    assert!(path.ends_with("shot-actual.png") && index > 0, "{path:?}");
    key(handle, cx, "c");
    wait_for(handle, cx, executor, "the comparison", |v| {
        v.compare.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            let session = v.compare.as_ref().unwrap();
            assert!(v.image.is_none() && !v.loading && v.error.is_none());
            assert_eq!(session.members.len(), 3);
            assert!(session.pair.baseline.ends_with("shot-expected.png"));
            assert!(session.pair.current.ends_with("shot-actual.png"));
            // 10×6の矩形と、離れた1画素。
            assert_eq!(session.field.differing(0), 61);
            assert_eq!(session.layout, Layout::SideBySide);
            assert_eq!(v.album.current_path(), Some(path.as_path()));
        })
        .unwrap();
    // Tabで表示方法が一巡し、Shift+Tabで戻る。
    let mut seen = Vec::new();
    for _ in 0..Layout::ALL.len() {
        key(handle, cx, "tab");
        seen.push(state(cx).0);
    }
    assert_eq!(seen.last(), Some(&Layout::SideBySide));
    assert!(Layout::ALL.iter().all(|layout| seen.contains(layout)));
    key(handle, cx, "shift-tab");
    assert_eq!(state(cx).0, Layout::Toggle);
    // 前へ・次へは表示方法ごとの調整になり、アルバムの位置を変えない。
    for layout in Layout::ALL {
        while state(cx).0 != *layout {
            key(handle, cx, "tab");
        }
        let before = state(cx);
        key(handle, cx, "right");
        let after = state(cx);
        assert_eq!(after.4, index, "{layout:?} moved in the album");
        let changed = (
            before.1 != after.1,
            before.2 != after.2,
            before.3 != after.3,
            before.5 != after.5,
        );
        let expected = match layout {
            Layout::Toggle => (true, false, false, false),
            Layout::SideBySide => (false, false, false, false),
            Layout::Swipe => (false, true, false, false),
            Layout::Overlay => (false, false, true, false),
            Layout::Difference => (false, false, false, true),
        };
        assert_eq!(changed, expected, "{layout:?}");
        executor.timer(Duration::from_millis(100)).await;
        snapshot(&format!("compare {layout:?}")).await;
    }
    eprintln!("PASS: comparison entry, layout cycling and per-layout adjustment");
    // 差分マップ（しきい値5）を、枠（200×120）の半分の物理画素（100×60）で表示する。表示解像度で
    // 作った画像にも、矩形と離れた1画素の差が不透明な画素として残り、枠はその2つを別々に囲む。
    assert_eq!(state(cx).0, Layout::Difference);
    assert_eq!(state(cx).5, 5);
    key(handle, cx, "-");
    handle
        .update(cx, |v, window, cx| {
            let session = v.compare.as_mut().unwrap();
            assert!(!session.view.fit, "zooming out acts on the shared view");
            session.view.zoom = 0.5 / window.scale_factor();
            cx.notify();
        })
        .unwrap();
    wait_for(handle, cx, executor, "the reduced difference map", |v| {
        let session = v.compare.as_ref().unwrap();
        session.map.image().is_some_and(|image| {
            [image.size(0).width, image.size(0).height].map(u32::from) == [100, 60]
        }) && session.map.regions().is_some()
    })
    .await;
    handle
        .update(cx, |v, window, _| {
            let session = v.compare.as_ref().unwrap();
            let pixels = session.map.image().unwrap().as_bytes(0).unwrap();
            // 100×60の画像の画素の不透明度。元の画素(x, y)は(x/2, y/2)に入る。
            let alpha = |x: usize, y: usize| pixels[(y * 100 + x) * 4 + 3];
            assert_eq!(
                alpha(75, 45),
                255,
                "the isolated pixel (150, 90) survives the reduction"
            );
            assert_eq!(
                alpha(12, 16),
                255,
                "the rectangle (20〜29, 30〜35) survives the reduction"
            );
            assert_eq!(alpha(50, 30), 0, "matching pixels stay transparent");
            assert_eq!(
                session.map.regions(),
                Some(Some(&[[20, 30, 10, 6], [150, 90, 1, 1]][..]))
            );
            // ステータスバーは読み取り値だけを出す。しきい値（0.02）は比較バーに出し、最大差は
            // 独立した項目として出す。
            let status = v.compare_status(v.area(window)).unwrap();
            let max = crate::i18n::magnitude_fraction(session.field.max());
            assert!(
                !status.contains("0.02") && status.contains(&max),
                "{status}"
            );
            assert!(!status.contains(&crate::compare::Layout::Difference.label()));
        })
        .unwrap();
    snapshot("compare Difference reduced").await;
    eprintln!("PASS: difference map keeps single pixels when reduced and outlines both changes");
    // 全メンバーを補間し、結果を台帳に載せる。逼迫の段階2で捨てる。
    handle
        .update(cx, |v, _, cx| {
            v.settings.enlarge_algorithm = crate::resample::Algorithm::Nearest;
            v.settings.shrink_algorithm = crate::resample::Algorithm::Nearest;
            cx.notify();
        })
        .unwrap();
    key(handle, cx, "1");
    key(handle, cx, "+");
    // 差分マップは原寸（Fieldの寸法）で作り直し、拡大は常に最近傍で補間する。
    let held = |v: &Viewer, state: &crate::resample::State| {
        state.ready_images().count() == 1
            && state
                .ready_images()
                .all(|image| v.ledger.holds(crate::memory::Holder::Viewer, image.id))
    };
    wait_for(handle, cx, executor, "resampled members", |v| {
        let session = v.compare.as_ref().unwrap();
        session
            .members
            .iter()
            .all(|member| held(v, &member.resampling))
            && held(v, &session.map.resampling)
            && session.map.image().is_some_and(|image| {
                u32::from(image.size(0).width) == 200
                    && v.ledger.holds(crate::memory::Holder::Viewer, image.id)
            })
    })
    .await;
    snapshot("compare zoomed").await;
    // 差分マップの拡大は、ほかの表示方法へ移ると手放し（台帳からも外す）、戻ると作り直す。
    let enlarged = handle
        .read_with(cx, |v, _| {
            let session = v.compare.as_ref().unwrap();
            session.map.resampling.ready_images().next().unwrap().id
        })
        .unwrap();
    key(handle, cx, "tab");
    wait_for(handle, cx, executor, "the released enlargement", |v| {
        let session = v.compare.as_ref().unwrap();
        session.layout != Layout::Difference
            && session.map.resampling.ready_images().next().is_none()
            && !v.ledger.holds(crate::memory::Holder::Viewer, enlarged)
            && session
                .members
                .iter()
                .all(|member| held(v, &member.resampling))
    })
    .await;
    key(handle, cx, "shift-tab");
    wait_for(handle, cx, executor, "the enlargement again", |v| {
        let session = v.compare.as_ref().unwrap();
        session.layout == Layout::Difference && held(v, &session.map.resampling)
    })
    .await;
    crate::memory::signal_pressure();
    executor.timer(Duration::from_millis(100)).await;
    crate::memory::signal_pressure();
    wait_for(handle, cx, executor, "dropped resampling", |v| {
        v.pressure_level >= 2
            && v.compare
                .as_ref()
                .unwrap()
                .members
                .iter()
                .all(|member| member.resampling.ready_images().next().is_none())
            && v.compare
                .as_ref()
                .unwrap()
                .map
                .resampling
                .ready_images()
                .next()
                .is_none()
    })
    .await;
    // F5は組を読み直し、表示方法と調整値を引き継ぐ。
    let before = state(cx);
    let first = |v: &Viewer| v.compare.as_ref().unwrap().members[0].image.id;
    let old = handle.read_with(cx, |v, _| first(v)).unwrap();
    key(handle, cx, "f5");
    wait_for(handle, cx, executor, "the reloaded set", |v| {
        first(v) != old
    })
    .await;
    assert_eq!(state(cx), before);
    // 読み直した組の不一致度から、差分マップを作り直す。
    wait_for(handle, cx, executor, "the reloaded difference map", |v| {
        v.compare.as_ref().unwrap().map.image().is_some()
    })
    .await;
    // 読み直しを待つ間は、Tabや→を押しても「読み込み中」の通知を残す。比較中の設定の保存
    // （ここでは並べ替えの反転）は、読み直しを取り消さず、通常側の画像を読まない。
    let old = handle.read_with(cx, |v, _| first(v)).unwrap();
    key(handle, cx, "f5");
    key(handle, cx, "tab");
    key(handle, cx, "right");
    handle
        .update(cx, |v, window, cx| {
            assert!(v.compare_pending());
            assert_eq!(v.notice, Some(tr!("compare-loading")));
            let mut settings = original.clone();
            settings.reverse = !settings.reverse;
            v.settings_draft = Some(settings);
            v.command(Command::SaveSettings, window, cx);
            assert_eq!(v.notice, Some(tr!("compare-loading")));
        })
        .unwrap();
    wait_for(
        handle,
        cx,
        executor,
        "the reload while saving the settings",
        |v| v.compare.as_ref().is_some_and(|_| first(v) != old) && !v.loading,
    )
    .await;
    handle
        .read_with(cx, |v, _| {
            assert_ne!(v.settings.reverse, original.reverse);
            assert!(v.image.is_none() && v.player.is_none() && !v.compare_pending());
            assert!(
                v.notice.is_none() && v.error.is_none() && v.settings_error.is_none(),
                "{:?} {:?} {:?}",
                v.notice,
                v.error,
                v.settings_error
            );
            assert_eq!(v.album.current_path(), Some(path.as_path()));
        })
        .unwrap();
    // 後のシナリオも同じ設定ファイルを使うので、元の設定を保存し直す。
    handle
        .update(cx, |v, window, cx| {
            v.settings_draft = Some(original.clone());
            v.command(Command::SaveSettings, window, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "the restored settings", |v| {
        !v.loading && v.settings.reverse == original.reverse
    })
    .await;
    handle
        .read_with(cx, |v, _| assert!(v.compare.is_some() && v.image.is_none()))
        .unwrap();
    eprintln!("PASS: comparison resampling, memory pressure, reload and saving the settings");
    // GPUのテクスチャの上限を64にすると、等倍のメンバーは元の画像の小片（4×2枚）で描く。描く小片は
    // 表示方法の切り抜きに従う（重ねるは2枚、差分は下地の現在の画像だけ、スワイプは境界の両側）。
    let real_side = handle.read_with(cx, |v, _| v.texture_side).unwrap();
    let set_layout = |cx: &mut AsyncApp, layout: Layout| {
        handle
            .update(cx, |v, window, cx| {
                v.texture_side = 64;
                v.pressure_level = 0;
                let session = v.compare.as_mut().unwrap();
                session.layout = layout;
                session.split = 0.5;
                session.view.fit = false;
                session.view.zoom = 1. / window.scale_factor();
                session.view.pan = [0., 0.];
                cx.notify();
            })
            .unwrap();
    };
    // メンバーごとの小片（位置→画像）と、このフレームで描いた画像。
    let tiles_of = |v: &Viewer| -> Vec<std::collections::HashMap<[u32; 2], ImageId>> {
        let session = v.compare.as_ref().unwrap();
        session
            .members
            .iter()
            .map(|member| member.tiles.ready_ids())
            .collect()
    };
    let drawn_tiles = |v: &Viewer| -> std::collections::HashSet<ImageId> {
        v.unshown.drawn.borrow().iter().copied().collect()
    };
    let all = |tiles: &std::collections::HashMap<[u32; 2], ImageId>| tiles.len() == 8;
    set_layout(cx, Layout::SideBySide);
    wait_for(handle, cx, executor, "tiled members side by side", |v| {
        let tiles = tiles_of(v);
        let drawn = drawn_tiles(v);
        tiles.iter().all(all)
            && tiles
                .iter()
                .all(|t| t.values().all(|id| drawn.contains(id)))
            && v.compare.as_ref().unwrap().tiled()
    })
    .await;
    set_layout(cx, Layout::Overlay);
    wait_for(handle, cx, executor, "tiled members overlaid", |v| {
        let tiles = tiles_of(v);
        let drawn = drawn_tiles(v);
        tiles[..2]
            .iter()
            .all(|t| all(t) && t.values().all(|id| drawn.contains(id)))
            && tiles[2].values().all(|id| !drawn.contains(id))
    })
    .await;
    set_layout(cx, Layout::Difference);
    wait_for(
        handle,
        cx,
        executor,
        "the tiled backdrop of the difference",
        |v| {
            let tiles = tiles_of(v);
            let drawn = drawn_tiles(v);
            all(&tiles[1])
                && tiles[1].values().all(|id| drawn.contains(id))
                && tiles[0].values().all(|id| !drawn.contains(id))
                && v.unshown_shown.is_none()
        },
    )
    .await;
    set_layout(cx, Layout::Swipe);
    wait_for(
        handle,
        cx,
        executor,
        "tiles on each side of the swipe",
        |v| {
            let tiles = tiles_of(v);
            let drawn = drawn_tiles(v);
            let has = |member: usize, key: [u32; 2]| {
                tiles[member].get(&key).is_some_and(|id| drawn.contains(id))
            };
            // 現在の画像は全面に描き、基準は境界（画像の中央）まで切り抜くので、左の小片だけを描く。
            has(0, [0, 0]) && !has(0, [3, 1]) && has(1, [0, 0]) && has(1, [3, 1])
        },
    )
    .await;
    // 上限を戻すと、小片を手放す。
    handle
        .update(cx, |v, _, cx| {
            v.texture_side = real_side;
            let session = v.compare.as_mut().unwrap();
            session.layout = Layout::SideBySide;
            session.view.fit = true;
            cx.notify();
        })
        .unwrap();
    wait_for(
        handle,
        cx,
        executor,
        "no tiles after restoring the limit",
        |v| {
            let session = v.compare.as_ref().unwrap();
            session.members.iter().all(|member| !member.tiles.active())
        },
    )
    .await;
    eprintln!(
        "PASS: comparison members larger than the GPU texture limit are drawn from tiles in every layout"
    );
    // 表示方法と調整値を続けて変えても、退役した画像の解放で落ちない。
    for _ in 0..200 {
        key(handle, cx, "tab");
        key(handle, cx, "right");
        executor.timer(Duration::from_millis(8)).await;
    }
    key(handle, cx, "escape");
    wait_for(handle, cx, executor, "the normal view", |v| {
        v.compare.is_none() && v.image.is_some() && !v.loading
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert_eq!(v.album.current_path(), Some(path.as_path()));
            assert!(v.error.is_none(), "{:?}", v.error);
        })
        .unwrap();
    // 比較中に別の画像へ移る操作は、比較を出てから働く。
    key(handle, cx, "c");
    wait_for(handle, cx, executor, "the comparison again", |v| {
        v.compare.is_some()
    })
    .await;
    key(handle, cx, "ctrl-home");
    wait_for(handle, cx, executor, "the first image", |v| {
        v.compare.is_none() && v.image.is_some() && !v.loading && v.album.index == 0
    })
    .await;
    eprintln!("PASS: 200 layout and adjustment changes, leaving by Escape and by navigation");
    // 通常の表示で組の読み込みを待つ間に別の画像へ移る・Escを押すと、読み込みを中止し（比較の
    // 世代が進む）、比較に入らない。読み込みを始めた直後に、結果を受け取る前にキーを送る。
    let pair = crate::compare::detect(&path, &crate::compare::files).unwrap();
    for (what, cancel) in [("moving to the next image", "right"), ("Escape", "escape")] {
        let started = handle
            .update(cx, |v, _, cx| {
                v.start_compare(pair.clone(), cx);
                assert!(v.compare_pending(), "{what}");
                v.compare_generation.load(Ordering::Relaxed)
            })
            .unwrap();
        key(handle, cx, cancel);
        handle
            .read_with(cx, |v, _| {
                assert!(!v.compare_pending(), "{what}");
                assert!(
                    v.compare_generation.load(Ordering::Relaxed) > started,
                    "{what}"
                );
            })
            .unwrap();
        wait_for(handle, cx, executor, what, |v| {
            v.image.is_some() && !v.loading
        })
        .await;
        executor.timer(Duration::from_millis(400)).await;
        handle
            .read_with(cx, |v, _| {
                assert!(v.compare.is_none(), "{what} entered the comparison");
                assert!(
                    v.notice.is_none() && v.error.is_none(),
                    "{what}: {:?} {:?}",
                    v.notice,
                    v.error
                );
                assert_eq!(v.album.current_path(), Some(path.as_path()), "{what}");
            })
            .unwrap();
    }
    // 読み込み中のCは比較を始めず、読み込みの後に見える通知を出す。
    handle
        .update(cx, |v, window, cx| {
            v.command(Command::Next, window, cx);
            assert!(v.loading);
            v.command(Command::Compare, window, cx);
        })
        .unwrap();
    wait_for(
        handle,
        cx,
        executor,
        "the image after C while loading",
        |v| v.image.is_some() && !v.loading,
    )
    .await;
    executor.timer(Duration::from_millis(400)).await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.compare.is_none());
            assert_eq!(v.notice, Some(tr!("compare-busy")));
            assert_eq!(v.album.index, index + 1);
        })
        .unwrap();
    eprintln!(
        "PASS: moving or Escape cancels a pending comparison and C while loading shows a notice"
    );
}

/// 比較バー（`NAGAME_UI_COMPARE_BAR`）。合成した組の現在を開いた状態から、比較バーの有無と画像
/// 領域の寸法、日本語・英語で各表示方法のバーが収まること、表示方法・表示する画像・操作ボタン、
/// スライダーの押下とドラッグ、バーを押した後のキー操作を確かめる。
///
/// GPUI 0.2.2はアプリ内でマウスの入力を発行する手段を公開していなかった（`Window::dispatch_event`
/// の戻り値の型がクレートの外から使えない。0.3.0では公開されたが、この方式は変えていない）。そこで、直前のフレームで部品を描いた位置
/// （`Viewer::probe`）がバーの中に収まり、画像領域と重ならないことを確かめ、ボタンはクリックと同じ
/// `Viewer::command`、スライダーはマウスのリスナーと同じ `Viewer::slider_down` 等を、描いた帯の
/// 位置と帯やバーの外の位置で呼ぶ。実マウスでの操作は手動で確かめる。
async fn compare_bar_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::compare::{Layout, slider_fraction};
    use crate::compare_ui::BAR_HEIGHT;
    use crate::menu_ui::HEIGHT as MENU;
    let snapshot = async |name: &str| {
        if std::env::var_os("NAGAME_UI_COMPARE_SNAPSHOT").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            eprintln!("SNAPSHOT: {name}");
            executor.timer(Duration::from_secs(3)).await;
        }
    };
    // 次のフレームを描かせてから、部品の位置を読む。
    let probe = async |cx: &mut AsyncApp, name: &str| {
        next_frame(handle, cx, executor).await;
        handle
            .read_with(cx, |v, _| v.probes.borrow().get(name).copied())
            .unwrap()
    };
    // 描いた位置は物理画素へ丸めるので、1論理ピクセル未満の差は同じとみなす。
    let near = |drawn: Pixels, expected: f32| (f32::from(drawn) - expected).abs() < 1.;
    let inside = |outer: Bounds<Pixels>, inner: Bounds<Pixels>| {
        outer.left() <= inner.left()
            && inner.right() <= outer.right()
            && outer.top() <= inner.top()
            && inner.bottom() <= outer.bottom()
    };
    // 今の表示方法でバーに出る操作のボタン。
    let buttons = |cx: &mut AsyncApp| {
        handle
            .read_with(cx, |v, _| {
                let session = v.compare.as_ref().unwrap();
                let mut commands: Vec<_> = Layout::ALL
                    .iter()
                    .map(|layout| Command::CompareLayout(*layout))
                    .collect();
                if session.layout == Layout::Toggle {
                    commands.extend((0..session.members.len()).map(Command::CompareShow));
                }
                commands.extend([Command::CompareSwap, Command::Reload, Command::Compare]);
                commands
            })
            .unwrap()
    };
    // ボタンを押す。描いた位置がバーの中に収まり、ほかのボタンと重ならないことを確かめてから、
    // クリックと同じ処理を呼ぶ。
    let press = async |cx: &mut AsyncApp, command: Command| {
        let all = buttons(cx);
        next_frame(handle, cx, executor).await;
        let (bar, button, others) = handle
            .read_with(cx, |v, _| {
                let probes = v.probes.borrow();
                let bounds = |command: &Command| probes.get(&format!("{command:?}")).copied();
                (
                    probes["compare-bar"],
                    bounds(&command).unwrap_or_else(|| panic!("{command:?} is not drawn")),
                    all.iter()
                        .filter(|other| **other != command)
                        .map(|other| bounds(other).unwrap_or_else(|| panic!("{other:?}")))
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap();
        assert!(
            inside(bar, button),
            "{command:?} {button:?} is cut off from {bar:?}"
        );
        assert!(
            others.iter().all(|other| !other.intersects(&button)),
            "{command:?} overlaps another button"
        );
        handle
            .update(cx, |v, window, cx| v.command(command, window, cx))
            .unwrap();
    };
    let session = |cx: &mut AsyncApp| {
        handle
            .read_with(cx, |v, _| {
                let session = v.compare.as_ref().expect("comparing");
                (session.layout, session.shown, session.slider())
            })
            .unwrap()
    };
    // 画像領域（`Viewer::area`）、描いた画像領域、ウィンドウの高さ。フォーカスも確かめる。
    let area = |cx: &mut AsyncApp| {
        handle
            .update(cx, |v, window, _| {
                (
                    v.area(window),
                    v.probes.borrow().get("viewport").copied().unwrap(),
                    f32::from(window.viewport_size().height),
                )
            })
            .unwrap()
    };
    wait_for(handle, cx, executor, "the current image", |v| {
        v.image.is_some() && !v.loading
    })
    .await;
    // 通常の表示には比較バーが無く、画像領域はメニューバーとステータスバーを除いた高さのまま。
    assert!(probe(cx, "compare-bar").await.is_none());
    let (normal, viewport, height) = area(cx);
    assert_eq!(normal[1], height - MENU - crate::FOOTER);
    assert!(
        near(viewport.top(), MENU) && near(viewport.size.height, normal[1]),
        "{viewport:?}"
    );
    key(handle, cx, "c");
    wait_for(handle, cx, executor, "the comparison", |v| {
        v.compare.is_some()
    })
    .await;
    // 比較中はメニューバーの直下に比較バーがあり、画像領域はその分だけ低い（バーと重ならない）。
    // 表示方法のペインと倍率・パンの計算（`active_view`）も、低くなった領域を使う。バーの位置は
    // 下端の線を除いた内側。
    let bar = probe(cx, "compare-bar").await.expect("the comparison bar");
    assert!(near(bar.top(), MENU), "{bar:?}");
    let (compared, viewport, _) = area(cx);
    assert_eq!(compared, [normal[0], normal[1] - BAR_HEIGHT]);
    assert!(
        near(viewport.top(), MENU + BAR_HEIGHT) && near(viewport.size.height, compared[1]),
        "{viewport:?}"
    );
    assert!(bar.bottom() <= viewport.top());
    handle
        .update(cx, |v, window, _| {
            let (_, _, pane) = v.active_view(window);
            assert_eq!(pane, [compared[0] / 3., compared[1]]);
        })
        .unwrap();
    eprintln!(
        "PASS: the comparison bar appears only in comparison mode and the image area shrinks by its height"
    );
    // 日本語と英語のどちらでも、どの表示方法でも、札・表示方法・操作ボタンがバーに収まり、
    // スライダーは縮んでも操作できる幅を残す。
    let width = handle
        .update(cx, |_, window, _| f32::from(window.viewport_size().width))
        .unwrap();
    let language = handle.read_with(cx, |v, _| v.settings.language).unwrap();
    for shown in [Language::Japanese, Language::English] {
        crate::i18n::activate(shown);
        for layout in Layout::ALL {
            press(cx, Command::CompareLayout(*layout)).await;
            for command in buttons(cx) {
                let button = probe(cx, &format!("{command:?}")).await.unwrap();
                assert!(
                    inside(bar, button),
                    "{shown:?} {layout:?}: {command:?} is cut off"
                );
            }
            let chip = probe(cx, "compare-mode").await.unwrap();
            assert!(inside(bar, chip), "{shown:?}: the mode tag is cut off");
            if let Some(track) = probe(cx, "compare-slider").await {
                assert!(layout_has_slider(*layout), "{layout:?}");
                assert!(
                    inside(bar, track),
                    "{shown:?} {layout:?}: the slider is cut off"
                );
                assert!(
                    f32::from(track.size.width) >= 60.,
                    "{shown:?} {layout:?}: the slider shrank to {track:?} in a {width} px window"
                );
            } else {
                assert!(!layout_has_slider(*layout), "{layout:?}");
            }
            snapshot(&format!("bar {shown:?} {layout:?}")).await;
        }
    }
    crate::i18n::activate(language);
    eprintln!("PASS: the comparison bar fits in Japanese and English for every layout");
    // 表示方法のボタンで表示方法を選ぶ。押した後もTab・→のキー操作が効く。
    for layout in Layout::ALL.iter().rev() {
        press(cx, Command::CompareLayout(*layout)).await;
        assert_eq!(session(cx).0, *layout);
        let _ = area(cx);
    }
    key(handle, cx, "tab");
    assert_eq!(session(cx).0, Layout::ALL[1]);
    // 切り替えでは、表示する画像を直接選ぶ。
    press(cx, Command::CompareLayout(Layout::Toggle)).await;
    for index in [2, 0, 1] {
        press(cx, Command::CompareShow(index)).await;
        assert_eq!(session(cx), (Layout::Toggle, index, None));
    }
    key(handle, cx, "right");
    assert_eq!(session(cx).1, 2);
    eprintln!(
        "PASS: comparison bar buttons choose the layout and the shown image, and keys still work after pressing them"
    );
    // スライダーは、帯を押した位置へ動き、押したままなら帯やバーの外（画像領域、帯の両端の外）
    // まで横の位置を追う。離すと終わり、ボタンを押さずに動かしても変わらない。スワイプの境界線の
    // ドラッグとパンには触れない。しきい値の段は1/255。
    // 枠（200×120）を8倍にして、パンできる（パンが0に制限されない）状態にする。
    handle
        .update(cx, |v, _, cx| {
            let session = v.compare.as_mut().unwrap();
            session.view.fit = false;
            session.view.zoom = 8.;
            cx.notify();
        })
        .unwrap();
    for layout in [Layout::Swipe, Layout::Overlay, Layout::Difference] {
        press(cx, Command::CompareLayout(layout)).await;
        let track = probe(cx, "compare-slider").await.expect("the slider");
        assert!(inside(bar, track));
        let (left, width) = (f32::from(track.left()), f32::from(track.size.width));
        let x = |fraction: f32| px(left + width * fraction);
        let y = track.center().y;
        let below = viewport.center().y;
        let expect = |cx: &mut AsyncApp, position: Pixels, what: &str| {
            let fraction = slider_fraction(f32::from(position) - left, width);
            let (shown, _, value) = session(cx);
            assert_eq!(shown, layout);
            let value = value.unwrap();
            assert!(
                (value - fraction).abs() <= 0.5 / 255. + f32::EPSILON,
                "{layout:?} {what}: {value} for {fraction}"
            );
            value
        };
        if layout == Layout::Difference {
            wait_for(handle, cx, executor, "the difference map", |v| {
                v.compare.as_ref().unwrap().map.image().is_some()
            })
            .await;
        }
        let (pan, old_map) = handle
            .update(cx, |v, window, _| {
                let map = v
                    .compare
                    .as_ref()
                    .unwrap()
                    .map
                    .image()
                    .map(|image| image.id);
                (v.active_view(window).0.pan, map)
            })
            .unwrap();
        // 実際の配送の順に呼ぶ。押下と解放はウィンドウ全体のリスナー（`mouse_tracker`）が先に受け、
        // 移動は、カーソルが画像領域の上なら画像領域のリスナー、次にスライダーのリスナーが受ける。
        let mouse = |cx: &mut AsyncApp, event: &str, position: Point<Pixels>| {
            handle
                .update(cx, |v, window, cx| {
                    let dragging = event == "drag";
                    if matches!(event, "drag" | "hover") && viewport.contains(&position) {
                        v.viewport_mouse_move(
                            &MouseMoveEvent {
                                position,
                                pressed_button: dragging.then_some(MouseButton::Left),
                                modifiers: Modifiers::default(),
                            },
                            window,
                        );
                    }
                    match event {
                        "down" => {
                            v.mouse_pressed();
                            v.slider_down(position, track, window, cx)
                        }
                        "drag" | "hover" => assert_eq!(
                            v.slider_move(position, dragging, track, window, cx),
                            dragging
                        ),
                        _ => {
                            v.mouse_released();
                            v.slider_up()
                        }
                    }
                })
                .unwrap();
        };
        mouse(cx, "down", point(x(0.25), y));
        mouse(cx, "up", point(x(0.25), y));
        expect(cx, x(0.25), "click");
        // 画像領域で始めたパンの解放が届かず、古いドラッグが残った状態でスライダーを押す。押下で
        // 古いドラッグを終えるので、スライダーを画像領域までドラッグしても画像は動かない。
        handle
            .update(cx, |v, window, _| {
                v.mouse_pressed();
                v.viewport_mouse_down(
                    &left_press(point(viewport.left() + px(20.), below), 1),
                    window,
                );
                assert!(v.drag.is_some(), "{layout:?}: the pan did not start");
            })
            .unwrap();
        mouse(cx, "down", point(x(0.25), y));
        for (position, what) in [
            (point(x(0.75), below), "drag into the image area"),
            (point(x(1.) + px(300.), below), "drag past the right end"),
            (point(x(0.) - px(100.), y), "drag past the left end"),
            (point(x(0.6), y + px(200.)), "drag below the bar"),
        ] {
            mouse(cx, "drag", position);
            expect(cx, position.x, what);
        }
        mouse(cx, "up", point(x(0.6), below));
        mouse(cx, "hover", point(x(0.1), y));
        let released = expect(cx, x(0.6), "released");
        handle
            .update(cx, |v, window, _| {
                let session = v.compare.as_ref().unwrap();
                assert!(!session.slider_drag && !session.split_drag && v.drag.is_none());
                assert_eq!(v.active_view(window).0.pan, pan, "{layout:?} panned");
            })
            .unwrap();
        // 押した後も→で調整できる。
        key(handle, cx, "right");
        assert!(session(cx).2.unwrap() > released, "{layout:?}");
        if layout == Layout::Difference {
            // しきい値を変えると、差分マップを作り直す（待ち時間と世代の仕組みは同じ）。
            mouse(cx, "down", point(x(0.1), y));
            mouse(cx, "up", point(x(0.1), y));
            let threshold = expect(cx, x(0.1), "click");
            wait_for(handle, cx, executor, "the redrawn difference map", |v| {
                let session = v.compare.as_ref().unwrap();
                session.map.image().map(|image| image.id) != old_map
                    && session.map.regions().is_some()
                    && session.threshold == (threshold * 255.).round() as u8
            })
            .await;
        }
        let _ = area(cx);
        snapshot(&format!("bar {layout:?} slider")).await;
    }
    eprintln!(
        "PASS: comparison bar sliders follow presses and drags beyond the bar, end a stale pan, and the threshold redraws the difference map"
    );
    // 画像領域のダブルクリックで全画面にするのは、1回目の押下も画像領域だったときだけ。1回目が
    // 比較バーの「終了」などで、2回目がバーの消えた後の画像領域に届いても切り替えない。画像領域の
    // 外で離しても、パンのドラッグは終わる。
    let spot = point(viewport.left() + px(20.), viewport.center().y);
    handle
        .update(cx, |v, window, _| {
            v.mouse_pressed();
            v.mouse_released();
            v.mouse_pressed();
            assert!(!v.viewport_mouse_down(&left_press(spot, 2), window));
            v.mouse_released();
            assert!(
                v.drag.is_none(),
                "releasing outside the image area kept the pan"
            );
            v.mouse_pressed();
            assert!(!v.viewport_mouse_down(&left_press(spot, 1), window));
            v.mouse_released();
            v.mouse_pressed();
            assert!(v.viewport_mouse_down(&left_press(spot, 2), window));
            v.mouse_released();
        })
        .unwrap();
    eprintln!(
        "PASS: only a double-click whose first press was in the image area toggles fullscreen"
    );
    // 操作ボタン。入れ替えると基準と現在が入れ替わり、読み直すと組を読み直す（表示方法は保つ）。
    let name = |v: &Viewer| {
        let session = v.compare.as_ref().unwrap();
        session.members[0].path.file_name().unwrap().to_owned()
    };
    press(cx, Command::CompareSwap).await;
    wait_for(handle, cx, executor, "the swapped pair", |v| {
        v.compare.is_some() && name(v) == "shot-actual.png"
    })
    .await;
    let first = |v: &Viewer| v.compare.as_ref().unwrap().members[0].image.id;
    let old = handle.read_with(cx, |v, _| first(v)).unwrap();
    press(cx, Command::Reload).await;
    wait_for(handle, cx, executor, "the reloaded pair", |v| {
        v.compare.is_some() && first(v) != old
    })
    .await;
    assert_eq!(session(cx).0, Layout::Difference);
    // バーのボタンを押した後もEscで比較モードを出る。
    press(cx, Command::CompareLayout(Layout::Overlay)).await;
    key(handle, cx, "escape");
    wait_for(handle, cx, executor, "the normal view after Escape", |v| {
        v.compare.is_none() && v.image.is_some() && !v.loading
    })
    .await;
    // 終了ボタンで出ると、比較バーが消えて画像領域が元の高さに戻る。
    key(handle, cx, "c");
    wait_for(handle, cx, executor, "the comparison again", |v| {
        v.compare.is_some()
    })
    .await;
    press(cx, Command::Compare).await;
    wait_for(handle, cx, executor, "the normal view", |v| {
        v.compare.is_none() && v.image.is_some() && !v.loading
    })
    .await;
    assert!(probe(cx, "compare-bar").await.is_none());
    let (restored, viewport, _) = area(cx);
    assert_eq!(restored, normal);
    assert!(near(viewport.size.height, normal[1]), "{viewport:?}");
    eprintln!("PASS: comparison bar swaps, reloads and exits, and leaving restores the image area");
}

/// positionを左ボタンでclicks回目のクリックとして押す入力。
fn left_press(position: Point<Pixels>, clicks: usize) -> MouseDownEvent {
    MouseDownEvent {
        button: MouseButton::Left,
        position,
        modifiers: Modifiers::default(),
        click_count: clicks,
        first_mouse: false,
    }
}

/// 比較バーにスライダーを出す表示方法。
fn layout_has_slider(layout: crate::compare::Layout) -> bool {
    use crate::compare::Layout;
    matches!(layout, Layout::Swipe | Layout::Overlay | Layout::Difference)
}

/// 比較モードの起動経路。合成した組を、現在・基準・差分画像の順に相対パスの起動引数で渡して
/// 始める（作業ディレクトリーは組のフォルダ）。引数・Esc・右クリックメニュー・入れ替えと、
/// 設定 `compare_on_open` が開く操作でだけ働くこと（前後移動・F5では比較に入らない）を確かめる。
/// 引数の組は相対パス、検出した組と一覧は正規化したパスになるので、ファイル名で比べる。
async fn compare_launch_check(
    handle: WindowHandle<Viewer>,
    cx: &mut AsyncApp,
    executor: &BackgroundExecutor,
) {
    use crate::compare::Layout;
    use std::path::{Path, PathBuf};
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    // 組の基準・現在・差分画像のファイル名と、差分画素数。
    let pair_of = |v: &Viewer| {
        let session = v.compare.as_ref().expect("comparing");
        (
            name(&session.pair.baseline),
            name(&session.pair.current),
            session.pair.diff.as_deref().map(name),
            session.field.differing(0),
        )
    };
    let album_file = |v: &Viewer| v.album.current_path().map(name);
    // 比較に入らないことを確かめる（入るなら、組の小さな画像はこの間に読み終わる）。
    let stays_normal = async |cx: &mut AsyncApp, what: &str, file: &str| {
        wait_for(handle, cx, executor, what, |v| {
            v.image.is_some() && !v.loading
        })
        .await;
        executor.timer(Duration::from_millis(400)).await;
        handle
            .read_with(cx, |v, _| {
                assert!(v.compare.is_none(), "{what} entered the comparison");
                assert!(
                    v.notice.is_none() && v.error.is_none(),
                    "{what}: {:?} {:?}",
                    v.notice,
                    v.error
                );
                assert_eq!(album_file(v).as_deref(), Some(file), "{what}");
            })
            .unwrap();
    };
    let leaves = async |cx: &mut AsyncApp, what: &str, file: &str| {
        wait_for(handle, cx, executor, what, |v| {
            v.compare.is_none() && v.image.is_some() && !v.loading
        })
        .await;
        handle
            .read_with(cx, |v, _| {
                assert!(v.error.is_none(), "{what}: {:?}", v.error);
                assert_eq!(album_file(v).as_deref(), Some(file), "{what}");
            })
            .unwrap();
    };
    let names = |baseline: &str, current: &str, diff: Option<&str>| {
        (
            baseline.to_owned(),
            current.to_owned(),
            diff.map(str::to_owned),
            61,
        )
    };
    // 3つの引数で比較に入る。役割は名前から決まり、一覧は基準のフォルダで基準を選ぶ。
    wait_for(
        handle,
        cx,
        executor,
        "the comparison from the arguments",
        |v| v.compare.is_some(),
    )
    .await;
    let actual = handle
        .read_with(cx, |v, _| {
            assert!(v.image.is_none() && v.player.is_none() && !v.loading && v.error.is_none());
            assert!(!v.settings.compare_on_open);
            assert_eq!(
                pair_of(v),
                names(
                    "shot-expected.png",
                    "shot-actual.png",
                    Some("shot-diff.png")
                )
            );
            assert_eq!(album_file(v).as_deref(), Some("shot-expected.png"));
            // 引数のとおりの相対パス。
            let current = &v.compare.as_ref().unwrap().pair.current;
            assert!(current.is_relative(), "{current:?}");
            current.clone()
        })
        .unwrap();
    // Escで比較を出ると、基準の通常表示になる。
    key(handle, cx, "escape");
    leaves(cx, "the baseline", "shot-expected.png").await;
    eprintln!("PASS: three launch arguments compare by their names and Escape shows the baseline");
    // 右クリックメニューは、比較中は表示方法で始まり「比較モードを終了」で終わる。
    key(handle, cx, "c");
    wait_for(handle, cx, executor, "the comparison again", |v| {
        v.compare.is_some()
    })
    .await;
    let context_menu = |cx: &mut AsyncApp| {
        handle
            .update(cx, |v, _, cx| {
                v.open_context_menu([200., 200.]);
                cx.notify();
            })
            .unwrap();
    };
    context_menu(cx);
    key(handle, cx, "enter");
    handle
        .read_with(cx, |v, _| {
            assert!(v.active_menu.is_none());
            assert_eq!(v.compare.as_ref().unwrap().layout, Layout::Toggle);
        })
        .unwrap();
    // 入れ替えると、基準と現在のパスが入れ替わり、差分画素数・表示方法は変わらない。
    handle
        .update(cx, |v, window, cx| {
            v.command(Command::CompareSwap, window, cx)
        })
        .unwrap();
    wait_for(handle, cx, executor, "the swapped pair", |v| {
        v.compare.is_some() && pair_of(v).0 == "shot-actual.png"
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            let session = v.compare.as_ref().unwrap();
            assert_eq!(
                pair_of(v),
                names(
                    "shot-actual.png",
                    "shot-expected.png",
                    Some("shot-diff.png")
                )
            );
            assert_eq!(name(&session.members[0].path), "shot-actual.png");
            assert_eq!(session.layout, Layout::Toggle);
        })
        .unwrap();
    context_menu(cx);
    key(handle, cx, "up");
    key(handle, cx, "enter");
    leaves(cx, "the normal view from the menu", "shot-expected.png").await;
    eprintln!("PASS: comparison context menu and swapping the baseline and the current image");
    // 設定が無効（既定）なら、1件を開いても比較に入らない。
    let open = |cx: &mut AsyncApp, path: PathBuf| {
        handle
            .update(cx, |v, _, cx| v.open_paths(&[path], cx))
            .unwrap();
    };
    open(cx, actual.clone());
    stays_normal(cx, "opening with the setting off", "shot-actual.png").await;
    // 有効なら、組になる画像がある画像を開くと比較に入る（相対パスで開いても探せる）。
    handle
        .update(cx, |v, _, _| v.settings.compare_on_open = true)
        .unwrap();
    open(cx, actual.clone());
    wait_for(handle, cx, executor, "the comparison on open", |v| {
        v.compare.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert_eq!(
                pair_of(v),
                names(
                    "shot-expected.png",
                    "shot-actual.png",
                    Some("shot-diff.png")
                )
            );
            assert!(v.image.is_none());
        })
        .unwrap();
    key(handle, cx, "escape");
    leaves(cx, "the opened image", "shot-actual.png").await;
    // 前後移動とF5では、組になる画像があっても比較に入らない。
    key(handle, cx, "right");
    stays_normal(cx, "the next image", "shot-diff.png").await;
    key(handle, cx, "f5");
    stays_normal(cx, "reloading", "shot-diff.png").await;
    // 組になる画像が無ければ、何も出さずに通常どおり表示する。
    open(cx, actual.with_file_name("first.png"));
    stays_normal(cx, "opening an image without a partner", "first.png").await;
    eprintln!(
        "PASS: comparing on open follows the setting and never starts from navigation or reload"
    );
    // 兄弟フォルダの無いフォルダの組（../lonely/only）で、比較中に前隣のフォルダへ移ると、比較を
    // 出てから移動に失敗し、元の画像（基準）の通常表示に戻る。
    let lonely = Path::new("../lonely/only");
    handle
        .update(cx, |v, _, cx| {
            v.open_paths(&[lonely.join("old.png"), lonely.join("new.png")], cx)
        })
        .unwrap();
    wait_for(
        handle,
        cx,
        executor,
        "the comparison without siblings",
        |v| v.compare.is_some(),
    )
    .await;
    handle
        .update(cx, |v, window, cx| {
            v.command(Command::PreviousSibling, window, cx)
        })
        .unwrap();
    wait_for(handle, cx, executor, "the failed folder move", |v| {
        v.compare.is_none() && v.image.is_some() && !v.loading && v.error.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert_eq!(v.error, Some(tr!("destination-missing")));
            assert_eq!(album_file(v).as_deref(), Some("old.png"));
        })
        .unwrap();
    eprintln!("PASS: a failed folder move after the comparison shows the baseline again");
}

/// 合成したPDFで、開いた直後の状態、拡大時の描き直し、連続のページ送り、見開き、
/// メモリー逼迫で補助プロセスを止めた後の回復、最終ページから次の文書への移動を確かめる。
async fn pdf_check(handle: WindowHandle<Viewer>, cx: &mut AsyncApp, executor: &BackgroundExecutor) {
    use crate::pdf::synthetic::{Item, Page, pdf};
    let root = std::env::temp_dir().join(format!("nagame-ui-pdf-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    // 文字・図形のA4ページ（150 DPIで1240×1754）と、300 DPIのスキャン（600×800）を交互に並べる。
    let text = Page {
        size: [595., 842.],
        items: vec![
            Item::Rect {
                rgb: [30, 120, 30],
                rect: [50., 50., 200., 100.],
            },
            Item::Text {
                text: "Nagame".into(),
                position: [72., 700.],
                size: 24.,
                invisible: false,
            },
        ],
        ..Page::default()
    };
    // 300 DPIのスキャン。フォームXObjectで包んだものも画像主体として扱うことを確かめる。
    let scan = Page {
        size: [144., 192.],
        items: vec![Item::Image {
            pixels: [600, 800],
            left: [200, 40, 40],
            right: [40, 40, 200],
            rect: [0., 0., 144., 192.],
        }],
        ..Page::default()
    };
    let wrapped = Page {
        size: [144., 192.],
        items: vec![Item::FormImage {
            pixels: [600, 800],
            color: [200, 40, 40],
            rect: [0., 0., 144., 192.],
        }],
        ..Page::default()
    };
    let pages: Vec<_> = (0..240)
        .map(|i| match i % 4 {
            1 => scan.clone(),
            3 => wrapped.clone(),
            _ => text.clone(),
        })
        .collect();
    std::fs::write(root.join("vol1.pdf"), pdf(&pages, false)).unwrap();
    std::fs::write(
        root.join("vol2.pdf"),
        pdf(&[text.clone(), scan.clone()], false),
    )
    .unwrap();
    handle
        .update(cx, |v, _, cx| {
            v.settings.boundary = BoundaryAction::Folder;
            v.open(root.join("vol1.pdf"), cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "the first PDF page", |v| {
        v.album.document && v.image.is_some() && !v.loading
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert_eq!(v.album.entries.len(), 240);
            assert!(v.pdf.as_ref().unwrap().vector);
            assert!(
                v.view.fit_upscale,
                "Text pages fill the window regardless of the setting"
            );
            assert_eq!(v.dimensions, [1240., 1754.]);
        })
        .unwrap();
    // 原寸より拡大すると、補間ではなく表示解像度で描き直す（既定のGPU表示でも）。
    handle
        .update(cx, |v, window, cx| {
            v.command(Command::Actual, window, cx);
            v.command(Command::ZoomIn, window, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "the redrawn PDF page", |v| {
        v.resampling
            .ready_image()
            .is_some_and(|image| u32::from(image.size(0).width) > 1300)
    })
    .await;
    eprintln!("PASS: PDF text pages fill the window and are redrawn at the display resolution");
    crate::pipeline::LOAD_TIMES.lock().unwrap().clear();
    let start = std::time::Instant::now();
    for _ in 0..200 {
        key(handle, cx, "right");
        executor.timer(Duration::from_millis(8)).await;
    }
    wait_for(handle, cx, executor, "settled PDF navigation", |v| {
        !v.loading && v.image.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(v.error.is_none(), "{:?}", v.error);
            assert!(
                v.album.document && v.album.index > 100,
                "index {}",
                v.album.index
            );
        })
        .unwrap();
    let helpers = handle.read_with(cx, |v, _| v.helpers.clone()).unwrap();
    eprintln!(
        "PASS: 200 PDF page turns in {:?}, rss {} MiB, PDF helper {} MiB, transfer {} MiB",
        start.elapsed(),
        rss_mib(),
        helpers.pdf.helper_rss() / crate::memory::MIB,
        helpers.pdf.transfer_bytes() / crate::memory::MIB
    );
    eprintln!("TIME: 200 PDF page turns; {}", load_summary());
    // PDFの補助プロセスとの転送バッファーは、画像以外の保持量として台帳に数える。
    handle
        .update(cx, |v, _, _| {
            v.publish_live();
            let transfer = v.helpers.pdf.transfer_bytes();
            assert!(transfer > 0 && transfer <= v.budget.transfer);
            // 起動時に開いた画像の、静止画の補助プロセスとの転送バッファーも数える。
            assert_eq!(
                v.ledger.other(),
                transfer + v.helpers.still.transfer_bytes()
            );
        })
        .unwrap();
    handle
        .update(cx, |v, _, cx| {
            v.settings.manga = true;
            v.album.index = 0;
            v.load(true, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "a PDF spread", |v| {
        !v.loading && v.pages == 2
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            // 文字のページをスキャンの倍率（300 DPI）に揃えて並べる。
            assert!(v.error.is_none(), "{:?}", v.error);
            assert_eq!(v.dimensions, [3079., 3508.]);
        })
        .unwrap();
    eprintln!("PASS: PDF spreads align the page scales");
    handle
        .update(cx, |v, _, cx| {
            v.settings.manga = false;
            v.load(true, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "a single PDF page", |v| {
        !v.loading && v.pages == 1
    })
    .await;
    // 逼迫の段階1で転送バッファーを手放し、台帳からも外す。手放したバッファーのマッピングを
    // 持ち続けさせないよう、補助プロセスも止める。段階2を経ても、次のページは起動し直した補助
    // プロセスで描く。
    crate::memory::signal_pressure();
    wait_for(handle, cx, executor, "the released transfer buffer", |v| {
        v.pressure_level == 1
            && v.helpers.pdf.transfer_bytes() == 0
            && v.helpers.pdf.helper_rss() == 0
    })
    .await;
    handle
        .update(cx, |v, _, _| {
            v.publish_live();
            assert_eq!(v.ledger.other(), 0);
        })
        .unwrap();
    crate::memory::signal_pressure();
    wait_for(handle, cx, executor, "the stopped PDF helper", |v| {
        v.pressure_level == 2 && v.helpers.pdf.helper_rss() == 0
    })
    .await;
    key(handle, cx, "right");
    wait_for(
        handle,
        cx,
        executor,
        "a page from the restarted helper",
        |v| !v.loading && v.album.index == 1 && v.image.is_some(),
    )
    .await;
    handle
        .read_with(cx, |v, _| assert!(v.error.is_none(), "{:?}", v.error))
        .unwrap();
    eprintln!("PASS: memory pressure stops the PDF helper and the next page restarts it");
    handle
        .update(cx, |v, _, cx| {
            v.album.index = 3;
            v.load(true, cx);
        })
        .unwrap();
    wait_for(handle, cx, executor, "the wrapped scan", |v| {
        !v.loading && v.album.index == 3 && v.pdf.is_some()
    })
    .await;
    handle
        .read_with(cx, |v, _| {
            assert!(
                !v.pdf.as_ref().unwrap().vector,
                "A scan wrapped in a form is an image page"
            );
            assert_eq!(v.dimensions, [600., 800.]);
        })
        .unwrap();
    eprintln!("PASS: scans wrapped in form XObjects keep their embedded resolution");
    handle
        .update(cx, |v, window, cx| v.command(Command::Last, window, cx))
        .unwrap();
    wait_for(handle, cx, executor, "the last PDF page", |v| {
        !v.loading && v.album.index == 239
    })
    .await;
    key(handle, cx, "right");
    wait_for(handle, cx, executor, "the next PDF", |v| {
        !v.loading && v.album.directory.ends_with("vol2.pdf") && v.image.is_some()
    })
    .await;
    eprintln!("PASS: the last page continues to the next PDF in the folder");
    std::fs::remove_dir_all(root).unwrap();
}

/// 環境変数で選んだシナリオを実行し、終わったらウィンドウを閉じる。
pub fn start(handle: WindowHandle<Viewer>, cx: &mut App) {
    let executor = cx.background_executor().clone();
    cx.spawn(async move |cx| {
        frame_loop(handle, cx, &executor).await;
        if std::env::var_os("NAGAME_UI_COMPARE_LAUNCH").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            compare_launch_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_COMPARE_BAR").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            compare_bar_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_COMPARE").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            compare_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_STILL").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            still_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_TEXTURE").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            texture_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_PDF").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            pdf_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if let Ok(mode) = std::env::var("NAGAME_UI_WINDOW_STATE") {
            executor.timer(Duration::from_millis(300)).await;
            let expected = [1100., 620.];
            if mode == "resize" {
                handle.update(cx, |_, window, _| window.resize(size(px(expected[0]), px(expected[1])))).unwrap();
                wait_for_window_state(handle, cx, &executor, |viewer, window| {
                    viewer.window_state.size == expected && window.bounds().size == size(px(expected[0]), px(expected[1]))
                }).await;
                handle.update(cx, |_, window, _| window.toggle_fullscreen()).unwrap();
                wait_for_window_state(handle, cx, &executor, |_, window| window.is_fullscreen()).await;
            } else if mode == "restore" {
                let saved = crate::window_state::WindowState::load(&crate::window_state::WindowState::path().unwrap());
                handle.update(cx, |viewer, window, cx| {
                    assert!(!window.is_fullscreen());
                    assert_eq!(window.bounds().size, size(px(expected[0]), px(expected[1])));
                    if cx.compositor_name() == "X11" {
                        let saved = saved.position.unwrap();
                        let actual = viewer.window_state.position.unwrap();
                        assert!((saved[0] - actual[0]).abs() <= 5. && (saved[1] - actual[1]).abs() <= 5., "saved {saved:?}, actual {actual:?}");
                    } else {
                        assert!(viewer.window_state.position.is_none());
                    }
                    window.zoom_window();
                }).unwrap();
                wait_for_window_state(handle, cx, &executor, |viewer, window| window.is_maximized() && viewer.window_state.maximized).await;
            } else {
                assert_eq!(mode, "maximized");
                wait_for_window_state(handle, cx, &executor, |viewer, window| window.is_maximized() && viewer.window_state.maximized).await;
                handle.update(cx, |_, window, _| window.zoom_window()).unwrap();
                wait_for_window_state(handle, cx, &executor, |viewer, window| {
                    !window.is_maximized() && viewer.window_state.size == expected && window.bounds().size == size(px(expected[0]), px(expected[1]))
                }).await;
            }
            handle.update(cx, |viewer, _, cx| {
                assert_eq!(viewer.window_state.size, expected, "Normal geometry was overwritten");
                eprintln!("PASS: {} window state {mode}: {:?}", cx.compositor_name(), viewer.window_state);
            }).unwrap();
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_FOLDER_NAVIGATION").is_some() {
            for _ in 0..200 {
                executor.timer(Duration::from_millis(10)).await;
                if handle.read_with(cx, |v, _| !v.loading && !v.album.entries.is_empty()).unwrap() {
                    executor.timer(Duration::from_millis(100)).await;
                    break;
                }
            }
            let current = handle.read_with(cx, |v, _| v.album.directory.clone()).unwrap();
            let previous = current.parent().unwrap().join("01");
            for previous_first in [true, false] {
                for reverse in [false, true] {
                    for boundary in [BoundaryAction::Folder, BoundaryAction::Ask] {
                        handle.update(cx, |v, _, cx| {
                            v.settings = Settings {
                                previous_folder_first: previous_first,
                                reverse,
                                boundary,
                                ..Settings::default()
                            };
                            v.album =
                                crate::model::Album::open(&current, &v.helpers, &|| false).unwrap();
                            v.album.sort(&v.settings);
                            v.album.index = 0;
                            v.load(true, cx);
                        }).unwrap();
                        wait_for_folder_image(handle, cx, &executor, &current, 0).await;
                        key(handle, cx, "left");
                        if boundary == BoundaryAction::Ask {
                            handle.read_with(cx, |v, _| assert_eq!(v.boundary, Some(-1))).unwrap();
                            handle.update(cx, |v, window, cx| v.command(Command::BoundaryFolder, window, cx)).unwrap();
                        }
                        wait_for_folder_image(handle, cx, &executor, &previous, 2).await;
                        key(handle, cx, "right");
                        if boundary == BoundaryAction::Ask {
                            handle.read_with(cx, |v, _| assert_eq!(v.boundary, Some(1))).unwrap();
                            handle.update(cx, |v, window, cx| v.command(Command::BoundaryFolder, window, cx)).unwrap();
                        }
                        wait_for_folder_image(handle, cx, &executor, &current, 0).await;
                        key(handle, cx, "up");
                        let folder_index = if previous_first { 0 } else { 2 };
                        wait_for_folder_image(handle, cx, &executor, &previous, folder_index).await;
                        key(handle, cx, "down");
                        wait_for_folder_image(handle, cx, &executor, &current, 0).await;
                        key(handle, cx, "ctrl-left");
                        wait_for_folder_image(handle, cx, &executor, &previous, folder_index).await;
                    }
                }
            }
            eprintln!("PASS: boundary image navigation and explicit folder commands select different entry images, including prompts and reverse sorting");
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if let Ok(spec) = std::env::var("NAGAME_UI_MEMORY_PROFILE") {
            executor.timer(Duration::from_millis(300)).await;
            memory_profile(handle, cx, &executor, &spec).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_ANIMATION").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            animation_check(handle, cx, &executor).await;
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window()).unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_STRESS").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            let started = std::time::Instant::now();
            crate::pipeline::LOAD_TIMES.lock().unwrap().clear();
            for direction in ["right", "left", "right", "left"] {
                let before = handle.read_with(cx, |v, _| v.album.index).unwrap();
                for _ in 0..350 {
                    key(handle, cx, direction);
                    executor.timer(Duration::from_millis(8)).await;
                }
                executor.timer(Duration::from_millis(150)).await;
                handle
                    .read_with(cx, |v, _| {
                        assert!(v.error.is_none(), "{:?}", v.error);
                        assert!(v.image.is_some());
                        assert!(!v.loading);
                        assert!(if direction == "right" {
                            v.album.index > before
                        } else {
                            v.album.index < before
                        });
                    })
                    .unwrap();
                eprintln!("PASS: {direction}: 350 navigation events with rendered frames");
            }
            let loads = load_summary();
            eprintln!("TIME: 1400 navigation events in {:?}; {loads}", started.elapsed());
            let helpers = handle.read_with(cx, |v, _| v.helpers.clone()).unwrap();
            let still = &helpers.still;
            eprintln!(
                "PASS: still helper {} MiB, transfer {} MiB after 1400 navigation events",
                still.helper_rss() / crate::memory::MIB,
                still.transfer_bytes() / crate::memory::MIB
            );
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window())
                .unwrap();
            return;
        }
        if std::env::var_os("NAGAME_UI_RESTART").is_some() {
            executor.timer(Duration::from_millis(300)).await;
            handle
                .read_with(cx, |viewer, _| {
                    assert_eq!(viewer.settings.boundary, BoundaryAction::Wrap);
                    assert!(viewer.settings.manga);
                    assert_eq!(
                        viewer.settings.shrink_algorithm,
                        crate::resample::Algorithm::Nearest
                    );
                    assert_eq!(
                        viewer.settings.enlarge_algorithm,
                        crate::resample::Algorithm::Nearest
                    );
                    assert_eq!(viewer.settings.shortcuts.get("q"), Some(&Shortcut::Rotate));
                    assert!(!viewer.settings.shortcuts.contains_key("r"));
                    assert_eq!(viewer.pages, 2);
                    assert_eq!(viewer.settings.language, Language::English);
                    assert_eq!(tr!("settings"), "Settings");
                })
                .unwrap();
            eprintln!("PASS: saved settings restored after process restart");
            let any: AnyWindowHandle = handle.into();
            any.update(cx, |_, window, _| window.remove_window())
                .unwrap();
            return;
        }
        executor.timer(Duration::from_millis(300)).await;
        key(handle, cx, "ctrl-,");
        executor.timer(Duration::from_millis(100)).await;
        if std::env::var_os("NAGAME_UI_CHECKBOX_SNAPSHOT").is_some() {
            eprintln!("SNAPSHOT: settings checkboxes");
            executor.timer(Duration::from_secs(10)).await;
        }
        key(handle, cx, "down");
        key(handle, cx, "space");
        handle.read_with(cx, |v, _| {
            assert!(v.settings_draft.as_ref().unwrap().previous_folder_first);
            assert!(!v.settings.previous_folder_first);
        }).unwrap();
        executor.timer(Duration::from_millis(50)).await;
        key(handle, cx, "space");
        handle.read_with(cx, |v, _| assert!(!v.settings_draft.as_ref().unwrap().previous_folder_first)).unwrap();
        key(handle, cx, "space");
        handle.read_with(cx, |v, _| assert!(v.settings_draft.as_ref().unwrap().previous_folder_first)).unwrap();
        key(handle, cx, "escape");
        handle.read_with(cx, |v, _| assert!(!v.settings.previous_folder_first)).unwrap();
        key(handle, cx, "ctrl-,");
        executor.timer(Duration::from_millis(100)).await;
        handle.read_with(cx, |v, _| assert!(!v.settings_draft.as_ref().unwrap().previous_folder_first)).unwrap();
        eprintln!("PASS: Space toggles checkbox draft values and Cancel discards checkbox changes");
        key(handle, cx, "up");
        key(handle, cx, "right");
        key(handle, cx, "down");
        handle.read_with(cx, |v,_| {
            assert!(v.settings_selector.is_some());
            assert_eq!(v.settings_draft.as_ref().unwrap().boundary,BoundaryAction::Ask);
        }).unwrap();
        key(handle,cx,"escape");
        handle.read_with(cx, |v,_| {
            assert!(v.settings_selector.is_none());
            assert!(v.settings_draft.is_some());
            assert_eq!(v.settings_draft.as_ref().unwrap().boundary,BoundaryAction::Ask);
        }).unwrap();
        key(handle,cx,"space");key(handle,cx,"down");key(handle,cx,"enter");
        handle.read_with(cx, |v,_| {
            assert!(v.settings_selector.is_none());
            assert_eq!(v.settings_draft.as_ref().unwrap().boundary,BoundaryAction::Wrap);
            assert_eq!(v.settings.boundary,BoundaryAction::Ask);
        }).unwrap();
        key(handle, cx, "escape");
        handle
            .read_with(cx, |viewer, _| {
                assert_eq!(viewer.settings.boundary, BoundaryAction::Ask)
            })
            .unwrap();
        key(handle, cx, "ctrl-,");
        executor.timer(Duration::from_millis(100)).await;
        key(handle, cx, "right");
        key(handle, cx, "down");
        key(handle, cx, "enter");
        key(handle, cx, "enter");
        executor.timer(Duration::from_millis(150)).await;
        assert_eq!(
            Settings::read(&Settings::path().unwrap()).unwrap().boundary,
            BoundaryAction::Wrap
        );
        eprintln!("PASS: selector open, uncommitted highlight, Escape, selection, cancel, apply and disk persistence");
        key(handle, cx, "ctrl-,");
        executor.timer(Duration::from_millis(100)).await;
        key(handle, cx, "2");
        handle
            .read_with(cx, |viewer, _| assert!(viewer.settings_tab == Tab::Display))
            .unwrap();
        executor.timer(Duration::from_millis(100)).await;
        for _ in 0..4 {
            key(handle, cx, "down");
        }
        key(handle, cx, "space");
        handle
            .read_with(cx, |viewer, _| {
                assert!(viewer.settings_draft.as_ref().unwrap().manga)
            })
            .unwrap();
        key(handle, cx, "enter");
        executor.timer(Duration::from_millis(200)).await;
        handle
            .read_with(cx, |viewer, _| {
                assert!(viewer.settings.manga);
                assert_eq!(viewer.pages, 2);
                assert_eq!(viewer.dimensions, [800., 600.]);
            })
            .unwrap();
        eprintln!("PASS: display tab, manga toggle and real spread rendering");
        for (input, index, pages, dimensions) in [
            ("space", 2, 1, [800., 400.]),
            ("space", 3, 2, [800., 600.]),
            ("right", 2, 1, [800., 400.]),
            ("right", 0, 2, [800., 600.]),
            ("left", 2, 1, [800., 400.]),
            ("right", 0, 2, [800., 600.]),
        ] {
            key(handle, cx, input);
            executor.timer(Duration::from_millis(150)).await;
            handle
                .read_with(cx, |v, _| {
                    assert_eq!(v.album.index, index);
                    assert_eq!(v.pages, pages);
                    assert_eq!(v.dimensions, dimensions);
                    assert!(v.error.is_none());
                })
                .unwrap();
        }
        eprintln!("PASS: manga forward/backward, landscape boundaries and RTL controls");
        key(handle, cx, "i");
        handle
            .read_with(cx, |v, _| assert!(v.info_visible))
            .unwrap();
        key(handle, cx, "escape");
        key(handle, cx, "f10");
        handle
            .read_with(cx, |v, _| {
                assert_eq!(v.active_menu, Some(crate::menu_ui::Menu::File))
            })
            .unwrap();
        // ←で末尾の「表示」へ回り、→で「ファイル」「移動」を経て「並び順」へ移る。
        key(handle, cx, "left");
        handle
            .read_with(cx, |v, _| {
                assert_eq!(v.active_menu, Some(crate::menu_ui::Menu::View))
            })
            .unwrap();
        for _ in 0..3 {
            key(handle, cx, "right");
        }
        // 並び順のメニューで、上下キーは区切り線を飛ばして「逆順」へ移り、上端から下端へ回る。
        for _ in 0..5 {
            key(handle, cx, "down");
        }
        handle
            .read_with(cx, |v, _| {
                assert_eq!(v.active_menu, Some(crate::menu_ui::Menu::Sort));
                assert_eq!(v.menu_selected, 6);
            })
            .unwrap();
        key(handle, cx, "down");
        key(handle, cx, "up");
        handle
            .read_with(cx, |v, _| assert_eq!(v.menu_selected, 6))
            .unwrap();
        key(handle, cx, "escape");
        handle
            .read_with(cx, |v, _| assert!(v.active_menu.is_none()))
            .unwrap();
        key(handle, cx, "ctrl-,");
        key(handle, cx, "4");
        for _ in 0..Shortcut::ALL
            .iter()
            .position(|a| *a == Shortcut::Rotate)
            .unwrap()
        {
            key(handle, cx, "down");
        }
        next_frame(handle, cx, &executor).await;
        handle
            .read_with(cx, |v, _| {
                assert!(f32::from(v.settings_scroll.max_offset().y) > 0.);
                assert!(f32::from(v.settings_scroll.offset().y) < 0.);
            })
            .unwrap();
        if std::env::var_os("NAGAME_UI_SNAPSHOT").is_some() {
            eprintln!("SNAPSHOT: settings keyboard");
            executor.timer(Duration::from_secs(3)).await;
        }
        key(handle, cx, "space");
        key(handle, cx, "q");
        key(handle, cx, "enter");
        executor.timer(Duration::from_millis(200)).await;
        key(handle, cx, "r");
        handle
            .read_with(cx, |v, _| assert_eq!(v.dimensions, [800., 600.]))
            .unwrap();
        key(handle, cx, "q");
        executor.timer(Duration::from_millis(200)).await;
        handle
            .read_with(cx, |v, _| assert_eq!(v.dimensions, [600., 800.]))
            .unwrap();
        assert_eq!(
            Settings::read(&Settings::path().unwrap())
                .unwrap()
                .shortcuts
                .get("q"),
            Some(&Shortcut::Rotate)
        );
        eprintln!("PASS: menus, image information, custom key capture and replacement dispatch");
        key(handle, cx, "ctrl-,");
        key(handle, cx, "2");
        for _ in 0..8 {
            key(handle, cx, "down");
        }
        executor.timer(Duration::from_millis(100)).await;
        key(handle, cx, "right");
        if std::env::var_os("NAGAME_UI_SELECTOR_SNAPSHOT").is_some() {
            eprintln!("SNAPSHOT: interpolation selector");
            executor.timer(Duration::from_secs(3)).await;
        }
        key(handle, cx, "down");
        key(handle, cx, "enter");
        key(handle, cx, "down");
        key(handle, cx, "right");
        key(handle, cx, "down");
        key(handle, cx, "enter");
        key(handle, cx, "enter");
        executor.timer(Duration::from_millis(150)).await;
        for _ in 0..6 {
            key(handle, cx, "-");
        }
        for _ in 0..100 {
            executor.timer(Duration::from_millis(10)).await;
            if handle
                .read_with(cx, |v, _| v.resampling.ready_id().is_some())
                .unwrap()
            {
                break;
            }
        }
        handle
            .read_with(cx, |v, _| {
                assert_eq!(
                    v.settings.shrink_algorithm,
                    crate::resample::Algorithm::Nearest
                );
                assert!(v.resampling.ready_id().is_some());
                assert_ne!(
                    v.resampling.ready_id(),
                    v.image.as_ref().map(|image| image.id)
                );
            })
            .unwrap();
        key(handle, cx, "q");
        executor.timer(Duration::from_millis(200)).await;
        eprintln!(
            "PASS: settings auto-scroll, persisted interpolation selection and display resampling"
        );

        let initial_language = handle.read_with(cx, |v, _| v.settings.language).unwrap();
        let initial_label = tr!("settings");
        key(handle, cx, "ctrl-,");
        key(handle, cx, "2");
        for _ in 0..10 { key(handle, cx, "down"); }
        key(handle, cx, "right");
        key(handle, cx, "end");
        key(handle, cx, "enter");
        assert_eq!(tr!("settings"), initial_label);
        handle.read_with(cx, |v, _| {
            assert_eq!(v.settings_draft.as_ref().unwrap().language, Language::English);
            assert_eq!(v.settings.language, initial_language);
        }).unwrap();
        key(handle, cx, "escape");
        assert_eq!(tr!("settings"), initial_label);

        for (language, selection, expected_label) in [
            (Language::English, "end", "Settings"),
            (Language::Japanese, "home", "設定"),
            (Language::English, "end", "Settings"),
        ] {
            key(handle, cx, "ctrl-,");
            key(handle, cx, "2");
            for _ in 0..10 { key(handle, cx, "down"); }
            key(handle, cx, "right");
            key(handle, cx, selection);
            if language == Language::Japanese { key(handle, cx, "down"); }
            key(handle, cx, "enter");
            key(handle, cx, "enter");
            executor.timer(Duration::from_millis(150)).await;
            assert_eq!(tr!("settings"), expected_label);
            assert_eq!(Settings::read(&Settings::path().unwrap()).unwrap().language, language);
            if std::env::var_os("NAGAME_UI_LANGUAGE_SNAPSHOT").is_some() {
                key(handle, cx, "ctrl-,");
                key(handle, cx, "2");
                eprintln!("SNAPSHOT: language {language:?}");
                executor.timer(Duration::from_secs(3)).await;
                key(handle, cx, "escape");
            }
        }
        eprintln!("PASS: language draft, cancel, Japanese/English apply and persistence");
        // 補間の確認。物理の表示倍率を縮小（0.5）と拡大（1.5）にする。表示倍率は拡大率で割って決めるので、
        // どの画面の拡大率でも等倍にならず、縮小と拡大の両方の補間を確かめる。
        let device_scale = handle
            .update(cx, |_, window, _| window.scale_factor())
            .unwrap();
        for physical in [0.5, 1.5] {
            for algorithm in [crate::resample::Algorithm::Linear,crate::resample::Algorithm::Cubic,crate::resample::Algorithm::Lanczos3] {
                let old=handle.read_with(cx,|v,_|v.resampling.ready_id()).unwrap();
                handle.update(cx,|v,_,cx| {
                    v.view.fit=false;
                    v.view.zoom=physical / device_scale;
                    v.settings.shrink_algorithm=algorithm;
                    v.settings.enlarge_algorithm=algorithm;
                    cx.notify();
                }).unwrap();
                for _ in 0..200 {
                    executor.timer(Duration::from_millis(10)).await;
                    if handle.read_with(cx,|v,_|v.resampling.ready_id().is_some() && v.resampling.ready_id()!=old).unwrap(){break;}
                }
                handle.read_with(cx,|v,_| {
                    assert_ne!(v.resampling.ready_id(),old,"{algorithm:?} at {physical}x did not finish: {}",describe(v));
                    let image=v.resampling.ready_image().expect("filtered display image missing");
                    // 補間後の寸法は、元の寸法に物理の倍率を掛けたもの（丸めで1画素までずれうる）。
                    let size=image.size(0);
                    for (actual,source) in [(i32::from(size.width),v.dimensions[0]),(i32::from(size.height),v.dimensions[1])] {
                        let expected=source*physical;
                        assert!((actual as f32-expected).abs()<=1.,"{algorithm:?} at {physical}x: size {actual} is not {expected}");
                    }
                    let pixels=image.as_bytes(0).unwrap().as_chunks::<4>().0;
                    assert!(pixels.iter().all(|p|p[3]==255),"{algorithm:?} at {physical}x: opaque image lost alpha");
                    assert!(pixels.iter().any(|p|p[0]>200 || p[2]>200),"{algorithm:?} at {physical}x: image lost color");
                }).unwrap();
                executor.timer(Duration::from_millis(100)).await;
                eprintln!("PASS: {algorithm:?} at {physical}x filtered display preserves opacity and color");
                if std::env::var_os("NAGAME_UI_FILTER_SNAPSHOT").is_some() {
                    eprintln!("SNAPSHOT: {algorithm:?} {physical}x");
                    executor.timer(Duration::from_secs(3)).await;
                }
            }
        }
        let any: AnyWindowHandle = handle.into();
        any.update(cx, |_, window, _| window.remove_window())
            .unwrap();
    })
    .detach();
}
