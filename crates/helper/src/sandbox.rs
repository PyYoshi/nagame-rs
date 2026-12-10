//! 補助プロセスの権限を絞る。役割の準備（ライブラリーと設定の読み込み）の後に呼ぶ。
//!
//! - Landlock: ファイルの読み取りを指定のディレクトリー（PDFではフォント）だけにし、
//!   書き込み・実行・作成とTCP・UDPの接続・待ち受け、外部へのシグナルを禁止する。入力は本体が
//!   開いた記述子で受け取るため、パスで開く必要がない。読み取りを許すディレクトリーが0件でも掛ける。
//! - seccomp（拒否リスト）: プロセスの生成・プログラムの実行・新しいソケット・カーネル管理系に加えて、
//!   Landlockが制御しない操作（資源制限の変更（自分のものも。本体が外から設定する）、他のプロセスの
//!   資源制限の読み取り・優先度・CPUの割り当て、自分以外への
//!   シグナル、ファイルの属性と大きさの変更、書き込み用に開くこと、ioctl、共有メモリー（memfdを
//!   含む。転送バッファーは本体が作って渡す）の作成、待機中に止めた補助プロセスが自分で動き出す
//!   経路（SIGCONTを送るPOSIXタイマーと、自分宛てのSIGCONTの送信（止めるシグナルと競合させる）。
//!   SIGCONTの処理関数の登録の拒否は、念のための備え）、本体の終了後に残るためのprctl、ファイルの
//!   監視・ロック、非同期入出力（AIO）、カーネルのログ）を拒否する。スレッドの作成は許す（役割が
//!   足す項目で拒否できる）。
//!
//! どちらも、カーネルが対応していれば全スレッドへ掛ける（seccompのTSYNC、LandlockのABI 8以降の
//! TSYNC）。対応していなくても効くよう、掛ける前にスレッドが1本であることを確かめる。
//! seccompを掛けられなければ断る（補助プロセスは準備完了を返さずに終わる）。Landlockはカーネルが
//! 対応しなければ（古い、LSMで無効）掛けずに続け、[`Report`] で本体へ知らせる。

use std::{os::fd::AsRawFd, path::Path};

/// 掛けた制限。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    /// 使えたLandlockのABIの版。
    pub landlock: Option<u32>,
    pub seccomp: bool,
}

/// 制限を掛けなかった理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// スレッドが1本でない（数を調べられなければ0）。準備の間に残ったスレッドは制限の外に残りうる。
    Threads(usize),
    /// seccompを掛けられなかった。
    Seccomp,
}

/// readableのディレクトリー（の中）だけを読み取り可能にして、制限を掛ける。extraは役割が足す
/// seccompの項目で、基本の項目より先に調べる。スレッドが1本でなければ何もせずに断る。seccompを
/// 掛けられなければ断る（Landlockは掛かっていても、呼び出し側は準備完了を返さずに終わる）。
pub fn restrict(readable: &[&Path], extra: &[Rule]) -> Result<Report, Refused> {
    // Landlockの後は/proc/selfを読めないので、先に数える。
    let threads = std::fs::read_dir("/proc/self/task").map_or(0, Iterator::count);
    if threads != 1 && !threads_allowed() {
        return Err(Refused::Threads(threads));
    }
    // SAFETY: 自分のプロセスの属性を変えるだけ。LandlockとseccompはこれをNo New Privsを前提にする。
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    }
    let landlock = landlock(readable);
    if !seccomp(extra) {
        return Err(Refused::Seccomp);
    }
    Ok(Report {
        landlock,
        seccomp: true,
    })
}

/// テストバイナリーを補助プロセスとして起動し直すと、libtestのメインスレッドが残る。テスト用の
/// 入口だけが、スレッドが1本であることの確認を緩める（seccompはTSYNCで全スレッドへ掛かる）。
#[cfg(any(test, feature = "probe"))]
pub fn allow_threads() {
    THREADS_ALLOWED.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(any(test, feature = "probe"))]
static THREADS_ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn threads_allowed() -> bool {
    #[cfg(any(test, feature = "probe"))]
    return THREADS_ALLOWED.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(any(test, feature = "probe")))]
    false
}

// linux/landlock.hの定義。
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
/// ABIの版ごとに扱えるファイルの権限（1: 実行〜シンボリックリンク作成、2: 移動、3: 切り詰め、
/// 5: デバイスのioctl、9: パス名のUnixソケットの解決）。
const FS_BY_ABI: [(u32, u64); 5] = [
    (1, (1 << 13) - 1),
    (2, 1 << 13),
    (3, 1 << 14),
    (5, 1 << 15),
    (9, 1 << 16),
];
/// ABIの版ごとに扱えるネットワークの権限（4: TCPの待ち受けと接続、10: UDPの待ち受けと送信）。
const NET_BY_ABI: [(u32, u64); 2] = [(4, 0b11), (10, 0b1100)];
/// ABI 6: 抽象Unixソケットへの接続とシグナル送信を、同じ制限の中に限る。
const SCOPE_ALL: u64 = 0b11;
/// ABI 8: 制限をプロセスの全スレッドへ掛ける。
const RESTRICT_SELF_TSYNC: u32 = 1 << 3;
const TSYNC_SINCE: u32 = 8;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

