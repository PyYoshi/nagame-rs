//! アニメーションの役割を通るテスト。テストバイナリー自身を補助プロセスとして起動し直す（静止画・
//! PDFのテストと同じ方式）。合成データだけを使う。

use super::*;
use crate::decode::gif::GifFrames;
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
/// 制限を確かめるテスト用の役割の名前（準備はアニメーションの役割と同じ関数を通る）。
const PROBE_ROLE: &str = "animation-probe";
/// うそをつく役割の名前（[`Lie`] を環境変数で選ぶ）。
const LIAR_ROLE: &str = "animation-liar";
const LIE_ENV: &str = "NAGAME_TEST_LIE";
/// 1辺16,384ピクセルのRGBA。
const LIMIT: u64 = 16384 * 16384 * 4;
/// 転送バッファーを保持する上限。
const TRANSFER: u64 = 32 << 20;

/// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
#[test]
fn helper_process() {
    if let Some(role) = std::env::var_os(ROLE_ENV) {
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

/// テストバイナリーの `animation::tests::helper_process` を、roleの補助プロセスとして動かす。
fn launch_role(role: &str) -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "animation::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, role)
}

/// テストごとに別の補助プロセスを使う。
fn client_with(transfer: u64) -> Client {
    Client::new(launch_role(ROLE), LIMIT, transfer)
}

fn client() -> Client {
    client_with(TRANSFER)
}

/// テストごとの一時ディレクトリー。
fn folder(name: &str) -> PathBuf {
    let folder =
        std::env::temp_dir().join(format!("nagame-animation-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// フレームiの色（RGBA）。
fn color(i: usize) -> [u8; 4] {
    [(i * 20) as u8, 255 - (i * 10) as u8, (i * 3) as u8, 255]
}

/// width×heightのフレームをframes枚持つGIF。フレームiは全面が [`color`] で、遅延は(i＋1)×10 ms。
fn gif_bytes(width: u16, height: u16, frames: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = ::gif::Encoder::new(&mut bytes, width, height, &[]).unwrap();
        for i in 0..frames {
            let mut rgba: Vec<u8> =
                std::iter::repeat_n(color(i), usize::from(width) * usize::from(height))
                    .flatten()
                    .collect();
            let mut frame = ::gif::Frame::from_rgba_speed(width, height, &mut rgba, 30);
            frame.delay = (i + 1) as u16;
            encoder.write_frame(&frame).unwrap();
        }
    }
    bytes
}

fn gif(path: &Path, width: u16, height: u16, frames: usize) {
    std::fs::write(path, gif_bytes(width, height, frames)).unwrap();
}

fn probe(client: &Client, path: &Path) -> Result<Canvas, Failure> {
    client.probe(path, LIMIT, Class::Open, || false)
}

fn pull(
    client: &Client,
    path: &Path,
    session: Session,
    position: u64,
    count: u32,
) -> Result<Pulled, Failure> {
    let canvas = probe(client, path)?;
    client.pull(
        path,
        session,
        position,
        count,
        canvas,
        LIMIT,
        Class::Open,
        || false,
    )
}

/// 引いたフレームの番号（色から）と遅延。全画素が同じ色であることも確かめる。
fn indices(pulled: &Pulled) -> Vec<(usize, u32)> {
    pulled
        .frames
        .iter()
        .map(|frame| {
            let first: [u8; 4] = frame.pixels[..4].try_into().unwrap();
            assert!(frame.pixels.as_chunks::<4>().0.iter().all(|p| *p == first));
            // BGRA。
            let index = (0..64)
                .find(|i| {
                    let [r, g, b, a] = color(*i);
                    first == [b, g, r, a]
                })
                .expect("a known color");
            (index, frame.delay)
        })
        .collect()
}

#[test]
fn frames_are_pulled_from_any_position_and_loops_are_read_again() {
    let client = client();
    let folder = folder("positions");
    let path = folder.join("ten.gif");
    gif(&path, 5, 3, 10);
    assert_eq!(
        probe(&client, &path).unwrap(),
        Canvas {
            width: 5,
            height: 3
        }
    );
    let session = client.session();
    // 先頭から、続きから（同じデコーダー）、ループの終わり（頼んだより少ない）。
    let first = pull(&client, &path, session, 0, 4).unwrap();
    assert_eq!(indices(&first), [(0, 10), (1, 20), (2, 30), (3, 40)]);
    assert_eq!(first.after, After::More);
    let next = pull(&client, &path, session, 4, 4).unwrap();
    assert_eq!(
        indices(&next).iter().map(|f| f.0).collect::<Vec<_>>(),
        [4, 5, 6, 7]
    );
    let last = pull(&client, &path, session, 8, 4).unwrap();
    assert_eq!(
        indices(&last).iter().map(|f| f.0).collect::<Vec<_>>(),
        [8, 9]
    );
    assert_eq!(last.after, After::End);
    // ループの読み直しは位置0の要求。
    let again = pull(&client, &path, session, 0, 2).unwrap();
    assert_eq!(
        indices(&again).iter().map(|f| f.0).collect::<Vec<_>>(),
        [0, 1]
    );
    // デコーダーを持っていない位置（別の番号、または飛んだ位置）は、先頭から読み飛ばす。
    let middle = pull(&client, &path, client.session(), 6, 3).unwrap();
    assert_eq!(
        indices(&middle).iter().map(|f| f.0).collect::<Vec<_>>(),
        [6, 7, 8]
    );
    let jump = pull(&client, &path, session, 7, 1).unwrap();
    assert_eq!(indices(&jump).iter().map(|f| f.0).collect::<Vec<_>>(), [7]);
    // 最後より先の位置は、0枚でループの終わり。
    let beyond = pull(&client, &path, client.session(), 12, 2).unwrap();
    assert!(beyond.frames.is_empty());
    assert_eq!(beyond.after, After::End);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn broken_gifs_end_after_the_frames_that_were_read() {
    let client = client();
    let folder = folder("broken");
    let bytes = gif_bytes(4, 4, 6);
    // 途中で終わる（最後のフレームの途中から先がない）。
    let path = folder.join("truncated.gif");
    std::fs::write(&path, &bytes[..bytes.len() - 12]).unwrap();
    let pulled = pull(&client, &path, client.session(), 0, 8).unwrap();
    assert_eq!(pulled.frames.len(), 5);
    assert!(
        matches!(pulled.after, After::Failed(Failure::Corrupt(Some(_)))),
        "{:?}",
        pulled.after
    );
    // 読み飛ばしている途中で壊れていれば、0枚でその失敗（先頭のフレームは読めた）。
    let skipped = pull(&client, &path, client.session(), 7, 2).unwrap();
    assert!(skipped.frames.is_empty());
    assert!(
        matches!(skipped.after, After::Failed(Failure::Corrupt(Some(_)))),
        "{:?}",
        skipped.after
    );
    // 最初のフレームから読めなければ、引く要求の失敗。
    let head = folder.join("head.gif");
    std::fs::write(&head, &bytes[..40]).unwrap();
    let canvas = probe(&client, &head).unwrap();
    let failure = client
        .pull(
            &head,
            client.session(),
            0,
            2,
            canvas,
            LIMIT,
            Class::Open,
            || false,
        )
        .err();
    assert!(
        matches!(failure, Some(Failure::Corrupt(Some(_)))),
        "{failure:?}"
    );
    // GIFでないファイルは調べるときに壊れている。
    let png = folder.join("not.gif");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nnot a gif").unwrap();
    assert!(matches!(
        probe(&client, &png),
        Err(Failure::Corrupt(Some(_)))
    ));
    std::fs::remove_dir_all(folder).unwrap();
}

/// 引きの先頭のフレームで壊れていても、ファイルの先頭のフレームでなければ0枚でその失敗（本体は
/// 読めたところでループを終える）。続きのデコーダーでも、新しい番号で読み飛ばしてからでも同じ。
#[test]
fn a_broken_frame_at_the_start_of_a_later_pull_ends_the_loop() {
    let client = client();
    let folder = folder("broken-pull");
    let bytes = gif_bytes(4, 4, 6);
    let path = folder.join("truncated.gif");
    std::fs::write(&path, &bytes[..bytes.len() - 12]).unwrap();
    let session = client.session();
    let head = pull(&client, &path, session, 0, 5).unwrap();
    assert_eq!(head.frames.len(), 5);
    assert_eq!(head.after, After::More);
    for (session, how) in [(session, "continuing"), (client.session(), "skipping")] {
        let pulled = pull(&client, &path, session, 5, 2).unwrap_or_else(|failure| {
            panic!("{how}: a request failure ({failure:?}) instead of the end of the loop")
        });
        assert!(pulled.frames.is_empty(), "{how}");
        assert!(
            matches!(pulled.after, After::Failed(Failure::Corrupt(Some(_)))),
            "{how}: {:?}",
            pulled.after
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 種を固定した乱数で作ったGIF（正常なものと、途中で切ったもの）を、乱数の位置・枚数で区切って
/// 引いた結果が、補助プロセスを通さずに先頭から1回で順に読んだ結果（枚数・画素・遅延・失敗の位置と
/// 種類）と同じ。同じセッションで続ける・セッションを変える（3つ目で古いデコーダーが捨てられる）・
/// 位置を飛ばす、を混ぜる。
#[test]
fn split_pulls_agree_with_one_sequential_read_on_random_gifs() {
    use ::gif::{DisposalMethod, Encoder, Frame as GifFrame};
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound.max(1)
    };
    let client = client();
    let folder = folder("split");
    let path = folder.join("random.gif");
    let (mut pulls, mut continued, mut ended_by_failure, mut failed_requests) = (0, 0, 0, 0);
    for case in 0..200 {
        let (width, height) = (1 + next(24) as u16, 1 + next(24) as u16);
        let palette: Vec<u8> = (0..16 * 3).map(|_| next(256) as u8).collect();
        let mut bytes = Vec::new();
        {
            let mut encoder = Encoder::new(&mut bytes, width, height, &palette).unwrap();
            for _ in 0..1 + next(10) {
                let (w, h) = (
                    1 + next(u64::from(width)) as u16,
                    1 + next(u64::from(height)) as u16,
                );
                let frame = GifFrame {
                    left: next(u64::from(width)) as u16,
                    top: next(u64::from(height)) as u16,
                    width: w,
                    height: h,
                    dispose: [
                        DisposalMethod::Any,
                        DisposalMethod::Keep,
                        DisposalMethod::Background,
                        DisposalMethod::Previous,
                    ][next(4) as usize],
                    transparent: (next(2) == 0).then(|| next(16) as u8),
                    delay: next(50) as u16,
                    buffer: (0..u32::from(w) * u32::from(h))
                        .map(|_| next(16) as u8)
                        .collect::<Vec<_>>()
                        .into(),
                    ..GifFrame::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
        }
        // 半分は途中で切る（ヘッダーとパレットの後のどこか）。
        if next(2) == 0 {
            let header = 13 + palette.len() as u64;
            let cut = header + next(bytes.len() as u64 - header);
            bytes.truncate(cut as usize);
        }
        std::fs::write(&path, &bytes).unwrap();
        // 1回で順に読む（補助プロセスを通さない）。ヘッダーまでで切れていれば、調べるときに同じ失敗。
        let (mut frames, file) = match GifFrames::open(File::open(&path).unwrap(), LIMIT) {
            Ok(opened) => opened,
            Err(refused) => {
                let refused = crate::still::refused(refused, LIMIT);
                assert_eq!(probe(&client, &path), Err(refused), "case {case}");
                continue;
            }
        };
        let frame_bytes = frames.frame_bytes();
        let (expected, end) = frames.lend(file, |frames| {
            let mut expected = Vec::new();
            loop {
                let mut out = vec![0; frame_bytes];
                match frames.next_frame(Some(&mut out)) {
                    Some(Ok(delay)) => expected.push((out, delay)),
                    Some(Err(refused)) => break (expected, Some(refused)),
                    None => break (expected, None),
                }
            }
        });
        let readable = expected.len() as u64;
        let end = end.map(|refused| crate::still::refused(refused, LIMIT));
        let canvas = probe(&client, &path).unwrap();
        let most = (PULL_BYTES / canvas.bytes()).clamp(1, 8);
        // 各セッションと、続きから引くならその位置。
        let mut sessions: Vec<(Session, Option<u64>)> = Vec::new();
        for step in 0..1 + next(8) {
            let choice = next(sessions.len() as u64 + 1) as usize;
            if choice == sessions.len() {
                sessions.push((client.session(), Some(0)));
            }
            let (session, continuation) = sessions[choice];
            let position = match continuation {
                Some(position) if next(3) != 0 => {
                    continued += 1;
                    position
                }
                _ => next(readable + 3),
            };
            let count = 1 + next(most) as u32;
            let context = format!("case {case} step {step}: {position}+{count} of {readable}");
            let result = client.pull(
                &path,
                session,
                position,
                count,
                canvas,
                LIMIT,
                Class::Open,
                || false,
            );
            pulls += 1;
            sessions[choice].1 = None;
            let pulled = match result {
                // ファイルの先頭のフレームから読めないときだけ、要求の失敗。
                Err(failure) => {
                    assert_eq!((readable, Some(failure)), (0, end.clone()), "{context}");
                    failed_requests += 1;
                    continue;
                }
                Ok(pulled) => pulled,
            };
            assert!(readable > 0 || end.is_none(), "{context}");
            let written = u64::from(count).min(readable.saturating_sub(position));
            assert_eq!(pulled.frames.len() as u64, written, "{context}");
            for (index, frame) in pulled.frames.iter().enumerate() {
                let (pixels, delay) = &expected[position as usize + index];
                assert!(frame.pixels == *pixels, "{context}: frame {index}");
                assert_eq!(frame.delay, *delay, "{context}: frame {index}");
            }
            let after = if position + u64::from(count) <= readable {
                After::More
            } else {
                end.clone().map_or(After::End, After::Failed)
            };
            assert_eq!(pulled.after, after, "{context}");
            ended_by_failure += usize::from(matches!(after, After::Failed(_)));
            if after == After::More {
                sessions[choice].1 = Some(position + written);
            }
        }
    }
    // 偏りの確認用（続きから引いた数、失敗で終わった引き、要求の失敗の数）。
    eprintln!(
        "{pulls} pulls, {continued} continued, {ended_by_failure} ended by a failure, \
         {failed_requests} failed"
    );
    assert!(continued > 100 && ended_by_failure > 50 && failed_requests > 0);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn canvases_beyond_the_limits_are_refused_before_pulling() {
    let client = client();
    let folder = folder("limits");
    let path = folder.join("small.gif");
    gif(&path, 6, 5, 2);
    // 1フレームの展開上限（6×5×4＝120バイト）。
    assert_eq!(
        client.probe(&path, 119, Class::Open, || false).err(),
        Some(Failure::Limit(119))
    );
    assert!(client.probe(&path, 120, Class::Open, || false).is_ok());
    // 1辺が16,384を超えるキャンバス（論理画面の幅を書き換える）と、幅が0のキャンバス。
    let mut bytes = gif_bytes(6, 5, 1);
    bytes[6..8].copy_from_slice(&20_000u16.to_le_bytes());
    let wide = folder.join("wide.gif");
    std::fs::write(&wide, &bytes).unwrap();
    assert_eq!(probe(&client, &wide).err(), Some(Failure::Oversize));
    bytes[6..8].copy_from_slice(&0u16.to_le_bytes());
    let empty = folder.join("empty.gif");
    std::fs::write(&empty, &bytes).unwrap();
    assert_eq!(probe(&client, &empty).err(), Some(Failure::Size));
    // 呼び出し側が作ったキャンバスも、送る前に検査し直す。上限は本体が決めた値を添える。
    let canvas = Canvas {
        width: 6,
        height: 5,
    };
    let pull = |canvas, count, limit| {
        client.pull(
            &path,
            client.session(),
            0,
            count,
            canvas,
            limit,
            Class::Open,
            || false,
        )
    };
    assert_eq!(pull(canvas, 1, 119).err(), Some(Failure::Limit(119)));
    assert_eq!(
        pull(
            Canvas {
                width: 0,
                height: 5
            },
            1,
            LIMIT
        )
        .err(),
        Some(Failure::Size)
    );
    assert_eq!(
        pull(
            Canvas {
                width: 16385,
                height: 1
            },
            1,
            LIMIT
        )
        .err(),
        Some(Failure::Oversize)
    );
    // キャンバスの寸法が調べたときと違う（調べた後でファイルが変わった）なら、書かずに壊れている。
    let other = pull(
        Canvas {
            width: 5,
            height: 6,
        },
        1,
        LIMIT,
    )
    .err();
    assert!(
        matches!(other, Some(Failure::Corrupt(Some(_)))),
        "{other:?}"
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// 本体の使い方の誤り（0枚、多すぎる枚数、合計がチャンク1つを超える複数枚）は、送らずに失敗する。
/// 開発ビルドでは仲介スレッドの仕事の中でパニックし、レーンが受け止めて異常終了として返す。
#[test]
fn pulls_larger_than_a_chunk_are_a_bug_in_the_viewer() {
    let client = client();
    let folder = folder("invalid");
    let path = folder.join("frames.gif");
    gif(&path, 4, 4, 2);
    let pull = |canvas, count| {
        client.pull(
            &path,
            client.session(),
            0,
            count,
            canvas,
            LIMIT,
            Class::Open,
            || false,
        )
    };
    let small = Canvas {
        width: 4,
        height: 4,
    };
    let large = Canvas {
        width: 2048,
        height: 2048,
    };
    let expected = if cfg!(debug_assertions) {
        Failure::Crashed
    } else {
        Failure::Io
    };
    for (canvas, count) in [(small, 0), (small, MAX_PULL + 1), (large, 2)] {
        client.forget(&crate::Target::of(&path));
        assert_eq!(pull(canvas, count).err(), Some(expected.clone()), "{count}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn frames_beyond_the_transfer_buffer_arrive_in_bands() {
    let folder = folder("bands");
    let path = folder.join("wide.gif");
    // 1フレーム 300×200×4＝240,000バイト。転送バッファーは1ページ（4096バイト）。
    gif(&path, 300, 200, 3);
    let reference = client();
    let banded = client_with(4096);
    let session = banded.session();
    for position in 0..3 {
        let whole = pull(&reference, &path, reference.session(), position, 1).unwrap();
        let pulled = pull(&banded, &path, session, position, 1).unwrap();
        assert_eq!(pulled.frames.len(), 1);
        assert!(pulled.frames[0].pixels == whole.frames[0].pixels);
        assert_eq!(indices(&pulled)[0].0, position as usize);
    }
    assert_eq!(banded.transfer_bytes(), 4096);
    // ループの終わり（0枚）は、残りの帯を頼まずに終わる。補助プロセスは止めない。
    let rss = banded.helper_rss();
    let end = pull(&banded, &path, session, 3, 1).unwrap();
    assert!(end.frames.is_empty() && end.after == After::End);
    assert_ne!(rss, 0);
    let again = pull(&banded, &path, session, 0, 1).unwrap();
    assert_eq!(indices(&again)[0].0, 0);
    std::fs::remove_dir_all(folder).unwrap();
}

/// 帯に分けて運ぶ引きで、書いた枚数が頼んだ枚数より少ない（k＜n）とき、補助プロセスは本体が読む
/// 最後の帯（書いたフレームの終わり）を書いたら出力を捨てる（次の出力まで、ヒープに持ち続けない）。
/// 補助プロセスの常駐メモリーで確かめる（出力は16 MiB、書いたのは8 MiB）。
#[test]
fn a_short_pull_in_bands_does_not_keep_the_output() {
    let folder = folder("short-bands");
    let path = folder.join("large.gif");
    // 1フレーム 2048×1024×4＝8 MiB、1フレームだけ。転送バッファーは1 MiB（16帯のうち8帯を読む）。
    gif(&path, 2048, 1024, 1);
    let client = client_with(1 << 20);
    // レーンは仕事の後に補助プロセスの常駐メモリーを読む。2回調べれば、1回目の後（補助プロセスが
    // 前の仕事の後始末を終えた後）に読んだ値が見える。
    let rss = || {
        for _ in 0..2 {
            probe(&client, &path).unwrap();
        }
        client.helper_rss()
    };
    let before = rss();
    assert_ne!(before, 0);
    let pulled = pull(&client, &path, client.session(), 0, 2).unwrap();
    assert_eq!(indices(&pulled), [(0, 10)]);
    assert_eq!(pulled.after, After::End);
    let after = rss();
    assert!(
        after < before + (4 << 20),
        "the helper kept the output: {before} → {after} bytes"
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// キャンバスより大きい範囲のフレームを読んだデコーダーは、その範囲の領域を持ち越さない（続きが
/// あってデコーダーを持ち続けても、補助プロセスに残るのはキャンバスと、キャンバス1枚分までの
/// 索引だけ）。16×16のキャンバスで、先頭のフレームの範囲だけが4800×4800（索引で22 MiB）。
#[test]
fn a_large_frame_rectangle_is_not_kept_between_pulls() {
    let folder = folder("large-rect");
    let path = folder.join("small-canvas.gif");
    let mut bytes = Vec::new();
    {
        let mut encoder = ::gif::Encoder::new(&mut bytes, 16, 16, &[0, 0, 0, 255, 0, 0]).unwrap();
        for (width, height) in [(4800, 4800), (16, 16)] {
            let frame = ::gif::Frame {
                width,
                height,
                buffer: vec![1; usize::from(width) * usize::from(height)].into(),
                ..::gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
    }
    std::fs::write(&path, bytes).unwrap();
    let client = client();
    // レーンは仕事の後に補助プロセスの常駐メモリーを読む。2回調べれば、1回目の後に読んだ値が見える。
    let rss = || {
        for _ in 0..2 {
            probe(&client, &path).unwrap();
        }
        client.helper_rss()
    };
    let before = rss();
    let pulled = pull(&client, &path, client.session(), 0, 1).unwrap();
    assert_eq!(pulled.frames.len(), 1);
    assert_eq!(pulled.after, After::More);
    let after = rss();
    assert!(
        after < before + (8 << 20),
        "the decoder kept the rectangle: {before} → {after} bytes"
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn playback_and_saving_pull_alternately_and_a_third_session_still_reads() {
    let client = client();
    let folder = folder("sessions");
    let path = folder.join("frames.gif");
    gif(&path, 8, 8, 12);
    let (play, save, third) = (client.session(), client.session(), client.session());
    let mut positions = [0u64; 3];
    // 3つの番号で交互に引く（補助プロセスは2つまで持ち、古いものを捨てる。捨てられた番号は
    // 先頭から開いて読み飛ばす）。どの番号も、続きのフレームを正しく受け取る。
    for round in 0..4 {
        for (index, session) in [play, save, third].into_iter().enumerate() {
            if index == 2 && round % 2 == 1 {
                continue;
            }
            let pulled = pull(&client, &path, session, positions[index], 3).unwrap();
            let got: Vec<_> = indices(&pulled).iter().map(|f| f.0).collect();
            let start = positions[index] as usize;
            let expected: Vec<_> = (start..(start + 3).min(12)).collect();
            assert_eq!(got, expected, "round {round} session {index}");
            positions[index] = (positions[index] + 3) % 12;
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_stopped_helper_recovers_with_the_same_request() {
    let client = client();
    let folder = folder("recover");
    let path = folder.join("frames.gif");
    gif(&path, 8, 8, 9);
    let session = client.session();
    let first = pull(&client, &path, session, 0, 3).unwrap();
    assert_eq!(indices(&first).len(), 3);
    // 補助プロセスを止める（デコーダーも消える）。同じ要求で、先頭から読み飛ばして続きを返す。
    client.role.trim();
    let start = Instant::now();
    while client.helper_rss() != 0 && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.helper_rss(), 0);
    let next = pull(&client, &path, session, 3, 3).unwrap();
    assert_eq!(
        indices(&next).iter().map(|f| f.0).collect::<Vec<_>>(),
        [3, 4, 5]
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// 再生の引きは「現在」で、最新の1件だけを待たせる。前のGIFの待っていた引きは中止として返る。
#[test]
fn a_waiting_playback_pull_is_cancelled_by_the_next_gif() {
    let client = Arc::new(client());
    let folder = folder("current");
    let slow = folder.join("slow.gif");
    // 補助プロセスを忙しくする大きいGIF（先頭からノイズのフレームを読み飛ばす）。
    {
        let mut bytes = Vec::new();
        let palette: Vec<u8> = (0..=255u8).flat_map(|i| [i, i ^ 0x5a, 255 - i]).collect();
        let mut encoder = ::gif::Encoder::new(&mut bytes, 1024, 1024, &palette).unwrap();
        let mut state = 0x2545_f491u32;
        for _ in 0..24 {
            let mut frame = ::gif::Frame {
                width: 1024,
                height: 1024,
                ..::gif::Frame::default()
            };
            frame.buffer = (0..1024 * 1024)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state as u8
                })
                .collect::<Vec<_>>()
                .into();
            encoder.write_frame(&frame).unwrap();
        }
        drop(encoder);
        std::fs::write(&slow, bytes).unwrap();
    }
    let (previous, next) = (folder.join("previous.gif"), folder.join("next.gif"));
    gif(&previous, 4, 4, 3);
    gif(&next, 4, 4, 3);
    let canvas = Canvas {
        width: 4,
        height: 4,
    };
    let slow_canvas = probe(&client, &slow).unwrap();
    let busy = {
        let (client, slow) = (client.clone(), slow.clone());
        std::thread::spawn(move || {
            client.pull(
                &slow,
                client.session(),
                23,
                1,
                slow_canvas,
                LIMIT,
                Class::Open,
                || false,
            )
        })
    };
    std::thread::sleep(Duration::from_millis(30));
    let waiting = {
        let (client, previous) = (client.clone(), previous.clone());
        std::thread::spawn(move || {
            client.pull(
                &previous,
                client.session(),
                0,
                1,
                canvas,
                LIMIT,
                Class::Current,
                || false,
            )
        })
    };
    std::thread::sleep(Duration::from_millis(30));
    let latest = client
        .pull(
            &next,
            client.session(),
            0,
            1,
            canvas,
            LIMIT,
            Class::Current,
            || false,
        )
        .unwrap();
    assert_eq!(latest.frames.len(), 1);
    assert_eq!(waiting.join().unwrap().err(), Some(Failure::Cancelled));
    assert!(busy.join().unwrap().is_ok());
    // 待つのをやめた呼び出し側も、中止として返る。
    let cancelled = Arc::new(AtomicBool::new(true));
    let result = client.pull(
        &next,
        client.session(),
        0,
        1,
        canvas,
        LIMIT,
        Class::Current,
        || cancelled.load(Ordering::Relaxed),
    );
    assert_eq!(result.err(), Some(Failure::Cancelled));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn responses_are_checked_and_helpers_cannot_claim_host_failures() {
    for claim in ["Cancelled", "Crashed", "Timeout", "Startup", "Library"] {
        let json = format!(r#"{{"Failed":"{claim}"}}"#);
        assert!(serde_json::from_str::<Response>(&json).is_err(), "{claim}");
        let json = format!(
            r#"{{"Pulled":{{"frames":0,"delays":[],"next":{{"Failed":"{claim}"}},"micros":0}}}}"#
        );
        assert!(serde_json::from_str::<Response>(&json).is_err(), "{claim}");
    }
    let reply = |frames, delays: &[u32], next| Response::Pulled {
        frames,
        delays: delays.to_vec(),
        next,
        micros: 1,
    };
    // 頼んだ枚数以下、遅延の数が枚数と同じ、遅延の範囲、続きがあるなら頼んだ枚数を書いた。
    assert!(pulled(reply(2, &[10, 20], Next::More), 2, LIMIT).is_ok());
    assert!(pulled(reply(1, &[MAX_DELAY_MS], Next::End), 2, LIMIT).is_ok());
    for (frames, delays, next) in [
        (3, &[1, 2, 3][..], Next::More),
        (2, &[1][..], Next::End),
        (1, &[MAX_DELAY_MS + 1][..], Next::End),
        (1, &[1][..], Next::More),
        (0, &[][..], Next::More),
    ] {
        assert_eq!(
            pulled(reply(frames, delays, next), 2, LIMIT).err(),
            Some(Failure::Corrupt(None)),
            "{frames} {delays:?}"
        );
    }
    // 補助プロセスが名乗った失敗。上限は本体が送った値を添え、詳細の文は表示できる形にする。
    let (_, after, _) = pulled(
        reply(
            0,
            &[],
            Next::Failed(Refused::Corrupt("\u{1b}[31mbad\u{7}".into())),
        ),
        2,
        LIMIT,
    )
    .unwrap();
    assert_eq!(
        after,
        After::Failed(Failure::Corrupt(Some("[31mbad".into())))
    );
    assert_eq!(
        pulled(Response::Failed(Refused::Limit), 1, 1234).err(),
        Some(Failure::Limit(1234))
    );
    assert_eq!(
        pulled(Response::Sent, 1, LIMIT).err(),
        Some(Failure::Corrupt(None))
    );
    // 調べる応答: 1辺の範囲と展開上限。違う種類の応答と記述子は壊れている。
    assert_eq!(
        probed(
            Response::Probed {
                width: 4,
                height: 4
            },
            vec![],
            63
        )
        .err(),
        Some(Failure::Limit(63))
    );
    assert_eq!(
        probed(
            Response::Probed {
                width: 0,
                height: 4
            },
            vec![],
            LIMIT
        )
        .err(),
        Some(Failure::Size)
    );
    assert_eq!(
        probed(Response::Sent, vec![], LIMIT).err(),
        Some(Failure::Corrupt(None))
    );
    let extra: Vec<OwnedFd> = vec![std::fs::File::open("/proc/self/exe").unwrap().into()];
    assert_eq!(
        probed(
            Response::Probed {
                width: 4,
                height: 4
            },
            extra,
            LIMIT
        )
        .err(),
        Some(Failure::Corrupt(None))
    );
}

/// うそのつき方（環境変数で選ぶ）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lie {
    /// 頼まれたより多い枚数を書いたと答え、バッファーの全体を書く。
    MoreFrames,
    /// 遅延の数を枚数と違えて答える。
    Delays,
    /// 続きの帯にも最初の帯の応答を返す。
    Bands,
    /// 調べると、毎回違うキャンバスの寸法を答える。
    Canvas,
    /// 引く要求に応答しない。
    Silent,
    /// どの位置でも、頼まれた枚数を書いて「続きがある」と答える（ループが終わらない）。
    Forever,
}

impl Lie {
    fn name(self) -> &'static str {
        match self {
            Self::MoreFrames => "more-frames",
            Self::Delays => "delays",
            Self::Bands => "bands",
            Self::Canvas => "canvas",
            Self::Silent => "silent",
            Self::Forever => "forever",
        }
    }
}

/// うそをつく補助プロセス（乗っ取られたものの代わり）。準備はアニメーションの役割と同じ。
fn liar_role() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    if helper::prepare(&connection).is_none() {
        return 1;
    }
    let lie = std::env::var(LIE_ENV).unwrap_or_default();
    let mut outgoing = nagame_helper::Outgoing::default();
    let mut probes = 0;
    connection.serve(|request, fds| {
        let response = match (request, fds) {
            (Request::Probe { .. }, _) => {
                probes += 1;
                let width = if lie == Lie::Canvas.name() {
                    3 + probes
                } else {
                    4
                };
                Response::Probed { width, height: 4 }
            }
            (Request::Pull { count, band, .. }, fds) => {
                if lie == Lie::Silent.name() {
                    std::thread::sleep(Duration::from_secs(60));
                }
                let mut fds = fds.into_iter();
                if band.offset == 0 {
                    fds.next();
                }
                let total = band.length.max(band.offset + band.length);
                let total = total.max(u64::from(count) * 64);
                let fill = |target: &mut [u8]| {
                    target.fill(0xff);
                    Ok::<_, Refused>(())
                };
                let _ = outgoing.write(band, fds.next(), total, fill);
                if band.offset > 0 && lie != Lie::Bands.name() {
                    Response::Sent
                } else {
                    let frames = if lie == Lie::MoreFrames.name() {
                        count + 1
                    } else {
                        count
                    };
                    let delays = if lie == Lie::Delays.name() { 0 } else { frames };
                    Response::Pulled {
                        frames,
                        delays: vec![10; delays as usize],
                        next: Next::More,
                        micros: 0,
                    }
                }
            }
        };
        (response, nagame_helper::Afterwards::Nothing)
    })
}

fn liar(lie: Lie, transfer: u64) -> Client {
    let mut client = Client::new(
        launch_role(LIAR_ROLE).env(LIE_ENV, lie.name()),
        LIMIT,
        transfer,
    );
    client.pull_timeout = Duration::from_millis(300);
    client
}

/// 補助プロセスが「続きがある」と答え続けても、再生（「現在」）と保存の読み直し（「開く」）の引きは、
/// 本体が開いた入力の大きさから決まる枚数（大きさ÷12。GIFの1フレームは12バイト以上）に届いたところで、
/// 壊れた応答として止まる。
#[test]
fn endless_pulls_stop_at_the_frames_the_file_can_hold() {
    let client = liar(Lie::Forever, TRANSFER);
    let folder = folder("endless");
    let path = folder.join("four.gif");
    gif(&path, 4, 4, 4);
    let most = std::fs::metadata(&path).unwrap().len() / 12;
    let canvas = probe(&client, &path).unwrap();
    for class in [Class::Current, Class::Open] {
        let session = client.session();
        let mut position = 0;
        let failure = loop {
            assert!(
                position <= most * 2,
                "{class:?}: still pulling at {position} (the file holds fewer than {most} frames)"
            );
            match client.pull(&path, session, position, 4, canvas, LIMIT, class, || false) {
                Ok(pulled) => {
                    assert_eq!(pulled.after, After::More);
                    position += pulled.frames.len() as u64;
                }
                Err(failure) => break failure,
            }
        };
        assert_eq!(failure, Failure::Corrupt(None), "{class:?}");
        assert!(
            position < most && position + 4 >= most,
            "{class:?}: {position} of {most}"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 補助プロセスがうそをついても、本体は頼んだ範囲を超えて読まず、確保もしない（受け取るのは
/// 検査した寸法と頼んだ枚数の分だけで、応答の検査で断る）。応答しない補助プロセスは時間切れで止める。
#[test]
fn lying_helpers_are_refused_within_the_requested_range() {
    let folder = folder("liar");
    let path = folder.join("frames.gif");
    gif(&path, 4, 4, 4);
    let canvas = Canvas {
        width: 4,
        height: 4,
    };
    let pull_with = |client: &Client, count| {
        client.pull(
            &path,
            client.session(),
            0,
            count,
            canvas,
            LIMIT,
            Class::Open,
            || false,
        )
    };
    // 正直な形の応答は受け取る（この役割は白い画素を書く）。
    let honest = liar(Lie::Canvas, TRANSFER);
    let pulled = pull_with(&honest, 2).unwrap();
    assert_eq!(pulled.frames.len(), 2);
    assert!(
        pulled
            .frames
            .iter()
            .all(|f| f.pixels.len() == 64 && f.pixels.iter().all(|b| *b == 0xff))
    );
    // 調べるたびに寸法が変わる。本体は調べた値を検査して使い、引くときは自分が渡した寸法で読む。
    assert_eq!(
        probe(&honest, &path).unwrap(),
        Canvas {
            width: 4,
            height: 4
        }
    );
    assert_eq!(
        probe(&honest, &path).unwrap(),
        Canvas {
            width: 5,
            height: 4
        }
    );
    for lie in [Lie::MoreFrames, Lie::Delays] {
        let client = liar(lie, TRANSFER);
        assert_eq!(
            pull_with(&client, 2).err(),
            Some(Failure::Corrupt(None)),
            "{lie:?}"
        );
    }
    // 帯に分けて運ぶとき（1ページの転送バッファー）、続きの帯の応答が違えば断る。
    let bands = liar(Lie::Bands, 4096);
    let wide = Canvas {
        width: 64,
        height: 64,
    };
    let result = bands.pull(
        &path,
        bands.session(),
        0,
        1,
        wide,
        LIMIT,
        Class::Open,
        || false,
    );
    assert_eq!(result.err(), Some(Failure::Corrupt(None)));
    // 応答しない補助プロセスは、期限で止めて時間切れにする。
    let silent = liar(Lie::Silent, TRANSFER);
    let start = Instant::now();
    assert_eq!(pull_with(&silent, 1).err(), Some(Failure::Timeout));
    assert!(start.elapsed() < Duration::from_secs(10));
    std::fs::remove_dir_all(folder).unwrap();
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
    let Some(report) = helper::prepare(&connection) else {
        return 1;
    };
    loop {
        let response = match connection.recv::<ProbeRequest>() {
            Ok((ProbeRequest::Probe, fds)) => {
                let (Some(received), Some(memory)) = (fds.first(), fds.get(1)) else {
                    return 1;
                };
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

#[test]
fn the_animation_role_cannot_open_files_or_start_threads() {
    // 役割が足す項目も、基本の項目と同じ検査に乗る。
    sandbox::verify_rules(&helper::rules());
    let lane = Lane::<ProbeRole>::new(
        "animation-probe",
        launch_role(PROBE_ROLE),
        settings(data_limit(LIMIT), TRANSFER),
    );
    let folder = folder("probe");
    let path = folder.join("input.gif");
    gif(&path, 4, 4, 1);
    let reply = lane
        .call(
            nagame_helper::open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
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
    // 読み取りを許すパスはなく、開くこと自体をseccompで拒否する（Landlockがなくても読めない）。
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
    // スレッドを作れない（PDFの役割と同じ）。
    assert!(probe.thread_denied, "{probe:?}");
    assert_eq!(
        probe.limits[0],
        [data_limit(LIMIT), data_limit(LIMIT)],
        "{probe:?}"
    );
    assert_eq!(probe.limits[1..4], [[0, 0]; 3], "{probe:?}");
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn recorded_crashes_and_timeouts_are_retried_after_forgetting_the_target() {
    let folder = folder("forget");
    let path = folder.join("frames.gif");
    gif(&path, 4, 4, 2);
    let mut client = client();
    let canvas = probe(&client, &path).unwrap();
    client.pull_timeout = Duration::ZERO;
    let pull = |client: &Client| {
        client.pull(
            &path,
            client.session(),
            0,
            1,
            canvas,
            LIMIT,
            Class::Current,
            || false,
        )
    };
    for _ in 0..CRASH_LIMIT {
        assert_eq!(pull(&client).err(), Some(Failure::Timeout));
    }
    client.pull_timeout = PULL_TIMEOUT;
    assert_eq!(pull(&client).err(), Some(Failure::Timeout));
    client.forget(&crate::Target::of(&path));
    assert_eq!(pull(&client).unwrap().frames.len(), 1);
    std::fs::remove_dir_all(folder).unwrap();
}

/// 試験用の異常終了（featureの `fault-injection`。`ui-smoke` だけが有効にする）。GIFの終わりの後の
/// 目印で、補助プロセスが落ちる位置が決まる。
#[cfg(feature = "fault-injection")]
#[test]
fn fault_markers_crash_the_animation_helper_where_the_ui_check_expects() {
    let client = client();
    let folder = folder("fault");
    let marked = |name: &str, marker: &[u8]| {
        let path = folder.join(name);
        std::fs::write(&path, [gif_bytes(4, 4, 4), marker.to_vec()].concat()).unwrap();
        path
    };
    // 1回だけ: 持っているデコーダーで位置1を続きから引くと落ち、同じ要求をもう一度送ると、起動し
    // 直した補助プロセスが先頭から読み飛ばして返す。
    let once = marked("once.gif", b"NAGAME-FAULT-INJECTION-ONCE");
    let session = client.session();
    assert_eq!(pull(&client, &once, session, 0, 1).unwrap().frames.len(), 1);
    assert_eq!(
        pull(&client, &once, session, 1, 2).err(),
        Some(Failure::Crashed)
    );
    let again = pull(&client, &once, session, 1, 2).unwrap();
    assert_eq!(
        indices(&again).iter().map(|f| f.0).collect::<Vec<_>>(),
        [1, 2]
    );
    // 毎回: 先頭は読めて、位置1以降は落ちる。2回落ちたら、その対象は試さない。
    let always = marked("always.gif", b"NAGAME-FAULT-INJECTION");
    let session = client.session();
    assert_eq!(
        pull(&client, &always, session, 0, 1).unwrap().frames.len(),
        1
    );
    for _ in 0..3 {
        assert_eq!(
            pull(&client, &always, session, 1, 1).err(),
            Some(Failure::Crashed)
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 展開上限ちょうどのキャンバス（4096×8192＝128 MiB。転送バッファーより大きいので帯で運ぶ）のGIFを、
/// 2つのセッションで交互に引く。補助プロセスのメモリー上限（ハードリミット）を式の
/// 「展開上限×4＋256 MiB」より小さい「展開上限×4＋128 MiB」にしても、異常終了せずに読める
/// （補助プロセスが持つのは、使っていないデコーダーのキャンバス1枚＋引くデコーダーのキャンバスと
/// 範囲＋帯で運ぶ出力の4枚分と、ライブラリーなどの分）。
/// 展開上限ちょうど（1フレーム128 MiB＝転送バッファーより大きいので帯で運ぶ）のキャンバスのGIFを
/// 書く（3フレーム、範囲はキャンバス全体）。metadataが0でなければ、先頭のフレームの前にXMPとICCの
/// アプリケーション拡張を、それぞれmetadataバイト（255バイトの小区画の並び）置く。
fn frame_limit_gif(path: &Path, metadata: usize) -> u64 {
    const FRAME: u64 = 4096 * 8192 * 4;
    let mut bytes = Vec::new();
    let palette: Vec<u8> = (0..4u8).flat_map(|i| [i * 60, 255 - i * 60, 30]).collect();
    let mut encoder = ::gif::Encoder::new(&mut bytes, 4096, 8192, &palette).unwrap();
    for i in 0..3u8 {
        let mut frame = ::gif::Frame {
            width: 4096,
            height: 8192,
            ..::gif::Frame::default()
        };
        frame.buffer = vec![i; 4096 * 8192].into();
        encoder.write_frame(&frame).unwrap();
    }
    drop(encoder);
    if metadata > 0 {
        let mut extensions = Vec::new();
        for name in [b"XMP DataXMP", b"ICCRGBG1012"] {
            extensions.extend_from_slice(&[0x21, 0xff, 11]);
            extensions.extend_from_slice(name);
            for _ in 0..metadata / 255 {
                extensions.push(255);
                extensions.extend(std::iter::repeat_n(b'x', 255));
            }
            extensions.push(0);
        }
        // ヘッダー13バイトと大域パレット（4色＝12バイト）の後。
        bytes.splice(25..25, extensions);
    }
    std::fs::write(path, bytes).unwrap();
    FRAME
}

/// pathのGIF（1フレームframeバイト）を、補助プロセスのメモリー上限（ハードリミット）をdata_limitに
/// して、再生と保存の2つの番号で交互に引き、途中で3つ目の番号でも引く（一覧が満杯のときに新しい
/// デコーダーを開く）。最初に失敗した引きを返す。
fn pull_three_sessions(path: &Path, frame: u64, data_limit: u64) -> Result<(), String> {
    let client = Client::new(launch_role(ROLE), frame, TRANSFER);
    client.role.set_data_limit(data_limit);
    let canvas = client.probe(path, frame, Class::Open, || false).unwrap();
    assert_eq!(canvas.bytes(), frame);
    let (play, save, third) = (client.session(), client.session(), client.session());
    let steps = [
        (play, 0),
        (save, 0),
        (play, 1),
        (save, 1),
        (third, 0),
        (play, 2),
        (save, 2),
    ];
    for (step, (session, position)) in steps.into_iter().enumerate() {
        let pulled = client
            .pull(
                path,
                session,
                position,
                1,
                canvas,
                frame,
                Class::Open,
                || false,
            )
            .map_err(|failure| format!("step {step}: {failure:?}"))?;
        assert_eq!(pulled.frames.len(), 1, "{step}");
        assert_eq!(pulled.frames[0].pixels.len() as u64, frame);
    }
    Ok(())
}

/// gifクレートはXMPとICCのアプリケーション拡張を、それぞれ `memory_limit`（50 MB）までデコーダーの
/// 中に集めて持ち続ける。各49 MBを持つ展開上限ちょうどのGIFを2つの番号で交互に引いても、製品の
/// メモリー上限（展開上限×4＋256 MiB）の中で動く。
#[test]
fn metadata_kept_by_two_decoders_fits_within_the_product_data_limit() {
    let folder = folder("metadata");
    let path = folder.join("metadata.gif");
    let frame = frame_limit_gif(&path, 49_000_000);
    let client = Client::new(launch_role(ROLE), frame, TRANSFER);
    let canvas = client.probe(&path, frame, Class::Open, || false).unwrap();
    let (play, save) = (client.session(), client.session());
    for position in 0..3 {
        for session in [play, save] {
            let pulled = client
                .pull(
                    &path,
                    session,
                    position,
                    1,
                    canvas,
                    frame,
                    Class::Open,
                    || false,
                )
                .unwrap_or_else(|failure| panic!("{position}: {failure:?}"));
            assert_eq!(pulled.frames.len(), 1, "{position}");
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// 補助プロセスが持つ量は、展開上限Lちょうどのキャンバスで、使っていないデコーダー（キャンバス＋
/// 持ち越すキャンバス1枚分の索引＝1.25L）、引くデコーダー（同じく1.25L）、帯で運ぶ出力（L）の
/// 3.5Lと、ライブラリー等（実測で8 MiB未満）まで。3つ目の番号で引いても（開く前に一覧を減らす）
/// 変わらない。式に小さい余裕（32 MiB）を足したハードリミットで通り、3Lでは異常終了する（上限が
/// 効いていて、余裕に隠れていないこと）。
#[test]
fn sessions_at_the_frame_limit_fit_within_the_data_limit() {
    let folder = folder("memory");
    let path = folder.join("large.gif");
    let frame = frame_limit_gif(&path, 0);
    pull_three_sessions(&path, frame, frame * 7 / 2 + (32 << 20)).unwrap();
    assert!(pull_three_sessions(&path, frame, frame * 3).is_err());
    std::fs::remove_dir_all(folder).unwrap();
}

/// アニメーションの補助プロセスへ届く環境変数は、共通の表（`LD_LIBRARY_PATH`、診断の出力のときだけ
/// `NAGAME_PROFILE`・`RUST_BACKTRACE`）だけ（libheifを読み込まず、並列度も渡さない）。
#[test]
fn the_animation_helper_gets_only_the_common_environment() {
    use crate::environment_tests::{expected, names, source};
    for profiling in [true, false] {
        let client = Client::new(
            launch_role(ROLE).environment_for_tests(source(profiling)),
            LIMIT,
            TRANSFER,
        );
        assert_eq!(
            names(&client.launch),
            expected(
                &["LD_LIBRARY_PATH", "NAGAME_TEST_HELPER"],
                &["NAGAME_PROFILE", "RUST_BACKTRACE"],
                profiling,
            ),
            "profiling: {profiling}"
        );
    }
}
