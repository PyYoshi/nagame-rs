//! レーンと補助プロセスの基盤のテスト。テストバイナリー自身を、テスト用の役割の補助プロセス
//! として起動し直す。テストごとに別のレーン（と補助プロセス）を持つ。

use super::*;
use crate::lane::{Helper, Job, Queue};
use crate::transfer::Mapped;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::FileExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// テスト用の役割の要求。止まる・中止する・制限を確かめる・不正な応答を返す。
#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Echo,
    Hang,
    Abort,
    Probe,
    /// 応答を返した後、少し待ってから別の応答（Extra）を送る（頼んでいない応答）。
    Twice,
    /// 補助プロセスのpidを返す（起動し直したかを確かめる）。
    Pid,
    /// 長い応答を返す。
    Long,
    /// 応答の途中で止まる。
    Stall,
    /// 大きさtotalの出力（模様）の帯bandを転送バッファーへ書き（[`Outgoing`]。最後に付いた記述子）、
    /// claimを書いた大きさとして名乗る。spillなら、帯の後ろからバッファーの終わりまでも0xEEで埋める。
    /// slowなら、応答の前に20 ms待つ。
    Fill {
        total: u64,
        band: Band,
        claim: u64,
        spill: bool,
        slow: bool,
    },
    /// 転送バッファー（IDがid。最後に付いた記述子）の全体を0xEEで埋めてから止まる。
    Scribble {
        id: u64,
    },
    /// bytesバイトを確保して触れられるか（RLIMIT_DATAの内側か）。
    Allocate(usize),
    /// 転送バッファー（最後に付いた記述子）に、封印を足す・切り詰める・終端の先へ書くことを試す。
    Tamper,
    /// 転送バッファー（IDがid。最後に付いた記述子）の先頭bytesバイトのうち、0でないバイトの数を返す。
    Peek {
        id: u64,
        bytes: usize,
    },
    /// RLIMIT_DATA（ソフト・ハード）を返す。
    DataLimit,
    /// スレッドを作って止まる。
    Threads(usize),
    /// 応答を返した後に、止まったスレッドを作る（待機中に作る）。
    Spawn(usize),
    /// 自分へSIGCONTを休みなく送り続けるスレッドを作ってから応答する（拒否されても続ける）。
    ContinueSelf,
    /// 付いていた記述子の同一性（デバイスとiノード）を、付いていた順に返す。最後の記述子が転送
    /// バッファーなら、大きさtotalの出力（0）の帯bandを書く（[`Exchange::attach_input`] の確認）。
    Inputs {
        total: u64,
        band: Option<Band>,
    },
    /// 自分の環境変数の名前と値を返す。
    Environment,
    /// 標準エラーへ、制御文字を含む行・長い行・多バイト文字の長い行・改行のない終わりを書く。
    Shout,
    /// パスのファイルを読み、読めたバイト数か、失敗のerrnoを返す。
    Read(PathBuf),
    /// 掛けた制限（準備完了で返したもの）を返す。
    Restrictions,
}

/// 転送バッファーの記述子の、バッファー全体の書き込める領域（テスト用の役割が帯の外へ書く）。
fn whole(mapped: &mut Mapped, id: u64, fd: std::os::fd::OwnedFd) -> &mut [u8] {
    let size = File::from(fd.try_clone().unwrap())
        .metadata()
        .unwrap()
        .len() as usize;
    mapped.get(id, Some(fd), size).unwrap()
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Echoed,
    Probe(Box<probe::Probe>),
    Long(String),
    /// 頼んでいない応答。
    Extra,
    Pid(u32),
    /// 書いたと名乗る大きさ。
    Filled {
        claim: u64,
    },
    /// 帯を書けなかった（出力の外、続きの帯なのに出力がない等）。
    Refused,
    /// 封印を足す・切り詰める・終端の先へ書くことが、それぞれ拒否された。
    Tampered([bool; 3]),
    /// 0でないバイトの数。
    Nonzero(usize),
    /// 確保できたか。
    Allocated(bool),
    /// RLIMIT_DATA（ソフト・ハード）。
    Limit([u64; 2]),
    /// 付いていた記述子の同一性。
    Inputs(Vec<(u64, u64)>),
    /// 環境変数の名前と値（名前で並べ替えたもの）。
    Variables(Vec<(String, String)>),
    /// 読めたバイト数か、失敗のerrno。
    Read(Result<usize, i32>),
    /// 掛けた制限。
    Restrictions(sandbox::Report),
}

struct Test;
impl Protocol for Test {
    type Request = Request;
    type Response = Response;
}

/// テスト用の役割として起動されたことを示す環境変数と、読み取りを許すディレクトリー。値はtest、
/// strict（製品の入口と同じく、スレッドが1本でなければ権限を絞らずに終わる）、unavailable（準備
/// できないと答える）、unrestricted（seccompが掛かっていないと名乗る）。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
const READABLE_ENV: &str = "NAGAME_TEST_READABLE";
/// 準備完了を返す前に待つ時間（ミリ秒。起動が遅い補助プロセス）。
const SLOW_START_ENV: &str = "NAGAME_TEST_SLOW_START";
/// 読み取りを許すディレクトリーの中で、読めることを確かめるファイル。
const ALLOWED: &str = "allowed";
/// 応答の長さの上限（テスト用の役割の応答は小さい）。
const LIMIT: usize = 64 * 1024;

/// 要求の制限時間（テスト用に短くする）。
const TIMEOUT: Duration = Duration::from_secs(3);

const SETTINGS: Settings = Settings {
    start_timeout: Duration::from_secs(10),
    reap_timeout: Duration::from_millis(100),
    idle_after: Duration::from_millis(100),
    watch: Duration::from_millis(300),
    abandon_after: Duration::from_secs(1),
    preempt_prefetch: false,
    max_threads: None,
    poll: Duration::from_millis(50),
    cancel_check: Duration::from_millis(10),
    crash_limit: 2,
    data_limit: 1 << 30,
    transfer_limit: 1 << 20,
};

/// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
#[test]
fn helper_process() {
    if let Some(role) = std::env::var_os(ROLE_ENV) {
        if role == "test" {
            // libtestのメインスレッドが残るので、スレッドが1本であることの確認だけを緩める。
            sandbox::allow_threads();
        }
        std::process::exit(serve());
    }
}

fn serve() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    match std::env::var(ROLE_ENV).as_deref() {
        Ok("unavailable") => {
            connection.unavailable();
            return 1;
        }
        Ok("unrestricted") => {
            let _ = connection.ready(sandbox::Report::default());
            return 1;
        }
        _ => {}
    }
    let readable: Vec<PathBuf> = std::env::var_os(READABLE_ENV)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let paths: Vec<&Path> = readable.iter().map(PathBuf::as_path).collect();
    if let Some(delay) = std::env::var(SLOW_START_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
    {
        std::thread::sleep(Duration::from_millis(delay));
    }
    let Ok(report) = connection.restrict(&paths, &[]) else {
        return 1;
    };
    if connection.ready(report).is_err() {
        return 1;
    }
    let mut outgoing = Outgoing::default();
    let mut peeked = Mapped::default();
    loop {
        let (request, mut fds) = match connection.recv::<Request>() {
            Ok(received) => received,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        let response = match request {
            Request::Echo => Response::Echoed,
            Request::Environment => {
                let mut variables: Vec<(String, String)> = std::env::vars_os()
                    .map(|(key, value)| {
                        (
                            key.to_string_lossy().into_owned(),
                            value.to_string_lossy().into_owned(),
                        )
                    })
                    .collect();
                variables.sort();
                Response::Variables(variables)
            }
            Request::Read(path) => Response::Read(
                std::fs::read(&path)
                    .map(|bytes| bytes.len())
                    .map_err(|error| error.raw_os_error().unwrap_or(0)),
            ),
            Request::Restrictions => Response::Restrictions(report),
            // 製品の補助プロセスと同じく `eprint!` で書く（書けなければパニックする）。
            Request::Shout => {
                eprint!("{}", String::from_utf8(shout().2).unwrap());
                Response::Echoed
            }
            Request::Inputs { total, band } => {
                use std::os::unix::fs::MetadataExt;
                let inputs = fds
                    .iter()
                    .map(|fd| {
                        let metadata = File::from(fd.try_clone().unwrap()).metadata().unwrap();
                        (metadata.dev(), metadata.ino())
                    })
                    .collect();
                match band {
                    Some(band) => {
                        let zero = |target: &mut [u8]| {
                            target.fill(0);
                            Ok::<(), ()>(())
                        };
                        match outgoing.write(band, fds.pop(), total, zero) {
                            Ok(Ok(())) => Response::Inputs(inputs),
                            _ => Response::Refused,
                        }
                    }
                    None => Response::Inputs(inputs),
                }
            }
            Request::Hang => {
                std::thread::sleep(Duration::from_secs(600));
                Response::Echoed
            }
            Request::Abort => std::process::abort(),
            Request::Probe => {
                let allowed = readable
                    .first()
                    .map_or_else(PathBuf::new, |directory| directory.join(ALLOWED));
                let (Some(received), Some(memory)) = (fds.first(), fds.get(1)) else {
                    return 1;
                };
                Response::Probe(Box::new(probe::probe(
                    report,
                    &allowed,
                    received.as_fd(),
                    memory.as_fd(),
                )))
            }
            Request::Fill {
                total,
                band,
                claim,
                spill,
                slow,
            } => {
                if slow {
                    std::thread::sleep(Duration::from_millis(20));
                }
                // 仕事の最初の要求では、対象のファイルの後に付いている。
                let fd = fds.pop();
                let copy = fd
                    .as_ref()
                    .filter(|_| spill)
                    .map(|fd| fd.try_clone().unwrap());
                let make = |target: &mut [u8]| {
                    for (at, byte) in target.iter_mut().enumerate() {
                        *byte = pattern(at);
                    }
                    Ok::<(), ()>(())
                };
                match outgoing.write(band, fd, total, make) {
                    Ok(Ok(())) => {
                        if let Some(copy) = copy {
                            // 帯の後ろも書く（本体が読まないことを確かめる）。
                            let mut extra = Mapped::default();
                            whole(&mut extra, band.buffer, copy)[band.length as usize..].fill(0xee);
                        }
                        Response::Filled { claim }
                    }
                    _ => Response::Refused,
                }
            }
            Request::Scribble { id } => {
                let Some(fd) = fds.pop() else {
                    return 1;
                };
                let mut extra = Mapped::default();
                whole(&mut extra, id, fd).fill(0xee);
                std::thread::sleep(Duration::from_secs(600));
                Response::Echoed
            }
            Request::Allocate(bytes) => {
                let mut block = Vec::<u8>::new();
                let allocated = block.try_reserve_exact(bytes).is_ok();
                if allocated {
                    block.resize(bytes, 1);
                }
                Response::Allocated(allocated && block.iter().step_by(4096).all(|byte| *byte == 1))
            }
            Request::Peek { id, bytes } => match peeked.get(id, fds.pop(), bytes) {
                Ok(target) => Response::Nonzero(target.iter().filter(|byte| **byte != 0).count()),
                Err(_) => Response::Refused,
            },
            Request::Tamper => {
                let Some(memory) = fds.last() else {
                    return 1;
                };
                let fd = memory.as_raw_fd();
                let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
                // SAFETY: 渡されたmemfdを調べ、変えようとするだけ（本体の封印で拒否されるはず）。
                let refused = unsafe {
                    libc::fstat(fd, status.as_mut_ptr());
                    let size = status.assume_init().st_size;
                    [
                        libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_WRITE) < 0,
                        libc::ftruncate(fd, size / 2) < 0,
                        libc::pwrite(fd, b"x".as_ptr().cast(), 1, size) < 0,
                    ]
                };
                Response::Tampered(refused)
            }
            Request::DataLimit => {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: getrlimitはlimitへ書くだけ。
                unsafe {
                    libc::getrlimit(libc::RLIMIT_DATA, &mut limit);
                }
                Response::Limit([limit.rlim_cur, limit.rlim_max])
            }
            Request::ContinueSelf => {
                std::thread::spawn(|| {
                    loop {
                        // SAFETY: 自分へシグナルを送ろうとするだけ（seccompが拒否する）。
                        unsafe {
                            libc::kill(libc::getpid(), libc::SIGCONT);
                        }
                    }
                });
                Response::Echoed
            }
            Request::Spawn(count) => {
                if connection.reply(&Response::Echoed, &[]).is_err() {
                    return 0;
                }
                for _ in 0..count {
                    std::thread::spawn(|| std::thread::sleep(Duration::from_secs(600)));
                }
                continue;
            }
            Request::Threads(count) => {
                for _ in 0..count {
                    std::thread::spawn(|| std::thread::sleep(Duration::from_secs(600)));
                }
                std::thread::sleep(Duration::from_secs(600));
                Response::Echoed
            }
            Request::Twice => {
                let _ = connection.reply(&Response::Echoed, &[]);
                // 本体が次の要求を送った後に届くよう待つ（送る前の検査では見つからない）。
                std::thread::sleep(Duration::from_millis(300));
                Response::Extra
            }
            Request::Pid => Response::Pid(std::process::id()),
            Request::Long => Response::Long("x".repeat(LIMIT)),
            Request::Stall => {
                // 封筒の見出し（長さと番号）と、本文の最初の1バイトだけを送って止まる。
                let mut bytes = vec![16, 0, 0, 0];
                bytes.extend(connection.sequence.get().to_le_bytes());
                bytes.push(b'"');
                let _ = write_raw(&connection, &bytes);
                std::thread::sleep(Duration::from_secs(600));
                Response::Echoed
            }
        };
        drop(fds);
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
    }
}

