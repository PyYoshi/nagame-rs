//! 製品の実行ファイルを本体と同じ形（`nagame --helper pdf`、記述子3のソケット）でPDFの補助
//! プロセスとして起動し、準備完了の時点で、スレッドが1本で、そのスレッドに制限（No New Privsと
//! seccompのフィルター）が掛かっていることを確かめる。製品の入口は、スレッドが1本でなければ
//! 準備完了を返さない。制限はそれを掛けたスレッドにだけ効くので、
//! 準備の途中にスレッドが残ると、そのスレッドは制限の外になる。単体テストの補助プロセスは
//! libtestのスレッドで動くため、この形はここでしか確かめられない。制限の中身（読み取り・
//! プロセス生成・ソケットの拒否）は `nagame-codec` のテストが確かめる。

use std::{
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command, Stdio},
    time::Duration,
};

#[test]
fn pdf_helper_is_restricted_on_its_only_thread_when_ready() {
    let mut fds = [0; 2];
    // SAFETY: fdsは2要素の配列で、成功時はカーネルが有効な記述子を書き込む。
    let result = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(result, 0);
    // SAFETY: socketpairが返した記述子は、ここで初めて所有者を持つ。
    let (local, remote) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let raw = remote.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nagame"));
    command
        .args(["--helper", "pdf"])
        .env("NAGAME_HELPER_PARENT", std::process::id().to_string())
        .env("NAGAME_HELPER_LIMIT", (2u64 << 30).to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    // SAFETY: fork後・exec前に、非同期シグナル安全なdup2とfcntlだけを呼ぶ。
    unsafe {
        command.pre_exec(move || {
            let result = if raw == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(raw, 3)
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(remote);
    // 準備完了の応答（封筒: 4バイトの長さ、8バイトの番号（握手は0）、JSON）を待つ。PDFiumは
    // .cargo/config.tomlの環境変数で渡る。
    let mut socket = UnixStream::from(local);
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut header = [0; 12];
    socket.read_exact(&mut header).unwrap();
    assert_eq!(header[4..], [0; 8]);
    let mut payload = vec![0; u32::from_le_bytes(header[..4].try_into().unwrap()) as usize];
    socket.read_exact(&mut payload).unwrap();
    // 準備完了と、掛けた制限（Landlockはカーネルの対応に依存する）。
    let start: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(start["Ready"]["seccomp"], true, "{start}");
    let tasks: Vec<String> = std::fs::read_dir(format!("/proc/{}/task", child.id()))
        .unwrap()
        .map(|task| std::fs::read_to_string(task.unwrap().path().join("status")).unwrap())
        .collect();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(tasks.len(), 1, "{tasks:#?}");
    for status in &tasks {
        assert!(
            status.contains("NoNewPrivs:\t1") && status.contains("Seccomp:\t2"),
            "{status}"
        );
    }
}
