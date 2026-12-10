//! 転送バッファー。画素の置き場所は本体が作るmemfdで、補助プロセスは共有マッピングにして書く。
//! 補助プロセスにはmemfdを作らせない（`RLIMIT_DATA` は共有マッピングを数えないので、作れると上限の
//! 外でRAMを使える）。
//!
//! - レーンごとに1つで、大きさは固定: 最初に要るときに保持の上限の大きさで作る（書かれるまでRAMを
//!   使わない）。大きくするための作り直しはしない。上限を超える出力は帯（[`Band`]）に分けて同じ
//!   バッファーで運ぶ。
//! - 1つの補助プロセスが見るバッファーは1つだけ: 本体がバッファーを手放すときは、そのレーンの
//!   補助プロセスも止める（補助プロセスは手放されたバッファーのマッピングを持ち続けられるため。
//!   マッピングを外す協力には頼らない）。
//! - 止めた補助プロセスの後: 終了（回収）を確かめてから、本体が頼んだ範囲を0で埋め、その後ろに
//!   穴を開けて（補助プロセスが頼まれずに書いた範囲も消す）、次の補助プロセスへ渡す。確かめられ
//!   なければ捨てて作り直す（仲介。`lane::exchange`）。
//! - 大きさはページ（4096バイト）の倍数で、帯の境界は4096の倍数になる（画素の途中で切れない）。
//! - 本体側: 仲介スレッドが [`Retained`] で保持し、仕事の処理は [`crate::Exchange::receive`] で
//!   帯ごとに頼んで1つの `Vec` に読む。本体は補助プロセスが書いた後に、自分が決めた帯の長さだけを
//!   `pread` で読む。
//! - 補助プロセス側: [`Outgoing`] が、いま運んでいる出力（1つだけ）とマッピングを持ち、帯を書く。
//!
//! 本体は大きさを決めてから `F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_SEAL` を付けて渡す。補助プロセスは
//! 大きさを変えられず（読んでいる本体にSIGBUSを起こせない）、封印を足して使い回しを妨げることも
//! できない。書き込みは封印しない（本体は `pread` でコピーするので、同時に書き換えられても得るのは
//! 壊れた画素だけ）。
//!
//! 補助プロセスへ送る記述子は、開いたファイルの記述（OFD）を本体と共有する（`dup` と同じ）ので、
//! 補助プロセスが `F_SETFL` で変えた状態のフラグ（`O_APPEND` 等）は、その記述子にも効く。本体の
//! 読み書きは、`/proc/self/fd` から開き直した別の記述（補助プロセスへは送らない）で行う。`pread` は
//! `O_APPEND` の影響を受けないが、`pwrite` は `O_APPEND` の記述では位置を無視して終端へ書く
//! （封印で失敗する）ため、0で埋める書き込みを共有の記述で行わない。

use std::{
    fs::{File, OpenOptions},
    io,
    marker::PhantomData,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::fs::FileExt,
    },
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// ページの大きさ。バッファーの大きさはこの倍数（下限もこの値。保持の上限が0でも、1ページずつ
/// 運べる）。
const PAGE: u64 = 4096;
/// 0で埋めるときに1回で書く量。
const ZEROS: usize = 1 << 20;
/// この長さ以上の帯は、本体が読むとき（[`Retained::append`]）と補助プロセスが写すとき
/// （[`Outgoing::write_owned`]）に、範囲を分けて複数のスレッドで扱う。読み取りの時間の大半は
/// 受け取り先の新しいページの確保で、スレッドに分けると並べて進む（32 MiBの帯で5.4→3.1 ms、
/// 183 MiBで26.4→12.9 ms。4本、2026-12-10の計測）。
const SPLIT_FROM: usize = 8 << 20;
/// 本体が帯を分けて読むスレッドの数の上限。
const READERS: usize = 4;

/// 本体が帯を分けて読むスレッドの数（min(4, 本体の並列度)）。
fn readers() -> usize {
    static READERS_COUNT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *READERS_COUNT.get_or_init(|| {
        std::thread::available_parallelism().map_or(1, |threads| threads.get().min(READERS))
    })
}

/// lengthを、4096の倍数の境界でparts個以下の範囲に分けたときの、1つの範囲の長さ（最後は短い）。
fn part_length(length: usize, parts: usize) -> usize {
    length
        .div_ceil(parts.max(1))
        .next_multiple_of(PAGE as usize)
        .max(1)
}

/// fileのoffsetから、未初期化の領域intoの全体を読む（読み切れなければ失敗）。
fn read_uninit(file: &File, into: &mut [std::mem::MaybeUninit<u8>], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < into.len() {
        // SAFETY: intoの残りの範囲（done..）へ、その長さまでだけ書かせる。preadは書いたバイト数を
        // 返し、書いていない部分には触れない。
        let read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                into[done..].as_mut_ptr().cast(),
                into.len() - done,
                (offset + done as u64) as libc::off_t,
            )
        };
        match read {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            read if read < 0 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            read => done += read as usize,
        }
    }
    Ok(())
}