/// 転送バッファーのatバイト目に書く模様。
fn pattern(at: usize) -> u8 {
    (at * 7 + (at >> 13)) as u8
}

/// ソケットへそのまま書く（応答の途中で止まる送り手を作る）。
fn write_raw(connection: &Connection, bytes: &[u8]) -> isize {
    // SAFETY: bytesの範囲をソケットへ書くだけ。
    unsafe {
        libc::write(
            connection.socket.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
        )
    }
}

/// テストバイナリーの `tests::helper_process` を補助プロセスとして動かす。
fn launch() -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, "test")
}

fn lane() -> Lane<Test> {
    Lane::new("test", launch(), SETTINGS)
}

/// 止めた補助プロセスの回収を十分に待つレーン（同じバッファーを使い回すことを確かめるテストが、
/// 負荷で回収に間に合わずにバッファーを作り直して揺れないように）。
fn patient_lane() -> Lane<Test> {
    let patient = Settings {
        reap_timeout: Duration::from_secs(1),
        ..SETTINGS
    };
    Lane::new("test", launch(), patient)
}

/// 補助プロセスのpid。
fn pid(lane: &Lane<Test>, path: &Path) -> u32 {
    match call(lane, path, Request::Pid, Class::Open) {
        Ok(Response::Pid(pid)) => pid,
        other => panic!("no pid: {other:?}"),
    }
}

