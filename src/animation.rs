//! アニメーションの逐次デコードと再生。
//! フレームを数枚ずつの `RenderImage`（チャンク）にまとめ、Viewerが再生位置のフレームを描画する。
//! 全フレームが予算内なら保持して繰り返し再生し、超えたら再生済みのチャンクを捨てて
//! ループごとにファイルから読み直す（逐次デコード）。切り替えに先頭からの読み直しは要らない。
//!
//! GIFの復号はアニメーションの補助プロセス（`nagame_codec::animation`）だけが行う。復号スレッドは
//! 流れ制御（チャンク化・公開・先読みの抑制・全フレーム保持と逐次デコードの切り替え・ループ）を
//! 受け持ち、補助プロセスへ「セッションの番号、ループ内の位置、最大の枚数」で引いて、受け取った
//! フレーム（BGRA）に利用者の回転を反映する。クライアントの持ち主は `Viewer`（`helpers::Helpers`）。
//! 補助プロセスのメモリー上限・転送バッファーを保持する上限の決定もここで受け持つ（静止画の同じ層は
//! `still`）。

use crate::{helpers::Helpers, memory::Budget};
use gpui::RenderImage;
use image::Frame;
use nagame_codec::Class;
pub use nagame_codec::animation::Client;
use nagame_codec::{
    Failure,
    animation::{After, Canvas, PULL_BYTES, Pulled},
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, Weak},
    time::{Duration, Instant},
};

/// クライアントを作る（補助プロセスは最初の要求で起動する。事前に起動しない）。メモリー上限も
/// 転送バッファーの大きさも、逼迫していないときの予算（base）から決める（[`set_budget`]）。
pub fn client(_current: &Budget, base: &Budget) -> Client {
    Client::new(
        crate::helpers::launch(nagame_codec::animation::ROLE),
        base.still,
        base.transfer,
    )
}

/// 予算を求め直すたびに呼ぶ。静止画・PDFと違い、転送バッファーの大きさも逼迫していないときの予算
/// から決める（逼迫や空き容量の変動で現在の予算が下がっても、転送バッファーを手放さず、補助
/// プロセスも止めない。止めると、再生中のGIFを先頭から復号し直すことになる）。補助プロセスの
/// メモリー上限は、静止画と同じく逼迫していないときの展開上限から「展開上限×4＋256 MiB」。設定で
/// 予算を変えたとき（baseが変わる）は、静止画と同じく手放す・止めることがある。
pub fn set_budget(client: &Client, _current: &Budget, base: &Budget) {
    client.set_transfer_limit(base.transfer);
    client.set_limit(base.still);
}

/// アニメーションの補助プロセスを使っている間の番人（再生の復号スレッドと保存の読み直しが持つ）。
/// 最後の番人が外れると、アニメーションの補助プロセスと転送バッファーを手放す（`Client::release`）。
/// 次のGIFを始めるときは、ワーカーが前の復号スレッドへ停止を求める前に番人を持ち、次の復号スレッドの
/// 番人ができてから外す（`pipeline::open_animation`）ので、止めない。
pub struct Using(Arc<Helpers>);
impl Using {
    pub fn new(helpers: Arc<Helpers>) -> Self {
        helpers.animation.hold();
        Self(helpers)
    }
}
impl Drop for Using {
    fn drop(&mut self) {
        self.0.animation.release();
    }
}

/// 1チャンクの最大フレーム数。Viewerがアトラスから手放す（`drop_image`）のはチャンク単位。
/// GPUI 0.3.0はフレームごとに、最初に描くときに載せ、描かなくなったフレームを自分でも捨てる。
const CHUNK_FRAMES: usize = 16;
/// 1チャンクの最大容量。大きなフレームは少ない枚数でチャンクにする。補助プロセスから1回に引く量の
/// 上限と同じ（1回の引きでチャンク1つを満たす）。
const CHUNK_BYTES: u64 = PULL_BYTES;
/// 逐次デコードで、時間・容量の目標に関係なく先に用意するフレーム数。
const MIN_AHEAD_FRAMES: usize = 2;
/// 逐次デコードで先に用意する再生時間（先読み時間）の下限・初期値・上限。
/// 先読み不足が起きるたびに1.5倍にし、不足のないまま `RELAX_AFTER` が過ぎるたびに0.8倍に減らす。
const TARGET_MIN: Duration = Duration::from_millis(500);
const TARGET_START: Duration = Duration::from_secs(1);
const TARGET_MAX: Duration = Duration::from_secs(2);
/// 先読み不足が起きないまま、この時間が過ぎたら先読み時間を減らす。
const RELAX_AFTER: Duration = Duration::from_secs(10);

/// 再生に使う遅延。10ms以下は100msとして扱う（主要ブラウザと同じ）。保存には元の値を使う。
pub fn playback_delay(delay: image::Delay) -> Duration {
    let delay = Duration::from(delay);
    if delay <= Duration::from_millis(10) {
        Duration::from_millis(100)
    } else {
        delay
    }
}

/// 連続するフレームをまとめたGPU画像。
pub struct Chunk {
    pub image: Arc<RenderImage>,
    /// 先頭フレームの通し番号。ループしても増え続ける。
    pub seq: u64,
    /// 画素データの容量。
    pub bytes: u64,
    /// 再生に使う各フレームの遅延（`playback_delay` を適用済み）。
    delays: Vec<Duration>,
}
impl Chunk {
    pub fn frames(&self) -> usize {
        self.delays.len()
    }
}

/// 全フレームを保持したアニメーション。キャッシュとPlayerで共有する。
pub struct Clip {
    pub chunks: Vec<Arc<Chunk>>,
    /// chunksと同じ順の画像。表示補間と保存に使う。
    pub images: Vec<Arc<RenderImage>>,
    /// 1ループのフレーム数。
    pub frames: usize,
    /// 全チャンクの容量。
    pub bytes: u64,
}
impl Clip {
    fn new(chunks: Vec<Arc<Chunk>>) -> Self {
        Self {
            images: chunks.iter().map(|c| c.image.clone()).collect(),
            frames: chunks.iter().map(|c| c.frames()).sum(),
            bytes: chunks.iter().map(|c| c.bytes).sum(),
            chunks,
        }
    }
}

/// デコードの上限。`memory::Budget` から取る。
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// 1フレームの展開上限。
    pub frame: u64,
    /// 全フレームを保持する上限。超えたら逐次デコードへ移る。
    pub resident: u64,
    /// 再生位置より先に保持する量の上限。
    pub ahead: u64,
}

/// 再開位置。保持していたアニメーションを逐次デコードへ移すときに使う。
#[derive(Clone, Copy, Default)]
pub struct Resume {
    /// ループ内のフレーム番号。
    pub frame: usize,
    /// そのフレームに付ける通し番号。
    pub seq: u64,
    /// 1ループのフレーム数（既知の場合）。
    pub frames: Option<usize>,
}

