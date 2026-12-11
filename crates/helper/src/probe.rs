//! テストで、制限が効いているかを補助プロセスの中で確かめる（feature `probe`。通常のビルドには
//! 入れない）。どの確認も、拒否されなかった場合に本体や利用者のファイルを変えない形で試す。

use crate::sandbox::Report;
use std::{
    os::fd::{AsRawFd, BorrowedFd},
    path::Path,
};

/// 制限を通ったプロセスの中から見た結果。
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Probe {
    pub report: Report,
    /// 読み取りを許したディレクトリーの外のファイルを読めない。
    pub read_denied: bool,
    /// 読み取りを許したディレクトリーの中のファイルは読める。
    pub read_allowed: bool,
    pub fork_denied: bool,
    pub socket_denied: bool,
    /// 本体のpidfdを開けない（本体の記述子を取り出せない）。
    pub pidfd_denied: bool,
    /// 開いている記述子（0〜1023）。
    pub descriptors: Vec<i32>,
    /// 本体とは別のセッションのリーダー。
    pub session_leader: bool,
    /// 本体へのkill・prlimit64・setpriority・sched_setaffinityが、それぞれ拒否される。
    pub parent_denied: [bool; 4],
    /// 他のプロセス（本体。止めてある別の補助プロセスと同じく自分以外）へのSIGCONTがEPERMで
    /// 拒否される（待機中に止めた補助プロセスを、別の補助プロセスが動かせない）。
    pub continue_denied: bool,
    /// timer_create・SIGCONTの処理関数の登録（sigaction）が、それぞれEPERMで拒否される（待機中に
    /// 止めた補助プロセスが、自分で動き出せない）。
    pub wakeup_denied: [bool; 2],
    /// 自分を対象にしたprlimit64（読むだけ）・setpriority・sched_setaffinity・killは通る。
    pub self_allowed: bool,
    /// 自分の資源制限（RLIMIT_DATA）を、setrlimit・新しい値を渡すprlimit64で変えることが、それぞれ
    /// EPERMで拒否される（今と同じ値で試す）。
    pub limits_kept: [bool; 2],
    /// 渡された読み取り専用の記述子へのfchmod・fsetxattr・futimens・flockが、それぞれ拒否される。
    pub attributes_denied: [bool; 4],
    /// 本体が渡したmemfdを/proc/self/fdから書き込み用に開き直せない（Landlockの対象外なので、
    /// seccompで確かめる）。
    pub write_open_denied: bool,
    /// 同じmemfdを読み取り用には開き直せる。
    pub read_open_allowed: bool,
    /// TIOCSTI・TIOCLINUXがEPERMで拒否される（seccompがなければ/dev/nullではENOTTY）。
    pub terminal_denied: [bool; 2],
    /// PR_SET_PDEATHSIGを解除できない。
    pub pdeathsig_kept: bool,
    /// 共有の無名マッピングとSystem Vのメッセージキューを作れない。
    pub shared_denied: [bool; 2],
    /// memfd_create・ftruncate・fallocateが、それぞれEPERMで拒否される（ftruncateとfallocateは、
    /// 本体が渡したmemfdの大きさを変えない引数で試す）。
    pub memfd_denied: [bool; 3],
    /// スレッドを作れない（役割が拒否した場合）。
    pub thread_denied: bool,
    /// inotify_init1・io_setup、渡された記述子への記録ロック（F_SETLK）・OFDロック（F_OFD_SETLK）が、
    /// それぞれ拒否される。
    pub kernel_denied: [bool; 4],
    /// 資源制限（ソフト・ハード）。RLIMIT_DATA・RLIMIT_CORE・RLIMIT_MEMLOCK・RLIMIT_MSGQUEUE・
    /// RLIMIT_NOFILEの順。
    pub limits: [[u64; 2]; 5],
}