fn directory() -> PathBuf {
    let directory = std::env::temp_dir().join(format!("nagame-helper-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// 要求の対象にするファイル。名前ごとに別のファイル（別の同一性）になる。
fn write(name: &str) -> PathBuf {
    let path = directory().join(name);
    std::fs::write(&path, name).unwrap();
    path
}

/// requestを1回だけやり取りする仕事。
fn exchange(request: Request) -> impl FnOnce(&mut Exchange<'_, Test>) -> Result<Response, Error> {
    move |exchange| {
        exchange
            .call(&request, TIMEOUT, LIMIT)
            .map(|(response, _)| response)
    }
}

fn call_part(
    lane: &Lane<Test>,
    path: &Path,
    part: Option<u32>,
    request: Request,
    class: Class,
) -> Result<Response, Error> {
    lane.call(
        open_input(path).unwrap(),
        part,
        class,
        exchange(request),
        || false,
    )?
}

fn call(lane: &Lane<Test>, path: &Path, request: Request, class: Class) -> Result<Response, Error> {
    call_part(lane, path, None, request, class)
}

#[test]
fn crashes_restart_the_helper_and_stop_retrying_the_same_file() {
    let lane = lane();
    let crashing = write("crashing");
    for _ in 0..SETTINGS.crash_limit {
        assert_eq!(
            call(&lane, &crashing, Request::Abort, Class::Open).err(),
            Some(Error::Crashed)
        );
    }
    // 同じファイルで上限まで異常終了したら、別の要求も補助プロセスへ送らない。
    assert_eq!(
        call(&lane, &crashing, Request::Echo, Class::Open).err(),
        Some(Error::Crashed)
    );
    // 別のファイルは起動し直した補助プロセスで処理できる。
    let other = write("after-crash");
    assert!(matches!(
        call(&lane, &other, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn hung_requests_time_out_and_the_helper_restarts() {
    let lane = lane();
    let path = write("hang");
    let start = Instant::now();
    assert_eq!(
        call(&lane, &path, Request::Hang, Class::Open).err(),
        Some(Error::Timeout)
    );
    assert!(start.elapsed() < TIMEOUT * 3);
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn queue_keeps_the_latest_request_of_each_class_in_priority_order() {
    let job = |class| {
        let (reply, result) = mpsc::channel();
        (
            Job::<Test> {
                class,
                file: open_input(&write("queued")).unwrap(),
                part: None,
                task: Box::new(move |exchange| {
                    let _ = reply.send(exchange.err());
                }),
                abandoned: Arc::new(AtomicBool::new(false)),
            },
            result,
        )
    };
    let mut queue = Queue::default();
    let (prefetch, _) = job(Class::Prefetch);
    let (display, _) = job(Class::Display);
    let (old, replaced) = job(Class::Current);
    let (current, _) = job(Class::Current);
    let (opening, _) = job(Class::Open);
    for job in [prefetch, display, old, current, opening] {
        queue.push(job);
    }
    assert_eq!(replaced.try_recv().ok(), Some(Some(Error::Cancelled)));
    let order: Vec<_> = std::iter::from_fn(|| queue.pop())
        .map(|job| job.class)
        .collect();
    assert_eq!(
        order,
        [Class::Open, Class::Current, Class::Display, Class::Prefetch]
    );
}

#[test]
fn helpers_run_under_the_memory_limit_and_failed_starts_are_told_apart() {
    // 実行できない・握手の前に終わる・seccompが掛かっていないなら起動の失敗。
    assert_eq!(
        Helper::start("test", &Launch::new("/nonexistent/nagame"), &SETTINGS).err(),
        Some(Error::Startup)
    );
    assert_eq!(
        Helper::start("test", &Launch::new("/bin/true"), &SETTINGS).err(),
        Some(Error::Startup)
    );
    assert_eq!(
        Helper::start("test", &launch().env(ROLE_ENV, "unrestricted"), &SETTINGS).err(),
        Some(Error::Startup)
    );
    // 役割が準備できないと答えたら、それを返す。
    assert_eq!(
        Helper::start("test", &launch().env(ROLE_ENV, "unavailable"), &SETTINGS).err(),
        Some(Error::Unavailable)
    );
    // どちらも対象の失敗には数えない（何度でも試す）。
    let lane = Lane::<Test>::new("test", Launch::new("/nonexistent/nagame"), SETTINGS);
    let path = write("not-started");
    for _ in 0..=SETTINGS.crash_limit {
        assert_eq!(
            call(&lane, &path, Request::Echo, Class::Open).err(),
            Some(Error::Startup)
        );
    }
    let helper = Helper::start("test", &launch(), &SETTINGS).unwrap();
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", helper.pid())).unwrap();
    let data = limits
        .lines()
        .find(|line| line.starts_with("Max data size"))
        .unwrap();
    let values: Vec<_> = data.split_whitespace().skip(3).take(2).collect();
    let limit = SETTINGS.data_limit.to_string();
    assert_eq!(values, [limit.as_str(), limit.as_str()]);
}

#[test]
fn timed_out_files_are_skipped_for_background_requests_until_forgotten() {
    let lane = lane();
    let path = write("slow");
    assert_eq!(
        call(&lane, &path, Request::Hang, Class::Display).err(),
        Some(Error::Timeout)
    );
    // 先読み・表示解像度の描き直しでは時間切れになったファイルを試さない。開く要求は試し直す。
    let start = Instant::now();
    assert_eq!(
        call(&lane, &path, Request::Echo, Class::Display).err(),
        Some(Error::Timeout)
    );
    assert!(start.elapsed() < TIMEOUT);
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    lane.forget(open_input(&path).unwrap().identity().unwrap());
    assert!(call(&lane, &path, Request::Echo, Class::Display).is_ok());
}

#[test]
fn abandoned_long_requests_yield_to_waiting_ones_without_a_timeout_strike() {
    let lane = Arc::new(lane());
    let abandoned = write("abandoned");
    let waiting = write("waiting");
    let stop = Arc::new(AtomicBool::new(false));
    let hang = {
        let (lane, path, stop) = (lane.clone(), abandoned.clone(), stop.clone());
        std::thread::spawn(move || {
            lane.call(
                open_input(&path).unwrap(),
                None,
                Class::Prefetch,
                exchange(Request::Hang),
                || stop.load(Ordering::Relaxed),
            )
            .err()
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(hang.join().unwrap(), Some(Error::Cancelled));
    assert!(matches!(
        call(&lane, &waiting, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    // 時間切れではなく中断として扱ったので、先読みでもこのファイルを試せる。
    assert!(call(&lane, &abandoned, Request::Echo, Class::Prefetch).is_ok());
}

#[test]
fn helpers_cannot_read_outside_the_allowed_directories_start_processes_or_open_sockets() {
    let readable = directory().join("readable");
    std::fs::create_dir_all(&readable).unwrap();
    std::fs::write(readable.join(ALLOWED), b"allowed").unwrap();
    // CLOEXECのない記述子を本体に作っても、補助プロセスには見えない。
    let inherited =
        std::ffi::CString::new(readable.join(ALLOWED).into_os_string().into_encoded_bytes())
            .unwrap();
    // SAFETY: 開いた記述子はこのテストの最後に閉じる。
    let leaked = unsafe { libc::open(inherited.as_ptr(), libc::O_RDONLY) };
    assert!(leaked >= 0);
    let lane = Lane::<Test>::new("test", launch().env(READABLE_ENV, &readable), SETTINGS);
    let path = write("probe");
    // 本体が作った転送バッファーも渡す。
    let reply = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let slot = exchange.transfer().unwrap();
                exchange
                    .call_with_descriptors_for_tests(
                        &Request::Probe,
                        &[slot.as_fd()],
                        TIMEOUT,
                        LIMIT,
                    )
                    .map(|(response, _)| response)
            },
            || false,
        )
        .unwrap();
    // SAFETY: 上で開いた記述子を閉じる。
    unsafe {
        libc::close(leaked);
    }
    let Ok(Response::Probe(probe)) = reply else {
        panic!("no probe reply: {reply:?}");
    };
    assert!(probe.report.seccomp, "{probe:?}");
    assert!(
        probe.fork_denied && probe.socket_denied && probe.pidfd_denied,
        "{probe:?}"
    );
    assert!(probe.read_allowed, "{probe:?}");
    // Landlockはカーネルの対応に依存する。使えた場合は、許したディレクトリーの外を読めないこと。
    if probe.report.landlock.is_some() {
        assert!(probe.read_denied, "{probe:?}");
    }
    // 標準入出力・ソケット（3）と、要求に付いた記述子（対象と転送バッファー）だけ。
    assert_eq!(probe.descriptors.len(), 6, "{probe:?}");
    assert_eq!(probe.descriptors[..4], [0, 1, 2, 3], "{probe:?}");
    assert!(probe.session_leader, "{probe:?}");
    assert_eq!(probe.parent_denied, [true; 4], "{probe:?}");
    assert!(probe.continue_denied, "{probe:?}");
    assert_eq!(probe.wakeup_denied, [true; 2], "{probe:?}");
    assert!(probe.self_allowed, "{probe:?}");
    // 自分の資源制限は変えられない（本体が外から設定する）。
    assert_eq!(probe.limits_kept, [true; 2], "{probe:?}");
    assert_eq!(probe.attributes_denied, [true; 4], "{probe:?}");
    assert!(
        probe.write_open_denied && probe.read_open_allowed,
        "{probe:?}"
    );
    assert_eq!(probe.terminal_denied, [true; 2], "{probe:?}");
    assert!(probe.pdeathsig_kept, "{probe:?}");
    assert_eq!(probe.shared_denied, [true; 2], "{probe:?}");
    // memfdを作ること、大きさを変えることは拒否する（転送バッファーは本体が作る）。
    assert_eq!(probe.memfd_denied, [true; 3], "{probe:?}");
    assert_eq!(probe.kernel_denied, [true; 4], "{probe:?}");
    // 基本の項目はスレッドの作成を許す（役割が拒否する）。
    assert!(!probe.thread_denied, "{probe:?}");
    let data = SETTINGS.data_limit;
    assert_eq!(
        probe.limits,
        [[data, data], [0, 0], [0, 0], [0, 0], [64, 64]],
        "{probe:?}"
    );
}

/// pidの全スレッドの /proc/<pid>/task/*/status。
fn task_statuses(pid: u32) -> Vec<String> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .map(|task| std::fs::read_to_string(task.unwrap().path().join("status")).unwrap())
        .collect()
}

#[test]
fn every_thread_is_restricted_and_the_parent_can_still_read_the_status() {
    let helper = Helper::start("test", &launch(), &SETTINGS).unwrap();
    // コアダンプを止めた（PR_SET_DUMPABLE=0）後も、本体は常駐メモリーとスレッドの状態を読める。
    assert!(helper.rss() > 0);
    // メモリーが尽きたら本体より先に止められる。
    let adjust = std::fs::read_to_string(format!("/proc/{}/oom_score_adj", helper.pid())).unwrap();
    assert_eq!(adjust.trim(), "1000");
    let tasks = task_statuses(helper.pid());
    // テストの補助プロセスにはlibtestのメインスレッドも残るが、seccompはTSYNCで全スレッドに掛かる。
    assert!(tasks.len() >= 2, "{tasks:#?}");
    for status in &tasks {
        assert!(
            status.contains("NoNewPrivs:\t1") && status.contains("Seccomp:\t2"),
            "{status}"
        );
    }
}

#[test]
fn strict_entries_refuse_to_start_with_more_than_one_thread() {
    // 製品の入口と同じく確認を緩めない役割は、libtestのスレッドが残るので準備完了を返さない。
    let strict = Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE_ENV, "strict");
    assert_eq!(
        Helper::start("test", &strict, &SETTINGS).err(),
        Some(Error::Startup)
    );
}

#[test]
fn unsolicited_long_and_stalled_responses_stop_the_helper() {
    let lane = lane();
    let path = write("misbehaving");
    let first = pid(&lane, &path);
    // 次の仕事の要求を送った後に届いた頼んでいない応答は、番号が違うので取り違えない。
    // 起動し直して送り直す（失敗には数えない）ので、次の結果は送り直した要求への正しい応答。
    assert!(matches!(
        call(&lane, &path, Request::Twice, Class::Open),
        Ok(Response::Echoed)
    ));
    let second = pid(&lane, &path);
    assert_ne!(first, second);
    // 会話の途中で届いた頼んでいない応答は、その仕事の異常終了。
    let midway = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange
                    .call(&Request::Twice, TIMEOUT, LIMIT)
                    .map(|(response, _)| response);
                let second = exchange
                    .call(&Request::Pid, TIMEOUT, LIMIT)
                    .map(|(response, _)| response);
                (first, second)
            },
            || false,
        )
        .unwrap();
    assert!(matches!(midway.0, Ok(Response::Echoed)), "{midway:?}");
    assert_eq!(midway.1.err(), Some(Error::Crashed));
    assert_ne!(pid(&lane, &path), second);
    // 上限より長い応答は異常終了。
    let long = write("long");
    assert_eq!(
        call(&lane, &long, Request::Long, Class::Open).err(),
        Some(Error::Crashed)
    );
    // 応答の途中で止まった補助プロセスも、時間制限で止める。
    let stalled = write("stalled");
    let start = Instant::now();
    assert_eq!(
        call(&lane, &stalled, Request::Stall, Class::Open).err(),
        Some(Error::Timeout)
    );
    assert!(start.elapsed() < TIMEOUT * 2);
}

#[test]
fn stalled_responses_without_a_waiter_yield_to_waiting_requests() {
    let lane = Arc::new(lane());
    let stalled = write("stalled-abandoned");
    let waiting = write("stalled-waiting");
    let stop = Arc::new(AtomicBool::new(false));
    let stall = {
        let (lane, path, stop) = (lane.clone(), stalled.clone(), stop.clone());
        std::thread::spawn(move || {
            lane.call(
                open_input(&path).unwrap(),
                None,
                Class::Prefetch,
                exchange(Request::Stall),
                || stop.load(Ordering::Relaxed),
            )
            .err()
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    assert_eq!(stall.join().unwrap(), Some(Error::Cancelled));
    let start = Instant::now();
    assert!(matches!(
        call(&lane, &waiting, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    // 時間制限（3秒）まで待たず、待つ人がいない処理を止める時間（1秒）の後に進む。
    assert!(start.elapsed() < TIMEOUT, "{:?}", start.elapsed());
}

#[test]
fn too_many_descriptors_are_refused_before_sending() {
    let lane = lane();
    let path = write("descriptors");
    let extra = File::open(&path).unwrap();
    let result = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                let fds = [extra.as_fd(), extra.as_fd()];
                exchange
                    .call_with_descriptors_for_tests(&Request::Echo, &fds, TIMEOUT, LIMIT)
                    .err()
            },
            || false,
        )
        .unwrap();
    assert_eq!(result, Some(Error::Invalid));
    // 送っていないので、起動し直しも失敗の記録もない。
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn panicking_work_does_not_stop_the_lane_and_counts_as_a_crash() {
    let lane = lane();
    let path = write("panic");
    let ran = Arc::new(AtomicBool::new(false));
    let panicking = |ran: Arc<AtomicBool>| {
        move |exchange: &mut Exchange<'_, Test>| {
            ran.store(true, Ordering::Relaxed);
            let _ = exchange.call(&Request::Echo, TIMEOUT, LIMIT);
            panic!("work panicked on purpose");
        }
    };
    for _ in 0..SETTINGS.crash_limit {
        let result = lane.call(
            open_input(&path).unwrap(),
            None,
            Class::Prefetch,
            panicking(ran.clone()),
            || false,
        );
        assert_eq!(result.err(), Some(Error::Crashed));
        assert!(ran.swap(false, Ordering::Relaxed));
    }
    // 上限まで数えた対象は、仕事を動かさずに断る。
    let result = lane.call(
        open_input(&path).unwrap(),
        None,
        Class::Prefetch,
        panicking(ran.clone()),
        || false,
    );
    assert_eq!(result.err(), Some(Error::Crashed));
    assert!(!ran.load(Ordering::Relaxed));
    // 仲介スレッドは動き続け、別のファイルは処理できる。
    assert!(matches!(
        call(&lane, &write("after-panic"), Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn work_panicking_after_a_crash_counts_once() {
    let lane = lane();
    let path = write("crash-then-panic");
    let result = lane.call(
        open_input(&path).unwrap(),
        None,
        Class::Open,
        |exchange| {
            assert_eq!(
                exchange.call(&Request::Abort, TIMEOUT, LIMIT).err(),
                Some(Error::Crashed)
            );
            panic!("work panicked after the crash on purpose");
        },
        || false,
    );
    assert_eq!(result.err(), Some(Error::Crashed));
    // 数えたのは1回だけなので（上限は2）、同じファイルをまだ試せる。
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn strikes_keep_only_the_newest_records() {
    let mut book = crate::lane::Strikebook::new(3);
    let identity = open_input(&write("strikes")).unwrap().identity().unwrap();
    for part in 0..5 {
        book.entry((identity, Some(part))).crashes += 1;
    }
    assert_eq!(book.len(), 3);
    // 古いもの（0と1）から捨てた。
    assert_eq!(book.entry((identity, Some(4))).crashes, 1);
    assert_eq!(book.entry((identity, Some(0))).crashes, 0);
    assert_eq!(book.len(), 3);
}

#[test]
fn only_regular_files_are_passed_to_helpers() {
    let fifo = directory().join("fifo.pdf");
    let _ = std::fs::remove_file(&fifo);
    let name = std::ffi::CString::new(fifo.clone().into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: 名前はNUL終端の文字列。
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    // FIFOは書き手を待たずに断る。
    assert!(open_input(&fifo).is_err());
    assert!(open_input(&directory()).is_err());
    assert!(open_input(Path::new("/dev/null")).is_err());
    let file = open_input(&write("regular")).unwrap();
    // SAFETY: 自分が開いた記述子の状態フラグを読むだけ。
    let flags = unsafe { libc::fcntl(file.file().as_raw_fd(), libc::F_GETFL) };
    assert_eq!(flags & libc::O_NONBLOCK, 0);
}

/// カーネルが作る擬似的なファイル（`/proc`・`/sys`）と、magic link（`/proc/self/fd/N`）を経由した
/// 消したファイル・memfdは、シンボリックリンクの先でも渡さない。`openat2` のない場合の開き方でも
/// 同じものを断る。通常のファイル、そこへのシンボリックリンク、tmpfsの上のファイルは渡す。
#[test]
fn pseudo_and_unlinked_files_are_not_passed_to_helpers() {
    use crate::files::open_checked;
    use std::os::{fd::FromRawFd, unix::fs::symlink};
    let link = |name: &str, target: &Path| {
        let path = directory().join(name);
        let _ = std::fs::remove_file(&path);
        symlink(target, &path).unwrap();
        path
    };
    // SAFETY: 名前はNUL終端の文字列。成功すれば自分だけが持つ記述子を返す。
    let memory = unsafe { libc::memfd_create(c"nagame-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(memory >= 0);
    // SAFETY: 上で作った、ほかに持ち主のいない記述子。
    let memory = unsafe { std::os::fd::OwnedFd::from_raw_fd(memory) };
    let removed = write("removed");
    let removed_file = File::open(&removed).unwrap();
    std::fs::remove_file(&removed).unwrap();
    let refused = [
        link("mem.png", Path::new("/proc/self/mem")),
        link("environ.png", Path::new("/proc/self/environ")),
        link("sys.png", Path::new("/sys/devices/system/cpu/online")),
        link(
            "memfd.png",
            &PathBuf::from(format!("/proc/self/fd/{}", memory.as_raw_fd())),
        ),
        link(
            "removed.png",
            &PathBuf::from(format!("/proc/self/fd/{}", removed_file.as_raw_fd())),
        ),
    ];
    for path in &refused {
        assert!(open_input(path).is_err(), "{path:?}");
        assert!(open_checked(path, false).is_err(), "{path:?}");
    }
    // 通常のファイル、そこへのシンボリックリンク、tmpfs（/dev/shm）の上のファイルは渡す。
    let regular = write("linked");
    let shared = PathBuf::from(format!("/dev/shm/nagame-test-{}", std::process::id()));
    std::fs::write(&shared, "shared").unwrap();
    let accepted = [
        regular.clone(),
        link("linked.png", &regular),
        shared.clone(),
    ]
    .map(|path| {
        let opened = [
            open_input(&path).is_ok(),
            open_checked(&path, false).is_ok(),
        ];
        (path, opened)
    });
    std::fs::remove_file(&shared).unwrap();
    for (path, opened) in accepted {
        assert_eq!(opened, [true, true], "{path:?}");
    }
    // `openat2` を使えない失敗（ENOSYS・EPERM）だけが、通常の開き方へ戻る。
    use crate::files::unavailable;
    for (errno, expected) in [
        (libc::ENOSYS, true),
        (libc::EPERM, true),
        (libc::ELOOP, false),
        (libc::EACCES, false),
        (libc::ENOENT, false),
    ] {
        assert_eq!(
            unavailable(&std::io::Error::from_raw_os_error(errno)),
            expected,
            "{errno}"
        );
    }
}

#[test]
fn crashes_are_recorded_per_part_of_a_file() {
    let lane = lane();
    let path = write("parts");
    for _ in 0..SETTINGS.crash_limit {
        assert_eq!(
            call_part(&lane, &path, Some(0), Request::Abort, Class::Open).err(),
            Some(Error::Crashed)
        );
    }
    assert_eq!(
        call_part(&lane, &path, Some(0), Request::Echo, Class::Open).err(),
        Some(Error::Crashed)
    );
    // 同じファイルの別の対象（PDFの別のページ）と、ファイル全体の要求は試せる。
    assert!(matches!(
        call_part(&lane, &path, Some(1), Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

#[test]
fn conversations_exchange_several_times_and_a_crash_midway_is_not_resent() {
    let lane = lane();
    let path = write("conversation");
    let twice = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange.call(&Request::Echo, TIMEOUT, LIMIT).map(|_| ());
                let second = exchange.call(&Request::Echo, TIMEOUT, LIMIT).map(|_| ());
                (first, second)
            },
            || false,
        )
        .unwrap();
    assert_eq!(twice, (Ok(()), Ok(())));
    // 2回目のやり取りで補助プロセスが終わったら、送り直さずに異常終了とし、以後のやり取りも
    // 同じ失敗にする。
    let midway = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange.call(&Request::Echo, TIMEOUT, LIMIT).map(|_| ());
                let second = exchange.call(&Request::Abort, TIMEOUT, LIMIT).map(|_| ());
                let third = exchange.call(&Request::Echo, TIMEOUT, LIMIT).map(|_| ());
                (first, second, third)
            },
            || false,
        )
        .unwrap();
    assert_eq!(midway, (Ok(()), Err(Error::Crashed), Err(Error::Crashed)));
    // 次の仕事は起動し直した補助プロセスで処理できる。
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

/// 帯で受け取った結果。
#[derive(Debug)]
struct Received {
    id: u64,
    bands: Vec<Band>,
    output: Vec<u8>,
}

/// 本体が帯ごとに頼んで、補助プロセスにtotalバイトの模様を書かせて読む（[`Exchange::receive`]）。
fn receive(exchange: &mut Exchange<'_, Test>, total: u64, spill: bool) -> Result<Received, Error> {
    let mut bands = Vec::new();
    let output = exchange.receive(
        total,
        Instant::now() + TIMEOUT,
        LIMIT,
        |band| {
            bands.push(band);
            Request::Fill {
                total,
                band,
                // 書いた大きさを偽っても、本体は自分が決めた帯の長さだけを読む。
                claim: 1 << 40,
                spill,
                slow: false,
            }
        },
        |response, fds| match response {
            Response::Filled {
                claim: 1_099_511_627_776,
            } if fds.is_empty() => Ok(()),
            _ => Err(Error::Crashed),
        },
    )?;
    Ok(Received {
        id: bands.last().unwrap().buffer,
        bands,
        output,
    })
}

/// pathを対象にした1件の仕事として、totalバイトを受け取る。
fn fill(lane: &Lane<Test>, path: &Path, total: u64) -> Received {
    lane.call(
        open_input(path).unwrap(),
        None,
        Class::Open,
        move |exchange| receive(exchange, total, false),
        || false,
    )
    .unwrap()
    .unwrap()
}

fn patterned(bytes: usize) -> Vec<u8> {
    (0..bytes).map(pattern).collect()
}

/// conditionが真になるまで（最大でTIMEOUT）待つ。
fn eventually(condition: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn outputs_beyond_the_buffer_arrive_in_bands_through_one_fixed_buffer() {
    let lane = lane();
    let path = write("bands");
    let size = SETTINGS.transfer_limit;
    assert_eq!(lane.retained_bytes(), 0);
    // 帯（出力の番号は受け取るごとに変わる）。
    let band = |received: &Received, offset, length| Band {
        buffer: received.id,
        output: received.bands[0].output,
        offset,
        length,
    };
    // 小さい出力は1回。台帳に数えるのは確保されたページ。
    let small = fill(&lane, &path, 1000);
    assert_eq!(small.bands, [band(&small, 0, 1000)]);
    assert_eq!(small.output, patterned(1000));
    assert_eq!(lane.retained_bytes(), 4096);
    // ちょうどバッファーの大きさは1回、1バイト超えれば2回（最後の帯は1バイト）。
    let exact = fill(&lane, &path, size);
    assert_eq!(exact.id, small.id);
    assert_eq!(exact.bands, [band(&exact, 0, size)]);
    assert_eq!(exact.output, patterned(size as usize));
    let over = fill(&lane, &path, size + 1);
    assert_eq!(over.id, small.id);
    assert_eq!(over.bands, [band(&over, 0, size), band(&over, size, 1)]);
    assert_eq!(over.output, patterned(size as usize + 1));
    // 大きい出力は、同じバッファーで順に運ぶ。最後の帯は残りの長さ。
    let total = 3 * size + 12_345;
    let large = fill(&lane, &path, total);
    let expected: Vec<Band> = (0..3)
        .map(|index| band(&large, index * size, size))
        .chain([band(&large, 3 * size, 12_345)])
        .collect();
    assert_eq!(large.bands, expected);
    assert_eq!(large.output, patterned(total as usize));
    // 出力の番号は受け取るごとに違う。
    let outputs: Vec<u64> = [&small, &exact, &over, &large]
        .iter()
        .map(|received| received.bands[0].output)
        .collect();
    assert!(
        outputs.windows(2).all(|pair| pair[0] < pair[1]),
        "{outputs:?}"
    );
    // バッファーは大きくならない（確保されたページもバッファーの大きさまで）。
    assert_eq!(lane.retained_bytes(), size);
    // 空の出力は送らずに断る。
    let empty = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| receive(exchange, 0, false).err(),
            || false,
        )
        .unwrap();
    assert_eq!(empty, Some(Error::Invalid));
}

/// 出力（番号output、大きさtotal）の帯を1つだけ、本体が直接頼む（帯の途中で会話を終える補助
/// プロセスの側の扱いを確かめる）。
fn one_band(lane: &Lane<Test>, path: &Path, output: u64, total: u64, offset: u64) -> Response {
    let length = SETTINGS.transfer_limit;
    lane.call(
        open_input(path).unwrap(),
        None,
        Class::Open,
        move |exchange| {
            let slot = exchange.transfer().unwrap();
            let band = Band {
                buffer: slot.id(),
                output,
                offset,
                length,
            };
            let request = Request::Fill {
                total,
                band,
                claim: 0,
                spill: false,
                slow: false,
            };
            exchange
                .call_with_descriptors_for_tests(&request, &[slot.as_fd()], TIMEOUT, LIMIT)
                .map(|(response, _)| response)
        },
        || false,
    )
    .unwrap()
    .unwrap()
}

/// 本体が出力をpart_bytesバイトの部分parts個として受け取る（[`Exchange::receive_parts`]）。補助
/// プロセスは出力全体に模様を書き、書いた部分の数としてdeclaredを名乗る（Noneなら名乗らない＝全部）。
/// 頼んだ帯と、読んだ部分を返す。
fn receive_parts(
    lane: &Lane<Test>,
    path: &Path,
    part_bytes: u64,
    parts: usize,
    declared: Option<usize>,
) -> Result<(Vec<Band>, Vec<Vec<u8>>), Error> {
    const ALL: u64 = u64::MAX;
    let total = part_bytes * parts as u64;
    let claim = declared.map_or(ALL, |declared| declared as u64);
    lane.call(
        open_input(path).unwrap(),
        None,
        Class::Open,
        move |exchange| {
            let mut bands = Vec::new();
            let outputs = exchange.receive_parts(
                part_bytes,
                parts,
                Instant::now() + TIMEOUT,
                LIMIT,
                |band| {
                    bands.push(band);
                    Request::Fill {
                        total,
                        band,
                        claim,
                        spill: false,
                        slow: false,
                    }
                },
                |response, fds| match response {
                    Response::Filled { claim } if fds.is_empty() => {
                        Ok((claim != ALL).then_some(claim as usize))
                    }
                    _ => Err(Error::Crashed),
                },
            )?;
            Ok((bands, outputs))
        },
        || false,
    )?
}

#[test]
fn parts_are_read_separately_and_only_the_declared_ones() {
    let lane = lane();
    let path = write("received-parts");
    let size = SETTINGS.transfer_limit;
    // 部分は帯の境界をまたぐ（5部分で4帯）。
    let part = 700_000;
    let pattern_of = |index: usize| -> Vec<u8> {
        let start = index * part as usize;
        patterned(start + part as usize)[start..].to_vec()
    };
    let starts = |bands: &[Band]| bands.iter().map(|band| band.offset).collect::<Vec<_>>();
    let (bands, outputs) = receive_parts(&lane, &path, part, 5, None).unwrap();
    assert_eq!(starts(&bands), [0, size, 2 * size, 3 * size]);
    assert_eq!(outputs.len(), 5);
    for (index, output) in outputs.iter().enumerate() {
        assert!(*output == pattern_of(index), "part {index}");
        assert_eq!(output.capacity(), part as usize, "part {index}");
    }
    let before = pid(&lane, &path);
    // 書いたのが先頭の3部分（k＜n）なら、その3部分の終わり（2,100,000バイト）を含む帯までを頼み、
    // 3部分だけを読む。補助プロセスは止めない。
    let (bands, outputs) = receive_parts(&lane, &path, part, 5, Some(3)).unwrap();
    assert_eq!(starts(&bands), [0, size, 2 * size]);
    assert_eq!(outputs.len(), 3);
    for (index, output) in outputs.iter().enumerate() {
        assert!(*output == pattern_of(index), "part {index}");
    }
    assert_eq!(pid(&lane, &path), before);
    // 0部分なら、最初の帯だけで終わる。
    let (bands, outputs) = receive_parts(&lane, &path, part, 5, Some(0)).unwrap();
    assert_eq!(starts(&bands), [0]);
    assert!(outputs.is_empty());
    assert_eq!(pid(&lane, &path), before);
    // 頼んだより多い部分を名乗れば、本体の誤り（読まない）。帯が残っているので補助プロセスを止める。
    assert_eq!(
        receive_parts(&lane, &path, part, 5, Some(6)).err(),
        Some(Error::Invalid)
    );
    assert_ne!(pid(&lane, &path), before);
}

#[test]
fn helpers_drop_outputs_of_other_numbers_and_unfinished_receives_stop_them() {
    let lane = lane();
    let path = write("abandoned-bands");
    let size = SETTINGS.transfer_limit;
    let total = 3 * size;
    let output = 1 << 40;
    // 補助プロセスは、最初の帯の後に出力を持つ。
    assert!(matches!(
        one_band(&lane, &path, output, total, 0),
        Response::Filled { .. }
    ));
    let before = pid(&lane, &path);
    // 番号の違う続きの帯は断り、持っていた出力も捨てる（同じ番号の続きも頼めなくなる）。
    assert!(matches!(
        one_band(&lane, &path, output + 1, total, size),
        Response::Refused
    ));
    assert!(matches!(
        one_band(&lane, &path, output, total, size),
        Response::Refused
    ));
    assert_eq!(pid(&lane, &path), before);
    // 帯が残っているのに受け取りを終えたら（検査で断った）、補助プロセスを止める（途中の出力を
    // ヒープに持ったまま残さない）。断った結果はそのまま返り、対象の失敗には数えない。
    let refused = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                exchange
                    .receive(
                        total,
                        Instant::now() + TIMEOUT,
                        LIMIT,
                        |band| Request::Fill {
                            total,
                            band,
                            claim: 0,
                            spill: false,
                            slow: false,
                        },
                        |_, _| Err(Error::Invalid),
                    )
                    .err()
            },
            || false,
        )
        .unwrap();
    assert_eq!(refused, Some(Error::Invalid));
    let after = pid(&lane, &path);
    assert_ne!(after, before);
    // 新しい出力は最初から運べる。
    assert_eq!(fill(&lane, &path, total).output, patterned(total as usize));
    // 最後の帯で断ったときは、補助プロセスは出力を持っていないので止めない。
    let last = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                exchange
                    .receive(
                        size,
                        Instant::now() + TIMEOUT,
                        LIMIT,
                        |band| Request::Fill {
                            total: size,
                            band,
                            claim: 0,
                            spill: false,
                            slow: false,
                        },
                        |_, _| Err(Error::Invalid),
                    )
                    .err()
            },
            || false,
        )
        .unwrap();
    assert_eq!(last, Some(Error::Invalid));
    assert_eq!(pid(&lane, &path), after);
}

#[test]
fn receives_yield_between_bands_to_waiting_requests_when_nobody_waits() {
    let settings = Settings {
        abandon_after: Duration::ZERO,
        transfer_limit: 4096,
        ..SETTINGS
    };
    let lane = Arc::new(Lane::<Test>::new("test", launch(), settings));
    let path = write("yielding-bands");
    let before = pid(&lane, &path);
    // 帯ごとに20 ms掛かる50個の帯（1秒）。応答は待つ間隔（50 ms）より早く届くので、帯と帯の間で
    // 確かめなければ止まらない。
    let total = 50 * 4096;
    let long = {
        let (lane, path) = (lane.clone(), path.clone());
        let begun = Instant::now();
        std::thread::spawn(move || {
            lane.call(
                open_input(&path).unwrap(),
                None,
                Class::Open,
                move |exchange| {
                    exchange
                        .receive(
                            total,
                            Instant::now() + TIMEOUT,
                            LIMIT,
                            |band| Request::Fill {
                                total,
                                band,
                                claim: 0,
                                spill: false,
                                slow: true,
                            },
                            |_, _| Ok::<(), Error>(()),
                        )
                        .err()
                },
                // 100 ms後に待つのをやめる。
                move || begun.elapsed() >= Duration::from_millis(100),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(150));
    let start = Instant::now();
    let after = pid(&lane, &path);
    assert!(
        start.elapsed() < Duration::from_millis(700),
        "{:?}",
        start.elapsed()
    );
    assert_ne!(after, before);
    assert_eq!(long.join().unwrap().err(), Some(Error::Cancelled));
}

#[test]
fn restarted_first_bands_are_resent_with_a_fresh_buffer() {
    // 止めると必ずバッファーを捨てる設定。
    let impatient = Settings {
        reap_timeout: Duration::ZERO,
        ..SETTINGS
    };
    let lane = Lane::<Test>::new("test", launch(), impatient);
    let path = write("resent-band");
    // 仕事の最後に、少し後で頼んでいない応答を送る補助プロセス。
    let first = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let received = receive(exchange, 1000, false).unwrap();
                exchange.call(&Request::Twice, TIMEOUT, LIMIT).unwrap();
                received
            },
            || false,
        )
        .unwrap();
    // 次の仕事の最初の帯は、前の番号の応答で送り直しになる。補助プロセスを止めてバッファーを
    // 捨てたので、新しいバッファーで要求を作り直して送る。
    let again = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| receive(exchange, 1000, false).unwrap(),
            || false,
        )
        .unwrap();
    assert_eq!(again.bands.len(), 2, "{:?}", again.bands);
    assert_eq!(again.bands[0].buffer, first.id);
    assert_ne!(again.bands[1].buffer, first.id);
    assert_eq!(again.output, patterned(1000));
}

#[test]
fn helpers_cannot_reseal_or_resize_buffers_and_writes_beyond_a_band_are_not_read() {
    let lane = lane();
    let path = write("tamper");
    let size = SETTINGS.transfer_limit;
    let (refused, seals) = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                let slot = exchange.transfer().unwrap();
                let response = exchange.call_with_descriptors_for_tests(
                    &Request::Tamper,
                    &[slot.as_fd()],
                    TIMEOUT,
                    LIMIT,
                );
                let Ok((Response::Tampered(refused), _)) = response else {
                    panic!("not tampered: {response:?}");
                };
                // SAFETY: 自分が作ったmemfdの封印を問い合わせるだけ。
                let seals = unsafe { libc::fcntl(slot.as_fd().as_raw_fd(), libc::F_GET_SEALS) };
                assert_eq!(slot.file().metadata().unwrap().len(), size);
                (refused, seals)
            },
            || false,
        )
        .unwrap();
    // F_SEAL_SEAL済みなので封印を足せず、F_SEAL_SHRINK・F_SEAL_GROWで大きさを変えられない
    // （切り詰めはseccompでも拒否する）。
    assert_eq!(refused, [true; 3]);
    assert_eq!(seals & libc::F_SEAL_WRITE, 0);
    // 補助プロセスが帯の後ろまで書き、書いた大きさを偽っても、本体は自分が決めた帯の長さだけを
    // 読む。台帳には、補助プロセスが確保させたページ（バッファー全体）を数える。
    let (received, beyond) = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let received = receive(exchange, 4096, true).unwrap();
                let slot = exchange.transfer().unwrap();
                let mut beyond = vec![0; 16];
                slot.file().read_exact_at(&mut beyond, 4096).unwrap();
                (received, beyond)
            },
            || false,
        )
        .unwrap();
    assert_eq!(received.output, patterned(4096));
    assert_eq!(beyond, [0xee; 16]);
    assert_eq!(lane.retained_bytes(), size);
}

/// 補助プロセスに、転送バッファーの先頭bytesバイトのうち0でないバイトの数と、自分のpidを返させる。
fn peek(lane: &Lane<Test>, path: &Path, bytes: usize) -> (u64, usize, u32) {
    lane.call(
        open_input(path).unwrap(),
        None,
        Class::Open,
        move |exchange| {
            let slot = exchange.transfer().unwrap();
            let request = Request::Peek {
                id: slot.id(),
                bytes,
            };
            let response =
                exchange.call_with_descriptors_for_tests(&request, &[slot.as_fd()], TIMEOUT, LIMIT);
            let Ok((Response::Nonzero(count), _)) = response else {
                panic!("no peek: {response:?}");
            };
            let Ok((Response::Pid(pid), _)) = exchange.call(&Request::Pid, TIMEOUT, LIMIT) else {
                panic!("no pid");
            };
            (slot.id(), count, pid)
        },
        || false,
    )
    .unwrap()
}

#[test]
fn stopped_helpers_are_reaped_and_the_whole_buffer_is_cleared_before_reuse() {
    let size = SETTINGS.transfer_limit as usize;
    let kept = 300_000u64.next_multiple_of(4096);
    // 帯の外まで書いた補助プロセスが、異常終了・時間切れで止まった。
    let spilling = patient_lane();
    let path = write("reaped");
    for request in [Request::Abort, Request::Hang] {
        let spilled = spilling
            .call(
                open_input(&path).unwrap(),
                None,
                Class::Open,
                |exchange| receive(exchange, 300_000, true).unwrap(),
                || false,
            )
            .unwrap();
        let (id, nonzero, before) = peek(&spilling, &path, size);
        assert_eq!(id, spilled.id);
        // 動き続ける補助プロセスの間は消さない。
        assert!(nonzero > size / 2, "{nonzero}");
        let result = call(&spilling, &write("reaped-crash"), request, Class::Open);
        assert!(
            matches!(result, Err(Error::Crashed | Error::Timeout)),
            "{result:?}"
        );
        // 止めた補助プロセスの終了を確かめてから、頼んだ範囲を0で埋め（ページは残す）、後ろに穴を
        // 開けて、同じバッファーを次の補助プロセスへ渡す。
        assert_eq!(spilling.retained_bytes(), kept);
        let (id, nonzero, after) = peek(&spilling, &path, size);
        assert_ne!(after, before);
        assert_eq!(id, spilled.id);
        assert_eq!(nonzero, 0);
        assert_eq!(fill(&spilling, &path, 300_000).output, patterned(300_000));
    }
    // 本体が小さく読んだ後、補助プロセスがバッファー全体に書いて止まり、時間切れになった。
    let scribbling = patient_lane();
    let path = write("scribbled");
    fill(&scribbling, &path, 1000);
    let scribbled = scribbling
        .call(
            open_input(&write("scribbling")).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let slot = exchange.transfer().unwrap();
                let request = Request::Scribble { id: slot.id() };
                exchange
                    .call_with_descriptors_for_tests(&request, &[slot.as_fd()], TIMEOUT, LIMIT)
                    .err()
            },
            || false,
        )
        .unwrap();
    assert_eq!(scribbled, Some(Error::Timeout));
    assert_eq!(scribbling.retained_bytes(), 4096);
    let (_, nonzero, _) = peek(&scribbling, &path, size);
    assert_eq!(nonzero, 0);
}

#[test]
fn buffers_of_helpers_not_reaped_in_time_are_replaced() {
    // 終了を待たない設定では、止めた補助プロセスのバッファーを使い回さない。
    let impatient = Settings {
        reap_timeout: Duration::ZERO,
        ..SETTINGS
    };
    let lane = Lane::<Test>::new("test", launch(), impatient);
    let path = write("unreaped");
    let first = fill(&lane, &path, 300_000);
    assert_eq!(
        call(&lane, &write("unreaped-crash"), Request::Abort, Class::Open).err(),
        Some(Error::Crashed)
    );
    assert_eq!(lane.retained_bytes(), 0);
    let (id, nonzero, _) = peek(&lane, &path, 300_000);
    assert_ne!(id, first.id);
    assert_eq!(nonzero, 0);
}

/// pidの補助プロセスのRLIMIT_DATA（ソフト、ハード）。
fn data_limits(pid: u32) -> [String; 2] {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let data = limits
        .lines()
        .find(|line| line.starts_with("Max data size"))
        .unwrap();
    let values: Vec<_> = data.split_whitespace().skip(3).take(2).collect();
    [values[0].to_owned(), values[1].to_owned()]
}

#[test]
fn started_helpers_serve_the_first_job_and_a_new_data_limit_restarts_them() {
    let lane = lane();
    let path = write("prestart");
    // 仕事を待たずに起動し、最初の仕事はその補助プロセスが受ける。
    lane.start();
    assert!(eventually(|| lane.rss() > 0));
    let started = pid(&lane, &path);
    lane.start();
    assert_eq!(pid(&lane, &path), started);
    let limit = SETTINGS.data_limit.to_string();
    assert_eq!(data_limits(started), [limit.clone(), limit]);
    // 同じ値なら止めない。違う値なら止めて、次の仕事で新しいハードリミットで起動し直す。
    lane.set_data_limit(SETTINGS.data_limit);
    assert_eq!(pid(&lane, &path), started);
    let smaller = SETTINGS.data_limit / 2;
    lane.set_data_limit(smaller);
    let restarted = pid(&lane, &path);
    assert_ne!(restarted, started);
    let limit = smaller.to_string();
    assert_eq!(data_limits(restarted), [limit.clone(), limit]);
    // 起動できないなら何もしない（仕事のときに起動の失敗として返る）。
    let missing = Lane::<Test>::new("test", Launch::new("/nonexistent/nagame"), SETTINGS);
    missing.start();
    assert_eq!(
        call(&missing, &path, Request::Echo, Class::Open).err(),
        Some(Error::Startup)
    );
}

/// pidのCPUのアフィニティの数。
fn affinity_of(pid: u32) -> usize {
    // SAFETY: 0で初期化したcpu_set_tは有効で、sched_getaffinityは大きさの分だけ書く。
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        assert_eq!(
            libc::sched_getaffinity(
                pid as libc::pid_t,
                std::mem::size_of::<libc::cpu_set_t>(),
                &mut set
            ),
            0
        );
        libc::CPU_COUNT(&set) as usize
    }
}

#[test]
fn helpers_narrow_their_cpu_affinity_to_the_given_parallelism() {
    let path = write("affinity");
    let host = crate::affinity_count();
    // 渡さなければ絞らない。渡せば先頭からその数（本体から受け継いだ数まで）。
    for (parallelism, expected) in [
        (None, host),
        (Some(1), 1),
        (Some(2), 2.min(host)),
        (Some(8), 8.min(host)),
        (Some(host + 5), host),
    ] {
        let launch = match parallelism {
            Some(parallelism) => launch().parallelism(parallelism),
            None => launch(),
        };
        let lane = Lane::<Test>::new("test", launch, SETTINGS);
        // 絞るのは準備をするスレッド（製品の補助プロセスでは唯一のスレッド。テストではlibtestの
        // メインスレッドが別に残るので、スレッドごとの最小を見る）。
        let pid = pid(&lane, &path);
        let narrowest = std::fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .map(|task| affinity_of(task.unwrap().file_name().to_str().unwrap().parse().unwrap()))
            .min()
            .unwrap();
        assert_eq!(narrowest, expected, "{parallelism:?}");
    }
}

#[test]
fn releasing_the_buffer_stops_the_helper() {
    let lane = lane();
    let path = write("release");
    let size = SETTINGS.transfer_limit;
    let first = fill(&lane, &path, size);
    let before = pid(&lane, &path);
    // 保持の上限が上がっても作り直さない（補助プロセスもそのまま）。
    lane.set_transfer_limit(2 * size);
    assert_eq!(pid(&lane, &path), before);
    assert_eq!(fill(&lane, &path, 2 * size).bands.len(), 2);
    assert_eq!(lane.retained_bytes(), size);
    // 下がれば手放し、補助プロセスも止める。新しいバッファーは新しい大きさ。
    lane.set_transfer_limit(size / 2);
    assert!(eventually(|| lane.retained_bytes() == 0));
    let after = pid(&lane, &path);
    assert_ne!(after, before);
    let smaller = fill(&lane, &path, size);
    assert_ne!(smaller.id, first.id);
    assert_eq!(smaller.bands.len(), 2);
    assert_eq!(smaller.output, patterned(size as usize));
    // メモリー逼迫でも手放し、補助プロセスを止める。
    lane.trim();
    assert!(eventually(|| lane.retained_bytes() == 0));
    assert_ne!(pid(&lane, &path), after);
    assert_ne!(fill(&lane, &path, 16).id, smaller.id);
}

#[test]
fn conversations_time_out_from_the_first_request_without_the_start() {
    let lane = Lane::<Test>::new("test", launch().env(SLOW_START_ENV, "1500"), SETTINGS);
    let path = write("slow-start");
    let begun = Instant::now();
    let started = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                assert_eq!(exchange.started(), None);
                exchange.call(&Request::Echo, TIMEOUT, LIMIT).unwrap();
                exchange.started().unwrap()
            },
            || false,
        )
        .unwrap();
    // 起動（準備完了まで1.5秒）を含まない。
    assert!(
        started.duration_since(begun) >= Duration::from_millis(1400),
        "{:?}",
        started.duration_since(begun)
    );
}

/// 先読みの仕事でHangを頼み、300 ms後に開く要求を出す。先読みの結果と、開く要求の所要時間。
fn prefetch_then_open(lane: Lane<Test>) -> (Option<Error>, Duration) {
    let lane = Arc::new(lane);
    let prefetching = write("prefetching");
    let opening = write("opening");
    let prefetch = {
        let (lane, path) = (lane.clone(), prefetching.clone());
        // 待つ人はいる（cancelledはfalseのまま）。
        std::thread::spawn(move || call(&lane, &path, Request::Hang, Class::Prefetch).err())
    };
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    assert!(matches!(
        call(&lane, &opening, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    let waited = start.elapsed();
    let result = prefetch.join().unwrap();
    // 止めた先読みは失敗に数えないので、同じファイルをまた先読みできる。
    if result == Some(Error::Cancelled) {
        assert!(matches!(
            call(&lane, &prefetching, Request::Echo, Class::Prefetch),
            Ok(Response::Echoed)
        ));
    }
    (result, waited)
}

#[test]
fn prefetch_yields_to_higher_requests_only_where_enabled() {
    let preempting = Settings {
        preempt_prefetch: true,
        ..SETTINGS
    };
    let (result, waited) = prefetch_then_open(Lane::new("test", launch(), preempting));
    assert_eq!(result, Some(Error::Cancelled));
    // 時間制限（3秒）まで待たず、先読みを止める時間（1秒）の後に進む。
    assert!(waited < TIMEOUT, "{waited:?}");
    // 有効でないレーン（PDF）では、待つ人がいる先読みは時間制限まで続ける。
    let (result, waited) = prefetch_then_open(lane());
    assert_eq!(result, Some(Error::Timeout));
    assert!(waited >= TIMEOUT / 2, "{waited:?}");
}

#[test]
fn helpers_with_too_many_threads_are_stopped_as_crashes() {
    let limited = Settings {
        max_threads: Some(8),
        ..SETTINGS
    };
    let lane = Lane::<Test>::new("test", launch(), limited);
    let path = write("threads");
    // 上限以下のスレッド（libtestのスレッドを含む）なら動く。
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    let start = Instant::now();
    assert_eq!(
        call(&lane, &path, Request::Threads(16), Class::Open).err(),
        Some(Error::Crashed)
    );
    assert!(start.elapsed() < TIMEOUT, "{:?}", start.elapsed());
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
}

/// pidのプロセスの状態（/proc/PID/statの3番目の項目。なければNone）。
fn state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// pidのプロセスが回収された（/proc/PIDがない）。
fn reaped(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn idle_helpers_are_stopped_and_continued_for_the_next_job() {
    let lane = patient_lane();
    let path = write("idle");
    let before = pid(&lane, &path);
    // 待機に入って少し後（idle_after）に、SIGSTOPで止める。
    assert!(
        eventually(|| state(before) == Some('T')),
        "{:?}",
        state(before)
    );
    // 次の仕事は、止めた補助プロセスを動かして使う（起動し直さない）。
    let filled = fill(&lane, &path, 1000);
    assert_eq!(filled.output, patterned(1000));
    assert_eq!(pid(&lane, &path), before);
    // 止まっている補助プロセスも、逼迫で止めて回収する。
    assert!(eventually(|| state(before) == Some('T')));
    lane.trim();
    assert!(eventually(|| reaped(before)));
    assert_eq!(lane.retained_bytes(), 0);
    // 止めて動かした補助プロセスが時間切れになっても、止めて回収してから同じバッファーを使う。
    let filled = fill(&lane, &path, 1000);
    let hung = pid(&lane, &path);
    assert!(eventually(|| state(hung) == Some('T')));
    assert_eq!(
        call(&lane, &write("idle-hang"), Request::Hang, Class::Open).err(),
        Some(Error::Timeout)
    );
    assert!(reaped(hung));
    let (id, nonzero, _) = peek(&lane, &path, 1000);
    assert_eq!((id, nonzero), (filled.id, 0));
    // 止まっている補助プロセスも、レーンを捨てれば止めて回収する。
    let last = pid(&lane, &path);
    assert!(eventually(|| state(last) == Some('T')));
    drop(lane);
    assert!(eventually(|| reaped(last)));
}

#[test]
fn stopped_helpers_that_run_again_are_ended_without_a_strike() {
    let lane = lane();
    let path = write("woken");
    let before = pid(&lane, &path);
    // 止まったままの補助プロセスは、確かめる間隔を何回か跨いでもそのまま。
    assert!(eventually(|| state(before) == Some('T')));
    std::thread::sleep(SETTINGS.watch * 3 + SETTINGS.watch / 2);
    assert_eq!(state(before), Some('T'));
    assert_eq!(pid(&lane, &path), before);
    // 止めた補助プロセスが動き出したら（ここでは本体側から動かす。補助プロセスが自分で動き出す
    // 経路はseccompで塞いでいる）、確かめる間隔のうちに終わらせて回収する。
    for _ in 0..=SETTINGS.crash_limit {
        let woken = pid(&lane, &path);
        assert!(eventually(|| state(woken) == Some('T')));
        // SAFETY: このテストが起動させた補助プロセスへシグナルを送るだけ。
        assert_eq!(
            unsafe { libc::kill(woken as libc::pid_t, libc::SIGCONT) },
            0
        );
        let start = Instant::now();
        assert!(eventually(|| reaped(woken)));
        assert!(
            start.elapsed() < SETTINGS.watch * 3,
            "{:?}",
            start.elapsed()
        );
        // 次の仕事は新しい補助プロセスで動き、対象の失敗には数えない（同じファイルで何度でも）。
        assert_ne!(pid(&lane, &path), woken);
    }
}

#[test]
fn helpers_cannot_undo_the_stop_by_continuing_themselves() {
    let lane = lane();
    let path = write("self-continue");
    // 自分宛てのSIGCONTは拒否されるので、送り続けても止めたシグナルを打ち消せない。
    assert!(matches!(
        call(&lane, &path, Request::ContinueSelf, Class::Open),
        Ok(Response::Echoed)
    ));
    let helper = pid(&lane, &path);
    assert!(eventually(|| state(helper) == Some('T')));
    // 確かめる間隔を何回か跨いでも、止まったまま生きている（動き出しも、終わらされもしない）。
    for _ in 0..4 {
        std::thread::sleep(SETTINGS.watch);
        assert_eq!(state(helper), Some('T'));
    }
    // 次の仕事は同じ補助プロセスで普通に動く。
    assert!(matches!(
        call(&lane, &path, Request::Echo, Class::Open),
        Ok(Response::Echoed)
    ));
    assert_eq!(pid(&lane, &path), helper);
}

#[test]
fn failures_before_the_first_band_do_not_stop_a_healthy_helper() {
    // 転送バッファーを作れない大きさ。
    let unbuffered = Settings {
        transfer_limit: u64::MAX,
        ..SETTINGS
    };
    let lane = Lane::<Test>::new("test", launch(), unbuffered);
    let path = write("unbuffered");
    let (before, failed) = lane
        .call(
            open_input(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let Ok((Response::Pid(pid), _)) = exchange.call(&Request::Pid, TIMEOUT, LIMIT)
                else {
                    panic!("no pid");
                };
                (pid, receive(exchange, 1000, false).err())
            },
            || false,
        )
        .unwrap();
    assert_eq!(failed, Some(Error::Buffer));
    // 帯をまだ送っていないので、補助プロセスは止めない。
    assert_eq!(pid(&lane, &path), before);
}

#[test]
fn threads_created_after_a_reply_are_found_before_pausing_and_unreadable_counts_fail_closed() {
    let limited = Settings {
        max_threads: Some(8),
        ..SETTINGS
    };
    let lane = Lane::<Test>::new("test", launch(), limited);
    let path = write("idle-threads");
    let before = pid(&lane, &path);
    // 応答の後にスレッドを作る補助プロセスは、止める前の確かめで見つけて終わらせる。
    assert!(matches!(
        call(&lane, &path, Request::Spawn(16), Class::Open),
        Ok(Response::Echoed)
    ));
    assert!(eventually(|| reaped(before)));
    // 次の仕事は新しい補助プロセスで動き、対象の失敗には数えない（同じファイルで何度でも）。
    for _ in 0..=SETTINGS.crash_limit {
        assert_ne!(pid(&lane, &path), before);
    }
    // 数を読めないプロセスは、上限を超えたとみなす。上限がなければ調べない。
    let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
    let gone = child.id();
    child.wait().unwrap();
    assert!(lane::crowded(Some(8), gone).is_some());
    assert_eq!(lane::crowded(None, gone), None);
    assert_eq!(lane::crowded(Some(64), std::process::id()), None);
}

/// pathを対象にした1件の仕事で、bytesを確保できるかを補助プロセスに試させる。data_limitがあれば
/// その仕事のソフトリミットにする。
fn allocate(lane: &Lane<Test>, path: &Path, data_limit: Option<u64>, bytes: usize) -> bool {
    let response = lane
        .call(
            open_input(path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                if let Some(limit) = data_limit {
                    exchange.set_data_limit(limit);
                }
                exchange.call(&Request::Allocate(bytes), TIMEOUT, LIMIT)
            },
            || false,
        )
        .unwrap();
    match response {
        Ok((Response::Allocated(allocated), _)) => allocated,
        other => panic!("not allocated: {other:?}"),
    }
}

#[test]
fn soft_data_limits_are_set_by_the_host_and_reset_for_the_next_job() {
    let lane = lane();
    let path = write("soft-limit");
    let hard = SETTINGS.data_limit;
    for (requested, expected) in [
        (hard / 4, hard / 4),
        // 本体は下げ上げできるが、ハードリミットは超えない（補助プロセス自身は変えられない）。
        (hard / 2, hard / 2),
        (hard * 2, hard),
    ] {
        let limit = lane
            .call(
                open_input(&path).unwrap(),
                None,
                Class::Open,
                move |exchange| {
                    exchange.set_data_limit(requested);
                    exchange.call(&Request::DataLimit, TIMEOUT, LIMIT)
                },
                || false,
            )
            .unwrap();
        match limit {
            Ok((Response::Limit(limit), _)) => assert_eq!(limit, [expected, hard]),
            other => panic!("no limit: {other:?}"),
        }
    }
    // 仕事が下げた上限は、指定のない次の仕事へ残さない（ハードリミットの値に戻す）。
    let before = pid(&lane, &path);
    assert!(!allocate(&lane, &path, Some(hard / 4), (hard / 2) as usize));
    assert!(allocate(&lane, &path, None, (hard / 2) as usize));
    assert_eq!(pid(&lane, &path), before);
    match call(&lane, &path, Request::DataLimit, Class::Open) {
        Ok(Response::Limit(limit)) => assert_eq!(limit, [hard, hard]),
        other => panic!("no limit: {other:?}"),
    }
}

/// 調べる要求の後に [`Exchange::attach_input`] を呼ぶと、最初の帯だけに仕事のファイルが（転送
/// バッファーより前に）もう一度付き、続きの帯には付かない。最初の帯を送る前に失敗しても、印は同じ
/// 仕事の続くやり取りにも次の仕事にも持ち越されない。
#[test]
fn attached_inputs_go_with_the_next_request_only() {
    use std::os::unix::fs::MetadataExt;
    let lane = Lane::<Test>::new(
        "test",
        launch(),
        Settings {
            transfer_limit: 4096,
            ..SETTINGS
        },
    );
    let path = write("attach");
    let metadata = std::fs::metadata(&path).unwrap();
    let file = (metadata.dev(), metadata.ino());
    let reply = lane.call(
        open_input(&path).unwrap(),
        None,
        Class::Open,
        |exchange| {
            let first = match exchange.call(
                &Request::Inputs {
                    total: 0,
                    band: None,
                },
                TIMEOUT,
                4096,
            )? {
                (Response::Inputs(inputs), _) => inputs,
                other => panic!("{other:?}"),
            };
            exchange.attach_input();
            let mut bands = Vec::new();
            let total = 3 * 4096;
            exchange.receive(
                total,
                Instant::now() + TIMEOUT,
                4096,
                |band| Request::Inputs {
                    total,
                    band: Some(band),
                },
                |response, _| match response {
                    Response::Inputs(inputs) => {
                        bands.push(inputs);
                        Ok::<(), Error>(())
                    }
                    other => panic!("{other:?}"),
                },
            )?;
            // 帯の後の要求にも付かない。
            let after = match exchange.call(
                &Request::Inputs {
                    total: 0,
                    band: None,
                },
                TIMEOUT,
                4096,
            )? {
                (Response::Inputs(inputs), _) => inputs,
                other => panic!("{other:?}"),
            };
            Ok::<_, Error>((first, bands, after))
        },
        || false,
    );
    let (first, bands, after) = reply.unwrap().unwrap();
    assert_eq!(first, [file]);
    assert_eq!(bands.len(), 3);
    assert_eq!(bands[0].len(), 2);
    assert_eq!(bands[0][0], file);
    assert_ne!(bands[0][1], file);
    assert_eq!(bands[1], [bands[0][1]]);
    assert_eq!(bands[2], [bands[0][1]]);
    assert!(after.is_empty(), "{after:?}");
    // 最初の帯を送る前に失敗した（空の出力）印は、同じ仕事の続くやり取りにも、次の仕事にも
    // 持ち越されない。
    let failed = lane.call(
        open_input(&path).unwrap(),
        None,
        Class::Open,
        |exchange| {
            exchange.call(&Request::Echo, TIMEOUT, 4096)?;
            exchange.attach_input();
            let failed = exchange.receive(
                0,
                Instant::now() + TIMEOUT,
                4096,
                |_| Request::Echo,
                |_, _| Ok::<(), Error>(()),
            );
            let request = Request::Inputs {
                total: 0,
                band: None,
            };
            Ok::<_, Error>((failed.err(), exchange.call(&request, TIMEOUT, 4096)?))
        },
        || false,
    );
    match failed.unwrap() {
        Ok((Some(Error::Invalid), (Response::Inputs(inputs), _))) => {
            assert!(inputs.is_empty(), "{inputs:?}")
        }
        other => panic!("{other:?}"),
    }
    let next = lane.call(
        open_input(&path).unwrap(),
        None,
        Class::Open,
        |exchange| {
            exchange.call(
                &Request::Inputs {
                    total: 0,
                    band: None,
                },
                TIMEOUT,
                4096,
            )
        },
        || false,
    );
    match next.unwrap() {
        Ok((Response::Inputs(inputs), _)) => assert_eq!(inputs, [file]),
        other => panic!("{other:?}"),
    }
}

/// 補助プロセスに由来する文字列からは、制御文字・書式の文字（双方向の制御、ゼロ幅、タグ文字）・
/// 行と段落の区切りを除き、256文字で切る。
#[test]
fn printable_text_drops_invisible_characters() {
    assert_eq!(
        printable(
            "a\u{1b}b\u{202e}c\u{200f}d\u{061c}e\u{2028}f\u{2029}g\u{200b}h\u{feff}i\u{e0041}j\u{ad}k\nl"
        ),
        "abcdefghijkl"
    );
    // 表示できる文字（結合文字・全角・絵文字）は残す。
    assert_eq!(printable("e\u{301} 画像 🖼"), "e\u{301} 画像 🖼");
    assert_eq!(printable(&"x".repeat(300)).len(), 256);
}

/// 試験用の役割が標準エラーへ書くもの（[`Request::Shout`]）: 制御文字（ESCの色の指定、ベル、復帰）を
/// 含む行、1,000バイトの行、3バイトの文字を200個並べた行（600バイト。上限で分けると文字の途中に
/// 当たる）、改行のない終わり。
fn shout() -> (String, String, Vec<u8>) {
    let long = "x".repeat(1000);
    let wide = "あ".repeat(200);
    let text = format!("plain\nesc \x1b[31mred\x1b[0m bell\x07 return\r!\n{long}\n{wide}\ntail");
    (long, wide, text.into_bytes())
}

/// 本体の環境の代わり。表にない名前（秘密に見える名前、libheifの上限を外す変数、ライブラリーの
/// 読み込みを変える変数（値は空なので、届いても害はない）、並列度）を含む。
fn polluted(profiling: bool) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = [
        ("SECRET_TOKEN", "hunter2"),
        ("LIBHEIF_SECURITY_LIMITS", "off"),
        ("OPJ_NUM_THREADS", "64"),
        ("LD_PRELOAD", ""),
        ("GLIBC_TUNABLES", ""),
        ("MALLOC_ARENA_MAX", "1"),
        ("RUST_BACKTRACE", "1"),
        (PARALLELISM_ENV, "3"),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), value.into()))
    .collect();
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        vars.push((
            "LD_LIBRARY_PATH".into(),
            path.to_string_lossy().into_owned(),
        ));
    }
    if profiling {
        vars.push(("NAGAME_PROFILE".into(), "1".into()));
    }
    vars
}

/// 補助プロセスが受け取った環境変数（名前と値）。
fn variables(lane: &Lane<Test>) -> Vec<(String, String)> {
    match call(
        lane,
        &write("environment"),
        Request::Environment,
        Class::Open,
    ) {
        Ok(Response::Variables(variables)) => variables,
        other => panic!("no variables: {other:?}"),
    }
}

fn names(lane: &Lane<Test>) -> Vec<String> {
    variables(lane).into_iter().map(|(name, _)| name).collect()
}

/// 補助プロセスに届く環境変数は、共通の表（本体にあるものだけ）と、基盤・起動のしかたが明示的に
/// 付けるものだけ。本体の環境にある表の外の名前は届かない。
#[test]
fn helpers_get_only_the_allowed_environment() {
    let library_path = std::env::var_os("LD_LIBRARY_PATH").is_some();
    let mut expected = vec![LIMIT_ENV, PARENT_ENV, ROLE_ENV];
    if library_path {
        expected.push("LD_LIBRARY_PATH");
    }
    expected.sort();
    let lane = Lane::<Test>::new(
        "test",
        launch().environment_for_tests(polluted(false)),
        SETTINGS,
    );
    assert_eq!(names(&lane), expected);
    // 診断の出力を求めているときだけ、NAGAME_PROFILEとRUST_BACKTRACEも届く。
    let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
    let lane = Lane::<Test>::new(
        "test",
        launch()
            .environment_for_tests(polluted(true))
            .stderr_for_tests(sink),
        SETTINGS,
    );
    expected.extend(["NAGAME_PROFILE", "RUST_BACKTRACE"]);
    expected.sort();
    assert_eq!(names(&lane), expected);
    // 並列度は、指定したときだけ（本体の環境の値（3）ではなく、指定した値）。
    let lane = Lane::<Test>::new(
        "test",
        launch()
            .environment_for_tests(polluted(false))
            .parallelism(1),
        SETTINGS,
    );
    let parallelism: Vec<_> = variables(&lane)
        .into_iter()
        .filter(|(name, _)| name == PARALLELISM_ENV)
        .map(|(_, value)| value)
        .collect();
    assert_eq!(parallelism, ["1"]);
}

/// 試験用の役割に標準エラーへ書かせてから、レーンを捨てて補助プロセスを止め（改行のない終わりは、
/// パイプが閉じたときに出る）、sinkに出たもの（`NAGAME_PROFILE` のときの補助プロセスの標準エラー）を、
/// untilが現れるかwaitが過ぎるまで待って返す。
fn shouted(
    lane: Lane<Test>,
    sink: &std::sync::Mutex<Vec<u8>>,
    until: &str,
    wait: Duration,
) -> String {
    assert!(matches!(
        call(&lane, &write("shout"), Request::Shout, Class::Open),
        Ok(Response::Echoed)
    ));
    drop(lane);
    let deadline = Instant::now() + wait;
    loop {
        let text = String::from_utf8(sink.lock().unwrap().clone()).unwrap();
        if text.contains(until) || Instant::now() > deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 補助プロセスの標準エラーは、`NAGAME_PROFILE` のときだけ本体が受け、表示できない文字を除き、長い行を
/// 分け（文字の途中では分けない）、補助プロセスの名前を付けて出す。そうでなければ捨てる。
#[test]
fn helper_stderr_is_cleaned_and_split_only_when_profiling() {
    let (long, wide, _) = shout();
    let lane = |sink: &Arc<std::sync::Mutex<Vec<u8>>>, profiling: bool| {
        let launch = launch()
            .environment_for_tests(polluted(profiling))
            .stderr_for_tests(sink.clone());
        Lane::<Test>::new("test", launch, SETTINGS)
    };
    let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
    let profiled = lane(&sink, true);
    let text = shouted(profiled, &sink, "test helper: tail", Duration::from_secs(5));
    let bodies: Vec<&str> = text
        .lines()
        .map(|line| {
            line.strip_prefix("test helper: ")
                .unwrap_or_else(|| panic!("no prefix: {line:?}"))
        })
        .collect();
    // 制御文字なし、1行は256バイトまで、文字を途中で分けない。
    for body in &bodies {
        assert!(body.len() <= 256, "{} bytes", body.len());
        assert!(!body.chars().any(char::is_control), "{body:?}");
        assert!(
            !body.contains('\u{fffd}'),
            "a character was split: {body:?}"
        );
    }
    assert_eq!(bodies[0], "plain");
    assert_eq!(bodies[1], "esc [31mred[0m bell return!");
    // 1,000バイトの行は256バイトずつに分かれ、つなげると元に戻る。
    assert_eq!(bodies[2..6].concat(), long);
    assert_eq!(bodies[2].len(), 256);
    // 600バイト（3バイトの文字200個）の行は、文字の途中で分けない（255＋255＋90バイト）。
    assert_eq!(bodies[6..9].concat(), wide);
    assert_eq!(
        bodies[6..9]
            .iter()
            .map(|body| body.len())
            .collect::<Vec<_>>(),
        [255, 255, 90]
    );
    assert_eq!(bodies[9..], ["tail"]);
    // 診断の出力を求めていなければ、何も出さない。
    let quiet = Arc::new(std::sync::Mutex::new(Vec::new()));
    let unprofiled = lane(&quiet, false);
    assert_eq!(
        shouted(unprofiled, &quiet, "tail", Duration::from_millis(500)),
        ""
    );
}

/// `NAGAME_PROFILE` のときに標準エラーを転送するスレッドを作れなければ、その補助プロセスは使わない
/// （読み口を閉じたまま使うと、補助プロセスの `eprint!` がパニックして落ちる）。起動の失敗として
/// 返し、対象の失敗には数えない。スレッドを作れれば、同じ起動のしかたで使える。
#[test]
fn helpers_whose_stderr_cannot_be_forwarded_are_not_used() {
    let profiled = || {
        launch()
            .environment_for_tests(polluted(true))
            .stderr_for_tests(Arc::new(std::sync::Mutex::new(Vec::new())))
    };
    let failing = profiled().threads_fail_for_tests();
    assert_eq!(
        Helper::start("test", &failing, &SETTINGS).err(),
        Some(Error::Startup)
    );
    let lane = Lane::<Test>::new("test", failing, SETTINGS);
    let path = write("stderr-thread");
    for _ in 0..=SETTINGS.crash_limit {
        assert_eq!(
            call(&lane, &path, Request::Shout, Class::Open).err(),
            Some(Error::Startup)
        );
    }
    let lane = Lane::<Test>::new("test", profiled(), SETTINGS);
    assert!(matches!(
        call(&lane, &path, Request::Shout, Class::Open),
        Ok(Response::Echoed)
    ));
    // 診断の出力を求めていなければ、パイプもスレッドも作らないので、試験用の口は効かない。
    let quiet = launch()
        .environment_for_tests(polluted(false))
        .threads_fail_for_tests();
    assert!(Helper::start("test", &quiet, &SETTINGS).is_ok());
}

/// 破棄した補助プロセスを回収するスレッドを作れなくても、本体はパニックせず、その場で（回収を
/// 確かめる上限まで）回収する。上限は長くする（確かめるのは回収されることで、上限の長さではない。
/// 並列のテストの負荷で、SIGKILLから終了までが製品の100 msを超えても落ちない）。
#[test]
fn helpers_are_reaped_even_when_no_thread_can_be_started() {
    let settings = Settings {
        reap_timeout: Duration::from_secs(10),
        ..SETTINGS
    };
    let failing = launch().threads_fail_for_tests();
    let helper = Helper::start("test", &failing, &settings).unwrap();
    let pid = helper.pid();
    drop(helper);
    assert_eq!(state(pid), None, "pid {pid} was not reaped");
}

/// Landlockの読み取りの許可に `/proc` 全体が入っても（PDFの補助プロセスでは、フォントのディレクトリー
/// の候補から擬似的なファイルシステムを除くので入らない）、補助プロセスは本体の `/proc/<pid>/environ`
/// を読めない（Landlockは、制限の外のプロセスへのptraceに当たるアクセスを断る。`environ` は
/// `PTRACE_MODE_READ` を求める）。自分の `/proc/self/status` と、ptraceを求めない本体の
/// `/proc/<pid>/status` は読める。Landlockが使えない環境では確かめない。
#[test]
fn landlocked_helpers_cannot_read_the_host_environment_even_through_proc() {
    let lane = Lane::<Test>::new("test", launch().env(READABLE_ENV, "/proc"), SETTINGS);
    let path = write("read-proc");
    // Landlockが掛かったかは、補助プロセスが返す制限の報告で判定する（ほかの制限のテストと同じ）。
    let report = match call(&lane, &path, Request::Restrictions, Class::Open) {
        Ok(Response::Restrictions(report)) => report,
        other => panic!("no report: {other:?}"),
    };
    if report.landlock.is_none() {
        eprintln!("Landlock is not available; skipped");
        return;
    }
    let read = |file: PathBuf| match call(&lane, &path, Request::Read(file), Class::Open) {
        Ok(Response::Read(result)) => result,
        other => panic!("no read: {other:?}"),
    };
    let host = std::process::id();
    assert!(read(PathBuf::from("/proc/self/status")).is_ok());
    assert!(read(PathBuf::from(format!("/proc/{host}/status"))).is_ok());
    assert_eq!(
        read(PathBuf::from(format!("/proc/{host}/environ"))),
        Err(libc::EACCES)
    );
}

/// 書き込みが必ず失敗する出し先（閉じたパイプへ書く本体の標準エラーの代わり）。
struct Broken;
impl std::io::Write for Broken {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 本体の標準エラーへ書けなくても（閉じたパイプなど）、補助プロセスの標準エラーを読み続ける（捨てる）。
/// 補助プロセスは書き込みで詰まらず落ちず、仕事は成功して、同じ補助プロセスが使われ続ける。
#[test]
fn helpers_keep_working_when_their_stderr_cannot_be_written() {
    let lane = Lane::<Test>::new(
        "test",
        launch()
            .environment_for_tests(polluted(true))
            .stderr_for_tests(Arc::new(std::sync::Mutex::new(Broken))),
        SETTINGS,
    );
    let path = write("broken-stderr");
    let before = pid(&lane, &path);
    // パイプの容量（64 KiB）を超える量を書かせる。読み手が止まっていれば、補助プロセスが詰まる。
    for _ in 0..40 {
        assert!(matches!(
            call(&lane, &path, Request::Shout, Class::Open),
            Ok(Response::Echoed)
        ));
    }
    assert_eq!(pid(&lane, &path), before);
}
