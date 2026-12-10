//! 移行の間だけの計測ツール（段階3cで本体の `decoder` と一緒に消す）。同じ画像を、移行前の本体内の
//! 復号（`decoder`。ファイルを読んでBGRAの画素にするまで）と、静止画の補助プロセス経由の復号
//! （`nagame_codec::still::Client`）で交互に読み、それぞれの中央値と、差（補助プロセス経由−本体内）
//! の中央値を出す。寸法の取得も同じく比べる。
//!
//! `cargo run --locked --release --bin decode-compare -- [--repeat N] [--summary] 画像...`
//!
//! `--summary` は、全部の画像を1回ずつ交互に読み、1枚あたりの差の中央値と平均だけを出す
//! （小さい画像を連続で読む場合の計測）。補助プロセスは常駐させ、最初の1回（起動を含む）は捨てる。

#[path = "../decoder.rs"]
mod decoder;
#[path = "../heap.rs"]
mod heap;
// デコーダーのエラー文を共有するが、UI向けの翻訳ヘルパーは使わない。
#[allow(dead_code)]
#[path = "../i18n.rs"]
mod i18n;
#[path = "../icon.rs"]
mod icon;

use nagame_codec::{
    Class, Launch,
    still::{Client, ROLE},
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// 本体と同じく、JPEG XLの復号が確保する量に上限を付ける（補助プロセスの中では数えない）。
#[global_allocator]
static HEAP: heap::Capped = heap::Capped;

/// 展開上限（1辺16,384ピクセルのRGBA）。
const LIMIT: u64 = decoder::DEFAULT_LIMIT;
/// 転送バッファーの大きさ（本体の自動の予算の上限と同じ64 MiB）。
const TRANSFER: u64 = 64 << 20;

/// 差（補助プロセス経由−本体内。マイクロ秒）。
fn difference(helper: Duration, host: Duration) -> i64 {
    helper.as_micros() as i64 - host.as_micros() as i64
}

fn median<T: Copy + Ord>(mut values: Vec<T>) -> T {
    values.sort();
    values[values.len() / 2]
}

/// 本体内で1回復号する時間。
fn host_decode(path: &Path) -> Duration {
    let start = Instant::now();
    let decoded = decoder::decode_limited(path, 0, LIMIT, false, || false)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let elapsed = start.elapsed();
    assert!(decoded.frames.len() == 1 && decoded.dimensions[0] >= 1.);
    elapsed
}

/// 補助プロセス経由で1回復号する時間と、補助プロセスが測った復号の時間。
fn helper_decode(client: &Client, path: &Path) -> (Duration, Duration) {
    let start = Instant::now();
    let decoded = client
        .decode(path, LIMIT, Class::Open, || false)
        .unwrap_or_else(|failure| panic!("{}: {failure:?}", path.display()));
    (start.elapsed(), Duration::from_micros(decoded.micros))
}

fn main() {
    if let Some(code) = nagame_codec::helper_main() {
        std::process::exit(code);
    }
    // 本体と同じglibcの設定にする（本体はmainの最初に呼ぶ）。比べる本体内の復号を、アプリと同じ
    // 条件で計る。
    nagame_helper::tune_allocator();
    let mut repeat = 10;
    let mut summary = false;
    let mut paths = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--repeat" {
            repeat = args
                .next()
                .and_then(|value| value.to_str()?.parse().ok())
                .filter(|repeat| *repeat > 0)
                .expect("--repeat takes a positive number");
        } else if arg == "--summary" {
            summary = true;
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    let threads = std::thread::available_parallelism().map_or(1, |threads| threads.get());
    let client = Client::new(Launch::helper(ROLE), LIMIT, TRANSFER, threads);
    if let Some(path) = paths.first() {
        let _ = client.decode(path, LIMIT, Class::Open, || false);
    }
    if summary {
        let mut differences = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            // 順番による偏りを避けるため、1枚ごとに先に読む側を入れ替える。
            let (host, (helper, _)) = if index % 2 == 0 {
                let host = host_decode(path);
                (host, helper_decode(&client, path))
            } else {
                let helper = helper_decode(&client, path);
                (host_decode(path), helper)
            };
            differences.push(difference(helper, host));
        }
        let mean = differences.iter().sum::<i64>() as f64 / differences.len() as f64;
        println!(
            "{} images: increment median {} µs, mean {mean:.0} µs",
            paths.len(),
            median(differences)
        );
        return;
    }
    println!(
        "image\thost decode\thelper decode\tincrement\thelper's own decode\thost size\thelper size\tsize increment"
    );
    for path in &paths {
        let (mut hosts, mut helpers, mut insides, mut differences) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut host_sizes, mut helper_sizes, mut size_differences) =
            (Vec::new(), Vec::new(), Vec::new());
        for round in 0..repeat {
            let (host, (helper, inside)) = if round % 2 == 0 {
                let host = host_decode(path);
                (host, helper_decode(&client, path))
            } else {
                let helper = helper_decode(&client, path);
                (host_decode(path), helper)
            };
            differences.push(difference(helper, host));
            hosts.push(host);
            helpers.push(helper);
            insides.push(inside);
            let start = Instant::now();
            decoder::dimensions(path).unwrap_or_else(|error| panic!("{error}"));
            let host_size = start.elapsed();
            let start = Instant::now();
            client
                .probe(path, LIMIT, Class::Open, || false)
                .unwrap_or_else(|failure| panic!("{failure:?}"));
            let helper_size = start.elapsed();
            size_differences.push(difference(helper_size, host_size));
            host_sizes.push(host_size);
            helper_sizes.push(helper_size);
        }
        println!(
            "{}\t{:?}\t{:?}\t{} µs\t{:?}\t{:?}\t{:?}\t{} µs",
            path.display(),
            median(hosts),
            median(helpers),
            median(differences),
            median(insides),
            median(host_sizes),
            median(helper_sizes),
            median(size_differences),
        );
    }
}
