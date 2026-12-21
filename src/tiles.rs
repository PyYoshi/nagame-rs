//! GPUのテクスチャの上限を超える画像を、上限以下の小片（タイル）に分けて描く。
//!
//! 元の画像が上限を超えると、`resample::State::prepare` は上限に収めて縮めた画像を作る。
//! 縮めた画像より細かく表示するとき（拡大・等倍・その手前）は、元の画像から写した小片で描き、
//! 元の細かさを見せる。理由と規則は docs/architecture.md の「GPUのテクスチャの上限」を参照。
//!
//! - 小片の1辺は `min(TILE, 上限)`。中身の周りに1画素の縁を付け、中身の範囲だけを描く。内側の辺の
//!   縁は隣の小片の画素（GPUの線形補間が境目で隣の画素を使う）、画像の端の縁は端の画素の繰り返し。
//!   GPUIの共有のアトラスは画像の間に余白を置かないので、縁が無いと、画像の端の補間がアトラスで
//!   隣に置かれた別の画像の画素を拾う（ヘッドレスの撮影で、端の列の色が変わるのを確かめた）。
//! - 見える小片を選ぶのは描画の中（`View::paint`）。全体の矩形とGPUIの切り抜き（content mask）
//!   の交わりから選び、記録する。`Tiles::tick` がそれを読んで、足りない小片を別のスレッドで
//!   写させる。できるまでの範囲には、縮めた画像の同じ部分を描く。
//! - 小片は補間の結果と同じく台帳と `live_images` に数え、上限（`Budget::resample`）を超えたら
//!   見えていないものから古い順に退役させる。
#[cfg(any(test, feature = "ui-smoke"))]
use gpui::ImageId;
use gpui::{Bounds, ContentMask, Corners, Pixels, RenderImage, Window, point, px};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

/// 小片のテクスチャの1辺の上限（重なりを含む）。512以下ならGPUIの共有のアトラス（1,024×1,024）
/// に入る。
pub const TILE: u32 = 512;

/// 小片の位置（列・行）。
pub type Key = [u32; 2];

/// 元の画像の上の矩形（左上と右下。右下は含まない。画素）。
type Rect = [[u32; 2]; 2];

/// 元の画像を小片に分ける格子。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    /// 元の画像の寸法。
    source: [u32; 2],
    /// 小片の中身の1辺（テクスチャの1辺から、両側の縁の2画素を引いたもの）。
    step: u32,
}

impl Grid {
    /// sourceの画像を、1辺がside以下（`TILE` 以下）のテクスチャの小片に分ける。
    pub fn new(source: [u32; 2], side: u32) -> Self {
        Self {
            source: source.map(|value| value.max(1)),
            step: side.clamp(3, TILE) - 2,
        }
    }

    /// 列と行の数。
    pub fn counts(&self) -> [u32; 2] {
        self.source.map(|value| value.div_ceil(self.step))
    }

    /// 小片の中身の範囲（小片どうしで重ならず、元の画像をすき間なく覆う）。
    pub fn content(&self, key: Key) -> Rect {
        let start = key.map(|index| index * self.step);
        [
            start,
            [0, 1].map(|axis| (start[axis] + self.step).min(self.source[axis])),
        ]
    }

    /// 小片のテクスチャの範囲（元の画像の座標。中身の周りに1画素の縁。画像の外にはみ出すことがある）。
    pub fn texture(&self, key: Key) -> [[i64; 2]; 2] {
        let [start, end] = self.content(key);
        [
            start.map(|value| i64::from(value) - 1),
            end.map(|value| i64::from(value) + 1),
        ]
    }

    /// 小片のテクスチャのバイト数（BGRA）。
    pub fn bytes(&self, key: Key) -> u64 {
        let [start, end] = self.content(key);
        u64::from(end[0] - start[0] + 2) * u64::from(end[1] - start[1] + 2) * 4
    }

    /// 元の画像の範囲（画素。小数を含む。終わりは含まない）と交わる小片。行ごとに左から並べる。
    pub fn covering(&self, x: [f32; 2], y: [f32; 2]) -> Vec<Key> {
        let counts = self.counts();
        let range = |[low, high]: [f32; 2], count: u32| {
            let step = self.step as f32;
            let first = (low.max(0.) / step).floor() as u32;
            let last = ((high / step).ceil() as u32).min(count);
            first..last.max(first)
        };
        let columns = range(x, counts[0]);
        range(y, counts[1])
            .flat_map(|row| columns.clone().map(move |column| [column, row]))
            .collect()
    }
}

