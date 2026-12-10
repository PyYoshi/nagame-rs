//! 補助プロセスへ渡すファイルの検査。

use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

/// 開くときのフラグ。止まらないようO_NONBLOCKを付け（FIFO・デバイスは書き手や装置を待たない）、
/// 確かめた後に外す。
const FLAGS: libc::c_int = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;

/// カーネルが作る擬似的なファイルシステム（`statfs` の `f_type`）。この上の「通常のファイル」は、
/// 開いたプロセスの権限や状態を記述子に結び付ける（本体が開いた `/proc/self/mem` を渡すと、補助
/// プロセスが本体のメモリーを読める）ので渡さない。tmpfs・FUSE・NFSなどは利用者のファイルが置かれる
/// ので許す。値は `libc` の定数、`libc` にないものはLinuxの `include/uapi/linux/magic.h`（
/// `MQUEUE_MAGIC` は `ipc/mqueue.c`、`FUSE_CTL_SUPER_MAGIC` は `fs/fuse/control.c`、
/// nfsdは `fs/nfsd/nfsctl.c` の `nfsd_fill_super` が `simple_fill_super` へ渡すリテラル（名前付きの
/// 定数はない）、rpc_pipefsは `net/sunrpc/rpc_pipe.c` の `RPCAUTH_GSSMAGIC`（`rpc_fill_super` が
/// `s_magic` に設定する））から。
///
/// これは拒否リストで、カーネルの擬似的なファイルシステムを網羅することは保証しない（新しいものが
/// 増えうる）。守りの主体は、magic linkを経由しないこと（`RESOLVE_NO_MAGICLINKS`）、通常のファイル
/// であること、リンクの数が1以上であることとの組み合わせで、この表は `/proc`・`/sys` のように経路
/// でたどれる擬似的なファイルを断る。
const PSEUDO_FILE_SYSTEMS: &[u32] = &[
    libc::PROC_SUPER_MAGIC as u32,
    libc::SYSFS_MAGIC as u32,
    libc::DEBUGFS_MAGIC as u32,
    libc::TRACEFS_MAGIC as u32,
    libc::SECURITYFS_MAGIC as u32,
    libc::CGROUP_SUPER_MAGIC as u32,
    libc::CGROUP2_SUPER_MAGIC as u32,
    libc::DEVPTS_SUPER_MAGIC as u32,
    libc::BPF_FS_MAGIC as u32,
    libc::SELINUX_MAGIC as u32,
    libc::SMACK_MAGIC as u32,
    libc::NSFS_MAGIC as u32,
    libc::RDTGROUP_SUPER_MAGIC as u32,
    libc::BINDERFS_SUPER_MAGIC as u32,
    libc::USBDEVICE_SUPER_MAGIC as u32,
    libc::OPENPROM_SUPER_MAGIC as u32,
    libc::XENFS_SUPER_MAGIC as u32,
    libc::FUTEXFS_SUPER_MAGIC as u32,
    0x6165_676c, // PSTOREFS_MAGIC
    0x6265_6570, // CONFIGFS_MAGIC
    0xde5e_81e4, // EFIVARFS_MAGIC
    0x1980_0202, // MQUEUE_MAGIC
    0x5049_5045, // PIPEFS_MAGIC
    0x534f_434b, // SOCKFS_MAGIC
    0x0904_1934, // ANON_INODE_FS_MAGIC
    0x4249_4e4d, // BINFMTFS_MAGIC
    0x5a3c_69f0, // AAFS_MAGIC（AppArmorのsecurityfs）
    0x5049_4446, // PID_FS_MAGIC
    0x444d_4142, // DMA_BUF_MAGIC
    0x454d_444d, // DEVMEM_MAGIC
    0x5345_434d, // SECRETMEM_MAGIC
    0x474d_454d, // GUEST_MEMFD_MAGIC
    0x6264_6576, // BDEVFS_MAGIC
    0x6464_6178, // DAXFS_MAGIC
    0x6573_5543, // FUSE_CTL_SUPER_MAGIC
    0x6e66_7364, // nfsd（ASCIIの "nfsd"。nfsdの制御用）
    0x6759_6969, // RPCAUTH_GSSMAGIC（rpc_pipefs）
];

/// 補助プロセスへ渡すファイルを読み取り用に開く。次のすべてを満たすものだけを受け付ける。
///
/// - 経路にmagic link（`/proc/<pid>/fd/N`・`exe`・`map_files` など）を含まない（`openat2` の
///   `RESOLVE_NO_MAGICLINKS`。本体が開いているmemfdや消したファイルを開き直させない）。`openat2` を
///   使えないとき（ENOSYS・EPERM。[`unavailable`]）だけは通常の開き方に戻り、下の検査で同じものを
///   断る。
/// - 通常のファイル（FIFO・デバイス・ディレクトリーは、開くときに止まったり、補助プロセスに一覧を
///   読ませたりする）で、リンクの数が1以上（消したファイル・memfdを断る）。
/// - カーネルが作る擬似的なファイルシステム（[`PSEUDO_FILE_SYSTEMS`]）の上にない。
///
/// 利用者の別のファイルへのシンボリックリンクはたどる。断った理由は呼び出し側へ区別して返さない
/// （どれも読み込めないファイル）。
pub fn open_input(path: &Path) -> io::Result<Input> {
    open_checked(path, true).map(Input)
}

