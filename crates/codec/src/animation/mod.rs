//! アニメーションの補助プロセス（`--helper animation`）と、本体が使うクライアント。GIFのフレーム列を
//! 補助プロセスで復号し、本体は検査したキャンバスの寸法と、BGRAのフレーム・遅延・その後の状態だけを
//! 受け取る。流れ制御（チャンク化・先読み・ループ・全フレーム保持と逐次デコードの切り替え）は本体の
//! 復号スレッド（`animation::Stream`）に残り、補助プロセスは頼まれた枚数を返すだけ。
//! 設計はdocs/decode-isolation.mdの「GIFのフレーム列」を参照。
//!
//! 1. **調べる**（[`Client::probe`]。ファイルの記述子を付ける）: キャンバスの寸法を返す。本体が、1辺が
//!    1以上16,384以下で、幅×高さ×4が1フレームの展開上限以下であることを確かめる。
//! 2. **引く**（[`Client::pull`]）: 「セッションの番号、ループ内の位置 `p`、最大 `n` 枚」と、調べた
//!    キャンバスの寸法を送る。記述子は毎回付ける（最初の帯）。補助プロセスは、その番号で位置 `p` まで
//!    進んだデコーダーを持っていれば続きを、なければ先頭から開いて `p` 枚を読み飛ばし、`n` 枚まで
//!    転送バッファーへ書く。応答は、書いた枚数 `k`（0以上 `n` 以下）、各フレームの遅延、その後の状態
//!    （続きがある／ループの終わり／エラーの種類）。本体が確保する量は、検査した寸法と自分が頼んだ
//!    `n` だけで決まり、読むのは先頭の `k` 枚（フレームごとに別の `Vec`）。
//!
//! 補助プロセスが持つデコーダーは2つまで（再生と、保存の読み直し）で、番号で探し、古いものから捨てる。
//! デコーダーは入力のファイルの記述子を持たない（要求の間だけ借りる。`decode::gif`）。

mod helper;
#[cfg(test)]
mod tests;

use crate::{
    Failure,
    client::{RoleClient, no_descriptors},
    decode::Refused,
    still::{check_sides, data_limit, refused},
};
pub use helper::run as run_helper;
use nagame_helper::{Band, Class, Exchange, Launch, Protocol, Settings};
use serde::{Deserialize, Serialize};
use std::{
    os::fd::OwnedFd,
    path::Path,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// 補助プロセスの役割の名前（`--helper animation`）。
pub const ROLE: &str = "animation";
/// 1回の引きの大きさの上限（バイト）。これを超えるなら1枚ずつ引く（1枚が転送バッファーより大きい
/// GIFは、1枚を帯に分けて運ぶ）。本体のチャンクの容量の上限と同じ。
pub const PULL_BYTES: u64 = 16 << 20;
/// 1回に引く枚数の上限（本体のチャンクの最大フレーム数は16）。
pub const MAX_PULL: u32 = 64;
/// GIFの遅延の上限（ミリ秒）。GIFの遅延は1/100秒単位の16bit。
pub const MAX_DELAY_MS: u32 = 655_350;
/// GIFの1フレームの最小の大きさ（バイト。画像記述子10＋LZWの最小符号長1＋ブロックの終端1）。
/// ファイルのフレームの数は、ファイルの大きさをこれで割った数より少ない。
const MIN_FRAME_BYTES: u64 = 12;
/// 補助プロセスの起動の制限時間。
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// 「調べる」の制限時間。
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// 引く仕事の制限時間は、これに展開後の大きさ（読み飛ばす分を含む）[`BYTES_PER_SECOND`] ごとに
/// 1秒を足す。会話の最初の要求を送った時点から数える。
const PULL_TIMEOUT: Duration = Duration::from_secs(20);
const BYTES_PER_SECOND: u64 = 4 << 20;
/// 止めた補助プロセスの終了を確かめるまで待つ時間。
const REAP_TIMEOUT: Duration = Duration::from_millis(100);
/// 仕事の後、次の要求が来ないまま補助プロセスを止める（SIGSTOP）までの時間と、止めている間に
/// 止まったままであることを確かめる間隔。
const IDLE_AFTER: Duration = Duration::from_millis(100);
const WATCH: Duration = Duration::from_secs(1);
/// 待つ人がいなくなった仕事を止めるまでの時間（静止画と同じ）。
const ABANDON_AFTER: Duration = Duration::from_millis(100);
/// 同じファイルでこの回数だけ異常終了（時間切れ）したら、再試行しない。
const CRASH_LIMIT: u8 = 2;
const POLL: Duration = Duration::from_millis(50);
const CANCEL_CHECK: Duration = Duration::from_millis(10);
/// 応答の長さの上限（エラーの詳細の文と、1枚あたりの遅延の分を足す）。
const SMALL_MESSAGE: usize = 4096;
const PER_FRAME_MESSAGE: usize = 16;
/// アニメーションのレーンの設定値。
fn settings(data_limit: u64, transfer_limit: u64) -> Settings {
    Settings {
        start_timeout: START_TIMEOUT,
        reap_timeout: REAP_TIMEOUT,
        idle_after: IDLE_AFTER,
        watch: WATCH,
        abandon_after: ABANDON_AFTER,
        // 先読みの種類は使わない（再生は「現在」、保存の読み直しは「開く」）。
        preempt_prefetch: false,
        // スレッドを作れない（seccomp。PDFの役割と同じ）。
        max_threads: None,
        poll: POLL,
        cancel_check: CANCEL_CHECK,
        crash_limit: CRASH_LIMIT,
        data_limit,
        transfer_limit,
    }
}

/// 補助プロセスへの要求。limitは1フレームの展開上限（バイト）。
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Request {
    /// キャンバスの寸法を調べる（ファイルの記述子を付ける）。
    Probe { limit: u64 },
    /// セッションsessionで、ループ内の位置positionから最大count枚を、width×heightのBGRAで転送
    /// バッファーへ書く（count枚分を1つの出力とした帯band）。最初の帯はファイルと転送バッファーの
    /// 記述子を付け（この順）、そこで復号する。続きの帯は転送バッファーだけを付け、復号した出力から
    /// 写す。
    Pull {
        session: u64,
        position: u64,
        count: u32,
        width: u32,
        height: u32,
        limit: u64,
        band: Band,
    },
}

/// 引いた後の状態。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Next {
    /// 続きがある（頼んだ枚数を書いた）。
    More,
    /// ループの終わり（ファイルの最後のフレームまで読んだ）。
    End,
    /// 書いた枚数の後で、デコーダーが失敗した。
    Failed(Refused),
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    /// キャンバスの寸法。
    Probed {
        width: u32,
        height: u32,
    },
    /// 最初の帯の応答。書いた枚数（frames）、各フレームの遅延（ミリ秒）、その後の状態、補助プロセスが
    /// 測った復号の時間（マイクロ秒。読み飛ばしを含む。本体は信頼せず、計測にだけ使う）。
    Pulled {
        frames: u32,
        delays: Vec<u32>,
        next: Next,
        micros: u64,
    },
    /// 続きの帯を書いた。
    Sent,
    Failed(Refused),
}