/// デコードスレッドとPlayerが共有する状態。
struct State {
    /// 公開済みで、Playerがまだ受け取っていないチャンク。
    ready: VecDeque<Arc<Chunk>>,
    /// 全フレームを保持できたときのClip。
    clip: Option<Arc<Clip>>,
    /// 1ループのフレーム数。1周目を読み終えるまでは分からない（逐次デコードへの再開時は既知）。
    frames: Option<usize>,
    /// 逐次デコードへ移った。
    streaming: bool,
    /// もうチャンクは届かない（全フレームの保持、致命的なエラー、1フレームだけの逐次デコード）。
    finished: bool,
    error: Option<String>,
    /// 画面に出ているフレームの通し番号（Player → デコーダー）。
    playing: u64,
    /// 先読み時間の目標（Player → デコーダー）。
    target: Duration,
    /// メモリー逼迫中。先読みを最小にし、全フレーム保持の試みもやめる。
    low_memory: bool,
    /// 停止の要求（Streamの最後の参照が外れた、または次のアニメーションを始めた）。
    stop: bool,
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// 1つのアニメーションのデコードスレッド。最後の参照が外れると停止する。
pub struct Stream {
    shared: Arc<Shared>,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.wake.notify_all();
    }
}
impl Stream {
    /// streamingがfalseなら、全フレームが `limits.resident` に収まる限り保持を試み、
    /// 収まったときに `stored` を呼ぶ（キャッシュへの登録）。フレームはhelpersのアニメーションの
    /// 補助プロセスから引く。
    pub fn start(
        helpers: Arc<Helpers>,
        path: PathBuf,
        turns: u8,
        limits: Limits,
        resume: Resume,
        streaming: bool,
        stored: impl FnOnce(Arc<Clip>) + Send + 'static,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                ready: VecDeque::new(),
                clip: None,
                frames: resume.frames,
                streaming,
                finished: false,
                error: None,
                playing: resume.seq,
                target: TARGET_START,
                low_memory: false,
                stop: false,
            }),
            wake: Condvar::new(),
        });
        let worker = shared.clone();
        // 番人は呼び出し元のスレッドで作る（呼び出し元が持つ番人を外す前に数に入る）。
        let using = Using::new(helpers.clone());
        std::thread::Builder::new()
            .name("nagame-animation".into())
            .spawn(move || {
                let _using = using;
                Decoder::new(worker, limits, resume, streaming).run(&helpers, &path, turns, stored)
            })
            .expect("spawn animation decoder");
        Arc::new(Self { shared })
    }

    /// 停止を求めるための参照。デコードスレッドとフレームを生かし続けない。
    pub fn stopper(&self) -> Stopper {
        Stopper(Arc::downgrade(&self.shared))
    }

    /// 先頭チャンクかエラーを待つ。cancelledがtrueになったらNone。
    pub fn first(&self, cancelled: impl Fn() -> bool) -> Option<Result<Arc<Chunk>, String>> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(chunk) = state.ready.front() {
                return Some(Ok(chunk.clone()));
            }
            if let Some(error) = &state.error {
                return Some(Err(error.clone()));
            }
            if cancelled() {
                return None;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }

    /// 停止を求められ、復号スレッドが終わった（テスト用。スレッドはSharedの参照を1つ持つ）。
    #[cfg(test)]
    pub fn stopped_for_tests(&self) -> bool {
        self.shared.state.lock().unwrap().stop && Arc::strong_count(&self.shared) == 1
    }

    fn set_low_memory(&self, low: bool) {
        self.shared.state.lock().unwrap().low_memory = low;
        self.shared.wake.notify_all();
    }
}

/// 次のアニメーションを始めるときに、前のアニメーションの復号スレッドへ停止を求める（待たない）。
/// 止められた復号スレッドは、待っている引きを中止して終わる。補助プロセスの中で処理中の引きは、
/// レーンが次の仕事と直列にする（終わるのを待つか、待つ人がいなくなって長引けば補助プロセスごと
/// 止める）。弱い参照なので、デコード済みのフレーム（Clipや未取得のチャンク）を生かし続けない。
pub struct Stopper(Weak<Shared>);
impl Stopper {
    pub fn stop(&self) {
        if let Some(shared) = self.0.upgrade() {
            shared.state.lock().unwrap().stop = true;
            shared.wake.notify_all();
        }
    }

    /// 復号スレッドかStreamが残っている。
    pub fn alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// 同じアニメーションの復号スレッドを指す。
    pub fn same(&self, other: &Stopper) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }
}

/// デコードスレッド側の状態。デコードしたフレームを保留し、チャンクにまとめて公開する。
struct Decoder {
    shared: Arc<Shared>,
    limits: Limits,
    resume: Resume,
    streaming: bool,
    /// 次に公開するフレームの通し番号。
    seq: u64,
    /// 全フレーム保持の候補。逐次デコードへ移ったら捨てる。
    kept: Vec<Arc<Chunk>>,
    kept_bytes: u64,
    /// 公開済みで、まだ画面に出ていないフレーム（通し番号、遅延、容量）。
    unplayed: VecDeque<(u64, Duration, u64)>,
    /// デコード済みで、まだチャンクにしていないフレーム。
    pending: Vec<Frame>,
    pending_bytes: u64,
    /// 次のチャンクのフレーム数の上限。1から倍々に増やし、最初のフレームを早く見せる。
    chunk_limit: usize,
    /// 先読みを目標まで補充中か。満たしたら目標の半分を下回るまで休み、まとめて補充する。
    filling: bool,
}
impl Decoder {
    fn new(shared: Arc<Shared>, limits: Limits, resume: Resume, streaming: bool) -> Self {
        Self {
            shared,
            limits,
            resume,
            streaming,
            seq: resume.seq,
            kept: Vec::new(),
            kept_bytes: 0,
            unplayed: VecDeque::new(),
            pending: Vec::new(),
            pending_bytes: 0,
            chunk_limit: 1,
            filling: true,
        }
    }

    fn stopped(&self) -> bool {
        self.shared.state.lock().unwrap().stop
    }

    fn fail(&self, error: String) {
        let mut state = self.shared.state.lock().unwrap();
        state.error = Some(error);
        state.finished = true;
        drop(state);
        self.shared.wake.notify_all();
    }