fn landlock(readable: &[&Path]) -> Option<u32> {
    // SAFETY: 版の問い合わせは属性を渡さず、版の番号を返す。
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    let abi = u32::try_from(abi).ok().filter(|abi| *abi >= 1)?;
    let since = |table: &[(u32, u64)]| {
        table
            .iter()
            .filter(|(since, _)| abi >= *since)
            .fold(0, |access, (_, bits)| access | bits)
    };
    let handled = since(&FS_BY_ABI);
    let attr = RulesetAttr {
        handled_access_fs: handled,
        handled_access_net: since(&NET_BY_ABI),
        scoped: if abi >= 6 { SCOPE_ALL } else { 0 },
    };
    // 古いカーネルは知らない末尾のフィールドが0なら、大きい構造体も受け付ける。
    // SAFETY: attrはこの呼び出しの間有効。
    let ruleset = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    let ruleset = i32::try_from(ruleset).ok().filter(|fd| *fd >= 0)?;
    // SAFETY: 作ったルールセットの記述子を所有する。
    let ruleset = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(ruleset) };
    // 読み取りを許すディレクトリーを1つも登録できなくても制限は掛ける（PDFでは埋め込みのない
    // 文字が描けなくなるだけ）。
    for directory in readable {
        let Ok(directory) = std::fs::File::open(directory) else {
            continue;
        };
        let rule = PathBeneathAttr {
            allowed_access: (FS_READ_FILE | FS_READ_DIR) & handled,
            parent_fd: directory.as_raw_fd(),
        };
        // SAFETY: ruleはこの呼び出しの間有効。
        unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &rule,
                0u32,
            );
        }
    }
    let restrict = |flags: u32| {
        // SAFETY: 作ったルールセットで自分を制限する。
        unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), flags) }
    };
    // 全スレッドへ掛けられなければ、呼んだスレッドだけに掛ける（スレッドが1本であることは確かめた）。
    let mut result = if abi >= TSYNC_SINCE {
        restrict(RESTRICT_SELF_TSYNC)
    } else {
        -1
    };
    if result != 0 {
        result = restrict(0);
    }
    (result == 0).then_some(abi)
}

/// BPFの命令（linux/filter.hのsock_filter）。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Filter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct Program {
    len: u16,
    filter: *const Filter,
}

const LOAD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET: u16 = 0x06; // BPF_RET | BPF_K
/// struct seccomp_dataの位置。引数は64ビットで、リトルエンディアンの下位の語を読む
/// （intの引数はカーネルが32ビットに切り詰めるので、下位の語だけを比べれば足りる）。ポインターが
/// NULLであることは、上位の語（4バイト後）も読んで確かめる。
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARG0: u32 = 16;
#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;
const ALLOW: u32 = 0x7fff_0000;
const ERRNO: u32 = 0x0005_0000;
/// seccompのフィルターの命令数の上限（BPF_MAXINSNS）。
const MAX_INSTRUCTIONS: usize = 4096;

/// libcの版にまだない、全アーキテクチャー共通の番号のシステムコール（Linux 6.13以降の
/// 拡張属性の*at系と、6.17のfile_setattr）。
const SYS_SETXATTRAT: libc::c_long = 463;
const SYS_REMOVEXATTRAT: libc::c_long = 466;
const SYS_FILE_SETATTR: libc::c_long = 469;
/// libcの版にまだない番号（6.15のopen_tree_attr。424以降は全アーキテクチャー共通）。
const SYS_OPEN_TREE_ATTR: libc::c_long = 467;
/// libcの版にないアーキテクチャー固有の番号（asm/unistd_64.hとasm-generic/unistd.h）。
/// aarch64はrenameatを持つ（arch/arm64のsyscall_abis_64にrenameat）が、libcは定義しない。
#[cfg(target_arch = "x86_64")]
const SYS_IO_PGETEVENTS: libc::c_long = 333;
#[cfg(target_arch = "aarch64")]
const SYS_IO_PGETEVENTS: libc::c_long = 292;
#[cfg(target_arch = "aarch64")]
const SYS_RENAMEAT: libc::c_long = 38;

/// ioctlで許す要求（cmdの下位32ビット）。端末への入力の注入（TIOCSTI・TIOCLINUX）やファイルの
/// フラグの変更（FS_IOC_SETFLAGS等）は許さない。PDFの役割で、絞った後の処理（PDFium・fontconfig・
/// glibc・Rustの標準ライブラリー）がioctlを呼ばないことを、拒否を監査ログへ記録させて確かめた
/// （PDFのテストと実ウィンドウの回帰テストで0件）。役割が必要とする要求が見つかれば足す。
const IOCTLS: &[u32] = &[];

/// seccompの1項目。1つのシステムコールの扱いを決める。
#[derive(Clone, Debug)]
pub struct Rule {
    call: libc::c_long,
    check: Check,
}

#[derive(Clone, Debug)]
enum Check {
    /// 拒否する（errnoを返す）。
    Deny(i32),
    /// struct seccomp_dataの各位置の32ビット（引数の下位または上位の語）が、それぞれの許す値の
    /// どれかで（1つ目）、かつ2つ目の各位置の32ビットがどれも拒否する値でなければ許す。そうでなければ
    /// EPERM（許す値の検査を通っても、拒否する値なら拒否する）。
    Allow(Vec<(u32, Vec<u32>)>, Vec<(u32, Vec<u32>)>),
    /// 引数の下位32ビットが、masksのどれとも共通のビットを持てば拒否する（errnoを返す）。
    DenyBits {
        arg: u32,
        masks: Vec<u32>,
        errno: i32,
    },
    /// 引数の下位32ビットがvaluesのどれかなら、EPERMで拒否する。
    DenyValues { arg: u32, values: Vec<u32> },
    /// 引数の下位32ビットがmaskと共通のビットを持つときだけ許す。そうでなければEPERM。
    RequireBits { arg: u32, mask: u32 },
}

