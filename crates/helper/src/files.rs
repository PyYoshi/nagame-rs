//! 本体と補助プロセスの間で受け渡す記述子の検査。

use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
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

/// 補助プロセスが応答に付けた記述子を、共有メモリー（memfd）の通常のファイルとして受け取る。
/// 封印を問い合わせられる（memfdとtmpfsのファイルだけ）ことと、通常のファイルであることを確かめる。
/// FUSE上のファイルやパイプを渡されて、読み取りで止まることを防ぐ。
pub fn shared_memory(fd: OwnedFd) -> Option<File> {
    // SAFETY: 受け取った記述子の封印を問い合わせるだけ。
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    let file = File::from(fd);
    (seals >= 0 && file.metadata().ok()?.is_file()).then_some(file)
}
