//! レーンと補助プロセスの基盤のテスト。テストバイナリー自身を、テスト用の役割の補助プロセス
//! として起動し直す。テストごとに別のレーン（と補助プロセス）を持つ。

use super::*;
use crate::lane::{Helper, Job, Queue};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd},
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
    Trim,
    /// 応答を返した後、少し待ってから別の応答（Extra）を送る（頼んでいない応答）。
    Twice,
    /// 補助プロセスのpidを返す（起動し直したかを確かめる）。
    Pid,
    /// 長い応答を返す。
    Long,
    /// 応答の途中で止まる。
    Stall,
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Echoed,
    Trimmed,
    Probe(Box<probe::Probe>),
    Long(String),
    /// 頼んでいない応答。
    Extra,
    Pid(u32),
}

struct Test;
impl Protocol for Test {
    type Request = Request;
    type Response = Response;
    fn trim() -> Request {
        Request::Trim
    }
    fn trimmed(response: &Response) -> bool {
        matches!(response, Response::Trimmed)
    }
}

/// テスト用の役割として起動されたことを示す環境変数と、読み取りを許すディレクトリー。値はtest、
/// strict（製品の入口と同じく、スレッドが1本でなければ権限を絞らずに終わる）、unavailable（準備
/// できないと答える）、unrestricted（seccompが掛かっていないと名乗る）。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
const READABLE_ENV: &str = "NAGAME_TEST_READABLE";
/// 読み取りを許すディレクトリーの中で、読めることを確かめるファイル。
const ALLOWED: &str = "allowed";
/// 応答の長さの上限（テスト用の役割の応答は小さい）。
const LIMIT: usize = 64 * 1024;

/// 要求の制限時間（テスト用に短くする）。
const TIMEOUT: Duration = Duration::from_secs(3);

const SETTINGS: Settings = Settings {
    start_timeout: Duration::from_secs(10),
    trim_timeout: TIMEOUT,
    abandon_after: Duration::from_secs(1),
    poll: Duration::from_millis(50),
    cancel_check: Duration::from_millis(10),
    crash_limit: 2,
    data_limit: 1 << 30,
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
    let Ok(report) = connection.restrict(&paths, &[]) else {
        return 1;
    };
    if connection.ready(report).is_err() {
        return 1;
    }
    loop {
        let (request, fds) = match connection.recv::<Request>() {
            Ok(received) => received,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        let response = match request {
            Request::Echo => Response::Echoed,
            Request::Hang => {
                std::thread::sleep(Duration::from_secs(600));
                Response::Echoed
            }
            Request::Abort => std::process::abort(),
            Request::Probe => {
                let allowed = readable
                    .first()
                    .map_or_else(PathBuf::new, |directory| directory.join(ALLOWED));
                let Some(received) = fds.first() else {
                    return 1;
                };
                Response::Probe(Box::new(probe::probe(report, &allowed, received.as_fd())))
            }
            Request::Trim => Response::Trimmed,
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
            .call(&request, &[], TIMEOUT, LIMIT)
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
        File::open(path).unwrap(),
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
                file: File::open("/proc/self/exe").unwrap(),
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
    lane.forget(Identity::of(&File::open(&path).unwrap()).unwrap());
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
                File::open(path).unwrap(),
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
    let reply = call(&lane, &path, Request::Probe, Class::Open);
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
    // 標準入出力・ソケット（3）と、要求に付いた記述子だけ。
    assert_eq!(probe.descriptors.len(), 5, "{probe:?}");
    assert_eq!(probe.descriptors[..4], [0, 1, 2, 3], "{probe:?}");
    assert!(probe.session_leader, "{probe:?}");
    assert_eq!(probe.parent_denied, [true; 4], "{probe:?}");
    assert!(probe.self_allowed, "{probe:?}");
    assert_eq!(probe.attributes_denied, [true; 4], "{probe:?}");
    assert!(
        probe.write_open_denied && probe.read_open_allowed,
        "{probe:?}"
    );
    assert_eq!(probe.terminal_denied, [true; 2], "{probe:?}");
    assert!(probe.pdeathsig_kept, "{probe:?}");
    assert_eq!(probe.shared_denied, [true; 2], "{probe:?}");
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
            File::open(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange
                    .call(&Request::Twice, &[], TIMEOUT, LIMIT)
                    .map(|(response, _)| response);
                let second = exchange
                    .call(&Request::Pid, &[], TIMEOUT, LIMIT)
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
                File::open(path).unwrap(),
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
            File::open(&path).unwrap(),
            None,
            Class::Open,
            move |exchange| {
                let fds = [extra.as_fd(), extra.as_fd()];
                exchange.call(&Request::Echo, &fds, TIMEOUT, LIMIT).err()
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
            let _ = exchange.call(&Request::Echo, &[], TIMEOUT, LIMIT);
            panic!("work panicked on purpose");
        }
    };
    for _ in 0..SETTINGS.crash_limit {
        let result = lane.call(
            File::open(&path).unwrap(),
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
        File::open(&path).unwrap(),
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
        File::open(&path).unwrap(),
        None,
        Class::Open,
        |exchange| {
            assert_eq!(
                exchange.call(&Request::Abort, &[], TIMEOUT, LIMIT).err(),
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
    let identity = Identity::of(&File::open(write("strikes")).unwrap()).unwrap();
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
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(flags & libc::O_NONBLOCK, 0);
}

#[test]
fn only_memfds_are_read_as_shared_memory() {
    // テストバイナリー（tmpfsでないファイルシステムにある）とパイプは共有メモリーではない。
    assert!(shared_memory(File::open("/proc/self/exe").unwrap().into()).is_none());
    let (pipe, _) = std::io::pipe().unwrap();
    assert!(shared_memory(pipe.into()).is_none());
    // SAFETY: 名前はNUL終端の定数。
    let fd = unsafe { libc::memfd_create(c"nagame-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: memfd_createが返した記述子の所有者になる。
    let memory = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    assert!(shared_memory(memory).is_some());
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
            File::open(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange
                    .call(&Request::Echo, &[], TIMEOUT, LIMIT)
                    .map(|_| ());
                let second = exchange
                    .call(&Request::Echo, &[], TIMEOUT, LIMIT)
                    .map(|_| ());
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
            File::open(&path).unwrap(),
            None,
            Class::Open,
            |exchange| {
                let first = exchange
                    .call(&Request::Echo, &[], TIMEOUT, LIMIT)
                    .map(|_| ());
                let second = exchange
                    .call(&Request::Abort, &[], TIMEOUT, LIMIT)
                    .map(|_| ());
                let third = exchange
                    .call(&Request::Echo, &[], TIMEOUT, LIMIT)
                    .map(|_| ());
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
