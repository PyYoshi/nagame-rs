//! アニメーションの補助プロセスの処理。準備はなく、権限を絞った後に、本体から受け取った記述子の
//! GIFのキャンバスを調べ、頼まれた位置からフレームを転送バッファーへ書く。デコーダーは2つまで持つ。

use super::{Next, Request, Response};
use crate::decode::{
    Refused,
    gif::{GifFrames, Identity, canvas},
};
use nagame_helper::{Connection, Ended, Outgoing, release_free_memory, sandbox};
use std::{fs::File, os::fd::OwnedFd, time::Instant};

/// 持つデコーダーの数（再生と、保存の読み直し）。
const SESSIONS: usize = 2;

/// 権限を絞って（準備の6・7）、準備完了を返す（8）。役割の準備はない（ライブラリーを読み込まない）。
/// 補助プロセスの本体と、テスト用の役割が同じ準備を通る。権限を絞れなければNone。
///
/// glibcのアロケーターは、アリーナの数の上限が決まるまで、新しいアリーナを作るたびにCPUの数を
/// `/sys` から読む（大きい帯を写すスレッドが確保すると開く）。静止画の役割と同じく、先に上限を
/// 設定する。
pub(super) fn prepare(connection: &Connection) -> Option<sandbox::Report> {
    // SAFETY: スレッドがまだ1本の準備の間に、CPUの数を読み、アロケーターの設定を変える。
    unsafe {
        let cpus = libc::sysconf(libc::_SC_NPROCESSORS_ONLN).clamp(1, 1 << 16) as i32;
        libc::mallopt(libc::M_ARENA_MAX, 8 * cpus);
    }
    let restricted = connection.restrict(&[], &rules()).ok()?;
    if std::env::var_os("NAGAME_PROFILE").is_some() {
        eprintln!("animation helper restricted: {restricted:?}");
    }
    connection.ready(restricted).ok()?;
    Some(restricted)
}

/// アニメーションの役割が基本の項目に足すseccompの項目。準備の後はファイルを開く必要がないので、
/// 静止画の役割と同じく開くこと自体を拒否する。GIFの復号と転送バッファーへの書き込みはスレッドを
/// 作らない（監査ログで確かめた）ので、PDFの役割と同じくスレッドの作成も拒否する（乗っ取られた
/// 補助プロセスがスレッドを作り続けて、利用者のタスク数の上限を使い切ることを防ぐ。clone3は基本の
/// 項目がENOSYSにする）。
pub(super) fn rules() -> Vec<sandbox::Rule> {
    let mut rules = crate::still::helper_rules();
    rules.push(sandbox::Rule::deny(libc::SYS_clone));
    rules
}

/// 持っているデコーダー（番号と、最後に使った順）。
#[derive(Default)]
struct Sessions {
    /// 古い順（後ろほど最近使った）。
    list: Vec<(u64, GifFrames)>,
}

impl Sessions {
    /// sessionの番号で、同じファイルの位置positionまで進んだデコーダーを取り出す。番号が同じでも
    /// 合わないもの（ファイルが変わった、位置が違う）は捨てる。取り出せなければ（新しく開く）、
    /// 開く前に一覧を [`SESSIONS`]−1 個にする（最後に使ったのが古いものから捨てる）。補助プロセスが
    /// 持つデコーダーは、引いている間も含めて2つまで。
    fn take(&mut self, session: u64, identity: Identity, position: u64) -> Option<GifFrames> {
        let found = match self.list.iter().position(|(id, _)| *id == session) {
            Some(index) => {
                let (_, frames) = self.list.remove(index);
                (frames.identity() == identity && frames.position() == position).then_some(frames)
            }
            None => None,
        };
        if found.is_none() {
            while self.list.len() >= SESSIONS {
                self.list.remove(0);
            }
        }
        found
    }