impl Rule {
    /// callを拒否する（EPERM）。役割が足す項目に使う。
    pub fn deny(call: libc::c_long) -> Self {
        Self::new(call, Check::Deny(libc::EPERM))
    }

    fn new(call: libc::c_long, check: Check) -> Self {
        Self { call, check }
    }

    /// 各引数の下位32ビットが、それぞれの許す値のどれかなら許す（intの引数）。
    fn allow(call: libc::c_long, args: &[(u32, &[u32])]) -> Self {
        Self::new(
            call,
            Check::Allow(
                args.iter()
                    .map(|(arg, values)| (low(*arg), values.to_vec()))
                    .collect(),
                Vec::new(),
            ),
        )
    }

    /// allowに加えて、intの引数argの下位32ビットがvaluesのどれかなら拒否する（上位の語は見ない。
    /// カーネルが32ビットに切り詰める）。
    fn except(mut self, arg: u32, values: &[u32]) -> Self {
        if let Check::Allow(_, except) = &mut self.check {
            except.push((low(arg), values.to_vec()));
        }
        self
    }

    /// allowに加えて、ポインターの引数argがNULL（上位・下位の語とも0）であることを求める。
    fn null(mut self, arg: u32) -> Self {
        if let Check::Allow(words, _) = &mut self.check {
            words.push((low(arg), vec![0]));
            words.push((low(arg) + 4, vec![0]));
        }
        self
    }

    /// 1つのシステムコールの命令列。累積器にシステムコールの番号がある状態で始まり、番号が
    /// 違えば次の項目へ進む（累積器は変えない）。番号が同じなら、引数を読んだ後は必ず返す。
    fn compile(&self) -> Vec<Filter> {
        let body = match &self.check {
            Check::Deny(errno) => vec![deny(*errno)],
            Check::Allow(args, except) => {
                let length: usize = args
                    .iter()
                    .map(|(_, values)| 1 + values.len().max(1))
                    .chain(except.iter().map(|(_, values)| 1 + values.len()))
                    .sum();
                let (allow, refuse) = (length, length + 1);
                let mut body = Vec::new();
                for (offset, values) in args {
                    let next = body.len() + 1 + values.len().max(1);
                    body.push(load(*offset));
                    // 許す値が1つもなければ、必ず拒否する。
                    if values.is_empty() {
                        let at = body.len();
                        let refuse = jump(refuse - at - 1);
                        body.push(op(JEQ, 0, refuse, refuse));
                    }
                    for (index, value) in values.iter().enumerate() {
                        let at = body.len();
                        let jf = if index + 1 == values.len() {
                            jump(refuse - at - 1)
                        } else {
                            0
                        };
                        body.push(op(JEQ, *value, jump(next - at - 1), jf));
                    }
                }
                // 拒否する値なら拒否し、どれでもなければ次の位置へ（最後なら許す）。
                for (offset, values) in except {
                    body.push(load(*offset));
                    for value in values {
                        let at = body.len();
                        body.push(op(JEQ, *value, jump(refuse - at - 1), 0));
                    }
                }
                body.extend([op(RET, ALLOW, 0, 0), deny(libc::EPERM)]);
                debug_assert_eq!(body.len(), allow + 2);
                body
            }
            Check::DenyBits { arg, masks, errno } => {
                // 全部の組で共通のビットがあれば拒否する。どれかの組で無ければ許す。
                let allow = 1 + masks.len() + 1;
                let mut body = vec![load(OFFSET_ARG0 + 8 * arg)];
                for mask in masks {
                    let at = body.len();
                    body.push(op(JSET, *mask, 0, jump(allow - at - 1)));
                }
                body.extend([deny(*errno), op(RET, ALLOW, 0, 0)]);
                body
            }
            Check::DenyValues { arg, values } => {
                let refuse = 1 + values.len() + 1;
                let mut body = vec![load(OFFSET_ARG0 + 8 * arg)];
                for value in values {
                    let at = body.len();
                    body.push(op(JEQ, *value, jump(refuse - at - 1), 0));
                }
                body.extend([op(RET, ALLOW, 0, 0), deny(libc::EPERM)]);
                body
            }
            Check::RequireBits { arg, mask } => vec![
                load(OFFSET_ARG0 + 8 * arg),
                op(JSET, *mask, 1, 0),
                deny(libc::EPERM),
                op(RET, ALLOW, 0, 0),
            ],
        };
        let mut block = vec![op(JEQ, self.call as u32, 0, jump(body.len()))];
        block.extend(body);
        block
    }
}

fn op(code: u16, k: u32, jt: u8, jf: u8) -> Filter {
    Filter { code, jt, jf, k }
}

fn load(offset: u32) -> Filter {
    op(LOAD, offset, 0, 0)
}

/// 引数argの下位の語の位置（リトルエンディアン。上位の語は4バイト後）。
fn low(arg: u32) -> u32 {
    OFFSET_ARG0 + 8 * arg
}

fn deny(errno: i32) -> Filter {
    op(RET, ERRNO | errno as u32, 0, 0)
}

/// ジャンプの距離（1つの項目の中だけで跳ぶので、8ビットに収まる）。
fn jump(distance: usize) -> u8 {
    u8::try_from(distance).expect("a seccomp rule fits an 8-bit jump")
}

/// 書き込み用に開くことを示すフラグ。O_TMPFILEはO_DIRECTORYを含む合成値なので、固有のビットだけ
/// を使う（ディレクトリーを読み取り用に開くことは許す）。
const WRITE_FLAGS: u32 = (libc::O_ACCMODE
    | libc::O_CREAT
    | libc::O_TRUNC
    | libc::O_APPEND
    | (libc::O_TMPFILE & !libc::O_DIRECTORY)) as u32;
