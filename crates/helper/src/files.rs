//! 補助プロセスへ渡すファイルの検査。

use std::{
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
};

/// 補助プロセスへ渡すファイルを読み取り用に開く。通常のファイルだけを受け付ける（FIFO・デバイス・
/// ディレクトリーは、開くときに止まったり、補助プロセスに一覧を読ませたりするため）。開くときは
/// 止まらないようO_NONBLOCKを付け、確かめた後に外す。
pub fn open_input(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    // SAFETY: 自分が開いた記述子の状態フラグを読み書きするだけ。
    unsafe {
        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}