    /// デコーダーを最近使ったものとして戻す。超えた分は古いものから捨てる。
    fn put(&mut self, session: u64, frames: GifFrames) {
        self.list.push((session, frames));
        while self.list.len() > SESSIONS {
            self.list.remove(0);
        }
    }
}

/// 補助プロセスの本体。本体がソケットを閉じたら終了する。
pub fn run() -> i32 {
    let Some(connection) = Connection::accept() else {
        return 2;
    };
    if prepare(&connection).is_none() {
        return 1;
    }
    let mut outgoing = Outgoing::default();
    let mut sessions = Sessions::default();
    let mut written = None;
    loop {
        let (request, fds) = match connection.recv::<Request>() {
            Ok(received) => received,
            Err(Ended::Closed) => return 0,
            Err(Ended::Invalid) => return 1,
        };
        let (response, done) = respond(&mut sessions, &mut outgoing, &mut written, request, fds);
        if connection.reply(&response, &[]).is_err() {
            return 0;
        }
        // 出力を運び終えたら、解放したヒープの空きを返す（次の仕事のソフトリミットを下げても、
        // 前の仕事の残りで確保が失敗しないように）。
        if done {
            release_free_memory();
        }
    }
}

/// 引いた結果（応答に載せるもの）。
struct Pulled {
    delays: Vec<u32>,
    next: Next,
    micros: u64,
}

/// 帯に分けて運んでいる出力のうち、フレームを書いた範囲（出力の番号と、先頭からのバイト数）。本体は
/// この範囲の帯だけを頼むので、その終わりを含む帯を書いたら出力を捨てる。
type Written = Option<(u64, u64)>;

/// 1件の要求に応える。応答と、出力を運び終えた（または失敗した）かを返す。fdsは要求に付いていた
/// 記述子で、使い終えたら閉じる（入力のファイルを要求をまたいで持たない）。
fn respond(
    sessions: &mut Sessions,
    outgoing: &mut Outgoing,
    written: &mut Written,
    request: Request,
    fds: Vec<OwnedFd>,
) -> (Response, bool) {
    match request {
        Request::Probe { .. } => {
            let response = match fds.into_iter().next() {
                Some(file) => match canvas(File::from(file)) {
                    Ok((width, height)) => Response::Probed { width, height },
                    Err(refused) => Response::Failed(refused),
                },
                None => Response::Failed(Refused::Io),
            };
            (response, true)
        }
        Request::Pull {
            session,
            position,
            count,
            width,
            height,
            limit,
            band,
        } => {
            let frame = u64::from(width) * u64::from(height) * 4;
            let total = frame.saturating_mul(u64::from(count));
            let mut fds = fds.into_iter();
            let file = if band.offset == 0 { fds.next() } else { None };
            let buffer = fds.next();
            let last = band.offset.saturating_add(band.length) >= total;
            let mut pulled = None;
            let source = Source {
                sessions,
                file,
                session,
                position,
                count,
                size: (width, height),
                limit,
            };
            // フレームを書き先（1つの帯で収まれば転送バッファー、収まらなければ帯に分けて運ぶ出力）へ
            // BGRAで直接合成する。書かなかったフレームの範囲は、本体が読まない。
            let make = |target: &mut [u8]| {
                source.pull(target).map(|done| {
                    pulled = Some(done);
                })
            };
            if band.offset == 0 {
                *written = None;
            }
            let result = outgoing.write(band, buffer, total, make);
            match result {
                Ok(Ok(())) if band.offset == 0 => match pulled {
                    Some(pulled) => {
                        // 書いたフレームがこの帯に収まれば、本体は続きの帯を頼まない。残りの出力
                        // （書かなかったフレームの分）を持ち続けない。収まらなければ、書いた範囲の
                        // 終わりを含む帯で捨てる。
                        let used = frame * pulled.delays.len() as u64;
                        let done = last || used <= band.length;
                        if done {
                            outgoing.discard();
                        } else {
                            *written = Some((band.output, used));
                        }
                        (
                            Response::Pulled {
                                frames: pulled.delays.len() as u32,
                                delays: pulled.delays,
                                next: pulled.next,
                                micros: pulled.micros,
                            },
                            done,
                        )
                    }
                    None => (Response::Failed(Refused::Io), true),
                },
                Ok(Ok(())) => {
                    let done = last
                        || written.is_some_and(|(output, used)| {
                            output == band.output && band.offset + band.length >= used
                        });
                    if done {
                        outgoing.discard();
                        *written = None;
                    }
                    (Response::Sent, done)
                }
                Ok(Err(refused)) => (Response::Failed(refused), true),
                // 帯・転送バッファー・確保の問題。
                Err(_) => (Response::Failed(Refused::Io), true),
            }
        }
    }
}