/// 帯の要求: 出力（番号が `output`）の `offset` から `length` バイトを、転送バッファー（IDが
/// `buffer`）の先頭へ書く。`offset` が0の帯は新しい出力を作らせ、続きの帯は補助プロセスが持って
/// いる出力から写させる。出力の番号は本体が [`crate::Exchange::receive`] ごとに振る（レーンの中で
/// 一意）。帯の境界は4096の倍数。本体は帯を同じ会話の中で順に頼み、帯が残っているのに会話を
/// 終えるとき（失敗・中止）は補助プロセスを止める。補助プロセス（[`Outgoing`]）は出力を1つだけ
/// 持ち、最後の帯を書いたら捨て、番号の違う帯が来ても捨てる。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Band {
    pub buffer: u64,
    pub output: u64,
    pub offset: u64,
    pub length: u64,
}

/// 大きさsizeのmemfdを作って封印する。
fn create(size: u64) -> io::Result<File> {
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // MFD_NOEXEC_SEAL（6.3以降）は実行の権限を外して封じる。知らないカーネルはEINVALを返すので、
    // 外して作り直す。
    // SAFETY: 名前はNUL終端の定数。成功時は新しい記述子を返す。
    let mut fd =
        unsafe { libc::memfd_create(c"nagame-transfer".as_ptr(), flags | libc::MFD_NOEXEC_SEAL) };
    if fd < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        // SAFETY: 同上。
        fd = unsafe { libc::memfd_create(c"nagame-transfer".as_ptr(), flags) };
    }
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_createが返した記述子の所有者になる。
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(size)?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: 自分が作ったmemfdに封印を足すだけ。
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// 本体が作ったmemfd。
struct Buffer {
    id: u64,
    /// 補助プロセスへ送る記述。
    shared: File,
    /// 本体が読み書きする別の記述（補助プロセスへは送らない）。
    own: File,
    size: u64,
    /// 本体がそれまでに頼んだ帯の長さの最大（帯の要求を送る前に数える）。
    used: u64,
}

impl Buffer {
    /// 実際に確保されているページの量（バイト）。
    fn allocated(&self) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        Ok(self.own.metadata()?.blocks() * 512)
    }
}

/// 仲介スレッドが保持する転送バッファー（レーンごとに最大1つ）。
pub(crate) struct Retained {
    buffer: Option<Buffer>,
    /// 次に作るバッファーのID（レーンの中で一意）。
    next: u64,
    /// 実際に確保されているページの量（バッファーがなければ0）。本体の別のスレッドが読む
    /// （[`crate::Lane::retained_bytes`]）。帯を読むたび・埋めた後・手放した後に更新する。
    allocated: Arc<AtomicU64>,
}

/// 保持の上限limitで作るバッファーの大きさ（ページの倍数に切り下げ、下限は1ページ）。
fn sized(limit: u64) -> u64 {
    (limit / PAGE * PAGE).max(PAGE)
}

impl Retained {
    pub(crate) fn new(allocated: Arc<AtomicU64>) -> Self {
        Self {
            buffer: None,
            next: 1,
            allocated,
        }
    }

    /// 保持しているバッファーの大きさ。
    pub(crate) fn size(&self) -> Option<u64> {
        self.buffer.as_ref().map(|buffer| buffer.size)
    }

    /// 保持しているバッファーが、保持の上限limitで作る大きさより大きい（手放す）。
    pub(crate) fn exceeds(&self, limit: u64) -> bool {
        self.size().is_some_and(|size| size > sized(limit))
    }