    /// アニメーションの補助プロセスでキャンバスを調べ、先頭（再開位置）から引いて、逐次デコードなら
    /// ループごとに先頭から引き直す。全フレームを保持できたら1周で終える。
    fn run(mut self, helpers: &Helpers, path: &Path, turns: u8, stored: impl FnOnce(Arc<Clip>)) {
        let client = &helpers.animation;
        let shared = self.shared.clone();
        let cancelled = move || shared.state.lock().unwrap().stop;
        let limit = self.limits.frame;
        let canvas = match self.request(|| client.probe(path, limit, Class::Current, &cancelled)) {
            Ok(canvas) => canvas,
            Err(None) => return,
            Err(Some(failure)) => return self.fail(crate::failure::message(failure)),
        };
        let session = client.session();
        let mut position = self.resume.frame as u64;
        let mut first_lap = true;
        loop {
            // このループで読んだフレームの数（再開位置までの分を含む）。
            let mut count = position as usize;
            let broken = loop {
                let n = self.pull_count(canvas, count);
                let pulled = self.request(|| {
                    client.pull(
                        path,
                        session,
                        position,
                        n,
                        canvas,
                        limit,
                        Class::Current,
                        &cancelled,
                    )
                });
                let Pulled { frames, after, .. } = match pulled {
                    Ok(pulled) => pulled,
                    Err(None) => return,
                    Err(Some(failure)) => return self.fail(crate::failure::message(failure)),
                };
                position += frames.len() as u64;
                for frame in frames {
                    count += 1;
                    if !self.push(rotated(frame, canvas, turns)) {
                        return;
                    }
                }
                match after {
                    After::More => {}
                    After::End => break None,
                    // 途中で壊れていたら、ブラウザと同じく読めたところでループを終える。
                    After::Failed(failure) if count > 0 => break Some(failure),
                    After::Failed(failure) => {
                        return self.fail(crate::failure::message(failure));
                    }
                }
            };
            if let Some(failure) = broken {
                self.shared.state.lock().unwrap().error = Some(crate::failure::message(failure));
            }
            self.publish();
            if count == 0 {
                return self.fail(crate::i18n::tr!("no-frames"));
            }
            if first_lap && self.resume.frames.is_none() {
                self.shared.state.lock().unwrap().frames = Some(count);
            }
            if !self.streaming {
                let clip = Arc::new(Clip::new(std::mem::take(&mut self.kept)));
                // 先にキャッシュへ登録する。ViewerはClipを受け取ると台帳を更新し、
                // キャッシュに数え直しを求めるため。
                stored(clip.clone());
                let mut state = self.shared.state.lock().unwrap();
                state.clip = Some(clip);
                state.finished = true;
                drop(state);
                self.shared.wake.notify_all();
                return;
            }
            if first_lap && count == 1 {
                // 全フレーム保持の上限より大きい1フレームだけの画像。繰り返すものがない。
                self.shared.state.lock().unwrap().finished = true;
                self.shared.wake.notify_all();
                return;
            }
            first_lap = false;
            position = 0;
        }
    }

    /// 補助プロセスへの要求callを行う。停止を求められたらErr(None)。前のアニメーションの引きと
    /// 入れ替わって中止になった（自分は止められていない）なら頼み直す。補助プロセスが異常終了したら、
    /// 同じ要求（位置）でもう一度だけ頼む（起動し直した補助プロセスは、先頭から開いて読み飛ばす）。
    /// 2回目の異常終了と、ほかの失敗はErr(Some)。
    fn request<T>(
        &self,
        mut call: impl FnMut() -> Result<T, Failure>,
    ) -> Result<T, Option<Failure>> {
        let mut crashed = false;
        loop {
            match call() {
                Ok(value) => return Ok(value),
                Err(_) if self.stopped() => return Err(None),
                Err(Failure::Cancelled) => {}
                Err(Failure::Crashed) if !crashed => crashed = true,
                Err(failure) => return Err(Some(failure)),
            }
        }
    }

    /// 次に引く枚数。次のチャンクを満たす枚数（1回の引きは [`CHUNK_BYTES`] まで）で、先読みが
    /// 足りないときは1枚。先読みの上限（ahead）の残りと、1ループのフレーム数が分かっていればその
    /// 残りも超えない（どれも1枚以上）。countはこのループで読んだフレームの数。
    fn pull_count(&mut self, canvas: Canvas, count: usize) -> u32 {
        let bytes = canvas.bytes().max(1);
        let per_chunk = ((CHUNK_BYTES / bytes) as usize).clamp(1, CHUNK_FRAMES);
        let mut n = self
            .chunk_limit
            .min(per_chunk)
            .saturating_sub(self.pending.len())
            .max(1);
        if self.running_low() {
            n = 1;
        }
        let held = self.pending_bytes + self.unplayed.iter().map(|(.., b)| b).sum::<u64>();
        let room = (self.limits.ahead.saturating_sub(held) / bytes) as usize;
        if self.streaming || self.kept_bytes + self.pending_bytes + bytes > self.limits.ahead {
            n = n.min(room.max(1));
        }
        if let Some(frames) = self.shared.state.lock().unwrap().frames {
            n = n.min(frames.saturating_sub(count).max(1));
        }
        n as u32
    }

    /// フレームを保留し、必要ならチャンクを公開して先読みの上限まで待つ。
    /// 停止を求められたらfalse。
    fn push(&mut self, frame: Frame) -> bool {
        let bytes = frame.buffer().len() as u64;
        if !self.streaming
            && (self.kept_bytes + self.pending_bytes + bytes > self.limits.resident
                || self.shared.state.lock().unwrap().low_memory)
        {
            self.streaming = true;
            self.kept.clear();
            self.kept_bytes = 0;
            self.shared.state.lock().unwrap().streaming = true;
        }
        self.pending.push(frame);
        self.pending_bytes += bytes;
        let per_chunk = ((CHUNK_BYTES / bytes.max(1)) as usize).clamp(1, CHUNK_FRAMES);
        if self.pending.len() >= self.chunk_limit.min(per_chunk) || self.running_low() {
            self.publish();
        }
        // 小さなアニメーションは全速でデコードする。先読みの上限を超えたら、全フレーム保持の
        // 試み中でも再生位置からahead以内にとどめる。後で逐次デコードへ移っても、未再生の
        // フレームはその量までしか残らない。
        if self.streaming || self.kept_bytes + self.pending_bytes > self.limits.ahead {
            return self.wait_for_room(bytes);
        }
        !self.stopped()
    }

    /// 公開済みで未再生のフレームが少なく、保留中のフレームをすぐ見せる必要があるか。
    fn running_low(&mut self) -> bool {
        let playing = self.shared.state.lock().unwrap().playing;
        while self
            .unplayed
            .front()
            .is_some_and(|(seq, ..)| *seq <= playing)
        {
            self.unplayed.pop_front();
        }
        self.unplayed.len() < MIN_AHEAD_FRAMES
            || self.unplayed.iter().map(|(_, d, _)| *d).sum::<Duration>() < TARGET_MIN / 2
    }

    /// 先読みに空きができるまで待つ。nextは次のフレームの容量の見込み（GIFのフレームは
    /// キャンバス全体の大きさなので、直前のフレームと同じとみなす）。停止を求められたらfalse。
    fn wait_for_room(&mut self, next: u64) -> bool {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if state.stop {
                return false;
            }
            let playing = state.playing;
            while self
                .unplayed
                .front()
                .is_some_and(|(seq, ..)| *seq <= playing)
            {
                self.unplayed.pop_front();
            }
            let frames = self.unplayed.len() + self.pending.len();
            let bytes = self.pending_bytes + self.unplayed.iter().map(|(.., b)| b).sum::<u64>();
            // フレームを再生するたびに起きると、クロックの下がったコアで1フレームずつデコード
            // することになる。目標に達したら半分を下回るまで休み、まとめて補充する。
            let (target, ahead) = if self.filling {
                (state.target, self.limits.ahead)
            } else {
                (state.target / 2, self.limits.ahead / 2)
            };
            // 時間の目標は逐次デコードだけに使う。全フレーム保持の試みは容量で制限する。
            let time_ok = !self.streaming || {
                let pending: Duration =
                    self.pending.iter().map(|f| playback_delay(f.delay())).sum();
                pending + self.unplayed.iter().map(|(_, d, _)| *d).sum::<Duration>() < target
            };
            let room = frames < MIN_AHEAD_FRAMES
                || (!state.low_memory && time_ok && bytes + next <= ahead);
            self.filling = room;
            if room {
                return true;
            }
            if !self.pending.is_empty() {
                // Playerにまだ見えないデコード済みのフレームを抱えたまま待たない。
                drop(state);
                self.publish();
                state = self.shared.state.lock().unwrap();
                continue;
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap()
                .0;
        }
    }

