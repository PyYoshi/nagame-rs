//! 静止画の補助プロセスの処理。libheifを読み込んで持ち続け、権限を絞った後に、本体から受け取った
//! 記述子のファイルを調べ・復号して、本体が頼んだ帯を転送バッファーへ書く。

use super::{MAX_THREADS, MAX_TILES, Request, Response, THREADS_ENV, TILES_ENV};
use crate::decode::{self, Context, Heif, Refused};
use nagame_helper::{Connection, Ended, Outgoing, release_free_memory, sandbox};
use std::{fs::File, os::fd::OwnedFd, time::Instant};

/// 本体が渡した並列度（nameの環境変数。なければ、または読めなければ1。maxまで）。
fn parallelism(name: &str, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map_or(1, |threads| threads.clamp(1, max))
}

/// libheifを読み込み（準備の5）、権限を絞って（6・7）、準備完了を返す（8）。復号に使うものと、
/// 掛けた制限を返す。補助プロセスの本体と、テスト用の役割が同じ準備を通る。権限を絞れなければNone。
///
/// 準備ではスレッドを作らない（作ったスレッドが残ると、絞る直前の「スレッドが1本」の検査で起動に
/// 失敗する）。権限を絞った後にファイルを開こうとするもの（拒否を監査ログへ記録させて全形式の復号で
/// 確かめた。docs/development.md）は、ここで済ませる。
/// - libheifのプラグイン（AV1・HEVCのデコーダー）は、`LibHeif` を作るときに読み込まれる。
/// - libheifは復号のたびにプラグインへ形式の対応を問い合わせる。ffmpegのプラグインはその中で
///   libx265の10・12bit版を読み込もうとする（`x265_api_get`）。先に一度問い合わせて読み込ませる
///   （読み込めたものは残り、以後は開かない）。
/// - glibcのアロケーターは、アリーナの数の上限が決まるまで、新しいアリーナを作るたびにCPUの数を
///   `get_nprocs`（`/sys/devices/system/cpu/online`）で読む（復号のスレッドが同時に確保すると、
///   その数だけ開く）。glibcの既定と同じ値（CPUの数の8倍。64ビットの既定）を先に設定する。
///
/// 残る1件は、glibcのアロケーターがスレッドのアリーナを縮めるときに1回だけ読む
/// `/proc/sys/vm/overcommit_memory`（`check_may_shrink_heap`）。開けなければ、厳格な
/// overcommit（2）でない環境と同じ扱いになる（縮めた分のコミット量を返さないだけで、ページは返す）。
/// 準備で済ませるにはスレッドが要るので、拒否されたままにする。
pub(super) fn prepare(connection: &Connection) -> Option<(Context, sandbox::Report)> {
    let context = Context {
        heif: Heif::new(),
        threads: parallelism(THREADS_ENV, MAX_THREADS),
        tiles: parallelism(TILES_ENV, MAX_TILES),
    };
    let decoders = context.heif.decoders();
    // SAFETY: スレッドがまだ1本の準備の間に、CPUの数を読み、アロケーターの設定を変える。
    unsafe {
        let cpus = libc::sysconf(libc::_SC_NPROCESSORS_ONLN).clamp(1, 1 << 16) as i32;
        libc::mallopt(libc::M_ARENA_MAX, 8 * cpus);
    }
    let restricted = connection.restrict(&[], &rules()).ok()?;
    if std::env::var_os("NAGAME_PROFILE").is_some() {
        eprintln!(
            "still helper restricted: {restricted:?}, threads {}, tiles {}, heif decoders {decoders:?}",
            context.threads, context.tiles,
        );
    }
    connection.ready(restricted).ok()?;
    Some((context, restricted))
}

/// 静止画の役割が基本の項目に足すseccompの項目。準備の後はファイルを開く必要がない（入力は本体が
/// 開いた記述子で受け取る）ので、開くこと自体を拒否する（Landlockが使えない環境でも読めない
/// ようにする）。スレッドの作成は許す（JPEG XLの並列実行、libheifとコーデック）。
pub(super) fn rules() -> Vec<sandbox::Rule> {
    let mut rules = vec![sandbox::Rule::deny(libc::SYS_openat)];
    #[cfg(target_arch = "x86_64")]
    rules.push(sandbox::Rule::deny(libc::SYS_open));
    rules
}

/// 補助プロセスの本体。本体がソケットを閉じたら終了する。
pub fn run() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let Some((context, _)) = prepare(&connection) else {
        return 1;
    };
    // 大きい帯は、タイルの並列度と同じmin(W, 4)本で写す（スレッドの数の上限の式の範囲内）。
    let mut outgoing = Outgoing::with_places(context.tiles);
    loop {
        let (request, fds) = match connection.recv::<Request>() {
            Ok(received) => received,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        let (response, done) = respond(&context, &mut outgoing, request, fds);
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
        // 出力を運び終えたら、解放したヒープの空きを返す（次の仕事のソフトリミットを下げても、
        // 前の仕事の残りで確保が失敗しないように）。応答の後に行い、本体を待たせない。
        if done {
            release_free_memory();
        }
    }
}

/// 1件の要求に応える。応答と、出力を運び終えた（または失敗した）かを返す。fdsは要求に付いていた
/// 記述子で、使い終えたら閉じる（入力のファイルを要求をまたいで持たない）。
fn respond(
    context: &Context,
    outgoing: &mut Outgoing,
    request: Request,
    fds: Vec<OwnedFd>,
) -> (Response, bool) {
    match request {
        Request::Probe { limit, hint } => {
            let response = match fds.into_iter().next() {
                Some(file) => match decode::probe(File::from(file), &hint, limit, context) {
                    Ok(probed) => Response::Probed {
                        format: probed.format,
                        width: probed.width,
                        height: probed.height,
                    },
                    Err(refused) => Response::Failed(refused),
                },
                None => Response::Failed(Refused::Io),
            };
            (response, true)
        }
        Request::Decode {
            limit,
            hint,
            width,
            height,
            band,
        } => {
            let total = u64::from(width) * u64::from(height) * 4;
            let mut fds = fds.into_iter();
            // 最初の帯はファイルと転送バッファー、続きの帯は転送バッファーだけ。
            let file = if band.offset == 0 { fds.next() } else { None };
            let buffer = fds.next();
            let mut micros = 0;
            let make = || {
                let file = file.ok_or(Refused::Io)?;
                let start = Instant::now();
                let image = decode::decode(File::from(file), &hint, limit, context)?;
                micros = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                // コンテナーと中身の寸法が食い違うファイルは、書かずに「壊れている」にする。
                if [image.width, image.height] != [width, height] {
                    return Err(Refused::Corrupt(format!(
                        "decoded {}×{} instead of {width}×{height}",
                        image.width, image.height
                    )));
                }
                Ok(image.pixels)
            };
            let last = band.offset.saturating_add(band.length) >= total;
            match outgoing.write_owned(band, buffer, total, make, bgra) {
                Ok(Ok(())) => (
                    Response::Decoded {
                        width,
                        height,
                        micros,
                    },
                    last,
                ),
                Ok(Err(refused)) => (Response::Failed(refused), true),
                // 帯・転送バッファー・確保の問題。
                Err(_) => (Response::Failed(Refused::Io), true),
            }
        }
    }
}

/// RGBAの帯を、BGRAに並べ替えながら転送バッファーへ写す（帯の境界は4096の倍数で、画素の途中に
/// 来ない）。
fn bgra(from: &[u8], to: &mut [u8]) {
    for (to, from) in to
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(from.as_chunks::<4>().0)
    {
        *to = [from[2], from[1], from[0], from[3]];
    }
}