/// アニメーションの役割のやり取り。
struct Animation;
impl Protocol for Animation {
    type Request = Request;
    type Response = Response;
}

/// 調べたキャンバスの寸法（検査済み。幅×高さ×4が、調べたときの展開上限以下）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
}
impl Canvas {
    /// 1フレームの大きさ（バイト）。
    pub fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }
}

/// デコーダーを区別する番号（復号スレッドの再生や、保存の読み直しごとに [`Client::session`] で作る）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session(u64);

/// 引いた後の状態（検査済み）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum After {
    /// 続きがある。
    More,
    /// ループの終わり。
    End,
    /// 返したフレームの後で読めなかった（途中で壊れたGIFなど）。
    Failed(Failure),
}

/// 1枚のフレーム。画素はキャンバス全体のBGRA（利用者の回転は含まない）。
pub struct Frame {
    pub pixels: Vec<u8>,
    /// 表示時間（ミリ秒。ファイルの値のまま）。
    pub delay: u32,
}

/// 引いた結果。
pub struct Pulled {
    /// 書かれたフレーム（頼んだ枚数以下）。
    pub frames: Vec<Frame>,
    pub after: After,
    /// 補助プロセスが測った復号の時間（マイクロ秒。読み飛ばしを含む）。補助プロセスの申告で、
    /// 本体は信頼しない（`decode-bench` だけが使う）。
    pub micros: u64,
}

/// アニメーションの補助プロセスのクライアント。
pub struct Client {
    launch: Launch,
    probe_timeout: Duration,
    pull_timeout: Duration,
    sessions: AtomicU64,
    /// 使っているもの（再生の復号スレッド、保存の読み直し）の数（[`Client::hold`]）。
    users: Mutex<usize>,
    role: RoleClient<Animation>,
}