    /// 保留中のフレームを1つのチャンクにして公開する。
    fn publish(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let frames = std::mem::take(&mut self.pending);
        let delays: Vec<_> = frames.iter().map(|f| playback_delay(f.delay())).collect();
        let bytes = std::mem::take(&mut self.pending_bytes);
        let seq = self.seq;
        let each = bytes / frames.len() as u64;
        for (i, delay) in delays.iter().enumerate() {
            self.unplayed.push_back((seq + i as u64, *delay, each));
        }
        self.seq += frames.len() as u64;
        let chunk = Arc::new(Chunk {
            image: Arc::new(RenderImage::new(frames)),
            seq,
            bytes,
            delays,
        });
        if !self.streaming {
            self.kept.push(chunk.clone());
            self.kept_bytes += bytes;
        }
        self.chunk_limit = (self.chunk_limit * 2).min(CHUNK_FRAMES);
        self.shared.state.lock().unwrap().ready.push_back(chunk);
        self.shared.wake.notify_all();
    }
}

/// 補助プロセスから受け取ったフレーム（BGRA）に、利用者の回転（時計回りにturns×90°）を反映する。
/// 遅延は元の値（ミリ秒）を保つ。
fn rotated(frame: nagame_codec::animation::Frame, canvas: Canvas, turns: u8) -> Frame {
    let delay = image::Delay::from_numer_denom_ms(frame.delay, 1);
    let pixels = image::RgbaImage::from_raw(canvas.width, canvas.height, frame.pixels)
        .expect("the client returns frames of the probed canvas");
    let pixels = match turns % 4 {
        1 => image::imageops::rotate90(&pixels),
        2 => image::imageops::rotate180(&pixels),
        3 => image::imageops::rotate270(&pixels),
        _ => pixels,
    };
    Frame::from_parts(pixels, 0, 0, delay)
}

/// Viewerが所有する再生状態。tickで時刻を進め、描画は `current` のフレームを使う。
pub struct Player {
    stream: Option<Arc<Stream>>,
    chunks: VecDeque<Arc<Chunk>>,
    /// 表示中のチャンクの位置と、その中のフレーム番号。
    index: usize,
    frame: usize,
    /// 次のフレームへ進む時刻。
    due: Instant,
    clip: Option<Arc<Clip>>,
    frames: Option<usize>,
    streaming: bool,
    /// デコードが追いつかず、次のフレームを待っている。
    stalled: bool,
    target: Duration,
    /// 最後に先読み不足が起きた、または先読み時間を減らした時刻。
    smooth_since: Instant,
    low_memory: bool,
    /// 元ファイルと追加回転。逐次デコードへ移るときと保存で読み直す。
    path: PathBuf,
    turns: u8,
    chunks_changed: bool,
    /// 全フレーム保持の試みの途中でデコードスレッドが失敗した（補助プロセスが落ち続けた等）。
    /// Streamを手放す前に受け取っておき、`take_error` で返す。
    failed: Option<String>,
}
impl Player {
    /// 全フレームを保持したClipを先頭から再生する。
    pub fn from_clip(clip: Arc<Clip>, path: PathBuf, turns: u8, now: Instant) -> Self {
        let mut player = Self::empty(path, turns, now);
        player.chunks = clip.chunks.iter().cloned().collect();
        player.frames = Some(clip.frames);
        player.clip = Some(clip);
        player.start(now);
        player
    }
    /// streamは先頭チャンクを公開済みであること（`Stream::first`）。
    pub fn from_stream(stream: Arc<Stream>, path: PathBuf, turns: u8, now: Instant) -> Self {
        let mut player = Self::empty(path, turns, now);
        player.stream = Some(stream);
        player.pull();
        player.start(now);
        player
    }
    fn empty(path: PathBuf, turns: u8, now: Instant) -> Self {
        Self {
            stream: None,
            chunks: VecDeque::new(),
            index: 0,
            frame: 0,
            due: now,
            clip: None,
            frames: None,
            streaming: false,
            stalled: false,
            target: TARGET_START,
            smooth_since: now,
            low_memory: false,
            path,
            turns,
            chunks_changed: true,
            failed: None,
        }
    }
    fn start(&mut self, now: Instant) {
        self.due = now + self.chunks.front().map_or(Duration::ZERO, |c| c.delays[0]);
    }

    /// デコードスレッドが公開したチャンクと状態を取り込む。
    fn pull(&mut self) {
        let Some(stream) = &self.stream else {
            return;
        };
        let mut state = stream.shared.state.lock().unwrap();
        if !state.ready.is_empty() {
            self.chunks.extend(state.ready.drain(..));
            self.chunks_changed = true;
        }
        self.streaming = state.streaming;
        self.frames = state.frames.or(self.frames);
        let clip = state.clip.clone();
        let finished = state.finished;
        if finished && !state.streaming && state.clip.is_none() && state.frames != Some(1) {
            self.failed = state.error.take().or(self.failed.take());
        }
        drop(state);
        if let Some(clip) = clip {
            self.clip = Some(clip);
        }
        if finished && !self.streaming {
            // デコードスレッドは全フレームを保持して（または失敗して）終了した。もう何も届かない。
            self.stream = None;
        }
    }

    /// 時刻を進める。表示フレームが変わったらtrue。逐次デコードで再生済みになった
    /// チャンクはretiredへ移す。
    pub fn tick(&mut self, now: Instant, retired: &mut Vec<Arc<RenderImage>>) -> bool {
        self.pull();
        if self.frames == Some(1) || self.chunks.is_empty() {
            return false;
        }
        let mut changed = false;
        // 遅れを取り戻すのは一度に64フレームまで。1秒以上遅れたら時刻を合わせ直す。
        for _ in 0..64 {
            if now < self.due {
                break;
            }
            let chunk = &self.chunks[self.index];
            let next = if self.frame + 1 < chunk.frames() {
                Some((self.index, self.frame + 1))
            } else if self.index + 1 < self.chunks.len() {
                Some((self.index + 1, 0))
            } else if self.clip.is_some() && !self.streaming {
                Some((0, 0))
            } else {
                None
            };
            let Some((index, frame)) = next else {
                if self.streaming && !self.stalled && self.stream.is_some() {
                    // デコードが再生に追いつかなかった。以後は多めに先読みする。
                    self.target = (self.target * 3 / 2).min(TARGET_MAX);
                    self.smooth_since = now;
                    self.send_target();
                }
                self.stalled = true;
                break;
            };
            self.index = index;
            self.frame = frame;
            changed = true;
            let delay = self.chunks[index].delays[frame];
            self.due = if self.stalled
                || now.saturating_duration_since(self.due) > Duration::from_secs(1)
            {
                now + delay
            } else {
                self.due + delay
            };
            self.stalled = false;
            if self.streaming {
                while self.index > 0 {
                    if let Some(old) = self.chunks.pop_front() {
                        retired.push(old.image.clone());
                    }
                    self.index -= 1;
                    self.chunks_changed = true;
                }
            }
        }
        if changed && let Some(stream) = &self.stream {
            stream.shared.state.lock().unwrap().playing = self.seq();
            stream.shared.wake.notify_all();
        }
        if self.streaming
            && self.target > TARGET_MIN
            && now.saturating_duration_since(self.smooth_since) >= RELAX_AFTER
        {
            self.target = (self.target * 4 / 5).max(TARGET_MIN);
            self.smooth_since = now;
            self.send_target();
        }
        changed
    }