    /// バッファーを返す。なければ保持の上限limitの大きさで作る。
    pub(crate) fn slot<'a>(&mut self, limit: u64) -> io::Result<Slot<'a>> {
        if self.buffer.is_none() {
            use std::os::unix::fs::MetadataExt;
            let size = sized(limit);
            let shared = create(size)?;
            let own = OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("/proc/self/fd/{}", shared.as_raw_fd()))?;
            // 開き直したものが同じmemfdであること（違うファイルを読み書き・0で埋めない）。
            let (theirs, ours) = (shared.metadata()?, own.metadata()?);
            if (theirs.dev(), theirs.ino()) != (ours.dev(), ours.ino()) {
                return Err(io::Error::other("reopened a different file"));
            }
            self.buffer = Some(Buffer {
                id: self.next,
                shared,
                own,
                size,
                used: 0,
            });
            self.next += 1;
        }
        let buffer = self.buffer.as_ref().expect("created above");
        Ok(Slot {
            id: buffer.id,
            file: buffer.shared.try_clone()?,
            size: buffer.size,
            job: PhantomData,
        })
    }

    /// 長さlengthの帯を頼む（要求を送る前に、頼んだ範囲に数える）。
    pub(crate) fn claim(&mut self, length: u64) {
        if let Some(buffer) = &mut self.buffer {
            buffer.used = buffer.used.max(length.min(buffer.size));
        }
    }

    /// バッファーのfromからlengthバイト（補助プロセスが書いた帯の一部）を、outputの後ろへ読み足す。
    /// outputの未使用の容量はlength以上あること。8 MiB以上の帯は、重ならない範囲に分けて最大4本のスレッドで読む
    /// （0で埋めてから分けない。ページの確保を並べて進めるため）。どこか1つでも読めなければ、
    /// outputの長さは変えずに失敗する（中途半端な帯を返さない）。スレッドを作れなければ、帯全体を
    /// 呼んだスレッドで読む。
    pub(crate) fn append(
        &mut self,
        output: &mut Vec<u8>,
        from: u64,
        length: usize,
    ) -> io::Result<()> {
        let buffer = self
            .buffer
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no buffer"))?;
        if from.saturating_add(length as u64) > buffer.size
            || output.capacity() - output.len() < length
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "larger than the buffer or the output",
            ));
        }
        let file = &buffer.own;
        let spare = &mut output.spare_capacity_mut()[..length];
        let threads = if length >= SPLIT_FROM { readers() } else { 1 };
        if threads <= 1 {
            read_uninit(file, spare, from)?;
        } else {
            let part = part_length(length, threads);
            let spawned = std::thread::scope(|scope| {
                let mut readers = Vec::new();
                for (index, range) in spare.chunks_mut(part).enumerate() {
                    let offset = from + (index * part) as u64;
                    match std::thread::Builder::new()
                        .spawn_scoped(scope, move || read_uninit(file, range, offset))
                    {
                        Ok(reader) => readers.push(reader),
                        // スレッドを作れなかった。作れた分を待ってから、帯全体を1本で読み直す。
                        Err(_) => break,
                    }
                }
                let all = readers.len() == length.div_ceil(part);
                let read = readers.into_iter().try_for_each(|reader| {
                    reader
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                });
                read.map(|()| all)
            })?;
            if !spawned {
                read_uninit(file, spare, from)?;
            }
        }
        // 台帳の更新（確保されたページの量）は長さを伸ばす前に行う（失敗したら長さを変えずに返る）。
        self.account()?;
        // SAFETY: 未使用の容量の先頭lengthバイトを、重ならない範囲（chunks_mut）に分けて、どの範囲も
        // 最後まで読み切った（どれか1つでも失敗したら上で戻り、長さは変えない）。合計は帯の長さ
        // lengthで、容量の内側にある。
        unsafe {
            output.set_len(output.len() + length);
        }
        Ok(())
    }

    /// 先頭のinto.len()バイト（補助プロセスが書いた帯）をintoへ読む（テスト用）。
    #[cfg(test)]
    pub(crate) fn read(&mut self, into: &mut [u8]) -> io::Result<()> {
        let buffer = self
            .buffer
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no buffer"))?;
        if into.len() as u64 > buffer.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "larger than the buffer",
            ));
        }
        buffer.own.read_exact_at(into, 0)?;
        self.account()
    }

    /// 止めた補助プロセスの終了を確かめた後、次の補助プロセスへ渡す前に、前の内容を消す。本体が
    /// 頼んだ範囲を含むページは0で埋め（正直な補助プロセスが次に書く範囲なので、ページを残す。新しい
    /// ページの確保は1 MiBあたり1.3〜1.5 msかかる）、その後ろ（ページの境界から）には穴を開ける
    /// （補助プロセスが頼まれずに書いた範囲。本体は何が書かれたかを知らない）。失敗したら、
    /// 呼び出し側はバッファーを手放す。
    pub(crate) fn wipe(&mut self) -> io::Result<()> {
        let Some(buffer) = &self.buffer else {
            return Ok(());
        };
        // 穴はページ単位でしか開かないので、0で埋めるのは頼んだ範囲を含むページの終わりまで。
        let tail = buffer.used.next_multiple_of(PAGE).min(buffer.size);
        let zeros = vec![0u8; ZEROS];
        let mut offset = 0;
        while offset < tail {
            let length = (tail - offset).min(ZEROS as u64) as usize;
            buffer.own.write_all_at(&zeros[..length], offset)?;
            offset += length as u64;
        }
        if tail < buffer.size {
            // SAFETY: 本体の記述で、自分が作ったmemfdの範囲に穴を開けるだけ（大きさは変えない。
            // 書き込みの封印は付けていない）。
            let result = unsafe {
                libc::fallocate(
                    buffer.own.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    tail as libc::off_t,
                    (buffer.size - tail) as libc::off_t,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        self.account()
    }

    /// 台帳に数える量（実際に確保されているページ）を更新する。
    fn account(&self) -> io::Result<()> {
        let allocated = match &self.buffer {
            Some(buffer) => buffer.allocated()?,
            None => 0,
        };
        self.allocated.store(allocated, Ordering::Relaxed);
        Ok(())
    }

    /// 保持しているバッファーを手放す。呼び出し側は、補助プロセスも止める。
    pub(crate) fn release(&mut self) {
        self.buffer = None;
        self.allocated.store(0, Ordering::Relaxed);
    }
}

/// 仕事の中で使う転送バッファー。記述子を要求に付けて送り、IDを要求に載せる。`'a` は仕事の
/// 会話（[`crate::Exchange`]）の寿命で、仕事の外へは持ち出せない。
pub struct Slot<'a> {
    id: u64,
    file: File,
    size: u64,
    job: PhantomData<&'a mut ()>,
}

impl Slot<'_> {
    /// 要求に載せるバッファーのID。補助プロセスは同じIDならマッピングを使い回す。
    pub fn id(&self) -> u64 {
        self.id
    }

    /// バッファーの大きさ（バイト）。1つの帯の長さの上限。
    pub fn size(&self) -> u64 {
        self.size
    }

    #[cfg(test)]
    pub(crate) fn file(&self) -> &File {
        &self.file
    }
}

