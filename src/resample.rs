//! 表示専用のリサイズ（補間）。元画像の画素は、保存・コピーと倍率の変更のために残す。
//! 文字・図形を含むPDFのページを拡大するときは、補間の代わりに表示解像度で描き直す。
use crate::i18n::tr;
use crate::{helpers::Helpers, pdf};
use gpui::{ImageId, RenderImage};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

/// 表示補間の方式。GpuはCPUで補間せず、元画像をGPUの線形補間で拡大縮小する。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    #[default]
    Gpu,
    Nearest,
    Linear,
    Cubic,
    Lanczos3,
}
impl Algorithm {
    pub const ALL: [Self; 5] = [
        Self::Gpu,
        Self::Nearest,
        Self::Linear,
        Self::Cubic,
        Self::Lanczos3,
    ];
    pub fn label(self) -> String {
        match self {
            Self::Gpu => tr!("gpu-linear"),
            Self::Nearest => tr!("nearest"),
            Self::Linear => tr!("bilinear"),
            Self::Cubic => tr!("bicubic"),
            Self::Lanczos3 => tr!("lanczos3"),
        }
    }
    pub fn next(self, direction: i32) -> Self {
        let index = Self::ALL.iter().position(|v| *v == self).unwrap_or(0) as i32;
        Self::ALL[(index + direction.signum()).rem_euclid(Self::ALL.len() as i32) as usize]
    }
    fn filter(self) -> image::imageops::FilterType {
        use image::imageops::FilterType::*;
        match self {
            Self::Gpu | Self::Linear => Triangle,
            Self::Nearest => Nearest,
            Self::Cubic => CatmullRom,
            Self::Lanczos3 => Lanczos3,
        }
    }
}
/// 補間の出力の上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// 出力の全フレームの合計のバイト数。
    pub bytes: u64,
    /// GPUが載せられるテクスチャの1辺（`gpu_limit`）。出力の1辺がこれを超えるなら補間しない。
    /// 元の画像の1辺がこれを超えるなら、元の画像はGPUへ渡せないので、収まるよう縮めて描く。
    pub side: u32,
}

/// 集合の画像（先頭のフレーム）の1辺が、GPUのテクスチャの上限を超える。
pub fn exceeds(sources: &[Arc<RenderImage>], side: u32) -> bool {
    sources.first().is_some_and(|source| {
        let size = source.size(0);
        u32::from(size.width) > side || u32::from(size.height) > side
    })
}

/// 元の画像がGPUのテクスチャに載らないときに描く寸法。元の寸法を、縦横比を保ったまま
/// テクスチャの1辺と出力の上限（全フレームの合計）に収めた最大の寸法（1辺は1以上）。
fn reduced_size(source: [u32; 2], limits: Limits, frames: u64) -> [u32; 2] {
    let [width, height] = source.map(|side| f64::from(side.max(1)));
    let side = f64::from(limits.side.max(1));
    let bytes = width * height * 4. * frames.max(1) as f64;
    let scale = (side / width)
        .min(side / height)
        .min((limits.bytes as f64 / bytes).sqrt())
        .min(1.);
    [width, height].map(|value| ((value * scale).floor() as u32).max(1))
}