/// F_SETSIG・F_SETOWN_EX（linux/fcntl.h。libcの版によっては定義がない）。
const F_SETSIG: i32 = 10;
const F_SETOWN_EX: i32 = 15;
/// IOPRIO_WHO_PROCESS（linux/ioprio.h）。
const IOPRIO_WHO_PROCESS: u32 = 1;

/// 常に拒否するシステムコール。プロセスの生成と実行、デバッグと他のプロセスの操作（pidfdで本体の
/// 記述子を取り出すことを含む）、新しいソケット、名前空間・マウント・モジュール・カーネル機能の
/// 操作、io_uringとAIO、自分以外へのシグナル、ファイルの属性の変更とファイルシステムを変える
/// 呼び出し、ファイルの監視、共有メモリーとメッセージキュー、カーネルのログ、資源制限の変更。
fn denied() -> Vec<libc::c_long> {
    let mut calls = vec![
        // 資源制限の変更（RLIMIT_DATAのソフトリミットは本体が外から設定する。prlimit64は新しい値を
        // 渡さないときだけ許す）。
        libc::SYS_setrlimit,
        // POSIXタイマー（待機中にSIGSTOPで止めた補助プロセスが自分で動き出す経路の1つ。SIGCONTを
        // 送るタイマー）。
        libc::SYS_timer_create,
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_open,
        libc::SYS_pidfd_getfd,
        libc::SYS_pidfd_send_signal,
        libc::SYS_process_madvise,
        libc::SYS_process_mrelease,
        libc::SYS_kcmp,
        libc::SYS_setpgid,
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_mount,
        libc::SYS_umount2,
        // 新しいマウントAPI。
        libc::SYS_open_tree,
        SYS_OPEN_TREE_ATTR,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        // AIO（件数の上限がシステム全体で共有され、使い切ると他のプロセスを妨げる）。
        libc::SYS_io_setup,
        libc::SYS_io_submit,
        libc::SYS_io_destroy,
        libc::SYS_io_cancel,
        libc::SYS_io_getevents,
        SYS_IO_PGETEVENTS,
        // ファイルの監視（Landlockの対象外。利用者の操作を観測でき、利用者ごとの上限を使い切ると
        // 他のアプリを妨げる）。
        libc::SYS_inotify_init1,
        libc::SYS_inotify_add_watch,
        libc::SYS_fanotify_init,
        libc::SYS_fanotify_mark,
        libc::SYS_syslog,
        libc::SYS_personality,
        libc::SYS_reboot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        // 自分以外へのシグナル（kill・tgkill・rt_tgsigqueueinfoは自分宛てだけを許す）。
        libc::SYS_tkill,
        libc::SYS_rt_sigqueueinfo,
        // ファイルの属性（モード・所有者・拡張属性・時刻・ロック・フラグ）の変更。
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        libc::SYS_fchmodat2,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        SYS_SETXATTRAT,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        SYS_REMOVEXATTRAT,
        SYS_FILE_SETATTR,
        libc::SYS_utimensat,
        libc::SYS_flock,
        // ファイルシステムを変える呼び出し。
        libc::SYS_unlinkat,
        libc::SYS_renameat2,
        libc::SYS_mkdirat,
        libc::SYS_mknodat,
        libc::SYS_linkat,
        libc::SYS_symlinkat,
        libc::SYS_truncate,
        // 大きさを変えること（転送バッファーは本体が作って封印する）。fallocateは補助プロセスでは
        // 使わない（PDFの全経路を監査ログ付きで動かして確かめた）。
        libc::SYS_ftruncate,
        libc::SYS_fallocate,
        // RLIMIT_DATAの外でメモリーを使える共有メモリーとメッセージキュー（転送バッファーは本体が
        // 作って渡す）。
        libc::SYS_memfd_create,
        libc::SYS_memfd_secret,
        libc::SYS_shmget,
        libc::SYS_shmat,
        libc::SYS_shmctl,
        libc::SYS_shmdt,
        libc::SYS_msgget,
        libc::SYS_msgsnd,
        libc::SYS_msgrcv,
        libc::SYS_msgctl,
        libc::SYS_semget,
        libc::SYS_semop,
        libc::SYS_semtimedop,
        libc::SYS_semctl,
        libc::SYS_mq_open,
        libc::SYS_mq_unlink,
        libc::SYS_mq_timedsend,
        libc::SYS_mq_timedreceive,
        libc::SYS_mq_notify,
        libc::SYS_mq_getsetattr,
    ];
    // 以下は、aarch64に同じ名前の呼び出しがない（libcの定義で確かめた）。
    #[cfg(target_arch = "x86_64")]
    calls.extend([
        libc::SYS_fork,
        libc::SYS_vfork,
        libc::SYS_inotify_init,
        libc::SYS_modify_ldt,
        libc::SYS_uselib,
        libc::SYS_chmod,
        libc::SYS_chown,
        libc::SYS_lchown,
        libc::SYS_utime,
        libc::SYS_utimes,
        libc::SYS_futimesat,
        libc::SYS_creat,
        libc::SYS_unlink,
        libc::SYS_rename,
        libc::SYS_renameat,
        libc::SYS_rmdir,
        libc::SYS_mkdir,
        libc::SYS_mknod,
        libc::SYS_link,
        libc::SYS_symlink,
    ]);
    #[cfg(target_arch = "aarch64")]
    calls.push(SYS_RENAMEAT);
    calls
}