impl AsFd for Slot<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

/// 補助プロセス側の、いま運んでいる出力（1つだけ）と転送バッファーのマッピング。
pub struct Outgoing {
    /// 帯に分けて運んでいる途中の出力（番号と、自分のヒープの中身。`RLIMIT_DATA` に数えられる）。
    output: Option<(u64, Vec<u8>)>,
    mapped: Mapped,
    /// 8 MiB以上の帯を写すスレッドの数（[`Outgoing::with_places`]。既定は1本）。
    places: usize,
}

impl Default for Outgoing {
    fn default() -> Self {
        Self {
            output: None,
            mapped: Mapped::default(),
            places: 1,
        }
    }
}

impl Outgoing {
    /// [`Outgoing::write_owned`] が8 MiB以上の帯を、places本のスレッドに分けて写す（スレッドを作れる
    /// 役割だけが使う。既定は1本）。スレッドを作れなければ、呼んだスレッドで写す。
    pub fn with_places(places: usize) -> Self {
        Self {
            places: places.max(1),
            ..Self::default()
        }
    }

    /// bandを転送バッファーの先頭へ書く。fdは要求に付いていた転送バッファーの記述子。totalは出力の
    /// 大きさ。bandの `offset` が0なら新しい出力をmakeで作る。出力全体が1つの帯なら転送バッファーへ
    /// 直接作り、そうでなければ自分のヒープに作って持つ。makeは渡した領域の全バイトを書くこと
    /// （1つの帯のときの領域には、前の出力が残っている）。例外は、出力を部分ごとに受け取る本体
    /// （[`crate::Exchange::receive_parts`]）へ先頭の一部の部分だけを書いたと答える場合で、書かな
    /// かった部分は本体が読まない（その帯も頼まないので、書いた範囲を運び終えたら
    /// [`Outgoing::discard`] で捨てる）。続きの帯は持っている出力から写す。
    /// 外側の失敗は、帯・バッファー・確保の問題、内側はmakeの失敗。
    pub fn write<E>(
        &mut self,
        band: Band,
        fd: Option<OwnedFd>,
        total: u64,
        make: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> io::Result<Result<(), E>> {
        let size = self.start(band, total)?;
        if band.offset == 0 {
            if band.length == total {
                let target = self.mapped.get(band.buffer, fd, size)?;
                return Ok(make(target));
            }
            let mut output = Vec::new();
            output
                .try_reserve_exact(size)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            output.resize(size, 0);
            if let Err(error) = make(&mut output) {
                return Ok(Err(error));
            }
            self.output = Some((band.output, output));
        }
        self.copy(band, fd, total, |from, to| to.copy_from_slice(from))
            .map(Ok)
    }

    /// [`Outgoing::write`] と同じく帯を書くが、出力はmakeが返した `Vec`（長さがtotalでなければ
    /// 失敗）をそのまま持ち、帯を転送バッファーへ写すときに `place(出力の帯, バッファーの帯)` を
    /// 呼ぶ（並べ替えながら写す。1つの帯でも複数の帯でも同じ経路で、出力のためにもう1つ確保しない）。
    /// placeは長さを変えない並べ替えだけ（帯の境界は4096の倍数で、3の倍数ではない）。RGB等は、makeの
    /// 中で4バイトの画素へ広げてから返す。placeは、4096の倍数の境界で分けたどの範囲にも独立に呼べる
    /// こと（8 MiB以上の帯は、範囲に分けて [`Outgoing::with_places`] の本数のスレッドで呼ぶ）と、同じ
    /// 範囲に何度呼んでも同じ結果になること（スレッドを作れなければ、帯全体に呼び直す）。
    /// 1つの帯で終わる出力は、写した直後に捨てる。
    pub fn write_owned<E>(
        &mut self,
        band: Band,
        fd: Option<OwnedFd>,
        total: u64,
        make: impl FnOnce() -> Result<Vec<u8>, E>,
        place: impl Fn(&[u8], &mut [u8]) + Sync,
    ) -> io::Result<Result<(), E>> {
        let size = self.start(band, total)?;
        if band.offset == 0 {
            let output = match make() {
                Ok(output) => output,
                Err(error) => return Ok(Err(error)),
            };
            if output.len() != size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "output of a different size",
                ));
            }
            self.output = Some((band.output, output));
        }
        self.copy(band, fd, total, place).map(Ok)
    }

    /// 帯に分けて運んでいる途中の出力を捨てる。出力の先頭の一部だけを書いたと答え、本体が残りの帯を
    /// 頼まないとき（[`crate::Exchange::receive_parts`]）に、残りをヒープに持ち続けない。
    pub fn discard(&mut self) {
        self.output = None;
    }

    /// bandを検査し、番号の違う出力と、新しい出力を作る帯の前の出力を捨てる。出力の大きさを返す。
    fn start(&mut self, band: Band, total: u64) -> io::Result<usize> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_owned());
        band.offset
            .checked_add(band.length)
            .filter(|end| band.length > 0 && *end <= total)
            .ok_or_else(|| invalid("band outside the output"))?;
        if band.offset == 0
            || self
                .output
                .as_ref()
                .is_some_and(|(output, _)| *output != band.output)
        {
            self.output = None;
        }
        usize::try_from(total).map_err(|_| invalid("too large"))
    }

    /// 持っている出力のbandを、placeで転送バッファーの先頭へ写す。最後の帯なら出力を捨てる。
    fn copy(
        &mut self,
        band: Band,
        fd: Option<OwnedFd>,
        total: u64,
        place: impl Fn(&[u8], &mut [u8]) + Sync,
    ) -> io::Result<()> {
        let (start, length) = (band.offset as usize, band.length as usize);
        let Some((_, output)) = self
            .output
            .as_ref()
            .filter(|(_, output)| output.len() as u64 == total)
        else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no output"));
        };
        let target = self.mapped.get(band.buffer, fd, length)?;
        let from = &output[start..start + length];
        if length < SPLIT_FROM || self.places <= 1 {
            place(from, target);
        } else {
            let part = part_length(length, self.places);
            let place = &place;
            let spawned = std::thread::scope(|scope| {
                let mut all = true;
                for (from, to) in from.chunks(part).zip(target.chunks_mut(part)) {
                    if std::thread::Builder::new()
                        .spawn_scoped(scope, move || place(from, to))
                        .is_err()
                    {
                        all = false;
                        break;
                    }
                }
                all
            });
            // スレッドを作れなかった（上限・資源）。帯全体を呼んだスレッドで写し直す（placeは同じ
            // 範囲に何度呼んでも同じ結果）。
            if !spawned {
                place(from, target);
            }
        }
        if band.offset + band.length == total {
            self.output = None;
        }
        Ok(())
    }
}