    fn send_target(&self) {
        if let Some(stream) = &self.stream {
            stream.shared.state.lock().unwrap().target = self.target;
            stream.shared.wake.notify_all();
        }
    }

    fn seq(&self) -> u64 {
        self.chunks[self.index].seq + self.frame as u64
    }

    /// 描画するチャンクの位置、画像、チャンク内のフレーム番号。
    pub fn current(&self) -> (usize, &Arc<RenderImage>, usize) {
        (self.index, &self.chunks[self.index].image, self.frame)
    }
    /// 現在保持しているチャンク。台帳とGPU画像の再利用判定に使う。
    pub fn chunks(&self) -> impl Iterator<Item = &Arc<Chunk>> {
        self.chunks.iter()
    }
    /// 保持中のチャンクが前回から変わったか。読むとリセットする。
    pub fn take_chunks_changed(&mut self) -> bool {
        std::mem::take(&mut self.chunks_changed)
    }
    /// 動いている復号スレッドへ停止を求めるための参照（なければNone）。
    pub fn stopper(&self) -> Option<Stopper> {
        self.stream.as_ref().map(|stream| stream.stopper())
    }
    /// 全フレームを保持していればそのアニメーション。表示補間と保存に使う。
    pub fn clip(&self) -> Option<&Arc<Clip>> {
        self.clip.as_ref().filter(|_| !self.streaming)
    }
    /// 1ループのフレーム数。1周目のデコード中はNone。
    pub fn frames(&self) -> Option<usize> {
        self.frames
    }
    /// 逐次デコードへ移った。
    pub fn streaming(&self) -> bool {
        self.streaming
    }
    /// デコードスレッドが動いている（保持の試み中か逐次デコード中）。
    pub fn decoding(&self) -> bool {
        self.stream.is_some()
    }
    /// 元ファイルと追加回転。全フレームを保持していない間（1周目のデコード中・逐次デコード中）
    /// の保存で読み直すのに使う。
    pub fn source(&self) -> (&std::path::Path, u8) {
        (&self.path, self.turns)
    }
    /// 保持しているチャンクをすべて退役させる。
    pub fn retire(self, retired: &mut Vec<Arc<RenderImage>>) {
        retired.extend(self.chunks.into_iter().map(|c| c.image.clone()));
    }

    /// メモリー逼迫時に使用量を下げる。デコード中は先読みを最小にし、全フレームを保持して
    /// いる場合は現在のチャンクだけ残して逐次デコードへ移る（ahead以下の小さなものは除く）。
    pub fn reduce(
        &mut self,
        helpers: &Arc<Helpers>,
        limits: Limits,
        retired: &mut Vec<Arc<RenderImage>>,
    ) {
        self.low_memory = true;
        if let Some(stream) = &self.stream {
            stream.set_low_memory(true);
            return;
        }
        let (Some(clip), Some(frames)) = (self.clip.as_ref(), self.frames) else {
            return;
        };
        // 小さなアニメーションを逐次デコードにしても減る量は少なく、ループごとのデコードの
        // 負担が増えるだけ。
        if clip.bytes <= limits.ahead || frames < 2 {
            return;
        }
        self.clip = None;
        let current = self.chunks[self.index].clone();
        for (i, chunk) in self.chunks.drain(..).enumerate() {
            if i != self.index {
                retired.push(chunk.image.clone());
            }
        }
        self.chunks.push_back(current.clone());
        self.index = 0;
        self.chunks_changed = true;
        self.streaming = true;
        let next = current.seq + current.frames() as u64;
        let stream = Stream::start(
            helpers.clone(),
            self.path.clone(),
            self.turns,
            limits,
            Resume {
                frame: (next % frames as u64) as usize,
                seq: next,
                frames: Some(frames),
            },
            true,
            |_| {},
        );
        stream.set_low_memory(true);
        stream.shared.state.lock().unwrap().playing = self.seq();
        self.stream = Some(stream);
        self.send_target();
    }
    /// デコードスレッドが致命的なエラーで止まった場合のエラー（ファイルの削除など）。
    /// 1周目の途中の破損はそこでループを終えるだけなので含めない。
    pub fn take_error(&mut self) -> Option<String> {
        if let Some(error) = self.failed.take() {
            return Some(error);
        }
        let stream = self.stream.as_ref()?;
        let mut state = stream.shared.state.lock().unwrap();
        if state.finished && state.clip.is_none() && state.frames != Some(1) {
            state.error.take()
        } else {
            None
        }
    }
    /// 逼迫が収まったら先読みを戻す。
    pub fn relax(&mut self) {
        if std::mem::take(&mut self.low_memory)
            && let Some(stream) = &self.stream
        {
            stream.set_low_memory(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn gif(name: &str, frames: usize, size: u32, ms: u32) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nagame-animation-{name}-{}.gif",
            std::process::id()
        ));
        let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
        for i in 0..frames {
            encoder
                .encode_frame(Frame::from_parts(
                    image::RgbaImage::from_pixel(
                        size,
                        size,
                        image::Rgba([(i * 20) as u8, 0, 0, 255]),
                    ),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(ms, 1),
                ))
                .unwrap();
        }
        path
    }

    /// テストごとに自分のクライアント（テストバイナリーを補助プロセスとして起動する）。
    fn helpers() -> Arc<Helpers> {
        Arc::new(Helpers::new())
    }

    fn limits(resident: u64, ahead: u64) -> Limits {
        Limits {
            frame: crate::memory::STILL_MAX,
            resident,
            ahead,
        }
    }