/// 引く要求の入力（最初の帯で復号する）。
struct Source<'a> {
    sessions: &'a mut Sessions,
    file: Option<OwnedFd>,
    session: u64,
    position: u64,
    count: u32,
    size: (u32, u32),
    limit: u64,
}

impl Source<'_> {
    /// sessionのデコーダー（なければ先頭から開いて読み飛ばす）で、最大count枚をtargetへ順に書く
    /// （1枚はキャンバス全体の大きさ）。キャンバスの寸法が頼まれた寸法と違えば、書かずに
    /// 「壊れている」を返す（調べた後でファイルが変わった）。デコーダーは、続きがあれば戻す。
    fn pull(self, target: &mut [u8]) -> Result<Pulled, Refused> {
        let file = File::from(self.file.ok_or(Refused::Io)?);
        let identity = Identity::of(&file)?;
        #[cfg(feature = "fault-injection")]
        fault(
            &file,
            self.position,
            self.sessions.list.iter().any(|(id, frames)| {
                *id == self.session
                    && frames.identity() == identity
                    && frames.position() == self.position
            }),
        );
        let start = Instant::now();
        let (mut frames, file) = match self.sessions.take(self.session, identity, self.position) {
            Some(frames) => (frames, file),
            None => GifFrames::open(file, self.limit)?,
        };
        let (width, height) = frames.dimensions();
        if (width, height) != self.size {
            return Err(Refused::Corrupt(format!(
                "the canvas is {width}×{height} instead of {}×{}",
                self.size.0, self.size.1
            )));
        }
        let frame = frames.frame_bytes();
        if target.len() != frame * self.count as usize {
            return Err(Refused::Io);
        }
        // 読み飛ばしでも書く途中でも、ファイルの先頭のフレームから読めないときだけ要求の失敗にする。
        // それより後で壊れていれば、書いた枚数（0枚もある）とその失敗を返す（本体は、読めたところで
        // ループを終える）。
        let (delays, next) = frames.lend(file, |frames| {
            // 読み飛ばす（デコーダーを持っていなかった）。
            while frames.position() < self.position {
                match frames.next_frame(None) {
                    Some(Ok(_)) => {}
                    Some(Err(refused)) if frames.position() == 0 => return Err(refused),
                    Some(Err(refused)) => return Ok((Vec::new(), Next::Failed(refused))),
                    None => return Ok((Vec::new(), Next::End)),
                }
            }
            let mut delays = Vec::new();
            for out in target.chunks_exact_mut(frame) {
                match frames.next_frame(Some(out)) {
                    Some(Ok(delay)) => delays.push(delay),
                    Some(Err(refused)) if frames.position() == 0 => return Err(refused),
                    Some(Err(refused)) => return Ok((delays, Next::Failed(refused))),
                    None => return Ok((delays, Next::End)),
                }
            }
            Ok((delays, Next::More))
        })?;
        if next == Next::More {
            self.sessions.put(self.session, frames);
        }
        Ok(Pulled {
            delays,
            next,
            micros: u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX),
        })
    }
}