/// 補助プロセス側の転送バッファーのマッピング。本体が要求に載せたIDが前と同じならマッピングを
/// 使い回し、違えば前のマッピングを外して、付いてきた記述子をマッピングする。
#[derive(Default)]
pub(crate) struct Mapped {
    current: Option<(u64, Mapping)>,
}

impl Mapped {
    /// idのバッファーの先頭bytesバイトを、書き込める領域として返す。fdは要求に付いていた転送
    /// バッファーの記述子で、マッピングを張り直すときだけ使う（同じIDなら閉じる）。張り直す前に、
    /// 記述子が通常のファイルで、大きさがbytes以上であることを `fstat` で確かめる。
    pub(crate) fn get(
        &mut self,
        id: u64,
        fd: Option<OwnedFd>,
        bytes: usize,
    ) -> io::Result<&mut [u8]> {
        if bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty buffer"));
        }
        if !matches!(&self.current, Some((current, _)) if *current == id) {
            // 前のマッピングを先に外す（同時に2つ持たない）。
            self.current = None;
            let fd = fd.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no buffer"))?;
            self.current = Some((id, Mapping::new(&fd)?));
        }
        let (_, mapping) = self.current.as_mut().expect("mapped above");
        let length = mapping.length;
        mapping.as_mut().get_mut(..bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("{bytes} > {length}"))
        })
    }

    /// いまマッピングしているバッファーのID。
    #[cfg(test)]
    pub(crate) fn id(&self) -> Option<u64> {
        self.current.as_ref().map(|(id, _)| *id)
    }
}

/// memfd全体を読み書きできるように割り当てた領域。破棄すると割り当てを外す。
struct Mapping {
    pointer: *mut u8,
    length: usize,
}