fn failed(result: libc::c_long) -> bool {
    result < 0
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn limit(resource: libc::__rlimit_resource_t) -> [u64; 2] {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimitはlimitへ書くだけ。
    unsafe {
        libc::getrlimit(resource, &mut limit);
    }
    [limit.rlim_cur, limit.rlim_max]
}

/// allowedは読み取りを許したディレクトリーの中のファイル、receivedは本体が渡した読み取り専用の
/// 通常のファイル、memoryは本体が渡したmemfd（転送バッファーと同じもの）。
pub fn probe(
    report: Report,
    allowed: &Path,
    received: BorrowedFd<'_>,
    memory: BorrowedFd<'_>,
) -> Probe {
    let read_denied = std::fs::read("/proc/self/status").is_err();
    let read_allowed = std::fs::File::open(allowed).is_ok();
    let file = received.as_raw_fd();
    // SAFETY: 以下はどれも、拒否されなければ状態を変えない引数（今と同じ値、何もしない指定）で
    // システムコールを試し、作れたものは閉じる。forkの子は直ちに終了する。
    unsafe {
        let fork_denied = {
            let pid = libc::fork();
            if pid == 0 {
                libc::_exit(0);
            }
            if pid > 0 {
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            pid < 0
        };
        let socket_denied = {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            if fd >= 0 {
                libc::close(fd);
            }
            fd < 0
        };
        let parent = libc::getppid();
        let pidfd_denied = {
            let fd = libc::syscall(libc::SYS_pidfd_open, parent, 0u32);
            if fd >= 0 {
                libc::close(fd as i32);
            }
            fd < 0
        };
        let descriptors = (0..1024)
            .filter(|fd| libc::fcntl(*fd, libc::F_GETFD) >= 0)
            .collect();
        let session_leader = libc::getsid(0) == libc::getpid();
        let mut old = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let mut affinity: libc::cpu_set_t = std::mem::zeroed();
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let parent_priority = libc::getpriority(libc::PRIO_PROCESS, parent as libc::id_t);
        let parent_denied = [
            failed(libc::kill(parent, 0).into()),
            failed(libc::syscall(
                libc::SYS_prlimit64,
                parent,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &mut old,
            )),
            failed(
                libc::setpriority(libc::PRIO_PROCESS, parent as libc::id_t, parent_priority).into(),
            ),
            libc::sched_getaffinity(parent, size, &mut affinity) != 0
                || failed(libc::sched_setaffinity(parent, size, &affinity).into()),
        ];
        let continue_denied = libc::kill(parent, libc::SIGCONT) < 0 && errno() == libc::EPERM;
        // カーネルのタイマーのID（kernel_timer_t）。
        let mut timer: libc::c_int = 0;
        let timer_created = libc::syscall(
            libc::SYS_timer_create,
            libc::CLOCK_MONOTONIC,
            std::ptr::null::<libc::sigevent>(),
            &mut timer,
        );
        let timer_denied = timer_created < 0 && errno() == libc::EPERM;
        if timer_created == 0 {
            libc::syscall(libc::SYS_timer_delete, timer);
        }
        // 今の扱いを読むだけ（拒否されなければ何も変えない）。
        let mut old: libc::sigaction = std::mem::zeroed();
        let handler_denied = libc::sigaction(libc::SIGCONT, std::ptr::null(), &mut old) < 0
            && errno() == libc::EPERM;
        let own_priority = libc::getpriority(libc::PRIO_PROCESS, 0);
        let self_allowed = libc::syscall(
            libc::SYS_prlimit64,
            0,
            libc::RLIMIT_NOFILE,
            std::ptr::null::<libc::rlimit>(),
            &mut old,
        ) == 0
            && libc::setpriority(libc::PRIO_PROCESS, 0, own_priority) == 0
            && libc::sched_getaffinity(0, size, &mut affinity) == 0
            && libc::sched_setaffinity(0, size, &affinity) == 0
            && libc::kill(libc::getpid(), 0) == 0;
        let mut data = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::getrlimit(libc::RLIMIT_DATA, &mut data);
        let limits_kept = [
            libc::syscall(libc::SYS_setrlimit, libc::RLIMIT_DATA, &data) < 0
                && errno() == libc::EPERM,
            libc::syscall(
                libc::SYS_prlimit64,
                0,
                libc::RLIMIT_DATA,
                &data,
                std::ptr::null_mut::<libc::rlimit>(),
            ) < 0
                && errno() == libc::EPERM,
        ];
        let mut status: libc::stat = std::mem::zeroed();
        libc::fstat(file, &mut status);
        let omit = [libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        }; 2];
        let attributes_denied = [
            failed(libc::fchmod(file, status.st_mode & 0o7777).into()),
            failed(
                libc::fsetxattr(
                    file,
                    c"user.nagame-probe".as_ptr(),
                    b"x".as_ptr().cast(),
                    1,
                    0,
                )
                .into(),
            ),
            failed(libc::futimens(file, omit.as_ptr()).into()),
            failed(libc::flock(file, libc::LOCK_SH | libc::LOCK_NB).into()),
        ];
        let memory = memory.as_raw_fd();
        let path = format!("/proc/self/fd/{memory}\0");
        let reopen = |flags| {
            let fd = libc::open(path.as_ptr().cast(), flags | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::close(fd);
            }
            fd >= 0
        };
        let write_open_denied = !reopen(libc::O_RDWR);
        let read_open_allowed = reopen(libc::O_RDONLY);
        let created = libc::memfd_create(c"nagame-probe".as_ptr(), libc::MFD_CLOEXEC);
        let created_denied = created < 0 && errno() == libc::EPERM;
        if created >= 0 {
            libc::close(created);
        }
        let mut buffer: libc::stat = std::mem::zeroed();
        libc::fstat(memory, &mut buffer);
        // 今と同じ大きさへの切り詰めと、大きさを変えない確保（拒否されなければ何も変えない）。
        let truncate_denied = libc::ftruncate(memory, buffer.st_size) < 0 && errno() == libc::EPERM;
        let allocate_denied =
            libc::fallocate(memory, libc::FALLOC_FL_KEEP_SIZE, 0, 1) < 0 && errno() == libc::EPERM;
        let mut byte = 0u8;
        let terminal_denied = [libc::TIOCSTI, libc::TIOCLINUX]
            .map(|request| libc::ioctl(0, request, &mut byte) < 0 && errno() == libc::EPERM);
        let pdeathsig_kept = libc::prctl(libc::PR_SET_PDEATHSIG, 0) < 0;
        let mapping = libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if mapping != libc::MAP_FAILED {
            libc::munmap(mapping, 4096);
        }
        let queue = libc::msgget(libc::IPC_PRIVATE, 0o600);
        if queue >= 0 {
            libc::msgctl(queue, libc::IPC_RMID, std::ptr::null_mut());
        }
        let thread_denied = std::thread::Builder::new()
            .spawn(|| {})
            .map(|thread| thread.join())
            .is_err();
        let inotify = libc::inotify_init1(libc::IN_CLOEXEC);
        if inotify >= 0 {
            libc::close(inotify);
        }
        let mut context: libc::c_ulong = 0;
        let aio = libc::syscall(libc::SYS_io_setup, 1, &mut context);
        if aio == 0 {
            libc::syscall(libc::SYS_io_destroy, context);
        }
        // 読み取りのロック（拒否されなければ、終了まで保持するだけで内容は変えない）。
        let mut lock: libc::flock = std::mem::zeroed();
        lock.l_type = libc::F_RDLCK as i16;
        lock.l_whence = libc::SEEK_SET as i16;
        let record = libc::fcntl(file, libc::F_SETLK, &lock);
        let open_file = libc::fcntl(file, libc::F_OFD_SETLK, &lock);
        Probe {
            report,
            read_denied,
            read_allowed,
            fork_denied,
            socket_denied,
            pidfd_denied,
            descriptors,
            session_leader,
            parent_denied,
            continue_denied,
            wakeup_denied: [timer_denied, handler_denied],
            self_allowed,
            limits_kept,
            attributes_denied,
            write_open_denied,
            read_open_allowed,
            terminal_denied,
            pdeathsig_kept,
            shared_denied: [mapping == libc::MAP_FAILED, queue < 0],
            memfd_denied: [created_denied, truncate_denied, allocate_denied],
            thread_denied,
            kernel_denied: [inotify < 0, aio < 0, record < 0, open_file < 0],
            limits: [
                libc::RLIMIT_DATA,
                libc::RLIMIT_CORE,
                libc::RLIMIT_MEMLOCK,
                libc::RLIMIT_MSGQUEUE,
                libc::RLIMIT_NOFILE,
            ]
            .map(limit),
        }
    }
}
