//! レーンと補助プロセスの基盤のテスト。テストバイナリー自身を、テスト用の役割の補助プロセス
//! として起動し直す。テストごとに別のレーン（と補助プロセス）を持つ。

use super::*;
use crate::lane::{Helper, Job, Queue};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// テスト用の役割の要求。止まる・中止する・制限を確かめる。
#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Echo,
    Hang,
    Abort,
    Probe,
    Trim,
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Ready,
    Echoed,
    Trimmed,
    Probe(sandbox::Probe),
}

struct Test;
impl Protocol for Test {
    type Request = Request;
    type Response = Response;
    fn ready(response: &Response) -> bool {
        matches!(response, Response::Ready)
    }
    fn trim() -> Request {
        Request::Trim
    }
    fn trimmed(response: &Response) -> bool {
        matches!(response, Response::Trimmed)
    }
}

/// テスト用の役割として起動されたことを示す環境変数と、読み取りを許すディレクトリー。
const ROLE_ENV: &str = "NAGAME_TEST_HELPER";
const READABLE_ENV: &str = "NAGAME_TEST_READABLE";
/// 読み取りを許すディレクトリーの中で、読めることを確かめるファイル。
const ALLOWED: &str = "allowed";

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
    if std::env::var_os(ROLE_ENV).is_some() {
        std::process::exit(serve());
    }
}

fn serve() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    let readable: Vec<PathBuf> = std::env::var_os(READABLE_ENV)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let paths: Vec<&Path> = readable.iter().map(PathBuf::as_path).collect();
    let report = sandbox::restrict(&paths);
    if connection.reply(&Response::Ready, &[]).is_err() {
        return 1;
    }
    loop {
        let request = match connection.recv::<Request>() {
            Ok((request, _)) => request,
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
                Response::Probe(sandbox::probe(report, &allowed))
            }
            Request::Trim => Response::Trimmed,
        };
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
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
            .call(&request, &[], TIMEOUT)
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
fn helpers_run_under_the_memory_limit_and_failed_starts_are_unavailable() {
    assert_eq!(
        Helper::start::<Test>(&Launch::new("/nonexistent/nagame"), &SETTINGS).err(),
        Some(Error::Unavailable)
    );
    let helper = Helper::start::<Test>(&launch(), &SETTINGS).unwrap();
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
    let lane = Lane::<Test>::new("test", launch().env(READABLE_ENV, &readable), SETTINGS);
    let path = write("probe");
    let Ok(Response::Probe(probe)) = call(&lane, &path, Request::Probe, Class::Open) else {
        panic!("no probe reply");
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
                let first = exchange.call(&Request::Echo, &[], TIMEOUT).map(|_| ());
                let second = exchange.call(&Request::Echo, &[], TIMEOUT).map(|_| ());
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
                let first = exchange.call(&Request::Echo, &[], TIMEOUT).map(|_| ());
                let second = exchange.call(&Request::Abort, &[], TIMEOUT).map(|_| ());
                let third = exchange.call(&Request::Echo, &[], TIMEOUT).map(|_| ());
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