/// 補間対象の画像の集合を識別する。静止画は1枚、アニメーションは全チャンク。
/// 先頭の `ImageId` は集合ごとに一意で、チャンクの並びは変わらない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    source: ImageId,
    count: usize,
    width: u32,
    height: u32,
    algorithm: Algorithm,
    /// 補間ではなくPDFのページを描き直す（方式は使わない）。
    vector: bool,
}
type Images = Arc<[Arc<RenderImage>]>;
/// 表示解像度で描き直せるPDFのページ（文字・図形を含むページ、またはその見開き）。
#[derive(Clone, Debug, PartialEq)]
pub struct Vector {
    pub path: std::path::PathBuf,
    pub page: u32,
    /// ページの論理寸法（pt）。
    pub size: [f32; 2],
    /// 見開きなら2ページ目と並べ方。
    pub spread: Option<crate::pipeline::Spread>,
    /// 利用者の追加回転。描いた後に反映する。
    pub turns: u8,
}
struct Request {
    key: Key,
    sources: Images,
    /// 描き直すページと、描かせるクライアント。
    vector: Option<(Vector, Arc<Helpers>)>,
    generation: u64,
}
/// PDFのページをwidth×height（追加回転後の寸法）で描き直す。
fn redraw(
    client: &pdf::Client,
    vector: &Vector,
    width: u32,
    height: u32,
    cancelled: impl Fn() -> bool,
) -> Result<Arc<RenderImage>, String> {
    let (width, height) = if vector.turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    let draw = |page, width, height| {
        client
            .render(
                &vector.path,
                page,
                pdf::Mode::Size { width, height },
                pdf::Class::Display,
                &cancelled,
            )
            .map(|rendered| rendered.pixels)
            .map_err(crate::failure::message)
    };
    let pixels = match vector.spread {
        None => draw(vector.page, width, height)?,
        Some(spread) => {
            // 見開きは2ページを同じ倍率で描き、パイプラインの合成と同じく上揃えで並べる。
            let scale = (width as f32 / (vector.size[0] + spread.size[0]))
                .min(height as f32 / vector.size[1].max(spread.size[1]));
            let pixels = |size: [f32; 2]| {
                (
                    ((size[0] * scale).round() as u32).max(1),
                    ((size[1] * scale).round() as u32).max(1),
                )
            };
            let (w1, h1) = pixels(vector.size);
            let (mut w2, h2) = pixels(spread.size);
            // 幅で倍率が決まったときは、丸めの端数を2ページ目に寄せて要求の幅に合わせる。
            if (width as f32 / (vector.size[0] + spread.size[0]) - scale).abs() < f32::EPSILON {
                w2 = width.saturating_sub(w1).max(1);
            }
            let first = draw(vector.page, w1, h1)?;
            let second = draw(spread.page, w2, h2)?;
            let mut canvas = image::RgbaImage::new(w1 + w2, h1.max(h2));
            let (x1, x2) = if spread.rtl { (w2, 0) } else { (0, w1) };
            image::imageops::replace(&mut canvas, &first, i64::from(x1), 0);
            image::imageops::replace(&mut canvas, &second, i64::from(x2), 0);
            canvas
        }
    };
    let pixels = match vector.turns % 4 {
        1 => image::imageops::rotate90(&pixels),
        2 => image::imageops::rotate180(&pixels),
        3 => image::imageops::rotate270(&pixels),
        _ => pixels,
    };
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
struct Response {
    key: Key,
    result: Result<Images, String>,
}

/// 1枚の画像の全フレームをCPUで補間する。cancelledはフレームごとに確認する。
/// 面積平均で縮める（GPUのテクスチャに載らない元の画像を、上限に収める）。乗算済みのアルファで
/// 平均する（透明な画素の色が縁ににじまない）。8bitのまま行ごとに足すので、元の画像の写しや
/// 浮動小数の作業バッファーを作らない（確保は出力と1行分の和だけ）。bytesはBGRAかRGBA
/// （色の並びは問わない。アルファは4番目）。sourceより大きい寸法では最近傍で拡大する。
fn area_average(
    bytes: &[u8],
    source: [u32; 2],
    target: [u32; 2],
    cancelled: &impl Fn() -> bool,
) -> Result<image::RgbaImage, String> {
    let [source_width, source_height] = source.map(|side| side as usize);
    let [width, height] = target.map(|side| side.max(1) as usize);
    if source_width == 0 || source_height == 0 || bytes.len() < source_width * source_height * 4 {
        return Err(tr!("dimensions-invalid"));
    }
    // 出力の1列・1行が覆う、元の画像の範囲（終わりを含まない）。
    let span = |index: usize, output: usize, input: usize| {
        let start = index * input / output;
        (start, ((index + 1) * input / output).max(start + 1))
    };
    let columns: Vec<_> = (0..width).map(|x| span(x, width, source_width)).collect();
    let mut output = vec![0u8; width * height * 4];
    let mut sums = vec![[0u64; 4]; width];
    for y in 0..height {
        if y % 32 == 0 && cancelled() {
            return Err("cancelled".into());
        }
        let (top, bottom) = span(y, height, source_height);
        sums.fill([0; 4]);
        let rows = &bytes[top * source_width * 4..bottom * source_width * 4];
        for row in rows.chunks_exact(source_width * 4) {
            for (sum, &(left, right)) in sums.iter_mut().zip(&columns) {
                for pixel in row[left * 4..right * 4].as_chunks::<4>().0 {
                    let alpha = u64::from(pixel[3]);
                    sum[0] += u64::from(pixel[0]) * alpha;
                    sum[1] += u64::from(pixel[1]) * alpha;
                    sum[2] += u64::from(pixel[2]) * alpha;
                    sum[3] += alpha;
                }
            }
        }
        let line = &mut output[y * width * 4..(y + 1) * width * 4];
        let pixels = line.as_chunks_mut::<4>().0.iter_mut();
        for ((out, sum), &(left, right)) in pixels.zip(&sums).zip(&columns) {
            let count = ((right - left) * (bottom - top)) as u64;
            let alpha = (sum[3] + count / 2) / count;
            if alpha == 0 {
                continue;
            }
            // 色は乗算済みの和をアルファの和で割る（どちらも同じ範囲の和）。
            for channel in 0..3 {
                out[channel] = ((sum[channel] + sum[3] / 2) / sum[3]) as u8;
            }
            out[3] = alpha as u8;
        }
    }
    image::RgbaImage::from_raw(width as u32, height as u32, output)
        .ok_or_else(|| tr!("dimensions-invalid"))
}

fn resize(
    source: &RenderImage,
    width: u32,
    height: u32,
    algorithm: Algorithm,
    cancelled: impl Fn() -> bool,
) -> Result<Arc<RenderImage>, String> {
    let mut frames = Vec::new();
    for index in 0..source.frame_count() {
        if cancelled() {
            return Err("cancelled".into());
        }
        let dimensions = source.size(index);
        let bytes = source.as_bytes(index).ok_or(tr!("frame-missing"))?;
        if algorithm == Algorithm::Gpu {
            let size = [u32::from(dimensions.width), u32::from(dimensions.height)];
            let pixels = area_average(bytes, size, [width, height], &cancelled)?;
            frames.push(image::Frame::from_parts(pixels, 0, 0, source.delay(index)));
            continue;
        }
        let original = image::RgbaImage::from_raw(
            u32::from(dimensions.width),
            u32::from(dimensions.height),
            bytes.to_vec(),
        )
        .ok_or(tr!("dimensions-invalid"))?;
        let pixels = if algorithm == Algorithm::Nearest {
            image::imageops::resize(&original, width, height, algorithm.filter())
        } else {
            // imageの浮動小数点リサンプラーは、全チャンネルを0〜1に切り詰める。
            // BGRAを0〜1に正規化してからアルファを乗算し、補間後に8bitへ戻す。
            // 乗算済みアルファで補間すると、透明部分のRGBが縁ににじまない。
            let premultiplied =
                image::Rgba32FImage::from_fn(original.width(), original.height(), |x, y| {
                    let p = original.get_pixel(x, y).0;
                    let a = p[3] as f32 / 255.;
                    image::Rgba([
                        p[0] as f32 / 255. * a,
                        p[1] as f32 / 255. * a,
                        p[2] as f32 / 255. * a,
                        a,
                    ])
                });
            let scaled = image::imageops::resize(&premultiplied, width, height, algorithm.filter());
            image::RgbaImage::from_fn(width, height, |x, y| {
                let p = scaled.get_pixel(x, y).0;
                let a = p[3].clamp(0., 1.);
                if a < 0.5 / 255. {
                    image::Rgba([0, 0, 0, 0])
                } else {
                    image::Rgba([
                        (p[0] * 255. / a).clamp(0., 255.).round() as u8,
                        (p[1] * 255. / a).clamp(0., 255.).round() as u8,
                        (p[2] * 255. / a).clamp(0., 255.).round() as u8,
                        (a * 255.).round() as u8,
                    ])
                }
            })
        };
        frames.push(image::Frame::from_parts(pixels, 0, 0, source.delay(index)));
    }
    if cancelled() {
        return Err("cancelled".into());
    }
    Ok(Arc::new(RenderImage::new(frames)))
}

/// 表示専用リサイズの要求と結果を管理する。
/// 退役した画像は呼び出し元へ返し、GPUからの遅延解放はViewerが担う。
pub struct State {
    sender: mpsc::Sender<Request>,
    receiver: mpsc::Receiver<Response>,
    active: Arc<AtomicU64>,
    generation: u64,
    wanted: Option<(Key, Images)>,
    /// wantedがPDFのページの描き直しなら、そのページ。
    wanted_vector: Option<(Vector, Arc<Helpers>)>,
    since: Instant,
    sent: bool,
    ready: Option<(Key, Images)>,
    /// CPU補間を選んでいるのに、GPUで拡大縮小している（出力が上限を超える、全フレームを
    /// 保持していないアニメーション、逼迫の段階2）。ステータスバーに表示する。
    pub fallback: bool,
    /// 元の画像の1辺がGPUのテクスチャの上限（値）を超えるので、上限に収めて縮めた画像を描く。
    /// 縮めた画像ができるまで、元の画像は描かない（GPUIが描けない）。ステータスバーに表示する。
    pub reduced: Option<u32>,
    pub error: Option<String>,
}
impl Default for State {
    fn default() -> Self {
        let (sender, input) = mpsc::channel::<Request>();
        let (output, receiver) = mpsc::channel();
        let active = Arc::new(AtomicU64::new(0));
        let cancellation = active.clone();
        std::thread::spawn(move || {
            while let Ok(mut request) = input.recv() {
                // 溜まった要求は最新のものだけを処理する。世代が変わった要求と結果は捨てる。
                while let Ok(newer) = input.try_recv() {
                    request = newer;
                }
                if cancellation.load(Ordering::Relaxed) != request.generation {
                    continue;
                }
                let cancelled = || cancellation.load(Ordering::Relaxed) != request.generation;
                let result = if let Some((vector, helpers)) = &request.vector {
                    redraw(
                        &helpers.pdf,
                        vector,
                        request.key.width,
                        request.key.height,
                        cancelled,
                    )
                    .map(|image| Images::from(vec![image]))
                } else {
                    request
                        .sources
                        .iter()
                        .map(|source| {
                            resize(
                                source,
                                request.key.width,
                                request.key.height,
                                request.key.algorithm,
                                cancelled,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map(Images::from)
                };
                if cancellation.load(Ordering::Relaxed) == request.generation
                    && output
                        .send(Response {
                            key: request.key,
                            result,
                        })
                        .is_err()
                {
                    break;
                }
            }
        });
        Self {
            sender,
            receiver,
            active,
            generation: 0,
            wanted: None,
            wanted_vector: None,
            since: Instant::now(),
            sent: false,
            ready: None,
            fallback: false,
            reduced: None,
            error: None,
        }
    }
}
impl State {
    #[cfg(feature = "ui-smoke")]
    pub fn ready_image(&self) -> Option<&RenderImage> {
        self.ready.as_ref().map(|(_, images)| images[0].as_ref())
    }
    #[cfg(any(test, feature = "ui-smoke"))]
    pub fn ready_id(&self) -> Option<ImageId> {
        self.ready.as_ref().map(|(_, images)| images[0].id)
    }
    /// 元の画像を上限に収めて縮めているとき（`reduced`）、縮めた画像の寸法（できる前も決まっている）。
    /// これより大きく表示するときは、元の画像の小片（`tiles`）で描く。
    pub fn reduced_size(&self) -> Option<[u32; 2]> {
        self.reduced?;
        self.wanted.as_ref().map(|(key, _)| [key.width, key.height])
    }
    /// 補間済みの画像。台帳とGPU画像の再利用判定に使う。
    pub fn ready_images(&self) -> impl Iterator<Item = &Arc<RenderImage>> {
        self.ready.iter().flat_map(|(_, images)| images.iter())
    }
    /// 要求と補間結果を捨てる。処理中の補間は世代番号で取り消す。
    pub fn clear(&mut self, retired: &mut Vec<Arc<RenderImage>>) {
        self.generation += 1;
        self.active.store(self.generation, Ordering::Relaxed);
        self.wanted = None;
        self.wanted_vector = None;
        self.sent = false;
        self.error = None;
        self.fallback = false;
        self.reduced = None;
        if let Some((_, images)) = self.ready.take() {
            retired.extend(images.iter().cloned());
        }
    }
    /// 補間しない状態にする。fallbackは「上限によりGPU表示」を表示するか。
    pub fn disable(&mut self, fallback: bool, retired: &mut Vec<Arc<RenderImage>>) {
        if self.wanted.is_some() || self.ready.is_some() || self.error.is_some() {
            self.clear(retired);
        }
        self.fallback = fallback;
        self.reduced = None;
    }
    /// sourcesの補間済み画像があれば返す。なければ元画像をGPUで拡大縮小して表示する。
    /// vectorのページを元画像より大きく表示するときは、方式によらず表示解像度で描き直す
    /// （helpersのPDFの補助プロセスで描く）。元の画像の1辺がGPUのテクスチャの上限を超えるときは、
    /// 表示の寸法・方式・逼迫によらず、上限に収めて縮めた画像を作る（`reduced`。できるまでNoneを
    /// 返し、呼び出し側は元の画像を描かない）。
    pub fn prepare(
        &mut self,
        sources: &[Arc<RenderImage>],
        target: [u32; 2],
        algorithm: Algorithm,
        limits: Limits,
        vector: Option<(&Vector, &Arc<Helpers>)>,
        retired: &mut Vec<Arc<RenderImage>>,
    ) -> Option<Images> {
        let frames: u64 = sources.iter().map(|s| s.frame_count() as u64).sum();
        let original = sources.first()?.size(0);
        if exceeds(sources, limits.side) {
            // 元の画像はGPUへ渡せない。表示の寸法と方式によらず、テクスチャの1辺と補間の上限に
            // 収まる最大の寸法へ、面積平均で1回だけ縮める（倍率や窓の大きさを変えても作り直さない）。
            // それと違う大きさの表示は、縮めた画像をGPUで拡大縮小する。
            let [width, height] = reduced_size(
                [u32::from(original.width), u32::from(original.height)],
                limits,
                frames,
            );
            // 予算（補間の上限）は1秒ごとに求め直すので、少し動くたびに作り直さない。今の縮めた
            // 画像が上限に収まり、新しい最大の寸法の面積の半分以上あれば使い続ける。
            if let Some((ready, images)) = &self.ready
                && ready.source == sources[0].id
                && ready.count == sources.len()
                && ready.algorithm == Algorithm::Gpu
                && !ready.vector
                && self.wanted.as_ref().map(|(k, _)| *k) == Some(*ready)
                && ready.width <= limits.side
                && ready.height <= limits.side
                && u64::from(ready.width) * u64::from(ready.height) * 4 * frames <= limits.bytes
                && u64::from(ready.width) * u64::from(ready.height) * 2
                    >= u64::from(width) * u64::from(height)
            {
                self.fallback = false;
                self.reduced = Some(limits.side);
                return Some(images.clone());
            }
            let key = Key {
                source: sources[0].id,
                count: sources.len(),
                width,
                height,
                algorithm: Algorithm::Gpu,
                vector: false,
            };
            if self.wanted.as_ref().map(|(k, _)| *k) != Some(key) {
                self.clear(retired);
                self.since = Instant::now();
                self.wanted = Some((key, sources.into()));
            }
            self.fallback = false;
            self.reduced = Some(limits.side);
            return self
                .ready
                .as_ref()
                .filter(|(k, _)| *k == key)
                .map(|(_, images)| images.clone());
        }
        self.reduced = None;
        let [width, height] = target;
        let fallback = width == 0
            || height == 0
            || width > limits.side
            || height > limits.side
            || u64::from(width) * u64::from(height) * 4 * frames > limits.bytes;
        // 丸めによる1画素程度の拡大では描き直さない。
        let enlarged = width as f32 > u32::from(original.width) as f32 * 1.02
            || height as f32 > u32::from(original.height) as f32 * 1.02;
        if let Some((vector, helpers)) = vector
            && enlarged
            && !fallback
            && sources.len() == 1
        {
            let key = Key {
                source: sources[0].id,
                count: 1,
                width,
                height,
                algorithm: Algorithm::Gpu,
                vector: true,
            };
            if self.wanted.as_ref().map(|(k, _)| *k) != Some(key)
                || self.wanted_vector.as_ref().map(|(wanted, _)| wanted) != Some(vector)
            {
                self.clear(retired);
                self.since = Instant::now();
                self.wanted = Some((key, sources.into()));
                self.wanted_vector = Some((vector.clone(), helpers.clone()));
            }
            return self
                .ready
                .as_ref()
                .filter(|(k, _)| *k == key)
                .map(|(_, images)| images.clone());
        }
        if algorithm == Algorithm::Gpu
            || fallback
            || (width == u32::from(original.width) && height == u32::from(original.height))
        {
            self.disable(algorithm != Algorithm::Gpu && fallback, retired);
            return None;
        }
        let key = Key {
            source: sources[0].id,
            count: sources.len(),
            width,
            height,
            algorithm,
            vector: false,
        };
        if self.wanted.as_ref().map(|(k, _)| *k) != Some(key) {
            self.clear(retired);
            self.since = Instant::now();
            self.wanted = Some((key, sources.into()));
        }
        self.ready
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, images)| images.clone())
    }
    /// 補間を待っている（要求があり、結果もエラーもまだない）。
    pub fn pending(&self) -> bool {
        self.wanted.is_some() && self.ready.is_none() && self.error.is_none()
    }
    /// 補間結果を受け取る。要求が60ms変わらなければワーカーへ送り、倍率の変更中に
    /// 途中の大きさを補間しない。状態が変わったらtrue。
    pub fn tick(&mut self, retired: &mut Vec<Arc<RenderImage>>) -> bool {
        let mut changed = false;
        while let Ok(response) = self.receiver.try_recv() {
            if self.wanted.as_ref().map(|(key, _)| *key) != Some(response.key) {
                continue;
            }
            match response.result {
                Ok(images) => {
                    if let Some((_, old)) = self.ready.replace((response.key, images)) {
                        retired.extend(old.iter().cloned());
                    }
                }
                Err(error) => self.error = Some(error),
            }
            changed = true;
        }
        if !self.sent
            && self.since.elapsed() >= Duration::from_millis(60)
            && let Some((key, sources)) = &self.wanted
        {
            self.sent = true;
            if self
                .sender
                .send(Request {
                    key: *key,
                    sources: sources.clone(),
                    vector: self.wanted_vector.clone(),
                    generation: self.generation,
                })
                .is_err()
            {
                self.error = Some(tr!("resampler-stopped"));
                changed = true;
            }
        }
        changed
    }
}
impl Drop for State {
    fn drop(&mut self) {
        // 処理中の補間を取り消す。送信側が外れるとワーカーも終了する。
        self.active.store(u64::MAX, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::{Algorithm, Helpers, Limits, Vector, redraw, resize};
    use crate::pdf;
    use gpui::RenderImage;

    /// 出力のバイト数の上限だけを決め、テクスチャの1辺は上限が分からないときの値にする。
    fn limits(bytes: u64) -> Limits {
        Limits {
            bytes,
            side: crate::gpu_limit::UNKNOWN,
        }
    }

    /// 補間の結果が届くまで待つ。
    fn wait_ready(state: &mut super::State, retired: &mut Vec<std::sync::Arc<RenderImage>>) {
        use std::time::{Duration, Instant};
        state.since = Instant::now() - Duration::from_millis(100);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ready_id().is_none() && state.error.is_none() && Instant::now() < deadline {
            state.tick(retired);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn the_area_average_premultiplies_alpha_and_keeps_transparent_pixels_empty() {
        use super::area_average;
        let never = || false;
        // 2×2 → 1×1: 不透明な赤と、透明な画素（色は緑）3つ。色は赤のまま、アルファは1/4。
        let mut bytes = vec![0u8; 2 * 2 * 4];
        bytes[..4].copy_from_slice(&[255, 0, 0, 255]);
        for pixel in bytes[4..].as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 0]);
        }
        let output = area_average(&bytes, [2, 2], [1, 1], &never).unwrap();
        assert_eq!(output.get_pixel(0, 0).0, [255, 0, 0, 64]);
        // 4×1 → 2×1: 左の2画素は不透明な青と白の平均、右の2画素は透明なので空。
        let bytes = [0, 0, 255, 255, 255, 255, 255, 255, 9, 9, 9, 0, 9, 9, 9, 0];
        let output = area_average(&bytes, [4, 1], [2, 1], &never).unwrap();
        assert_eq!(output.get_pixel(0, 0).0, [128, 128, 255, 255]);
        assert_eq!(output.get_pixel(1, 0).0, [0, 0, 0, 0]);
        // 中止を確かめる。
        assert!(area_average(&bytes, [4, 1], [2, 1], &|| true).is_err());
    }

    #[test]
    fn images_larger_than_the_gpu_texture_are_reduced_to_fit_whatever_the_algorithm() {
        use super::{State, exceeds, reduced_size};
        use std::sync::Arc;
        let source = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::from_pixel(300, 60, image::Rgba([200, 30, 20, 255])),
        )]));
        let sources = std::slice::from_ref(&source);
        let side = 100;
        let limits = Limits {
            bytes: 64 << 20,
            side,
        };
        assert!(exceeds(sources, side));
        assert!(!exceeds(sources, 300));
        // 表示の寸法がテクスチャに収まればその寸法、収まらなければ縦横比を保って1辺に収める。
        assert_eq!(reduced_size([90, 18], limits, 1), [90, 18]);
        assert_eq!(reduced_size([600, 120], limits, 1), [100, 20]);
        // 出力の上限（全フレームの合計）にも収める。
        let small = Limits {
            bytes: 50 * 10 * 4 * 2,
            side,
        };
        assert_eq!(reduced_size([100, 20], small, 2), [50, 10]);
        for algorithm in [Algorithm::Gpu, Algorithm::Nearest, Algorithm::Lanczos3] {
            let mut state = State::default();
            let mut retired = Vec::new();
            // 縮めた画像ができるまでは何も返さず（元の画像は描けない）、縮めていることを示す。
            assert!(
                state
                    .prepare(sources, [600, 120], algorithm, limits, None, &mut retired)
                    .is_none()
            );
            assert_eq!(state.reduced, Some(side));
            assert!(!state.fallback);
            assert!(state.pending());
            wait_ready(&mut state, &mut retired);
            let output = state
                .prepare(sources, [600, 120], algorithm, limits, None, &mut retired)
                .unwrap();
            let size = output[0].size(0);
            assert_eq!(
                [u32::from(size.width), u32::from(size.height)],
                [100, 20],
                "{algorithm:?}"
            );
            assert_eq!(state.reduced, Some(side));
            // 縮める寸法は表示の寸法によらないので、倍率を変えても作り直さない。
            let again = state
                .prepare(sources, [50, 10], algorithm, limits, None, &mut retired)
                .unwrap();
            assert_eq!(again[0].id, output[0].id);
            assert!(!state.pending());
            // 上限が少し動いても（新しい最大140×28の面積の半分以上あり、上限に収まる）作り直さない。
            let wider = Limits {
                side: 140,
                ..limits
            };
            let kept = state
                .prepare(sources, [600, 120], algorithm, wider, None, &mut retired)
                .unwrap();
            assert_eq!(kept[0].id, output[0].id);
            assert!(!state.pending());
            // 大きく広がれば（200×40の面積の半分未満）作り直す。
            let roomier = Limits {
                side: 200,
                ..limits
            };
            assert!(
                state
                    .prepare(sources, [600, 120], algorithm, roomier, None, &mut retired)
                    .is_none()
            );
            assert!(state.pending());
            // 上限に収まらなくなれば作り直す。
            let narrower = Limits { side: 90, ..limits };
            assert!(
                state
                    .prepare(sources, [600, 120], algorithm, narrower, None, &mut retired)
                    .is_none()
            );
            wait_ready(&mut state, &mut retired);
            let output = state
                .prepare(sources, [600, 120], algorithm, narrower, None, &mut retired)
                .unwrap();
            let size = output[0].size(0);
            assert_eq!([u32::from(size.width), u32::from(size.height)], [90, 18]);
            retired.clear();
            // 画像を手放すと、縮めている状態も消える（読み込み中に古い表示を残さない）。
            state.clear(&mut retired);
            assert_eq!(state.reduced, None);
            assert_eq!(retired.len(), 1);
            retired.clear();
            // 上限が元の画像より大きければ、従来どおりGPUで拡大縮小する（補間しない）。
            let roomy = Limits {
                side: 300,
                ..limits
            };
            assert!(
                state
                    .prepare(
                        sources,
                        [600, 120],
                        Algorithm::Gpu,
                        roomy,
                        None,
                        &mut retired
                    )
                    .is_none()
            );
            assert_eq!(state.reduced, None);
            assert!(!state.pending());
        }
    }

    #[test]
    fn pdf_spreads_are_redrawn_side_by_side_at_one_scale() {
        use crate::pdf::synthetic::{Item, Page};
        let page = |size: [f32; 2], rgb| Page {
            size,
            items: vec![Item::Rect {
                rgb,
                rect: [0., 0., size[0], size[1]],
            }],
            ..Page::default()
        };
        let helpers = Helpers::new();
        let path = std::env::temp_dir().join(format!("nagame-spread-{}.pdf", std::process::id()));
        std::fs::write(
            &path,
            pdf::synthetic::pdf(
                &[
                    page([100., 50.], [255, 0, 0]),
                    page([50., 50.], [0, 0, 255]),
                ],
                false,
            ),
        )
        .unwrap();
        for rtl in [false, true] {
            let vector = Vector {
                path: path.clone(),
                page: 0,
                size: [100., 50.],
                spread: Some(crate::pipeline::Spread {
                    page: 1,
                    size: [50., 50.],
                    rtl,
                }),
                turns: 0,
            };
            let image = redraw(&helpers.pdf, &vector, 300, 100, || false).unwrap();
            assert_eq!(
                (
                    u32::from(image.size(0).width),
                    u32::from(image.size(0).height)
                ),
                (300, 100)
            );
            let bytes = image.as_bytes(0).unwrap();
            let pixel = |x: usize| bytes[(50 * 300 + x) * 4..][..4].to_vec();
            // BGRAの赤と青。1ページ目（200画素）と2ページ目（100画素）を読む向きに並べる。
            let (red, blue) = (vec![0, 0, 255, 255], vec![255, 0, 0, 255]);
            let (left, right) = if rtl { (&blue, &red) } else { (&red, &blue) };
            assert_eq!(&pixel(10), left);
            assert_eq!(&pixel(290), right);
            assert_eq!(
                &pixel(if rtl { 90 } else { 190 }),
                if rtl { &blue } else { &red }
            );
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn stale_resize_results_are_discarded_and_oversized_targets_use_gpu() {
        use super::State;
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        let limit = 128 * 1024 * 1024;
        let source = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(8, 8),
        )]));
        let sources = std::slice::from_ref(&source);
        let mut state = State::default();
        let mut retired = Vec::new();
        assert!(
            state
                .prepare(
                    sources,
                    [16, 16],
                    Algorithm::Gpu,
                    limits(limit),
                    None,
                    &mut retired
                )
                .is_none()
        );
        assert!(!state.pending());
        state.prepare(
            sources,
            [16, 16],
            Algorithm::Nearest,
            limits(limit),
            None,
            &mut retired,
        );
        state.since = Instant::now() - Duration::from_millis(100);
        state.tick(&mut retired);
        std::thread::sleep(Duration::from_millis(10));
        state.prepare(
            sources,
            [24, 24],
            Algorithm::Linear,
            limits(limit),
            None,
            &mut retired,
        );
        state.tick(&mut retired);
        assert!(state.ready_id().is_none());
        state.since = Instant::now() - Duration::from_millis(100);
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.ready_id().is_none() && Instant::now() < deadline {
            state.tick(&mut retired);
            std::thread::sleep(Duration::from_millis(2));
        }
        let output = state
            .prepare(
                sources,
                [24, 24],
                Algorithm::Linear,
                limits(limit),
                None,
                &mut retired,
            )
            .unwrap();
        assert_eq!(u32::from(output[0].size(0).width), 24);
        assert_ne!(output[0].id, source.id);
        assert!(
            state
                .prepare(
                    sources,
                    [u32::MAX, u32::MAX],
                    Algorithm::Lanczos3,
                    limits(limit),
                    None,
                    &mut retired
                )
                .is_none()
        );
        assert!(state.fallback);
        assert!(!state.pending());
        assert_eq!(retired.len(), 1);
        // 出力の上限は、集合に含まれる全画像の全フレームの合計に適用する。
        assert!(
            state
                .prepare(
                    sources,
                    [24, 24],
                    Algorithm::Linear,
                    limits(24 * 24 * 4 - 1),
                    None,
                    &mut retired
                )
                .is_none()
        );
        assert!(state.fallback);
    }
    #[test]
    fn image_sets_resize_together_and_keep_their_order() {
        use super::State;
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        let chunk = |color| {
            Arc::new(RenderImage::new(vec![
                image::Frame::new(
                    image::RgbaImage::from_pixel(4, 4, image::Rgba(color))
                );
                2
            ]))
        };
        let sources = [chunk([255, 0, 0, 255]), chunk([0, 0, 255, 255])];
        let mut state = State::default();
        let mut retired = Vec::new();
        assert!(
            state
                .prepare(
                    &sources,
                    [8, 8],
                    Algorithm::Nearest,
                    limits(8 * 8 * 4 * 4),
                    None,
                    &mut retired
                )
                .is_none()
        );
        state.since = Instant::now() - Duration::from_millis(100);
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.ready_id().is_none() && Instant::now() < deadline {
            state.tick(&mut retired);
            std::thread::sleep(Duration::from_millis(2));
        }
        let output = state
            .prepare(
                &sources,
                [8, 8],
                Algorithm::Nearest,
                limits(8 * 8 * 4 * 4),
                None,
                &mut retired,
            )
            .unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[1].frame_count(), 2);
        assert_eq!(&output[0].as_bytes(1).unwrap()[..4], &[255, 0, 0, 255]);
        assert_eq!(&output[1].as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        assert_eq!(state.ready_images().count(), 2);
        state.disable(true, &mut retired);
        assert!(state.fallback);
        assert_eq!(retired.len(), 2);
    }
    #[test]
    fn filtered_resize_preserves_opaque_and_translucent_colors() {
        let colors = [
            [17, 83, 201, 255],
            [17, 83, 201, 128],
            [201, 83, 17, 32],
            [0, 0, 0, 0],
        ];
        let source = RenderImage::new(
            colors
                .into_iter()
                .enumerate()
                .map(|(index, color)| {
                    image::Frame::from_parts(
                        image::RgbaImage::from_pixel(8, 6, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(25 * (index as u32 + 1), 1),
                    )
                })
                .collect::<Vec<_>>(),
        );
        for algorithm in [
            Algorithm::Nearest,
            Algorithm::Linear,
            Algorithm::Cubic,
            Algorithm::Lanczos3,
        ] {
            for [w, h] in [[16, 12], [4, 3]] {
                let output = resize(&source, w, h, algorithm, || false).unwrap();
                assert_eq!(output.frame_count(), colors.len());
                for (index, color) in colors.iter().enumerate() {
                    assert_eq!(output.delay(index), source.delay(index));
                    for pixel in output.as_bytes(index).unwrap().as_chunks::<4>().0 {
                        for channel in 0..4 {
                            assert!(
                                pixel[channel].abs_diff(color[channel]) <= 1,
                                "{algorithm:?} {w}x{h} frame {index}: expected {color:?}, got {pixel:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn nearest_preserves_pixels_linear_filters_and_alpha_has_no_color_halo() {
        let mut pixels = image::RgbaImage::new(2, 1);
        pixels.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        pixels.put_pixel(1, 0, image::Rgba([0, 255, 0, 0]));
        let source = RenderImage::new(vec![image::Frame::from_parts(
            pixels,
            0,
            0,
            image::Delay::from_numer_denom_ms(70, 1),
        )]);
        let nearest = resize(&source, 6, 1, Algorithm::Nearest, || false).unwrap();
        assert_eq!(&nearest.as_bytes(0).unwrap()[4..8], &[255, 0, 0, 255]);
        for algorithm in [Algorithm::Linear, Algorithm::Cubic, Algorithm::Lanczos3] {
            let scaled = resize(&source, 6, 1, algorithm, || false).unwrap();
            assert_eq!(scaled.delay(0).numer_denom_ms(), (70, 1));
            for p in scaled.as_bytes(0).unwrap().as_chunks::<4>().0 {
                if p[3] > 0 {
                    assert_eq!(p[0], 255);
                    assert_eq!(p[1], 0);
                }
            }
        }
        assert!(resize(&source, 6, 1, Algorithm::Linear, || true).is_err());
    }
}