impl Client {
    /// launchで起動する補助プロセスを使う。limitは逼迫していないときの1フレームの展開上限
    /// （バイト）で、補助プロセスのメモリー上限を静止画と同じ「limit×4＋256 MiB」にする。
    /// transfer_limitは転送バッファーの大きさ（保持の上限）。
    pub fn new(launch: Launch, limit: u64, transfer_limit: u64) -> Self {
        Self {
            launch,
            probe_timeout: PROBE_TIMEOUT,
            pull_timeout: PULL_TIMEOUT,
            sessions: AtomicU64::new(0),
            users: Mutex::new(0),
            // アニメーションの役割は、準備できないと答えない。
            role: RoleClient::new(
                ROLE,
                settings(data_limit(limit), transfer_limit),
                Failure::Startup,
            ),
        }
    }

    /// 補助プロセスを使い始める（再生の復号スレッドや保存の読み直しの間。本体の番人が呼び、終われば
    /// [`Client::release`] を1回呼ぶ）。使っているものがある間は、転送バッファーも補助プロセスも
    /// そのままにする。
    pub fn hold(&self) {
        *self.users.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    }

    /// 使い終える。使っているものがなくなったら、転送バッファーを手放して補助プロセスを止める（処理中
    /// の仕事があればその後。次に使うときに起動し直す）。補助プロセスはデコーダー（使い終えたGIFの
    /// キャンバスなど）を持つので、使わない間に残さない。
    pub fn release(&self) {
        let mut users = self.users.lock().unwrap_or_else(PoisonError::into_inner);
        *users = users.saturating_sub(1);
        if *users == 0 {
            self.role.trim();
        }
    }