/// 基本の項目。meはフィルターを組む時点の自分のプロセスID。
fn rules(me: u32) -> Vec<Rule> {
    use libc::*;
    let mut rules: Vec<Rule> = denied().into_iter().map(Rule::deny).collect();
    let me_or_self: &[u32] = &[0, me];
    rules.extend([
        // clone3は引数を調べられないので、glibcがcloneへ切り替えるようENOSYSを返す。
        Rule::new(SYS_clone3, Check::Deny(ENOSYS)),
        // cloneはスレッドの作成（CLONE_THREAD）だけを許す。
        Rule::new(
            SYS_clone,
            Check::RequireBits {
                arg: 0,
                mask: CLONE_THREAD as u32,
            },
        ),
        // openat2は構造体のフラグを調べられないので、glibcがopenatへ切り替えるようENOSYSを返す。
        Rule::new(SYS_openat2, Check::Deny(ENOSYS)),
        // 書き込み用に開くこと。Landlockと同じEACCESを返す。
        Rule::new(
            SYS_openat,
            Check::DenyBits {
                arg: 2,
                masks: vec![WRITE_FLAGS],
                errno: EACCES,
            },
        ),
        // 他のプロセスの資源制限・優先度・CPUの割り当て・スケジューラー・メモリーの配置
        // （対象が0か自分のときだけ許す）。資源制限は読むだけ（新しい値のポインターがNULL）を許す
        // （glibcはスレッドの作成で自分の制限を読む。上限は本体が外から設定する）。
        Rule::allow(SYS_prlimit64, &[(0, me_or_self)]).null(2),
        Rule::allow(SYS_setpriority, &[(0, &[PRIO_PROCESS]), (1, me_or_self)]),
        Rule::allow(SYS_sched_setaffinity, &[(0, me_or_self)]),
        Rule::allow(SYS_sched_setscheduler, &[(0, me_or_self)]),
        Rule::allow(SYS_sched_setparam, &[(0, me_or_self)]),
        Rule::allow(SYS_sched_setattr, &[(0, me_or_self)]),
        Rule::allow(
            SYS_ioprio_set,
            &[(0, &[IOPRIO_WHO_PROCESS]), (1, me_or_self)],
        ),
        Rule::allow(SYS_migrate_pages, &[(0, me_or_self)]),
        Rule::allow(SYS_move_pages, &[(0, me_or_self)]),
        // シグナルは自分宛てだけ（kill(0)はプロセスグループ、kill(-1)は全プロセス）。
        // 自分宛てでもSIGCONTは送れない（本体が待機中に送ったSIGSTOPが保留中のうちにSIGCONTを
        // 送ると、カーネルは保留中の停止を捨てる）。
        Rule::allow(SYS_kill, &[(0, &[me])]).except(1, &[SIGCONT as u32]),
        Rule::allow(SYS_tgkill, &[(0, &[me])]).except(2, &[SIGCONT as u32]),
        Rule::allow(SYS_rt_tgsigqueueinfo, &[(0, &[me])]).except(2, &[SIGCONT as u32]),
        // 他のスレッドのrobust futexの一覧（本体のアドレスの手掛かり）。
        Rule::allow(SYS_get_robust_list, &[(0, me_or_self)]),
        // シグナルの送り先の設定、リース、記録ロック（入力のファイルへのロックで、他のアプリの
        // 書き込みを止められる）、パイプの拡大。
        Rule::new(
            SYS_fcntl,
            Check::DenyValues {
                arg: 1,
                values: [
                    F_SETOWN,
                    F_SETOWN_EX,
                    F_SETSIG,
                    F_SETLEASE,
                    F_SETLK,
                    F_SETLKW,
                    F_OFD_SETLK,
                    F_OFD_SETLKW,
                    F_SETPIPE_SZ,
                ]
                .map(|cmd| cmd as u32)
                .to_vec(),
            },
        ),
        // 共有の無名マッピング（RLIMIT_DATAに数えられない）。MAP_SHARED_VALIDATEも0x01を含む。
        Rule::new(
            SYS_mmap,
            Check::DenyBits {
                arg: 3,
                masks: vec![MAP_SHARED as u32, MAP_ANONYMOUS as u32],
                errno: EPERM,
            },
        ),
        // SIGCONTの処理関数（念のための備え。自分で動き出す経路はタイマーと自分宛てのSIGCONTの送信で、
        // どちらも拒否している。読み取りも拒否）。
        Rule::new(
            SYS_rt_sigaction,
            Check::DenyValues {
                arg: 0,
                values: vec![SIGCONT as u32],
            },
        ),
        // 本体の終了後に残ること、制限を緩めること。
        Rule::new(
            SYS_prctl,
            Check::DenyValues {
                arg: 0,
                values: vec![
                    PR_SET_PDEATHSIG as u32,
                    PR_SET_DUMPABLE as u32,
                    PR_SET_PTRACER as u32,
                    PR_SET_MM as u32,
                    PR_SET_CHILD_SUBREAPER as u32,
                ],
            },
        ),
        // 端末への入力の注入、ファイルのフラグの変更などを塞ぐ（許可リスト）。
        Rule::allow(SYS_ioctl, &[(1, IOCTLS)]),
    ]);
    #[cfg(target_arch = "x86_64")]
    rules.push(Rule::new(
        SYS_open,
        Check::DenyBits {
            arg: 1,
            masks: vec![WRITE_FLAGS],
            errno: EACCES,
        },
    ));
    rules
}