    /// 1回の呼び出しで、遅延が過ぎたものとして1フレーム進める。
    fn advance(player: &mut Player, retired: &mut Vec<Arc<RenderImage>>) -> Option<u64> {
        for _ in 0..500 {
            let now = player.due;
            if player.tick(now, retired) {
                return Some(player.seq());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    fn red(player: &Player) -> u8 {
        let (_, image, frame) = player.current();
        // BGRAなので、赤は3バイト目。
        image.as_bytes(frame).unwrap()[2]
    }

    #[test]
    fn playback_delay_clamps_tiny_values_like_browsers() {
        assert_eq!(
            playback_delay(image::Delay::from_numer_denom_ms(0, 1)),
            Duration::from_millis(100)
        );
        assert_eq!(
            playback_delay(image::Delay::from_numer_denom_ms(10, 1)),
            Duration::from_millis(100)
        );
        assert_eq!(
            playback_delay(image::Delay::from_numer_denom_ms(20, 1)),
            Duration::from_millis(20)
        );
    }

    #[test]
    fn resident_animation_keeps_growing_chunks_and_loops_without_redecoding() {
        let path = gif("resident", 10, 4, 50);
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        let first = stream.first(|| false).unwrap().unwrap();
        assert_eq!(first.frames(), 1, "the first frame is published alone");
        let clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(clip.frames, 10);
        let sizes: Vec<_> = clip.chunks.iter().map(|c| c.frames()).collect();
        // 最初は1フレームずつ公開し、十分に見えるようになったらチャンクを大きくしていく。
        assert_eq!(sizes[0], 1);
        assert_eq!(sizes.iter().sum::<usize>(), 10);
        assert!(sizes.len() < 10, "later frames are batched: {sizes:?}");
        assert!(Arc::ptr_eq(&clip.chunks[0], &first));
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        let mut reds = vec![red(&player)];
        for _ in 0..19 {
            advance(&mut player, &mut retired).unwrap();
            reds.push(red(&player));
        }
        assert!(player.clip().is_some());
        assert!(!player.streaming());
        assert!(retired.is_empty(), "resident chunks stay loaded");
        assert_eq!(&reds[..10], &reds[10..]);
        assert_eq!(reds[1], 20);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn over_budget_animation_streams_in_order_across_loops_and_bounds_lookahead() {
        let path = gif("stream", 12, 8, 20);
        let frame = 8 * 8 * 4;
        // 全フレーム保持の上限は3フレーム分、先読みの上限は4フレーム分。
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(frame * 3, frame * 4),
            Resume::default(),
            false,
            |_| panic!("an over-budget animation must not be stored"),
        );
        stream.first(|| false).unwrap().unwrap();
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        let mut reds = vec![red(&player)];
        for _ in 0..30 {
            advance(&mut player, &mut retired).expect("stream keeps up");
            reds.push(red(&player));
            let held: u64 = player.chunks().map(|c| c.bytes).sum();
            let state = player.stream.as_ref().unwrap().shared.state.lock().unwrap();
            let queued: u64 = state.ready.iter().map(|c| c.bytes).sum();
            // 再生済みのチャンクは手放す。残るのは先読みの上限と、表示中のチャンクまで。
            assert!(
                held + queued <= frame * (4 + 1 + CHUNK_FRAMES as u64),
                "held {held} queued {queued}"
            );
        }
        assert!(player.streaming());
        assert!(player.clip().is_none());
        assert!(!retired.is_empty(), "played chunks were retired");
        let expected: Vec<u8> = (0..31).map(|i| ((i % 12) * 20) as u8).collect();
        assert_eq!(reds, expected);
        assert_eq!(player.frames(), Some(12));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_resident_attempt_past_the_lookahead_size_is_paced_by_playback() {
        let path = gif("paced", 20, 8, 20);
        let frame = 8 * 8 * 4;
        // 先読みの上限は3フレーム分。全フレーム保持の上限には20フレームすべてが収まる。
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(frame * 20, frame * 3),
            Resume::default(),
            false,
            |_| {},
        );
        stream.first(|| false).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let decoded = |stream: &Stream| {
            let state = stream.shared.state.lock().unwrap();
            state.ready.iter().map(|c| c.frames()).sum::<usize>()
        };
        // 再生しなければ、20フレームすべてをデコードせず、先読みの上限付近で止まる。
        assert!(decoded(&stream) <= 4 + 2, "decoded {}", decoded(&stream));
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        for _ in 0..25 {
            advance(&mut player, &mut retired).unwrap();
        }
        assert!(
            player.clip().is_some(),
            "still resident once every frame was decoded"
        );
        assert!(retired.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn low_memory_abandons_a_resident_attempt() {
        let path = gif("abandon", 20, 8, 20);
        let frame = 8 * 8 * 4;
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, frame * 3),
            Resume::default(),
            false,
            |_| panic!("abandoned attempts are not stored"),
        );
        stream.first(|| false).unwrap().unwrap();
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        player.reduce(&helpers(), limits(u64::MAX, frame * 3), &mut retired);
        for _ in 0..25 {
            advance(&mut player, &mut retired).unwrap();
        }
        assert!(player.streaming());
        assert!(player.clip().is_none());
        assert!(!retired.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reducing_a_resident_animation_resumes_streaming_at_the_next_frame() {
        let path = gif("reduce", 12, 4, 30);
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        stream.first(|| false).unwrap().unwrap();
        let clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(stream);
        let mut player = Player::from_clip(clip, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        for _ in 0..4 {
            advance(&mut player, &mut retired).unwrap();
        }
        assert_eq!(red(&player), 80);
        player.reduce(&helpers(), limits(u64::MAX, 4 * 4 * 4 * 3), &mut retired);
        assert!(player.streaming());
        assert_eq!(player.chunks().count(), 1);
        assert!(!retired.is_empty());
        let mut reds = vec![red(&player)];
        for _ in 0..12 {
            advance(&mut player, &mut retired).expect("resumed stream delivers frames");
            reds.push(red(&player));
        }
        let expected: Vec<u8> = (4..17).map(|i| ((i % 12) * 20) as u8).collect();
        assert_eq!(reds, expected);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_single_frame_over_the_resident_limit_is_decoded_once() {
        let path = gif("single", 1, 8, 50);
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(1, u64::MAX),
            Resume::default(),
            false,
            |_| panic!("not resident"),
        );
        stream.first(|| false).unwrap().unwrap();
        let stopper = stream.stopper();
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        for _ in 0..20 {
            player.tick(Instant::now() + Duration::from_secs(10), &mut retired);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(player.frames(), Some(1));
        assert_eq!(player.chunks().count(), 1, "the frame is not decoded again");
        assert!(player.take_error().is_none());
        drop(player);
        wait_until(|| !stopper.alive());
        std::fs::remove_file(path).unwrap();
    }

    /// 全フレーム保持の試みの途中で、復号スレッドが失敗した（ここではファイルが消えた）。Playerは
    /// Streamを手放しても、そのエラーを返す。
    #[test]
    fn a_failure_during_a_resident_attempt_is_reported() {
        let path = gif("vanish", 20, 8, 20);
        let frame = 8 * 8 * 4;
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, frame * 3),
            Resume::default(),
            false,
            |_| panic!("not stored"),
        );
        stream.first(|| false).unwrap().unwrap();
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        std::fs::remove_file(&path).unwrap();
        let mut retired = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut error = None;
        while error.is_none() && Instant::now() < deadline {
            player.tick(Instant::now() + Duration::from_secs(10), &mut retired);
            error = player.take_error();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(error.is_some());
        assert!(player.clip().is_none() && !player.decoding());
    }

    /// conditionが成り立つまで待つ（10秒まで）。
    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(condition());
    }

    #[test]
    fn a_stopper_does_not_keep_decoded_frames_alive() {
        let path = gif("stopper", 6, 8, 20);
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        let stopper = stream.stopper();
        let clip = Arc::downgrade(&stored.recv_timeout(Duration::from_secs(10)).unwrap());
        let first = Arc::downgrade(&stream.first(|| false).unwrap().unwrap().image);
        drop(stream);
        wait_until(|| !stopper.alive());
        stopper.stop();
        assert!(clip.upgrade().is_none(), "the clip was released");
        assert!(first.upgrade().is_none(), "queued chunks were released");
        std::fs::remove_file(path).unwrap();
    }

    /// 止められていない2つのStream（逼迫で `Player::reduce` が始めた逐次デコードと、次のGIFの
    /// Stream）が重なっても、どちらも「現在」の枠で入れ替わりながら進む（中止になった方は頼み直す）。
    /// 次のGIFの先頭フレームと全フレームが届き、前のGIFの再生も順に進み続ける。どの順に重なっても
    /// 結果は同じなので時間には頼らない。重なり方は実行ごとに違うので、同じ場面を繰り返す。
    #[test]
    fn two_unstopped_streams_both_make_progress() {
        let previous = gif("overlap-previous", 12, 4, 30);
        let next = gif("overlap-next", 12, 8, 20);
        let helpers = helpers();
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers.clone(),
            previous.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        stream.first(|| false).unwrap().unwrap();
        let clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(stream);
        for round in 0..8 {
            let mut player = Player::from_clip(clip.clone(), previous.clone(), 0, Instant::now());
            let mut retired = Vec::new();
            player.reduce(&helpers, limits(u64::MAX, 4 * 4 * 4 * 3), &mut retired);
            assert!(player.decoding(), "reducing started a stream");
            let (sender, stored) = std::sync::mpsc::channel();
            let second = Stream::start(
                helpers.clone(),
                next.clone(),
                0,
                limits(u64::MAX, u64::MAX),
                Resume::default(),
                false,
                move |clip| sender.send(clip).unwrap(),
            );
            // 前のGIFの再生を進め続けながら（前のStreamに引きを続けさせる）、次のGIFを待つ。
            let mut reds = vec![red(&player)];
            for _ in 0..24 {
                advance(&mut player, &mut retired)
                    .unwrap_or_else(|| panic!("round {round}: the reduced stream stalled"));
                reds.push(red(&player));
            }
            let expected: Vec<u8> = (0..reds.len()).map(|i| ((i % 12) * 20) as u8).collect();
            assert_eq!(reds, expected, "round {round}");
            let deadline = Instant::now() + Duration::from_secs(10);
            let first = second
                .first(|| Instant::now() > deadline)
                .map(|first| first.map(|_| ()));
            assert_eq!(first, Some(Ok(())), "round {round}");
            let next_clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(next_clip.frames, 12, "round {round}");
            assert!(player.take_error().is_none(), "round {round}");
        }
        std::fs::remove_file(previous).unwrap();
        std::fs::remove_file(next).unwrap();
    }

    /// 次のアニメーションを始めるときの停止の求め。止められた復号スレッドは、Streamが残っていても
    /// 終わり、その後に始めたアニメーションは最後まで読める（前の引きと入れ替わっても頼み直す）。
    #[test]
    fn stopping_the_previous_stream_ends_its_decoder_and_the_next_one_plays() {
        let previous = gif("previous", 40, 64, 20);
        let next = gif("next", 12, 8, 20);
        let helpers = helpers();
        let frame = 64 * 64 * 4;
        let first = Stream::start(
            helpers.clone(),
            previous.clone(),
            0,
            limits(frame, frame * 2),
            Resume::default(),
            false,
            |_| panic!("streams"),
        );
        first.first(|| false).unwrap().unwrap();
        // 再生を進め続けて、前のアニメーションに引きを続けさせる。
        let mut player = Player::from_stream(first.clone(), previous.clone(), 0, Instant::now());
        let (sender, stored) = std::sync::mpsc::channel();
        first.stopper().stop();
        let second = Stream::start(
            helpers.clone(),
            next.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        let mut retired = Vec::new();
        for _ in 0..20 {
            player.tick(Instant::now() + Duration::from_secs(10), &mut retired);
        }
        let clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(clip.frames, 12);
        second.first(|| false).unwrap().unwrap();
        // 前の復号スレッドは終わった（Streamはまだ残っている）。
        drop(player);
        wait_until(|| Arc::strong_count(&first.shared) == 1);
        std::fs::remove_file(previous).unwrap();
        std::fs::remove_file(next).unwrap();
    }

    /// 逼迫（現在の予算だけが下がる）で予算を反映しても、アニメーションの補助プロセスは転送
    /// バッファーを手放さず止まらないので、持っているデコーダーで続きを引ける。見分け方: ファイルの
    /// 同一性（dev・ino・大きさ・更新時刻）を変えずに先頭（シグネチャー）を壊す。続きのデコーダーは
    /// 先頭を読み直さないので読めるが、補助プロセスが止まって開き直すと壊れている。
    #[test]
    fn pressure_keeps_the_animation_helper_and_its_decoder() {
        use crate::memory::MIB;
        use std::os::unix::fs::FileExt;
        let path = gif("pressure", 6, 8, 20);
        let helpers = helpers();
        let base = Budget::from_total(2048 * MIB);
        let pressed = Budget::from_total(512 * MIB);
        assert!(pressed.transfer < base.transfer);
        helpers.set_budget(&base, &base);
        let client = &helpers.animation;
        let canvas = client
            .probe(&path, base.still, Class::Open, || false)
            .unwrap();
        let pull = |session, position, count| {
            client.pull(
                &path,
                session,
                position,
                count,
                canvas,
                base.still,
                Class::Open,
                || false,
            )
        };
        let reds = |pulled: &Pulled| -> Vec<u8> {
            pulled.frames.iter().map(|frame| frame.pixels[2]).collect()
        };
        let session = client.session();
        assert_eq!(reds(&pull(session, 0, 2).unwrap()), [0, 20]);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(b"XXXXXX", 0).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        // 開き直せば壊れている（見分けられることの確認）。
        assert!(pull(client.session(), 2, 1).is_err());
        helpers.set_budget(&pressed, &base);
        let next = pull(session, 2, 2).expect("the helper kept its decoder under pressure");
        assert_eq!(reds(&next), [40, 60]);
        // 転送バッファーの上限を下げれば、手放して補助プロセスも止める（この見分け方で分かる）。
        client.set_transfer_limit(pressed.transfer);
        assert!(pull(session, 4, 1).is_err());
        std::fs::remove_file(path).unwrap();
    }

    /// アニメーションの補助プロセスは、使っているもの（番人）がある間だけ生かす。番人が入れ替わる間
    /// （次のGIFの番人が先にできる）は止めず、最後の番人が外れたら手放す。見分け方は逼迫のテストと
    /// 同じ（同一性を変えずに先頭を壊したファイルを、持っているデコーダーで続きから読めるか）。
    #[test]
    fn the_animation_helper_lives_only_while_something_uses_it() {
        use std::os::unix::fs::FileExt;
        let path = gif("users", 6, 8, 20);
        let helpers = helpers();
        let client = &helpers.animation;
        let limit = crate::memory::STILL_MAX;
        let canvas = client.probe(&path, limit, Class::Open, || false).unwrap();
        let pull = |session, position| {
            client.pull(
                &path,
                session,
                position,
                1,
                canvas,
                limit,
                Class::Open,
                || false,
            )
        };
        let first = Using::new(helpers.clone());
        let session = client.session();
        assert_eq!(pull(session, 0).unwrap().frames.len(), 1);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(b"XXXXXX", 0).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        // 次の番人ができてから前の番人が外れても、補助プロセスはそのまま（続きから読める）。
        let second = Using::new(helpers.clone());
        drop(first);
        assert_eq!(pull(session, 1).unwrap().frames[0].pixels[2], 20);
        // 最後の番人が外れたら手放す（起動し直した補助プロセスは開き直すので、壊れている）。
        drop(second);
        wait_until(|| client.helper_rss() == 0);
        assert_eq!(client.transfer_bytes(), 0);
        assert!(pull(session, 2).is_err());
        std::fs::remove_file(path).unwrap();
    }

    /// 再生の復号スレッドが番人を持つ。逐次デコードの間は補助プロセスが居て、別の画像へ移って
    /// （Playerを手放して）復号スレッドが終われば居なくなる。全フレームを保持し終えたときも同じ。
    #[test]
    fn decoding_threads_keep_the_helper_until_they_end() {
        let path = gif("held", 12, 8, 20);
        let helpers = helpers();
        let frame = 8 * 8 * 4;
        let stream = Stream::start(
            helpers.clone(),
            path.clone(),
            0,
            limits(frame * 3, frame * 4),
            Resume::default(),
            false,
            |_| panic!("streams"),
        );
        stream.first(|| false).unwrap().unwrap();
        let player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        wait_until(|| helpers.animation.helper_rss() > 0);
        assert!(player.decoding());
        drop(player);
        wait_until(|| helpers.animation.helper_rss() == 0);
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers.clone(),
            path.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            move |clip| sender.send(clip).unwrap(),
        );
        stored.recv_timeout(Duration::from_secs(10)).unwrap();
        // Clipを持つStreamが残っていても、復号スレッドが終われば手放す。
        wait_until(|| helpers.animation.helper_rss() == 0);
        drop(stream);
        std::fs::remove_file(path).unwrap();
    }

    /// 前のGIFの復号スレッドが終わって補助プロセスを手放すのと、次のGIFを始めるのが重なっても、
    /// 次のGIFは（必要なら起動し直した補助プロセスで）最後まで正しく読める。
    #[test]
    fn releasing_the_helper_as_the_next_gif_starts_is_harmless() {
        let path = gif("handover", 6, 4, 20);
        let helpers = helpers();
        for round in 0..10 {
            let (sender, stored) = std::sync::mpsc::channel();
            let stream = Stream::start(
                helpers.clone(),
                path.clone(),
                0,
                limits(u64::MAX, u64::MAX),
                Resume::default(),
                false,
                move |clip| sender.send(clip).unwrap(),
            );
            let clip = stored.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(clip.frames, 6, "round {round}");
            let first = clip.chunks[0].image.as_bytes(0).unwrap()[2];
            assert_eq!(first, 0, "round {round}");
            drop(stream);
        }
        std::fs::remove_file(path).unwrap();
    }

    /// 最後のフレームの途中で切れたGIF（読めるのはframes−1枚）。
    fn truncated_gif(name: &str, frames: usize, size: u32) -> PathBuf {
        let path = gif(name, frames, size, 20);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 12]).unwrap();
        path
    }

    /// 途中で切れたGIFは、全フレーム保持でも逐次デコード（次のテスト）でも、読めたところでループを
    /// 終えて繰り返す（エラーにしない）。壊れ目が引きの区切りのどこに当たっても同じ（全フレーム保持の
    /// 引きは1・2・4…枚、逐次デコードは先読み不足の1枚ずつと、2周目以降の1ループの枚数で区切る）。
    #[test]
    fn truncated_gifs_loop_over_the_frames_that_were_read() {
        let helpers = helpers();
        for frames in [2, 3, 4, 5, 8] {
            let path = truncated_gif(&format!("truncated-resident-{frames}"), frames, 4);
            let readable = frames - 1;
            let (sender, stored) = std::sync::mpsc::channel();
            let stream = Stream::start(
                helpers.clone(),
                path.clone(),
                0,
                limits(u64::MAX, u64::MAX),
                Resume::default(),
                false,
                move |clip| sender.send(clip).unwrap(),
            );
            stream.first(|| false).unwrap().unwrap();
            let clip = stored
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{frames} frames: no clip"));
            assert_eq!(clip.frames, readable, "{frames} frames");
            let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
            let mut retired = Vec::new();
            let mut reds = vec![red(&player)];
            if readable > 1 {
                for _ in 0..readable * 3 {
                    advance(&mut player, &mut retired).unwrap();
                    reds.push(red(&player));
                }
            }
            let expected: Vec<u8> = (0..reds.len())
                .map(|i| ((i % readable) * 20) as u8)
                .collect();
            assert_eq!(reds, expected, "{frames} frames");
            assert!(player.take_error().is_none(), "{frames} frames");
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn truncated_gifs_stream_over_the_frames_that_were_read() {
        let path = truncated_gif("truncated-streaming", 12, 8);
        let frame = 8 * 8 * 4;
        // 全フレーム保持の上限は3フレーム分、先読みの上限は4フレーム分。
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(frame * 3, frame * 4),
            Resume::default(),
            false,
            |_| panic!("an over-budget animation must not be stored"),
        );
        stream.first(|| false).unwrap().unwrap();
        let mut player = Player::from_stream(stream, path.clone(), 0, Instant::now());
        let mut retired = Vec::new();
        let mut reds = vec![red(&player)];
        for step in 0..11 * 3 {
            advance(&mut player, &mut retired)
                .unwrap_or_else(|| panic!("stalled at {step}: {:?}", player.take_error()));
            reds.push(red(&player));
            assert!(player.take_error().is_none(), "step {step}");
        }
        assert!(player.streaming());
        assert_eq!(player.frames(), Some(11));
        let expected: Vec<u8> = (0..reds.len()).map(|i| ((i % 11) * 20) as u8).collect();
        assert_eq!(reds, expected);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn decode_errors_before_the_first_frame_are_reported() {
        let path = std::env::temp_dir().join(format!(
            "nagame-animation-broken-{}.gif",
            std::process::id()
        ));
        std::fs::write(&path, b"GIF89a broken").unwrap();
        let stream = Stream::start(
            helpers(),
            path.clone(),
            0,
            limits(u64::MAX, u64::MAX),
            Resume::default(),
            false,
            |_| {},
        );
        assert!(stream.first(|| false).unwrap().is_err());
        std::fs::remove_file(path).unwrap();
    }
}