    /// 新しいデコーダーの番号。
    pub fn session(&self) -> Session {
        Session(self.sessions.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// pathのGIFのキャンバスの寸法を調べて検査する（1辺の範囲、幅×高さ×4がlimit以下）。
    pub fn probe(
        &self,
        path: &Path,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Canvas, Failure> {
        let timeout = self.probe_timeout;
        self.call(path, class, cancelled, move |exchange| {
            exchange.set_data_limit(data_limit(limit));
            let (response, fds) =
                exchange.call(&Request::Probe { limit }, timeout, SMALL_MESSAGE)?;
            probed(response, fds, limit)
        })
    }

    /// pathのGIFを、sessionのデコーダーで、ループ内の位置positionから最大count枚引く。canvasは
    /// [`Client::probe`] が返した寸法、limitは1フレームの展開上限。countは1以上 [`MAX_PULL`] 以下で、
    /// 2枚以上なら合計が [`PULL_BYTES`] 以下（本体の使い方の誤りは、送らずに失敗する）。
    #[allow(clippy::too_many_arguments)]
    pub fn pull(
        &self,
        path: &Path,
        session: Session,
        position: u64,
        count: u32,
        canvas: Canvas,
        limit: u64,
        class: Class,
        cancelled: impl Fn() -> bool,
    ) -> Result<Pulled, Failure> {
        let timeout = self.pull_timeout;
        self.call(path, class, cancelled, move |exchange| {
            exchange.set_data_limit(data_limit(limit));
            pull(exchange, session, position, count, canvas, limit, timeout)
        })
    }

    /// 逼迫していないときの1フレームの展開上限（バイト）を変える（設定で予算を変えたとき）。
    pub fn set_limit(&self, limit: u64) {
        self.role.set_data_limit(data_limit(limit));
    }

    /// 転送バッファーの大きさ（保持の上限。バイト）を変える。
    pub fn set_transfer_limit(&self, bytes: u64) {
        self.role.set_transfer_limit(bytes);
    }

    /// 転送バッファーのうち、実際に確保されているページの量（バイト）。
    pub fn transfer_bytes(&self) -> u64 {
        self.role.transfer_bytes()
    }

    /// targetで記録した異常終了・時間切れと、起動できなかったことを消す（F5）。
    pub fn forget(&self, target: &crate::Target) {
        self.role.forget(target);
    }

    /// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。
    pub fn helper_rss(&self) -> u64 {
        self.role.helper_rss()
    }

    /// 補助プロセスのpid。動いていなければ0（起動し直したかを見分ける。診断とテスト用）。
    pub fn helper_pid(&self) -> u32 {
        self.role.helper_pid()
    }

    fn call<T: Send + 'static>(
        &self,
        path: &Path,
        class: Class,
        cancelled: impl Fn() -> bool,
        work: impl FnOnce(&mut Exchange<'_, Animation>) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        self.role.call(
            path,
            None,
            class,
            cancelled,
            || Ok(self.launch.clone()),
            work,
        )
    }
}

/// 調べる要求の応答を検査する（1辺の範囲と、1フレームの展開上限）。
fn probed(response: Response, fds: Vec<OwnedFd>, limit: u64) -> Result<Canvas, Failure> {
    no_descriptors(&fds)?;
    match response {
        Response::Probed { width, height } => {
            check_sides(width, height)?;
            let canvas = Canvas { width, height };
            if canvas.bytes() > limit {
                return Err(Failure::Limit(limit));
            }
            Ok(canvas)
        }
        Response::Failed(failure) => Err(refused(failure, limit)),
        _ => Err(Failure::Corrupt(None)),
    }
}

/// 引く会話。canvasとcountは呼び出し側が作れる値なので、送る前に検査し直す。本体が確保するのは
/// count枚分（検査した寸法から決めた大きさ）で、読むのは補助プロセスが書いたと答えた先頭の枚数
/// （count以下）だけ。
fn pull(
    exchange: &mut Exchange<'_, Animation>,
    session: Session,
    position: u64,
    count: u32,
    canvas: Canvas,
    limit: u64,
    timeout: Duration,
) -> Result<Pulled, Failure> {
    check_sides(canvas.width, canvas.height)?;
    let frame = canvas.bytes();
    if frame > limit {
        return Err(Failure::Limit(limit));
    }
    if count == 0 || count > MAX_PULL || (count > 1 && frame * u64::from(count) > PULL_BYTES) {
        return Err(nagame_helper::Error::Invalid.into());
    }
    // 読み飛ばす分も復号するので、期限に数える（補助プロセスがデコーダーを持っていない場合）。
    let decoded = frame.saturating_mul(position.saturating_add(u64::from(count)));
    let deadline = exchange.started().unwrap_or_else(Instant::now)
        + timeout
        + Duration::from_secs(decoded / BYTES_PER_SECOND);
    // ループの長さの上限は、本体が開いた入力の大きさから決める（補助プロセスが「続きがある」と
    // 答え続けても、再生や保存の読み直しを際限なく続けない）。正当なGIFは断らない: ヘッダーと
    // キャンバスの記述で13バイト以上あるので、N枚のGIFは大きさ ≥ 13＋12N、つまり大きさ÷12 > N。
    let frames_at_most = exchange.input_size() / MIN_FRAME_BYTES;
    let mut first = None;
    // 補助プロセスが何を書いても、確保と読み取りはcount枚分（検査した寸法）まで。フレームごとに
    // 別の `Vec` へ読み、書かれたと答えた先頭の枚数だけを読む。
    let pixels = exchange.receive_parts(
        frame,
        count as usize,
        deadline,
        SMALL_MESSAGE + PER_FRAME_MESSAGE * count as usize,
        |band| Request::Pull {
            session: session.0,
            position,
            count,
            width: canvas.width,
            height: canvas.height,
            limit,
            band,
        },
        |response, fds| {
            no_descriptors(&fds)?;
            match (&first, response) {
                (None, response) => {
                    let checked = pulled(response, count, limit)?;
                    let written = checked.0.len();
                    // ファイルに入り切らない位置まで「続きがある」なら、壊れた応答。
                    if checked.1 == After::More
                        && position.saturating_add(written as u64) >= frames_at_most
                    {
                        return Err(Failure::Corrupt(None));
                    }
                    first = Some(checked);
                    Ok(Some(written))
                }
                (Some(_), Response::Sent) => Ok(None),
                (Some(_), _) => Err(Failure::Corrupt(None)),
            }
        },
    )?;
    let (delays, after, micros) = first.ok_or(Failure::Corrupt(None))?;
    Ok(Pulled {
        frames: pixels
            .into_iter()
            .zip(delays)
            .map(|(pixels, delay)| Frame { pixels, delay })
            .collect(),
        after,
        micros,
    })
}

/// 最初の帯の応答を検査する（書いた枚数が頼んだ枚数以下、遅延の数と範囲、続きがあるなら頼んだ
/// 枚数を書いたこと）。ループの長さの上限（ファイルの大きさから）は呼び出し側の [`pull`] が見る。遅延・その後の状態・復号の時間を返す。
fn pulled(response: Response, count: u32, limit: u64) -> Result<(Vec<u32>, After, u64), Failure> {
    match response {
        Response::Pulled {
            frames,
            delays,
            next,
            micros,
        } if frames <= count
            && delays.len() == frames as usize
            && delays.iter().all(|delay| *delay <= MAX_DELAY_MS)
            && (next != Next::More || frames == count) =>
        {
            let after = match next {
                Next::More => After::More,
                Next::End => After::End,
                Next::Failed(failure) => After::Failed(refused(failure, limit)),
            };
            Ok((delays, after, micros))
        }
        Response::Failed(failure) => Err(refused(failure, limit)),
        _ => Err(Failure::Corrupt(None)),
    }
}
