//! JPEG XL。jxlクレート（jxl-rs）で復号する。確保する量は補助プロセスの資源制限（`RLIMIT_DATA`）で
//! 抑える（確保を数える仕組みは持たず、デコーダーの確保のしかたには依存しない）。

use super::{Image, MAX_SIDE, Refused, check_bytes, check_size};
use jxl::api::{
    AlphaMode, Event, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer, JxlParallelRunner,
    JxlParallelRunnerFun, JxlPixelFormat, JxlSignature,
};
use std::{
    fs::File,
    io::BufReader,
    sync::atomic::{AtomicUsize, Ordering},
};

/// 先頭がJPEG XLのコードストリームかコンテナー。
pub(super) fn signature(head: &[u8]) -> bool {
    matches!(
        jxl::api::check_signature(head),
        JxlSignature::Codestream | JxlSignature::Container
    )
}

/// デコーダーへ渡す並列実行。呼ばれるたびに、仕事の数と並列度の小さいほうの本数で（呼び出した
/// スレッドを含めて）働き、終わったら待ち合わせる（スレッドを残さない）。仕事の番号は共有の数で
/// 先頭から配るので、どのスレッドが何本起きても、各仕事はちょうど1回行う（起こせなかったスレッドの
/// 分は、ほかのスレッドが行う）。jxl 0.8.0は `run` を `run_ordered` からしか呼ばないが、直接大きな
/// numで呼ぶ版になっても、補助プロセスのスレッドの数の上限を超えない。スレッドのパニックは呼び
/// 出したスレッドへ伝える（補助プロセスは受け止めずに終わる）。
pub(super) struct Threads(pub(super) usize);

impl JxlParallelRunner for Threads {
    fn run(&mut self, num: usize, fun: &JxlParallelRunnerFun<'_>) -> jxl::error::Result<()> {
        let next = AtomicUsize::new(0);
        let work = || {
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= num {
                    return Ok(());
                }
                fun(index)?;
            }
        };
        std::thread::scope(|scope| {
            let others: Vec<_> = (1..num.min(self.0))
                .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
                .collect();
            others.into_iter().fold(work(), |result, other| {
                result.and(
                    other
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                )
            })
        })
    }

    fn num_threads(&self) -> usize {
        self.0
    }
}

/// jxlクレートのエラー。`sample_limit` で止まった場合は上限にする。
fn error(error: jxl::error::Error) -> Refused {
    match error {
        jxl::error::Error::ImageSizeTooLarge(..) => Refused::Limit,
        error => Refused::corrupt(error),
    }
}

/// JPEG XLを開いてヘッダーまで読み、デコーダー、入力、向きを反映した幅と高さを返す。
/// limitがあれば、展開後がlimitに収まる画像のサンプル数（色3つと追加チャンネル。Level 5では
/// 4つまで）はlimitの7/4以下。デコーダーは幅を16以上として数えるので、細長い画像のサンプル数と
/// 比べて大きいほうを上限にする。それを超える画像と、キャンバスよりずっと大きいフレームは、
/// ヘッダーを読んだ時点でデコーダーが断る。limitがなければ（寸法だけを調べる）、1辺の上限の
/// 画像まで。
fn reader(
    file: File,
    limit: Option<u64>,
) -> Result<(JxlDecoder, BufReader<File>, [u32; 2]), Refused> {
    let mut options = JxlDecoderOptions::default();
    options.alpha_mode = AlphaMode::Unpremultiplied;
    let limit = limit.unwrap_or(u64::from(MAX_SIDE) * u64::from(MAX_SIDE) * 4);
    let samples = limit.saturating_mul(2).max(u64::from(MAX_SIDE) * 16 * 8);
    options.sample_limit = Some(usize::try_from(samples).unwrap_or(usize::MAX));
    let mut decoder = JxlDecoder::new(options);
    let mut input = BufReader::new(file);
    match decoder.process(&mut input, None, None) {
        Ok(Event::BasicInfo) => {}
        Ok(_) => return Err(Refused::corrupt("incomplete JPEG XL data")),
        Err(failure) => return Err(error(failure)),
    }
    let (width, height) = decoder
        .basic_info()
        .ok_or_else(|| Refused::corrupt("incomplete JPEG XL data"))?
        .size;
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(width), Ok(height)) => Ok((decoder, input, [width, height])),
        _ => Err(Refused::Large),
    }
}

/// 向きを反映した幅と高さ。
pub(super) fn dimensions(file: File) -> Result<[u32; 2], Refused> {
    Ok(reader(file, None)?.2)
}

/// 最初のフレームを、8bitのRGBA（乗算していないアルファ）へ復号する。展開後はlimitまで。
/// threadsは並列実行のスレッドの数（呼んだスレッドを含む）。
pub(super) fn decode(file: File, limit: u64, threads: usize) -> Result<Image, Refused> {
    let (mut decoder, mut input, [width, height]) = reader(file, Some(limit))?;
    check_size(width, height)?;
    check_bytes(width, height, limit)?;
    let extra = decoder
        .basic_info()
        .map_or(0, |info| info.extra_channels.len());
    decoder
        .set_pixel_format(JxlPixelFormat::rgba8(extra))
        .map_err(Refused::corrupt)?;
    let (row, rows) = (width as usize * 4, height as usize);
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(row * rows)
        .map_err(|_| Refused::Limit)?;
    pixels.resize(row * rows, 0);
    let mut output = [JxlOutputBuffer::new(&mut pixels, rows, row)];
    let mut runner = Threads(threads.max(1));
    loop {
        match decoder
            .process(&mut input, Some(&mut output), Some(&mut runner))
            .map_err(error)?
        {
            Event::FrameHeader => {}
            Event::FrameComplete { .. } => break,
            _ => return Err(Refused::corrupt("incomplete JPEG XL data")),
        }
    }
    Ok(Image {
        width,
        height,
        pixels,
    })
}