/// 元の画像（BGRA、先頭のフレーム）から、中身の範囲contentに1画素の縁を付けて写した画像。縁は
/// 隣の画素で、画像の外は端の画素を繰り返す。
fn copy(source: &RenderImage, content: Rect) -> Option<Arc<RenderImage>> {
    let bytes = source.as_bytes(0)?;
    let size = source.size(0);
    let [width, height] = [u32::from(size.width), u32::from(size.height)].map(|v| v as usize);
    let [[x0, y0], [x1, y1]] = content.map(|corner| corner.map(|value| value as usize));
    if x0 >= x1 || y0 >= y1 || x1 > width || y1 > height {
        return None;
    }
    let pixel = |row: usize, column: usize| {
        let at = (row * width + column) * 4;
        bytes.get(at..at + 4)
    };
    let mut pixels = Vec::with_capacity((x1 - x0 + 2) * (y1 - y0 + 2) * 4);
    for row in y0 as isize - 1..y1 as isize + 1 {
        let row = row.clamp(0, height as isize - 1) as usize;
        pixels.extend_from_slice(pixel(row, x0.saturating_sub(1))?);
        pixels.extend_from_slice(bytes.get((row * width + x0) * 4..(row * width + x1) * 4)?);
        pixels.extend_from_slice(pixel(row, x1.min(width - 1))?);
    }
    let buffer = image::RgbaImage::from_raw((x1 - x0 + 2) as u32, (y1 - y0 + 2) as u32, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// 描画が記録する、そのフレームで見えていた小片。
#[derive(Debug, Default)]
struct Seen {
    tiles: Vec<Key>,
    /// 実際に描いた（できていた）小片の数。
    drawn: usize,
    /// 見える小片の合計が上限を超えたので、縮めた画像だけを描いた。
    over: bool,
}

/// 写すスレッドへの仕事。
struct Job {
    /// これより新しい仕事が来たら（`latest` が変わったら）、残りを写さない。
    id: u64,
    epoch: u64,
    source: Arc<RenderImage>,
    grid: Grid,
    tiles: Vec<Key>,
}

/// 写し終えた小片。写せなければimageはNone（頼んだ小片の記録を必ず片付ける）。
struct Done {
    epoch: u64,
    key: Key,
    image: Option<Arc<RenderImage>>,
}

/// 1枚の元の画像の小片を、作らせ・保持し・退役させる。
#[derive(Default)]
pub struct Tiles {
    /// 写すスレッド。最初の仕事で作る。
    worker: Option<(mpsc::Sender<Job>, mpsc::Receiver<Done>)>,
    latest: Arc<AtomicU64>,
    jobs: u64,
    /// 元の画像が替わるたびに増やす。古い元の画像の小片は受け取らない。
    epoch: u64,
    source: Option<Arc<RenderImage>>,
    grid: Option<Grid>,
    budget: u64,
    ready: Arc<HashMap<Key, Arc<RenderImage>>>,
    /// 最後に見えた時刻（`clock`）。古い順に退役させる。
    used: HashMap<Key, u64>,
    clock: u64,
    /// 写させている小片（最新の仕事のうち、まだ届いていないもの）。
    requested: HashSet<Key>,
    /// 写せなかった小片。同じ元の画像の間は頼み直さない（その範囲は縮めた画像で描く）。
    failed: HashSet<Key>,
    /// 最後の `tick` の後に `prepare` した（描く要素を作った）。
    prepared: bool,
    /// 描画が記録する見える小片。比較のセッションは別のスレッドで作るので、Sendにする。
    seen: Arc<Mutex<Option<Seen>>>,
    /// 最後に記録された描画で、小片を描いたか（上限を超えて縮めた画像だけを描いたならfalse）。
    shown: bool,
}

impl Tiles {
    /// sourceを小片で描く準備をする。元の画像・格子が替わったら、前の小片を退役させる。
    /// budgetは小片の合計の上限（バイト）。描く要素に渡す `View` を返す。
    pub fn prepare(
        &mut self,
        source: &Arc<RenderImage>,
        side: u32,
        budget: u64,
        retired: &mut Vec<Arc<RenderImage>>,
    ) -> View {
        let size = source.size(0);
        let grid = Grid::new([u32::from(size.width), u32::from(size.height)], side);
        if self.source.as_ref().map(|s| s.id) != Some(source.id) || self.grid != Some(grid) {
            self.clear(retired);
            self.source = Some(source.clone());
            self.grid = Some(grid);
        }
        self.budget = budget;
        self.prepared = true;
        View {
            grid,
            ready: self.ready.clone(),
            budget,
            seen: self.seen.clone(),
        }
    }

    /// 小片をすべて退役させ、写している途中の仕事を取り消す。
    pub fn clear(&mut self, retired: &mut Vec<Arc<RenderImage>>) {
        self.epoch += 1;
        self.cancel();
        self.source = None;
        self.grid = None;
        retired.extend(self.ready.values().cloned());
        self.ready = Arc::default();
        self.used.clear();
        self.failed.clear();
        self.prepared = false;
        self.take_seen();
        self.shown = false;
    }

    /// 写している途中の仕事の残りを写させない。
    fn cancel(&mut self) {
        self.jobs += 1;
        self.latest.store(self.jobs, Ordering::Relaxed);
        self.requested.clear();
    }

    fn take_seen(&self) -> Option<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 小片を持っている・作らせている。
    pub fn active(&self) -> bool {
        self.source.is_some()
    }

    /// 最後の描画で小片を描いた（ステータスバーに出す）。
    pub fn shown(&self) -> bool {
        self.source.is_some() && self.shown
    }

    /// 保持している小片。台帳とGPU画像の再利用判定に使う。
    pub fn ready_images(&self) -> impl Iterator<Item = &Arc<RenderImage>> {
        self.ready.values()
    }

    /// 保持している小片のバイト数。
    pub fn bytes(&self) -> u64 {
        self.ready
            .values()
            .map(|image| crate::memory::image_bytes(image))
            .sum()
    }

    #[cfg(any(test, feature = "ui-smoke"))]
    pub fn ready_ids(&self) -> HashMap<Key, ImageId> {
        self.ready
            .iter()
            .map(|(key, image)| (*key, image.id))
            .collect()
    }

    /// 写し終えた小片を受け取り、描画が記録した見える小片から、足りないものを写させ、上限を
    /// 超えた分を古い順に退役させる。状態が変わったら（描き直しが要るなら）true。
    pub fn tick(&mut self, retired: &mut Vec<Arc<RenderImage>>) -> bool {
        let mut changed = false;
        let mut lost = false;
        if let Some((_, receiver)) = &self.worker {
            loop {
                let done = match receiver.try_recv() {
                    Ok(done) => done,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        lost = true;
                        break;
                    }
                };
                if done.epoch != self.epoch || self.source.is_none() {
                    continue;
                }
                self.requested.remove(&done.key);
                let Some(image) = done.image else {
                    self.failed.insert(done.key);
                    continue;
                };
                self.used.insert(done.key, self.clock);
                if let Some(old) = Arc::make_mut(&mut self.ready).insert(done.key, image) {
                    retired.push(old);
                }
                changed = true;
            }
        }
        if lost {
            // 写すスレッドが終わった（異常終了）。頼んだ小片は届かないので、次の仕事で作り直す。
            self.worker = None;
            self.requested.clear();
        }
        let prepared = std::mem::take(&mut self.prepared);
        let seen = self.take_seen();
        let (Some(source), Some(grid)) = (self.source.clone(), self.grid) else {
            return changed;
        };
        // 準備したのに描かなかった（比較の、今の表示方法で隠れているメンバー）なら、何も見えて
        // いない。描画も準備もしていなければ（画面が更新されていない）、そのままにする。
        let seen = match seen {
            Some(seen) => seen,
            None if prepared => Seen::default(),
            None => return changed,
        };
        self.clock += 1;
        let shown = !seen.over && seen.drawn > 0;
        changed |= shown != self.shown;
        self.shown = shown;
        let visible: HashSet<Key> = seen.tiles.iter().copied().collect();
        for key in &visible {
            if self.ready.contains_key(key) {
                self.used.insert(*key, self.clock);
            }
        }
        // 見えていて、まだ無い小片を写させる（見えた順。前の仕事の残りは置き換える）。見えて
        // いる小片がそろったら、前の仕事の残り（もう見えていない小片）は写させない。
        let mut missing = Vec::new();
        for key in &seen.tiles {
            if !self.ready.contains_key(key) && !self.failed.contains(key) && !missing.contains(key)
            {
                missing.push(*key);
            }
        }
        if missing.is_empty() {
            if !self.requested.is_empty() {
                self.cancel();
            }
        } else if missing.iter().copied().collect::<HashSet<_>>() != self.requested {
            self.send(source, grid, missing);
        }
        // 上限を超えた分を、見えていない小片から古い順に退役させる。
        let mut held: u64 = self.ready.keys().map(|key| grid.bytes(*key)).sum::<u64>()
            + self
                .requested
                .iter()
                .map(|key| grid.bytes(*key))
                .sum::<u64>();
        if held > self.budget {
            let mut idle: Vec<(u64, Key)> = self
                .ready
                .keys()
                .filter(|key| !visible.contains(*key))
                .map(|key| (self.used.get(key).copied().unwrap_or(0), *key))
                .collect();
            idle.sort_unstable();
            for (_, key) in idle {
                if held <= self.budget {
                    break;
                }
                if let Some(image) = Arc::make_mut(&mut self.ready).remove(&key) {
                    held -= grid.bytes(key);
                    self.used.remove(&key);
                    retired.push(image);
                    changed = true;
                }
            }
        }
        changed
    }

    fn send(&mut self, source: Arc<RenderImage>, grid: Grid, tiles: Vec<Key>) {
        let (sender, _) = self.worker.get_or_insert_with(|| {
            let (sender, jobs) = mpsc::channel::<Job>();
            let (finished, receiver) = mpsc::channel();
            let latest = self.latest.clone();
            std::thread::spawn(move || {
                while let Ok(mut job) = jobs.recv() {
                    // 溜まった仕事は最新のものだけを行う。
                    while let Ok(newer) = jobs.try_recv() {
                        job = newer;
                    }
                    for key in job.tiles {
                        if latest.load(Ordering::Relaxed) != job.id {
                            break;
                        }
                        let done = Done {
                            epoch: job.epoch,
                            key,
                            image: copy(&job.source, job.grid.content(key)),
                        };
                        if finished.send(done).is_err() {
                            return;
                        }
                    }
                }
            });
            (sender, receiver)
        });
        self.jobs += 1;
        self.latest.store(self.jobs, Ordering::Relaxed);
        let requested = tiles.iter().copied().collect();
        let job = Job {
            id: self.jobs,
            epoch: self.epoch,
            source,
            grid,
            tiles,
        };
        if sender.send(job).is_ok() {
            self.requested = requested;
        } else {
            // 写すスレッドが終わっていた。次の `tick` で作り直して頼む。
            self.worker = None;
            self.requested.clear();
        }
    }
}

/// 描く要素に渡す、小片の今の状態。
#[derive(Clone)]
pub struct View {
    grid: Grid,
    ready: Arc<HashMap<Key, Arc<RenderImage>>>,
    budget: u64,
    seen: Arc<Mutex<Option<Seen>>>,
}

/// 小片を1枚描いた・描けなかった結果。`gpu_limit` が描けなかった画像を記録するのに使う。
pub type Painted = (Arc<RenderImage>, gpui::Result<()>);

impl View {
    /// boundsに元の画像全体を置いたとして、見える小片を描く。まだ無い小片の範囲には、reducedの
    /// 同じ部分を描く。見える小片の合計が上限を超えるなら、reducedだけを全体に描く。見えていた
    /// 小片を記録する。描いた画像ごとの結果を返す。
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        reduced: Option<&Arc<RenderImage>>,
        grayscale: bool,
        window: &mut Window,
    ) -> Vec<Painted> {
        let mut painted = Vec::new();
        let mut draw = |window: &mut Window, clip, place, image: &Arc<RenderImage>| {
            let result =
                window.paint_image(clip, place, Corners::default(), image.clone(), 0, grayscale);
            painted.push((image.clone(), result));
        };
        let mut seen = Seen::default();
        let visible = bounds.intersect(&window.content_mask().bounds);
        if visible.size.width > px(0.) && visible.size.height > px(0.) {
            // 論理ピクセルあたりの元の画像の画素。
            let scale = [
                self.grid.source[0] as f32 / f32::from(bounds.size.width).max(f32::EPSILON),
                self.grid.source[1] as f32 / f32::from(bounds.size.height).max(f32::EPSILON),
            ];
            let tiles = self.grid.covering(
                [
                    f32::from(visible.left() - bounds.left()) * scale[0],
                    f32::from(visible.right() - bounds.left()) * scale[0],
                ],
                [
                    f32::from(visible.top() - bounds.top()) * scale[1],
                    f32::from(visible.bottom() - bounds.top()) * scale[1],
                ],
            );
            let bytes: u64 = tiles.iter().map(|key| self.grid.bytes(*key)).sum();
            if bytes > self.budget {
                seen.over = true;
                if let Some(reduced) = reduced {
                    draw(window, bounds, bounds, reduced);
                }
            } else {
                let place = |[start, end]: [[i64; 2]; 2]| {
                    let corner = |value: [i64; 2]| {
                        point(
                            bounds.left() + px(value[0] as f32 / scale[0]),
                            bounds.top() + px(value[1] as f32 / scale[1]),
                        )
                    };
                    Bounds::from_corners(corner(start), corner(end))
                };
                for key in tiles {
                    let content = place(self.grid.content(key).map(|corner| corner.map(i64::from)));
                    match self.ready.get(&key) {
                        Some(tile) => {
                            draw(window, content, place(self.grid.texture(key)), tile);
                            seen.drawn += 1;
                        }
                        // 縮めた画像は全体の大きさのまま描き、小片の範囲で切り抜く（部分を
                        // 切り出すと、GPUIが縮めた画像の画素の単位に丸めて位置がずれる）。
                        None => {
                            if let Some(reduced) = reduced {
                                let mask = ContentMask {
                                    bounds: device_mask(content, window.scale_factor()),
                                };
                                window.with_content_mask(Some(mask), |window| {
                                    draw(window, bounds, bounds, reduced)
                                });
                            }
                        }
                    }
                    seen.tiles.push(key);
                }
            }
        }
        let mut record = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let record = record.get_or_insert_default();
        record.tiles.extend(seen.tiles);
        record.drawn += seen.drawn;
        record.over |= seen.over;
        painted
    }
}