/// 試験用の異常終了（featureの `fault-injection` のときだけ）。ファイルの終わりが [`FAULT`] なら、
/// 位置1以降を引くときに中止する（先頭のフレームは表示でき、再生中に落ちる。止めた後の読み直しでも
/// 落ちるので、その画像のエラーになる）。[`FAULT_ONCE`] なら、持っているデコーダーで位置1を続きから
/// 引くときだけ中止する（起動し直した補助プロセスは先頭から開いて読み飛ばすので落ちず、再生が
/// 位置1から戻る）。GIFの終わり（トレーラー）の後に置くので、デコーダーは読まない。
#[cfg(feature = "fault-injection")]
fn fault(file: &File, position: u64, continuing: bool) {
    use std::os::unix::fs::FileExt;
    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return;
    };
    let mut tail = [0; FAULT_ONCE.len()];
    let start = size.saturating_sub(tail.len() as u64);
    let Ok(read) = file.read_at(&mut tail, start) else {
        return;
    };
    let tail = &tail[..read];
    if (tail.ends_with(FAULT) && position >= 1)
        || (tail.ends_with(FAULT_ONCE) && position == 1 && continuing)
    {
        std::process::abort();
    }
}

#[cfg(feature = "fault-injection")]
const FAULT: &[u8] = b"NAGAME-FAULT-INJECTION";
#[cfg(feature = "fault-injection")]
const FAULT_ONCE: &[u8] = b"NAGAME-FAULT-INJECTION-ONCE";

#[cfg(test)]
mod tests {
    use super::*;

    /// デコーダーは番号で探し、2つまで持って、最後に使ったのが古いものから捨てる。持っていない番号で
    /// 引くときは、開く前に1つまで減らす。番号が同じでも、ファイルか位置が違えば使わない。
    #[test]
    fn sessions_keep_two_decoders_and_drop_the_least_recently_used() {
        let path = std::env::temp_dir().join(format!(
            "nagame-animation-sessions-{}.gif",
            std::process::id()
        ));
        let mut bytes = Vec::new();
        {
            let mut encoder =
                ::gif::Encoder::new(&mut bytes, 2, 2, &[0, 0, 0, 255, 255, 255]).unwrap();
            for _ in 0..3 {
                let frame = ::gif::Frame {
                    width: 2,
                    height: 2,
                    buffer: vec![0, 1, 1, 0].into(),
                    ..::gif::Frame::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
        }
        std::fs::write(&path, &bytes).unwrap();
        let open = || {
            GifFrames::open(File::open(&path).unwrap(), 1 << 20)
                .unwrap()
                .0
        };
        let identity = open().identity();
        let mut sessions = Sessions::default();
        let ids = |sessions: &Sessions| sessions.list.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        sessions.put(1, open());
        sessions.put(2, open());
        // 1を使ってから戻すと、2が最も古くなる。3を足すと2を捨てる。
        let one = sessions.take(1, identity, 0).unwrap();
        sessions.put(1, one);
        sessions.put(3, open());
        assert_eq!(ids(&sessions), [1, 3]);
        // 持っていない番号（2）は、開く前に最も古いもの（1）を捨てて1つにする。
        assert!(sessions.take(2, identity, 0).is_none());
        assert_eq!(ids(&sessions), [3]);
        // 持っている番号は、ほかを捨てずに取り出す。
        sessions.put(1, open());
        assert!(sessions.take(3, identity, 0).is_some());
        assert_eq!(ids(&sessions), [1]);
        // 位置が違うものは使わない（取り出したときに捨てる）。
        sessions.put(3, open());
        assert!(sessions.take(3, identity, 1).is_none());
        assert!(sessions.take(3, identity, 0).is_none());
        assert_eq!(ids(&sessions), [1]);
        // ファイルが違う（同一性が違う）ものも使わない。
        sessions.put(4, open());
        std::fs::write(&path, [&bytes[..], b"x"].concat()).unwrap();
        let changed = Identity::of(&File::open(&path).unwrap()).unwrap();
        assert_ne!(changed, identity);
        assert!(sessions.take(4, changed, 0).is_none());
        std::fs::remove_file(path).unwrap();
    }
}
