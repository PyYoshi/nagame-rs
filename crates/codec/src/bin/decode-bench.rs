//! GUIを起動せずに、静止画の補助プロセス経由の時間を測る（利用者が体験する値）。
//! `cargo run --locked --release -p nagame-codec --bin decode-bench -- [--repeat N] [--threads W] [--limit MIB] [--idle MS] 画像...`。
//! Wは補助プロセスの並列度（既定は本体と同じく、CPUのアフィニティの数を32までに収めた値。補助
//! プロセスはアフィニティをW個に絞るので、アフィニティの数より大きいWは、その数と同じになる）。
//! MIBは展開上限（既定は1辺16,384ピクセルのRGBA。補助プロセスのメモリー上限は本体と同じく、その
//! 4倍＋256 MiB）。MSを指定すると、画像ごとにその時間だけ待つ（補助プロセスが待機に入って止まる。
//! 外から待機中のスレッド数を数えるときに使う）。
//!
//! 常駐の補助プロセス（このバイナリーを `--helper still` で起動し直したもの）を使い、画像ごとに
//! 寸法の取得（「調べる」だけ）と復号（調べる・書かせる・受け取る）をN回ずつ行って、それぞれの
//! 中央値と、補助プロセスが測った復号そのものの時間の中央値を出す。最初の1回は補助プロセスの起動を
//! 含むので、別に測って捨てる。公開のAPI（クライアント）だけを使う。復号に失敗したら、残りの画像は
//! 測らずに終了コード1で終わる。

use nagame_codec::{
    Class, Launch,
    still::{Client, ROLE},
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// 既定の展開上限（1辺16,384ピクセルのRGBA）。
const LIMIT: u64 = 16384 * 16384 * 4;
/// 転送バッファーの大きさ（本体の自動の予算の上限と同じ64 MiB）。
const TRANSFER: u64 = 64 << 20;

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort();
    values[values.len() / 2]
}

fn main() {
    if let Some(code) = nagame_codec::helper_main() {
        std::process::exit(code);
    }
    // 本体と同じglibcのアロケーターの設定で計る（利用者が体験する値にする）。
    nagame_helper::tune_allocator();
    let mut repeat = 10;
    // 本体の並列度の上限（src/still.rsの `MAX_PARALLELISM`）と同じ32。
    let mut threads = nagame_helper::affinity_count().min(32);
    let mut idle = Duration::ZERO;
    let mut limit = LIMIT;
    let mut paths = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| {
            args.next()
                .and_then(|value| value.to_str()?.parse::<usize>().ok())
                .filter(|value| *value > 0)
                .unwrap_or_else(|| panic!("{name} takes a positive number"))
        };
        if arg == "--repeat" {
            repeat = number("--repeat");
        } else if arg == "--threads" {
            threads = number("--threads");
        } else if arg == "--limit" {
            limit = number("--limit") as u64 * 1024 * 1024;
        } else if arg == "--idle" {
            idle = Duration::from_millis(number("--idle") as u64);
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    let client = Client::new(Launch::helper(ROLE), limit, TRANSFER, threads);
    // 補助プロセスを起動しておく（最初の1回の時間は捨てる）。
    if let Some(path) = paths.first() {
        let _ = client.probe(path, limit, Class::Open, || false);
    }
    println!("image\tformat\tsize\tprobe\tdecode\thelper decode");
    for path in &paths {
        let mut probes = Vec::new();
        let mut decodes = Vec::new();
        let mut inside = Vec::new();
        let mut shape = None;
        for _ in 0..repeat {
            let start = Instant::now();
            let probed = client.probe(path, limit, Class::Open, || false);
            probes.push(start.elapsed());
            let start = Instant::now();
            match client.decode(path, limit, Class::Open, || false) {
                Ok(decoded) => {
                    decodes.push(start.elapsed());
                    inside.push(Duration::from_micros(decoded.micros));
                    shape = Some((decoded.format, decoded.pixels.dimensions()));
                    std::thread::sleep(idle);
                }
                Err(failure) => {
                    eprintln!("{}: {failure:?} (probe: {probed:?})", path.display());
                    std::process::exit(1);
                }
            }
        }
        let (format, (width, height)) = shape.expect("decoded at least once");
        println!(
            "{}\t{format}\t{width}×{height}\t{:?}\t{:?}\t{:?}",
            path.display(),
            median(probes),
            median(decodes),
            median(inside),
        );
    }
}