/// seccompのフィルター。役割の項目（extra）を基本の項目より先に置く（同じシステムコールの
/// 項目は、先に置いたものだけが効く）。
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn program(extra: &[Rule], me: u32) -> Vec<Filter> {
    // 想定外のアーキテクチャー（x86_64上の32ビット呼び出し等）は番号が違うため、すべて拒否する。
    let mut program = vec![
        load(OFFSET_ARCH),
        op(JEQ, ARCH, 1, 0),
        deny(libc::EPERM),
        load(OFFSET_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    program.extend([op(JGE, 0x4000_0000, 0, 1), deny(libc::EPERM)]);
    for rule in extra.iter().chain(&rules(me)) {
        program.extend(rule.compile());
    }
    program.push(op(RET, ALLOW, 0, 0));
    program
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn seccomp(extra: &[Rule]) -> bool {
    let program = program(extra, std::process::id());
    if program.len() > MAX_INSTRUCTIONS {
        return false;
    }
    let fprog = Program {
        len: program.len() as u16,
        filter: program.as_ptr(),
    };
    // 全スレッドへ掛ける。失敗すると、掛けられなかったスレッドのID（正の値）か-1を返す。
    // SAFETY: fprogはこの呼び出しの間有効。No New Privsは設定済み。
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &fprog,
        )
    };
    result == 0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn seccomp(_extra: &[Rule]) -> bool {
    false
}

/// BPFの命令を1つずつ実行する（テスト用の小さな解釈器）。archとnrは呼び出しのアーキテクチャーと番号。
#[cfg(any(test, feature = "probe"))]
fn run(program: &[Filter], arch: u32, nr: u32, args: [u64; 6]) -> u32 {
    let mut data = [0u8; 64];
    data[0..4].copy_from_slice(&nr.to_le_bytes());
    data[4..8].copy_from_slice(&arch.to_le_bytes());
    for (index, arg) in args.iter().enumerate() {
        let at = 16 + 8 * index;
        data[at..at + 8].copy_from_slice(&arg.to_le_bytes());
    }
    let (mut pc, mut accumulator) = (0usize, 0u32);
    loop {
        let instruction = program[pc];
        match instruction.code {
            LOAD => {
                let at = instruction.k as usize;
                accumulator = u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                pc += 1;
            }
            RET => return instruction.k,
            code => {
                let taken = match code {
                    JEQ => accumulator == instruction.k,
                    JGE => accumulator >= instruction.k,
                    JSET => accumulator & instruction.k != 0,
                    _ => panic!("unknown instruction {instruction:?}"),
                };
                let skip = if taken {
                    instruction.jt
                } else {
                    instruction.jf
                };
                pc += 1 + skip as usize;
            }
        }
    }
}

#[cfg(any(test, feature = "probe"))]
impl Rule {
    /// この項目を確かめる引数と、期待する結果（拒否する側と、あれば許す側）。meは自分のプロセスID。
    fn cases(&self, me: u32) -> Vec<([u64; 6], u32)> {
        // 引数iだけをvalueにした組。
        let with = |pairs: &[(u32, u64)]| {
            let mut args = [0u64; 6];
            for (arg, value) in pairs {
                args[*arg as usize] = *value;
            }
            args
        };
        let refuse = |errno: i32| ERRNO | errno as u32;
        match &self.check {
            Check::Deny(errno) => vec![([0; 6], refuse(*errno)), ([u64::MAX; 6], refuse(*errno))],
            Check::Allow(words, except) => {
                // 位置ごとの32ビットの値の組（引数の下位・上位の語）。
                let at = |pairs: &[(u32, u32)]| {
                    let mut args = [0u64; 6];
                    for (offset, value) in pairs {
                        let index = ((offset - OFFSET_ARG0) / 8) as usize;
                        let shift = (offset - OFFSET_ARG0) % 8 * 8;
                        args[index] |= u64::from(*value) << shift;
                    }
                    args
                };
                let mut cases = Vec::new();
                // 許す値のどれでもない値。
                let outside = |values: &[u32]| {
                    [me.wrapping_add(1), 1, 0xdead_beef]
                        .into_iter()
                        .find(|value| !values.contains(value))
                        .expect("a value outside the list")
                };
                if words.iter().all(|(_, values)| !values.is_empty()) {
                    let allowed: Vec<(u32, u32)> = words
                        .iter()
                        .map(|(offset, values)| (*offset, values[0]))
                        .collect();
                    cases.push((at(&allowed), ALLOW));
                    // 調べない語（intの引数の上位の語）を立てても許す。
                    let noise: Vec<(u32, u32)> = words
                        .iter()
                        .chain(except)
                        .map(|(offset, _)| offset ^ 4)
                        .filter(|other| words.iter().all(|(offset, _)| offset != other))
                        .map(|other| (other, 1))
                        .collect();
                    let noisy: Vec<(u32, u32)> = allowed.iter().chain(&noise).copied().collect();
                    cases.push((at(&noisy), ALLOW));
                    for (index, (offset, values)) in words.iter().enumerate() {
                        for base in [&allowed, &noisy] {
                            let mut pairs = base.clone();
                            pairs[index] = (*offset, outside(values));
                            cases.push((at(&pairs), refuse(libc::EPERM)));
                        }
                    }
                    // 許す値でも、拒否する値（上位の語にごみがあっても）なら拒否する。拒否する値の
                    // どれでもなければ許す。
                    for (offset, values) in except {
                        assert!(!values.contains(&0), "0 is the value of the other cases");
                        for base in [&allowed, &noisy] {
                            for value in values {
                                let pairs: Vec<_> =
                                    base.iter().copied().chain([(*offset, *value)]).collect();
                                cases.push((at(&pairs), refuse(libc::EPERM)));
                            }
                            let pairs: Vec<_> = base
                                .iter()
                                .copied()
                                .chain([(*offset, outside(values))])
                                .collect();
                            cases.push((at(&pairs), ALLOW));
                        }
                    }
                } else {
                    let pairs: Vec<(u32, u32)> = words
                        .iter()
                        .map(|(offset, values)| (*offset, outside(values)))
                        .collect();
                    cases.push((at(&pairs), refuse(libc::EPERM)));
                }
                cases
            }
            Check::DenyBits { arg, masks, errno } => {
                let mut cases = vec![(with(&[(*arg, 0)]), ALLOW)];
                // どの組のどのビットでも、他の組のビットと揃えば拒否する。
                for (index, mask) in masks.iter().enumerate() {
                    let others = masks
                        .iter()
                        .enumerate()
                        .filter(|(other, _)| *other != index)
                        .fold(0, |bits, (_, mask)| bits | mask.isolate_lowest_one());
                    for bit in (0..32).map(|bit| 1u32 << bit).filter(|bit| mask & bit != 0) {
                        let value = u64::from(bit | others);
                        cases.push((with(&[(*arg, value)]), refuse(*errno)));
                    }
                    // 1つの組だけでは拒否しない（組が2つ以上のとき）。
                    if masks.len() > 1 {
                        cases.push((with(&[(*arg, u64::from(*mask))]), ALLOW));
                    }
                }
                cases
            }
            Check::DenyValues { arg, values } => {
                let mut cases: Vec<_> = values
                    .iter()
                    .map(|value| (with(&[(*arg, u64::from(*value))]), refuse(libc::EPERM)))
                    .collect();
                let other = (0..).find(|value| !values.contains(value)).unwrap();
                cases.push((with(&[(*arg, u64::from(other))]), ALLOW));
                cases
            }
            Check::RequireBits { arg, mask } => vec![
                (with(&[(*arg, u64::from(*mask))]), ALLOW),
                (with(&[(*arg, u64::from(!mask))]), refuse(libc::EPERM)),
            ],
        }
    }
}

/// 役割が足す項目（extra）と基本の項目を組んだフィルターで、各項目の拒否する側と許す側を
/// 確かめる（テスト用）。同じシステムコールの項目は、先に置いたものだけを確かめる。
#[cfg(any(test, feature = "probe"))]
pub fn verify_rules(extra: &[Rule]) {
    const ME: u32 = 4242;
    let program = program(extra, ME);
    assert!(program.len() <= MAX_INSTRUCTIONS, "{}", program.len());
    let mut seen = std::collections::HashSet::new();
    for rule in extra.iter().chain(&rules(ME)) {
        if !seen.insert(rule.call) {
            continue;
        }
        for (args, expected) in rule.cases(ME) {
            assert_eq!(
                run(&program, ARCH, rule.call as u32, args),
                expected,
                "{rule:?} {args:x?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 4242;
    const EPERM: u32 = ERRNO | libc::EPERM as u32;

    fn verdict(nr: libc::c_long, args: [u64; 6]) -> u32 {
        run(&program(&[], ME), ARCH, nr as u32, args)
    }

    #[test]
    fn every_rule_refuses_and_allows_what_it_should() {
        verify_rules(&[]);
        // 役割が足す項目も同じ検査に乗り、基本の項目より先に効く。
        verify_rules(&[Rule::deny(libc::SYS_clone), Rule::deny(libc::SYS_openat)]);
        let strict = program(&[Rule::deny(libc::SYS_openat)], ME);
        let directory = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
        assert_eq!(
            run(
                &strict,
                ARCH,
                libc::SYS_openat as u32,
                [0, 0, directory, 0, 0, 0]
            ),
            EPERM
        );
        assert_eq!(verdict(libc::SYS_openat, [0, 0, directory, 0, 0, 0]), ALLOW);
    }

    #[test]
    fn denied_calls_are_refused_and_others_pass() {
        let calls = denied();
        let mut unique = calls.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), calls.len(), "duplicates in the list");
        for call in calls {
            assert_eq!(verdict(call, [0; 6]), EPERM, "{call}");
        }
        for call in [
            libc::SYS_read,
            libc::SYS_pread64,
            libc::SYS_futex,
            libc::SYS_exit_group,
        ] {
            assert_eq!(verdict(call, [0; 6]), ALLOW, "{call}");
        }
        // 引数を調べられない呼び出しは、glibcが古い呼び出しへ切り替えるようENOSYSを返す。
        let enosys = ERRNO | libc::ENOSYS as u32;
        assert_eq!(verdict(libc::SYS_clone3, [0; 6]), enosys);
        assert_eq!(verdict(libc::SYS_openat2, [0; 6]), enosys);
    }

    #[test]
    fn zero_and_negative_targets_are_not_mistaken_for_self() {
        // kill(0)はプロセスグループ、kill(-1)は全プロセス。自分宛てだけを許す。
        assert_eq!(verdict(libc::SYS_kill, [ME.into(), 6, 0, 0, 0, 0]), ALLOW);
        assert_eq!(verdict(libc::SYS_kill, [0, 9, 0, 0, 0, 0]), EPERM);
        assert_eq!(
            verdict(libc::SYS_kill, [u32::MAX.into(), 9, 0, 0, 0, 0]),
            EPERM
        );
        // プロセスグループや利用者を対象にした指定は、対象が0でも拒否する。
        let group = libc::PRIO_PGRP as u64;
        assert_eq!(
            verdict(libc::SYS_setpriority, [group, 0, 5, 0, 0, 0]),
            EPERM
        );
        let user = libc::PRIO_USER as u64;
        assert_eq!(verdict(libc::SYS_setpriority, [user, 0, 5, 0, 0, 0]), EPERM);
        // 資源制限・robust futexの一覧は、0（自分）と自分のpidだけ。
        assert_eq!(verdict(libc::SYS_prlimit64, [0, 7, 0, 0, 0, 0]), ALLOW);
        // 資源制限は読むだけ（新しい値のポインターがNULL。上位の語だけを立てても拒否する）。
        let data = libc::RLIMIT_DATA as u64;
        for new in [0x7ffd_0000, 1 << 32, u64::MAX] {
            assert_eq!(
                verdict(libc::SYS_prlimit64, [0, data, new, 0x7ffd_0000, 0, 0]),
                EPERM,
                "{new:#x}"
            );
        }
        assert_eq!(
            verdict(libc::SYS_prlimit64, [ME.into(), data, 0, 0x7ffd_0000, 0, 0]),
            ALLOW
        );
        assert_eq!(
            verdict(libc::SYS_setrlimit, [data, 0x7ffd_0000, 0, 0, 0, 0]),
            EPERM
        );
        // 待機中に止めた補助プロセスが自分を動かす手掛かり（タイマー、SIGCONTの処理関数）。ほかの
        // シグナルの処理関数は登録できる。
        assert_eq!(verdict(libc::SYS_timer_create, [1, 0, 0, 0, 0, 0]), EPERM);
        // 自分宛てでもSIGCONTは送れない（上位の語にごみがあっても）。ほかのシグナル（abortの
        // SIGABRT）は自分宛てなら送れ、他人宛ては何でも送れない。
        let me = u64::from(ME);
        let other = me + 1;
        let cont = libc::SIGCONT as u64;
        let abort = libc::SIGABRT as u64;
        for (call, signal) in [
            (libc::SYS_kill, 1),
            (libc::SYS_tgkill, 2),
            (libc::SYS_rt_tgsigqueueinfo, 2),
        ] {
            let args = |target: u64, value: u64| {
                let mut args = [target, me, me, 0, 0, 0];
                args[signal] = value;
                args
            };
            for (target, value, expected) in [
                (me, cont, EPERM),
                (me, cont | 0xffff_0000 << 32, EPERM),
                (me, abort, ALLOW),
                (me | 1 << 32, abort | 1 << 32, ALLOW),
                (other, cont, EPERM),
                (other, abort, EPERM),
            ] {
                assert_eq!(
                    verdict(call, args(target, value)),
                    expected,
                    "{call} {target:#x} {value:#x}"
                );
            }
        }
        let sigcont = libc::SIGCONT as u64;
        assert_eq!(
            verdict(libc::SYS_rt_sigaction, [sigcont, 0, 1, 8, 0, 0]),
            EPERM
        );
        let sigsegv = libc::SIGSEGV as u64;
        assert_eq!(
            verdict(libc::SYS_rt_sigaction, [sigsegv, 1, 1, 8, 0, 0]),
            ALLOW
        );
        assert_eq!(verdict(libc::SYS_get_robust_list, [0; 6]), ALLOW);
        assert_eq!(
            verdict(
                libc::SYS_get_robust_list,
                [u64::from(ME) + 1, 0, 0, 0, 0, 0]
            ),
            EPERM
        );
        // 共有の無名マッピングだけを拒否し、ファイルの共有マッピングは許す。
        let both = (libc::MAP_SHARED | libc::MAP_ANONYMOUS) as u64;
        assert_eq!(verdict(libc::SYS_mmap, [0, 4096, 3, both, 0, 0]), EPERM);
        let shared = libc::MAP_SHARED as u64;
        assert_eq!(verdict(libc::SYS_mmap, [0, 4096, 3, shared, 3, 0]), ALLOW);
        // 記録ロック（読み取りのロックも）とOFDロックは拒否し、ロックの問い合わせは許す。
        for cmd in [
            libc::F_SETLK,
            libc::F_SETLKW,
            libc::F_OFD_SETLK,
            libc::F_OFD_SETLKW,
        ] {
            assert_eq!(verdict(libc::SYS_fcntl, [3, cmd as u64, 0, 0, 0, 0]), EPERM);
        }
        assert_eq!(
            verdict(libc::SYS_fcntl, [3, libc::F_GETLK as u64, 0, 0, 0, 0]),
            ALLOW
        );
    }

    #[test]
    fn other_architectures_and_x32_calls_are_refused() {
        // x86（i386）・ARM（32ビット）・別の64ビットのアーキテクチャーの番号は解釈できない。
        for arch in [0x4000_0003, 0x4000_0028, 0xC000_003E, 0xC000_00B7] {
            if arch == ARCH {
                continue;
            }
            assert_eq!(
                run(&program(&[], ME), arch, libc::SYS_read as u32, [0; 6]),
                EPERM,
                "{arch:#x}"
            );
        }
        #[cfg(target_arch = "x86_64")]
        {
            // x32の呼び出し（番号に0x4000_0000を足したもの）。
            let x32 = 0x4000_0000 | libc::SYS_read as u32;
            assert_eq!(run(&program(&[], ME), ARCH, x32, [0; 6]), EPERM);
            assert_eq!(run(&program(&[], ME), ARCH, u32::MAX, [0; 6]), EPERM);
            // 古いopenも、書き込み用には開けない。
            let write = libc::O_WRONLY as u64;
            assert_eq!(
                verdict(libc::SYS_open, [0, write, 0, 0, 0, 0]),
                ERRNO | libc::EACCES as u32
            );
            assert_eq!(verdict(libc::SYS_open, [0; 6]), ALLOW);
        }
    }
}