/// rectを、GPUIが画像を描くときと同じ丸め（辺ごとに装置の画素へ、0.5は0の方へ）でそろえた
/// 切り抜きの範囲。GPUIは切り抜きを外向きに丸める（近い辺は切り捨て、遠い辺は切り上げ）ので、
/// 浮動小数の誤差で1画素広がらないよう、わずかに内側へ寄せる。隣の小片と重ならず（半透明の
/// 画像でアルファが重ならない）、すき間もできない。
fn device_mask(rect: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
    let snap = |value: Pixels| {
        let device = f32::from(value) * scale;
        (device.abs() - 0.5).ceil().copysign(device)
    };
    let [left, top, right, bottom] = [
        snap(rect.left()),
        snap(rect.top()),
        snap(rect.right()),
        snap(rect.bottom()),
    ];
    let inset = 1. / 64.;
    Bounds::from_corners(
        point(px((left + inset) / scale), px((top + inset) / scale)),
        point(
            px(((right - inset) / scale).max((left + inset) / scale)),
            px(((bottom - inset) / scale).max((top + inset) / scale)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 画素ごとに違う値の合成の模様（BGRA。x・yとその組み合わせ）。
    fn pattern(width: u32, height: u32) -> Arc<RenderImage> {
        let pixels = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([x as u8, y as u8, (x / 256 + y / 256 * 16) as u8, 255])
        });
        Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
    }

    #[test]
    fn the_grid_covers_the_image_once_with_a_border_around_each_tile() {
        for (source, side) in [([200, 120], 64), ([1000, 513], 2048), ([510, 510], 512)] {
            let grid = Grid::new(source, side);
            let counts = grid.counts();
            let mut covered = vec![0u8; (source[0] * source[1]) as usize];
            for row in 0..counts[1] {
                for column in 0..counts[0] {
                    let key = [column, row];
                    let [start, end] = grid.content(key);
                    for y in start[1]..end[1] {
                        for x in start[0]..end[0] {
                            covered[(y * source[0] + x) as usize] += 1;
                        }
                    }
                    let [low, high] = grid.texture(key);
                    for axis in 0..2 {
                        let side = i64::from(side.min(TILE));
                        assert!(high[axis] - low[axis] <= side, "{source:?} {key:?}");
                        assert_eq!(i64::from(start[axis]) - low[axis], 1);
                        assert_eq!(high[axis] - i64::from(end[axis]), 1);
                    }
                    assert_eq!(
                        grid.bytes(key),
                        ((high[0] - low[0]) * (high[1] - low[1]) * 4) as u64
                    );
                }
            }
            assert!(covered.iter().all(|count| *count == 1), "{source:?}");
        }
        // 上限64は中身62の4×2、512は中身510。
        assert_eq!(Grid::new([200, 120], 64).counts(), [4, 2]);
        assert_eq!(Grid::new([510, 511], 16384).counts(), [1, 2]);
    }

    #[test]
    fn tiles_hold_the_source_pixels_and_repeat_the_image_edge_in_the_border() {
        let source = pattern(300, 200);
        let grid = Grid::new([300, 200], 64);
        let bytes = source.as_bytes(0).unwrap();
        for key in [[0, 0], [1, 1], [4, 3], [2, 0]] {
            let [start, end] = grid.texture(key);
            let tile = copy(&source, grid.content(key)).unwrap();
            let size = tile.size(0);
            let width = end[0] - start[0];
            assert_eq!(
                [
                    i64::from(u32::from(size.width)),
                    i64::from(u32::from(size.height))
                ],
                [width, end[1] - start[1]]
            );
            let pixels = tile.as_bytes(0).unwrap();
            for y in start[1]..end[1] {
                for x in start[0]..end[0] {
                    // 画像の外の縁は、いちばん近い端の画素。
                    let [sx, sy] = [x.clamp(0, 299), y.clamp(0, 199)];
                    let from = ((sy * 300 + sx) * 4) as usize;
                    let to = (((y - start[1]) * width + x - start[0]) * 4) as usize;
                    assert_eq!(pixels[to..to + 4], bytes[from..from + 4], "{key:?} {x},{y}");
                }
            }
        }
    }

    #[test]
    fn covering_picks_the_tiles_a_range_touches() {
        let grid = Grid::new([200, 120], 64);
        // 中身は62画素ごと。端に触れるだけの小片は選ばない。
        assert_eq!(grid.covering([0., 62.], [0., 62.]), [[0, 0]]);
        assert_eq!(
            grid.covering([61.5, 124.5], [10., 20.]),
            [[0, 0], [1, 0], [2, 0]]
        );
        assert_eq!(grid.covering([0., 200.], [0., 120.]).len(), 8);
        // 画像の外は切り詰める。
        assert_eq!(grid.covering([-10., 5000.], [100., 500.]).len(), 4);
        assert!(grid.covering([300., 400.], [0., 10.]).is_empty());
    }

    /// 写し終えるまでtickを繰り返す。
    fn settle(tiles: &mut Tiles, retired: &mut Vec<Arc<RenderImage>>) {
        for _ in 0..500 {
            tiles.tick(retired);
            if tiles.requested.is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("tiles were not copied");
    }

    /// 描画の記録を、見えて描いた小片の一覧として入れる。
    fn see(view: &View, tiles: &[Key]) {
        let mut seen = view.seen.lock().unwrap();
        let seen = seen.get_or_insert_default();
        seen.tiles.extend(tiles);
        seen.drawn += tiles
            .iter()
            .filter(|key| view.ready.contains_key(*key))
            .count();
    }

    #[test]
    fn visible_tiles_are_copied_and_old_ones_retired_within_the_budget() {
        let source = pattern(200, 120);
        let mut tiles = Tiles::default();
        let mut retired = Vec::new();
        // 中身62×62に縁を付けた64×64の小片を3枚まで持てる上限。
        let budget = 3 * 64 * 64 * 4;
        let view = tiles.prepare(&source, 64, budget, &mut retired);
        assert!(tiles.active() && !tiles.shown());
        // 描画の記録が無く、準備した後なら、何も見えていないとして何も写さない。
        assert!(!tiles.tick(&mut retired));
        assert!(tiles.ready.is_empty() && tiles.worker.is_none());
        see(&view, &[[0, 0], [1, 0]]);
        settle(&mut tiles, &mut retired);
        // まだ小片を1枚も描いていない（縮めた画像で代わりに描いた）間は、小片で描いたとしない。
        assert!(!tiles.shown());
        let first = tiles.ready_ids();
        assert_eq!(first.len(), 2);
        assert_eq!(
            tiles.ready[&[1, 0]].size(0),
            gpui::size(gpui::DevicePixels(64), gpui::DevicePixels(64))
        );
        let view = tiles.prepare(&source, 64, budget, &mut retired);
        see(&view, &[[0, 0], [1, 0]]);
        tiles.tick(&mut retired);
        assert!(tiles.shown());
        // 見えていた小片は残し、上限を超えた分は見えていない古いものから退役させる。
        let view = tiles.prepare(&source, 64, budget, &mut retired);
        see(&view, &[[2, 0], [3, 0]]);
        settle(&mut tiles, &mut retired);
        let view = tiles.prepare(&source, 64, budget, &mut retired);
        see(&view, &[[2, 0], [3, 0]]);
        tiles.tick(&mut retired);
        assert!(retired.iter().any(|image| image.id == first[&[0, 0]]));
        assert!(tiles.ready.contains_key(&[2, 0]) && tiles.ready.contains_key(&[3, 0]));
        assert!(tiles.bytes() <= budget, "{}", tiles.bytes());
        // 同じ元の画像なら、小片を作り直さない。
        let kept = tiles.ready_ids();
        let _ = tiles.prepare(&source, 64, budget, &mut retired);
        assert_eq!(tiles.ready_ids(), kept);
        tiles.clear(&mut retired);
        assert!(!tiles.active() && tiles.ready.is_empty());
    }

    #[test]
    fn tiles_of_a_previous_source_are_not_accepted() {
        let first = pattern(200, 120);
        // 画素が違う2枚目（左右反転の模様）。
        let pixels = image::RgbaImage::from_fn(200, 120, |x, y| {
            image::Rgba([(199 - x) as u8, y as u8, 7, 255])
        });
        let second = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
        let mut tiles = Tiles::default();
        let mut retired = Vec::new();
        let view = tiles.prepare(&first, 64, u64::MAX, &mut retired);
        see(&view, &[[0, 0], [1, 0], [2, 0], [3, 0]]);
        tiles.tick(&mut retired);
        assert_eq!(tiles.requested.len(), 4);
        // 写し終えて届いたまま受け取っていない間に、元の画像が替わる。
        std::thread::sleep(std::time::Duration::from_millis(200));
        let view = tiles.prepare(&second, 64, u64::MAX, &mut retired);
        assert!(tiles.requested.is_empty());
        tiles.tick(&mut retired);
        assert!(
            tiles.ready.is_empty(),
            "tiles of the previous source were accepted"
        );
        see(&view, &[[0, 1]]);
        settle(&mut tiles, &mut retired);
        assert_eq!(tiles.ready.len(), 1);
        // 小片の(0,0)は元の画像の(-1,61)、つまり端の繰り返しで(0,61)。
        let pixel = &tiles.ready[&[0, 1]].as_bytes(0).unwrap()[..4];
        let at = 61 * 200 * 4;
        assert_eq!(pixel, &second.as_bytes(0).unwrap()[at..at + 4]);
        assert_ne!(pixel, &first.as_bytes(0).unwrap()[at..at + 4]);
    }

    #[test]
    fn prepared_but_unpainted_tiles_are_not_shown_and_keep_to_the_budget() {
        let source = pattern(200, 120);
        let mut tiles = Tiles::default();
        let mut retired = Vec::new();
        let view = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        see(&view, &[[0, 0], [1, 0], [2, 0]]);
        settle(&mut tiles, &mut retired);
        let view = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        see(&view, &[[0, 0], [1, 0], [2, 0]]);
        tiles.tick(&mut retired);
        assert!(tiles.shown() && tiles.ready.len() == 3);
        // 準備したのに描かなかった（比較の隠れたメンバー）。小片で描いたとはせず、上限が
        // 下がったら、見えていない小片として退役させる。
        let _ = tiles.prepare(&source, 64, 64 * 64 * 4, &mut retired);
        assert!(tiles.tick(&mut retired));
        assert!(!tiles.shown());
        assert_eq!(tiles.ready.len(), 1);
        // 描画も準備もしていなければ、何も変えない。
        assert!(!tiles.tick(&mut retired));
        assert_eq!(tiles.ready.len(), 1);
    }

    #[test]
    fn leftover_requests_are_cancelled_and_failed_tiles_are_not_requested_again() {
        let source = pattern(200, 120);
        let mut tiles = Tiles::default();
        let mut retired = Vec::new();
        let view = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        see(&view, &[[0, 0], [1, 0], [2, 0], [3, 0], [0, 1], [1, 1]]);
        tiles.tick(&mut retired);
        assert_eq!(tiles.requested.len(), 6);
        // 見える小片がそろっている（何も見えていない）なら、前の仕事の残りは写させない。
        let _ = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        tiles.tick(&mut retired);
        assert!(tiles.requested.is_empty());
        // 写せなかった小片は記録を片付け、同じ元の画像の間は頼み直さない。
        let (sender, receiver) = mpsc::channel();
        tiles.worker = Some((mpsc::channel().0, receiver));
        sender
            .send(Done {
                epoch: tiles.epoch,
                key: [3, 1],
                image: None,
            })
            .unwrap();
        tiles.requested.insert([3, 1]);
        let view = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        see(&view, &[[3, 1]]);
        tiles.tick(&mut retired);
        assert!(tiles.requested.is_empty() && tiles.failed.contains(&[3, 1]));
        // 写すスレッドが終わっていたら、次の仕事で作り直す。
        drop(sender);
        tiles.failed.clear();
        let view = tiles.prepare(&source, 64, u64::MAX, &mut retired);
        see(&view, &[[3, 1]]);
        tiles.tick(&mut retired);
        assert!(tiles.worker.is_none() || tiles.requested.contains(&[3, 1]));
        settle(&mut tiles, &mut retired);
        assert!(tiles.ready.contains_key(&[3, 1]));
    }

    #[test]
    fn over_budget_views_are_recorded_without_requests() {
        let source = pattern(200, 120);
        let mut tiles = Tiles::default();
        let mut retired = Vec::new();
        let view = tiles.prepare(&source, 64, 1, &mut retired);
        view.seen.lock().unwrap().get_or_insert_default().over = true;
        tiles.tick(&mut retired);
        assert!(!tiles.shown() && tiles.requested.is_empty() && tiles.worker.is_none());
    }

    #[test]
    fn masks_snap_like_gpui_and_never_grow_past_a_device_pixel() {
        let rect = |left: f32, top: f32, right: f32, bottom: f32| {
            Bounds::from_corners(point(px(left), px(top)), point(px(right), px(bottom)))
        };
        for scale in [1., 1.25, 1.5, 2.] {
            for (left, right) in [(0., 62.), (10.4, 72.6), (99.5, 161.5), (3.2, 3.3)] {
                let mask = device_mask(rect(left, 0., right, 10.), scale);
                let round = |value: f32| ((value * scale).abs() - 0.5).ceil();
                if round(left) == round(right) {
                    // 装置の画素に満たない範囲は空（GPUIは空の切り抜きの中に何も描かない）。
                    assert!(mask.is_empty(), "{scale} {left} {right}");
                    continue;
                }
                // GPUIの切り抜き（外向きの丸め）と、画像の辺の丸め（0.5は0の方へ）が一致する。
                let floor = (f32::from(mask.left()) * scale).floor();
                let ceil = (f32::from(mask.right()) * scale).ceil();
                assert_eq!(floor, round(left), "{scale} {left}");
                assert_eq!(ceil, round(right), "{scale} {right}");
            }
        }
    }
}