impl Mapping {
    fn new(fd: &OwnedFd) -> io::Result<Self> {
        let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstatはstatusへ書くだけ。失敗したら読まない。
        let status = unsafe {
            if libc::fstat(fd.as_raw_fd(), status.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            status.assume_init()
        };
        if status.st_mode & libc::S_IFMT != libc::S_IFREG || status.st_size <= 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a buffer"));
        }
        let length = usize::try_from(status.st_size).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: fstatで確かめた大きさの、共有の読み書き可能な割り当てを作る。本体は封印で
        // 大きさを変えられないようにしてから渡す。
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pointer: pointer.cast(),
            length,
        })
    }

    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: mmapが返したlengthバイトの領域で、このMappingだけが参照する。
        unsafe { std::slice::from_raw_parts_mut(self.pointer, self.length) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: newで割り当てた領域を一度だけ外す。
        unsafe {
            libc::munmap(self.pointer.cast(), self.length);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retained() -> (Retained, Arc<AtomicU64>) {
        let allocated = Arc::<AtomicU64>::default();
        (Retained::new(allocated.clone()), allocated)
    }

    /// 割り当てられているページの量（バイト）。
    fn allocated(file: &File) -> u64 {
        use std::os::unix::fs::MetadataExt;
        file.metadata().unwrap().blocks() * 512
    }

    fn pattern(bytes: usize) -> Vec<u8> {
        (0..bytes).map(|at| (at * 7 + (at >> 13)) as u8).collect()
    }

    #[test]
    fn buffers_are_sealed_against_resizing_and_more_seals() {
        let (mut retained, _) = retained();
        let slot = retained.slot(1 << 20).unwrap();
        let fd = slot.as_fd().as_raw_fd();
        // SAFETY: 自分のmemfdの封印を問い合わせ・足すだけ。
        unsafe {
            let seals = libc::fcntl(fd, libc::F_GET_SEALS);
            let expected = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            assert_eq!(seals & expected, expected);
            // 書き込みの封印は付けない（補助プロセスが書く）。
            assert_eq!(seals & libc::F_SEAL_WRITE, 0);
            assert!(libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_WRITE) < 0);
        }
        assert!(slot.file().set_len(1).is_err());
        assert!(slot.file().set_len(2 << 20).is_err());
        assert_eq!(slot.file().metadata().unwrap().len(), 1 << 20);
    }

    #[test]
    fn buffers_have_the_limit_size_in_pages_stay_sparse_and_count_allocated_pages() {
        let (mut retained, ledger) = retained();
        let limit = 8 << 20;
        // 大きさはページの倍数に切り下げる。
        let slot = retained.slot(limit + 100).unwrap();
        assert_eq!(slot.size(), limit);
        // 書かれるまでRAMを使わない。
        assert_eq!(allocated(slot.file()), 0);
        assert_eq!(ledger.load(Ordering::Relaxed), 0);
        // 台帳に数えるのは、本体が読んだ量ではなく確保されているページ。
        let bytes = 3 << 20;
        slot.file().write_all_at(&pattern(bytes), 0).unwrap();
        retained.read(&mut [0; 16]).unwrap();
        assert_eq!(ledger.load(Ordering::Relaxed), allocated(slot.file()));
        assert!(ledger.load(Ordering::Relaxed) >= bytes as u64);
        let mut band = vec![0; bytes];
        retained.read(&mut band).unwrap();
        assert_eq!(band, pattern(bytes));
        // 大きさは固定（足りても足りなくても同じバッファー）。
        let again = retained.slot(1 << 30).unwrap();
        assert_eq!((again.id(), again.size()), (slot.id(), limit));
        assert!(retained.read(&mut vec![0; limit as usize + 1]).is_err());
        // 上限が下がったときだけ手放す（上がっても作り直さない）。下限は1ページ。
        assert!(!retained.exceeds(limit) && !retained.exceeds(2 * limit));
        assert!(!retained.exceeds(limit + PAGE - 1));
        assert!(retained.exceeds(limit - 1));
        retained.release();
        assert_eq!(ledger.load(Ordering::Relaxed), 0);
        assert_eq!(retained.size(), None);
        let small = retained.slot(0).unwrap();
        assert_eq!(small.size(), PAGE);
        assert_ne!(small.id(), slot.id());
    }

    #[test]
    fn wiping_zeroes_the_claimed_range_and_punches_the_rest_even_if_the_shared_description_appends()
    {
        let (mut retained, ledger) = retained();
        let size = 1 << 20;
        let slot = retained.slot(size).unwrap();
        // 本体が頼んだのは300,000バイトだが、補助プロセスはバッファー全体に書いた。
        let claimed = 300_000;
        retained.claim(claimed);
        slot.file()
            .write_all_at(&pattern(size as usize), 0)
            .unwrap();
        retained.read(&mut vec![0; 4096]).unwrap();
        assert_eq!(ledger.load(Ordering::Relaxed), size);
        // 補助プロセスは、共有の記述にO_APPENDを付けられる。共有の記述でのpwriteは位置を無視して
        // 終端へ書こうとし、封印（F_SEAL_GROW）で失敗する。
        let fd = slot.as_fd().as_raw_fd();
        // SAFETY: 自分のmemfdの状態のフラグを変えるだけ。
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND) == 0);
        }
        assert!(slot.file().write_all_at(&[1], 0).is_err());
        // 本体は別の記述で、頼んだ範囲を0で埋め（ページは残す）、後ろに穴を開ける。
        retained.wipe().unwrap();
        let mut all = vec![1; size as usize];
        retained.read(&mut all).unwrap();
        assert!(all.iter().all(|byte| *byte == 0));
        let kept = claimed.next_multiple_of(PAGE);
        assert_eq!(allocated(slot.file()), kept);
        assert_eq!(ledger.load(Ordering::Relaxed), kept);
    }

    fn band(buffer: u64, output: u64, offset: u64, length: u64) -> Band {
        Band {
            buffer,
            output,
            offset,
            length,
        }
    }

    #[test]
    fn bands_beyond_the_buffer_are_copied_from_the_output_held_by_the_helper() {
        let (mut retained, _) = retained();
        let size = 4096u64;
        let slot = retained.slot(size).unwrap();
        let id = slot.id();
        let fd = || Some(slot.as_fd().try_clone_to_owned().unwrap());
        let total = 2 * size + 100;
        let make = |target: &mut [u8]| {
            target.copy_from_slice(&pattern(target.len()));
            Ok::<(), ()>(())
        };
        let mut outgoing = Outgoing::default();
        let mut received = Vec::new();
        for (offset, length) in [(0, size), (size, size), (2 * size, 100)] {
            outgoing
                .write(band(id, 1, offset, length), fd(), total, make)
                .unwrap()
                .unwrap();
            let mut part = vec![0; length as usize];
            retained.read(&mut part).unwrap();
            received.extend(part);
        }
        assert_eq!(received, pattern(total as usize));
        // 最後の帯の後は出力を持たない。続きの帯は頼めない。
        assert!(outgoing.output.is_none());
        assert!(
            outgoing
                .write(band(id, 1, size, 1), fd(), total, make)
                .is_err()
        );
        // 番号の違う続きの帯は頼めない（途中の出力は捨てる）。
        outgoing
            .write(band(id, 2, 0, size), fd(), total, make)
            .unwrap()
            .unwrap();
        assert!(
            outgoing
                .write(band(id, 3, size, size), fd(), total, make)
                .is_err()
        );
        assert!(outgoing.output.is_none());
        assert!(
            outgoing
                .write(band(id, 2, size, size), fd(), total, make)
                .is_err()
        );
        // 出力の外、空、バッファーより長い帯は書かない。makeの失敗はそのまま返す。
        for bad in [
            band(id, 4, 0, 0),
            band(id, 4, total, 1),
            band(id, 4, u64::MAX, 2),
            band(id, 4, 0, size + 1),
        ] {
            assert!(
                outgoing.write(bad, fd(), size + 1, make).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            outgoing
                .write(band(id, 5, 0, 10), fd(), 10, |_| Err::<(), _>(7))
                .unwrap(),
            Err(7)
        );
        // 出力全体が1つの帯なら、転送バッファーへ直接作る。
        outgoing
            .write(band(id, 6, 0, size), fd(), size, make)
            .unwrap()
            .unwrap();
        assert!(outgoing.output.is_none());
    }

    #[test]
    fn owned_outputs_are_placed_once_over_every_band_and_must_have_the_total_size() {
        let (mut retained, _) = retained();
        let size = 4096u64;
        let slot = retained.slot(size).unwrap();
        let id = slot.id();
        let fd = || Some(slot.as_fd().try_clone_to_owned().unwrap());
        // RGBAをBGRAへ並べ替えながら写す。写した回数（バイト）も数える。
        let placed = AtomicU64::new(0);
        let place = |from: &[u8], to: &mut [u8]| {
            for (from, to) in from
                .as_chunks::<4>()
                .0
                .iter()
                .zip(to.as_chunks_mut::<4>().0)
            {
                *to = [from[2], from[1], from[0], from[3]];
            }
            placed.fetch_add(from.len() as u64, Ordering::Relaxed);
        };
        let rgba = |bytes: usize| pattern(bytes);
        let mut outgoing = Outgoing::default();
        for (output, total) in [(1, 3 * size - 8), (2, size), (3, 8)] {
            placed.store(0, Ordering::Relaxed);
            let mut received = Vec::new();
            let mut offset = 0;
            while offset < total {
                let length = (total - offset).min(size);
                let make = || Ok::<_, ()>(rgba(total as usize));
                outgoing
                    .write_owned(band(id, output, offset, length), fd(), total, make, place)
                    .unwrap()
                    .unwrap();
                let mut part = vec![0; length as usize];
                retained.read(&mut part).unwrap();
                received.extend(part);
                offset += length;
            }
            // 全域に1回ずつ掛かり、写し終えたら出力を捨てる。
            assert_eq!(placed.load(Ordering::Relaxed), total);
            assert!(outgoing.output.is_none());
            let mut expected = rgba(total as usize);
            for pixel in expected.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            assert_eq!(received, expected, "{total}");
        }
        // 長さの違う出力は持たない。makeの失敗はそのまま返す。
        let short = || Ok::<_, ()>(vec![0; 100]);
        assert!(
            outgoing
                .write_owned(band(id, 4, 0, 50), fd(), 200, short, place)
                .is_err()
        );
        assert!(outgoing.output.is_none());
        let failed = || Err::<Vec<u8>, _>(9);
        assert_eq!(
            outgoing
                .write_owned(band(id, 5, 0, 8), fd(), 8, failed, place)
                .unwrap(),
            Err(9)
        );
    }

    #[test]
    fn helpers_map_the_same_id_once_and_remap_on_a_new_id() {
        let (mut first_lane, _) = retained();
        let (mut other_lane, _) = retained();
        let first = first_lane.slot(4096).unwrap();
        let mut mapped = Mapped::default();
        let fd = || Some(first.as_fd().try_clone_to_owned().unwrap());
        mapped.get(first.id(), fd(), 4096).unwrap().fill(7);
        let pointer = mapped.get(first.id(), None, 16).unwrap().as_ptr();
        // 同じIDなら、記述子がなくても同じマッピング。
        assert_eq!(mapped.get(first.id(), fd(), 16).unwrap().as_ptr(), pointer);
        assert!(mapped.get(first.id(), None, 4097).is_err());
        let other_lane_id = 99;
        // 違うIDは記述子が要る。
        assert!(mapped.get(other_lane_id, None, 16).is_err());
        assert_eq!(mapped.id(), None);
        let other = other_lane.slot(8192).unwrap();
        let owned = Some(other.as_fd().try_clone_to_owned().unwrap());
        mapped.get(other_lane_id, owned, 8192).unwrap().fill(9);
        assert_eq!(mapped.id(), Some(other_lane_id));
        let mut read = vec![0; 8192];
        other_lane.read(&mut read).unwrap();
        assert_eq!(read, vec![9; 8192]);
        let mut read = vec![0; 4096];
        first_lane.read(&mut read).unwrap();
        assert_eq!(read, vec![7; 4096]);
        // 通常のファイルでない記述子はマッピングしない。
        let (pipe, _) = std::io::pipe().unwrap();
        assert!(mapped.get(100, Some(pipe.into()), 1).is_err());
    }

    /// RGBAをBGRAへ並べ替えながら写す。
    fn swap(from: &[u8], to: &mut [u8]) {
        for (from, to) in from
            .as_chunks::<4>()
            .0
            .iter()
            .zip(to.as_chunks_mut::<4>().0)
        {
            *to = [from[2], from[1], from[0], from[3]];
        }
    }

    #[test]
    fn large_bands_are_read_in_parts_like_one_read() {
        const MIB: usize = 1 << 20;
        let size = 16 * MIB as u64 + 8192;
        let (mut retained, _) = retained();
        let slot = retained.slot(size).unwrap();
        let mut file = File::from(slot.as_fd().try_clone_to_owned().unwrap());
        let content = pattern(size as usize);
        std::io::Write::write_all(&mut file, &content).unwrap();
        // 8 MiBちょうど・前後、スレッドの数で割り切れない長さ、バッファー全体。
        for length in [
            8 * MIB - 4096,
            8 * MIB,
            8 * MIB + 4,
            8 * MIB + 4096 * 3 + 12,
            size as usize,
        ] {
            let mut output = Vec::with_capacity(length + 7);
            output.extend_from_slice(&[9; 7]);
            retained.append(&mut output, 0, length).unwrap();
            let mut one = vec![0; length];
            retained.read(&mut one).unwrap();
            assert_eq!(output.len(), 7 + length);
            assert_eq!(output[..7], [9; 7]);
            assert!(output[7..] == one[..], "{length}");
            assert!(output[7..] == content[..length], "{length}");
        }
        // バッファーの途中からも読める（フレームごとの部分。8 MiB以上は分けて読む）。
        for (from, length) in [(4096 * 5 + 12, 4096), (MIB as u64, 8 * MIB + 4)] {
            let mut output = Vec::with_capacity(length);
            retained.append(&mut output, from, length).unwrap();
            assert!(
                output[..] == content[from as usize..from as usize + length],
                "{from}"
            );
        }
        // 容量が足りない、バッファーより長い帯、バッファーの終わりを超える範囲は、長さを変えずに断る。
        let mut beyond = Vec::with_capacity(8192);
        assert!(retained.append(&mut beyond, size - 4096, 8192).is_err());
        assert!(beyond.is_empty());
        let mut short = Vec::with_capacity(16);
        assert!(retained.append(&mut short, 0, 4096).is_err());
        assert!(short.is_empty());
        let mut long = Vec::with_capacity(size as usize + 4096);
        assert!(retained.append(&mut long, 0, size as usize + 4096).is_err());
        assert!(long.is_empty());
    }

    #[test]
    fn large_bands_are_placed_in_parts_like_one_thread() {
        const MIB: u64 = 1 << 20;
        // 転送バッファー（9 MiB）より大きい出力を、帯に分けて写す。どの帯も8 MiB以上か端数。
        let size = 9 * MIB;
        let (mut retained, _) = retained();
        let slot = retained.slot(size).unwrap();
        let id = slot.id();
        let fd = || Some(slot.as_fd().try_clone_to_owned().unwrap());
        for total in [2 * size - 4096 * 5 - 8, size, 8 * MIB + 12] {
            let mut results = Vec::new();
            for (output, places) in [(1, 1), (2, 3), (3, 4)] {
                let mut outgoing = Outgoing::with_places(places);
                let mut received = Vec::new();
                let mut offset = 0;
                while offset < total {
                    let length = (total - offset).min(size);
                    let make = || Ok::<_, ()>(pattern(total as usize));
                    outgoing
                        .write_owned(band(id, output, offset, length), fd(), total, make, swap)
                        .unwrap()
                        .unwrap();
                    let mut part = vec![0; length as usize];
                    retained.read(&mut part).unwrap();
                    received.extend(part);
                    offset += length;
                }
                results.push(received);
            }
            let mut expected = pattern(total as usize);
            swap(&expected.clone(), &mut expected);
            for received in &results {
                assert!(*received == expected, "{total}");
            }
        }
    }
}