/// 補助プロセスへ入力として渡せるファイル。作れるのは [`open_input`] だけで、レーンの仕事の対象
/// （[`crate::Lane::call`]）と、対象を付け直す要求（[`crate::Exchange::attach_input`]）はこの型しか
/// 受け取らない。検査（magic link・通常のファイル・リンクの数・擬似的なファイルシステム）を通って
/// いないファイルを補助プロセスへ渡すコードは、コンパイルできない。中の [`File`] を取り出す公開の
/// 手段はなく、記述子は基盤の中で送るときにだけ使う。
#[derive(Debug)]
pub struct Input(File);

impl Input {
    /// 中のファイル（基盤の中で、記述子を送るときと同一性を調べるときだけ使う）。
    pub(crate) fn file(&self) -> &File {
        &self.0
    }

    /// ファイルの同一性（失敗の記録のキー）。
    pub fn identity(&self) -> Option<crate::Identity> {
        crate::Identity::of(&self.0)
    }
}

/// pathが、カーネルが作る擬似的なファイルシステム（[`PSEUDO_FILE_SYSTEMS`]。[`open_input`] が断るものと
/// 同じ表）の上にあるか。ディレクトリーにも使える（PDFの補助プロセスが、読み取りを許すフォントの
/// ディレクトリーの候補から除く）。シンボリックリンクはたどる。開けない・調べられなければ、その失敗。
pub fn on_pseudo_file_system(path: &Path) -> io::Result<bool> {
    // 読み取り専用（`read(true)`。O_CLOEXECは標準ライブラリーが付ける）で、FIFO・デバイスを待たない
    // よう止まらずに開く。
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    Ok(PSEUDO_FILE_SYSTEMS.contains(&file_system(&file)?))
}

/// [`open_input`] の本体。resolveがfalseなら、`openat2` を使えない場合の開き方を試す（テスト用）。
pub(crate) fn open_checked(path: &Path, resolve: bool) -> io::Result<File> {
    let file = if resolve {
        match open_without_magic_links(path) {
            Err(error) if unavailable(&error) => open_plain(path)?,
            result => result?,
        }
    } else {
        open_plain(path)?
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() == 0 {
        return Err(refused("not a linked regular file"));
    }
    if PSEUDO_FILE_SYSTEMS.contains(&file_system(&file)?) {
        return Err(refused("on a pseudo file system"));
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

/// `openat2` そのものを使えない失敗。ENOSYSは古いカーネル、EPERMは `openat2` を拒否する古い
/// seccompの下（コンテナーの実行環境など）。通常の開き方に戻っても、通常のファイル・リンクの数・
/// ファイルシステムの検査は同じく掛かり、失うのはmagic linkの拒否だけ（magic link経由で残るのは
/// リンクのある通常のファイルで、直接のシンボリックリンクと同じ扱いになる）。EPERMが本物の権限の
/// 拒否なら、通常の開き方も同じく失敗する。すべてのファイルを読めなくするより害が小さい。
pub(crate) fn unavailable(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM))
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// magic linkをたどらずに開く（`openat2` と `RESOLVE_NO_MAGICLINKS`）。
fn open_without_magic_links(path: &Path) -> io::Result<File> {
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in the path"))?;
    // SAFETY: open_howは整数だけの構造体で、0は有効な値（modeは0、拡張の欄も0のまま渡す）。
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = FLAGS as u64;
    how.resolve = libc::RESOLVE_NO_MAGICLINKS;
    loop {
        // SAFETY: nameはNUL終端の文字列、howはこの呼び出しの間有効で、大きさを渡す。成功すれば
        // 自分だけが持つ新しい記述子を返す。
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                name.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd >= 0 {
            // SAFETY: 上で開いた、ほかに持ち主のいない記述子。
            return Ok(unsafe { File::from_raw_fd(fd as i32) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// `openat2` のないカーネルでの開き方。
fn open_plain(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

/// fileが置かれたファイルシステムの種類（`statfs` の `f_type` の下位32ビット。値は32ビットで、
/// 32ビットの環境では負の数として入る）。
fn file_system(file: &File) -> io::Result<u32> {
    let mut status = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fstatfsはstatusへ書くだけで、成功したときだけ読む。
    unsafe {
        if libc::fstatfs(file.as_raw_fd(), status.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(status.assume_init().f_type as u32)
    }
}
