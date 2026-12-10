//! GIFの解釈（補助プロセスの中だけで使う）。キャンバスの寸法を調べることと、先頭から順にフレームを
//! 合成して、キャンバス全体の大きさのBGRAで書くことを受け持つ。アニメーションの補助プロセスはフレーム
//! 列を（[`GifFrames`]）、静止画の補助プロセスは先頭フレームを（[`first_frame`]）使う。どちらも同じ
//! 合成を通るので、見開き・比較・先読みの判定で見える先頭フレームと、再生の先頭フレームは同じ。
//! GIFの差分描画と「前の状態に戻す」処理は前のフレームに依存するため、途中からは読めない（読み飛ばす）。
//!
//! 合成の規則はimageクレート（0.25）の `GifDecoder::into_frames` と同じ（透明な画素は前の状態を
//! 見せる、範囲の外は前の状態、処分の方法ごとに前の状態を更新する。背景色は使わない）。imageクレートは
//! フレームごとにキャンバス全体の新しい画像を確保して画素ごとに合成するが、ここでは前の状態
//! （キャンバス）とフレームの範囲の領域を使い回し、書き先（転送バッファー）へBGRAで直接書く
//! （新しいページの確保と、並べ替えのためのもう1回の写しをしない）。結果がimageクレートと同じことは
//! テストで確かめる。
//!
//! gifクレートには索引のまま読ませ（`ColorOutput::Indexed`）、パレットと透明色はここで引く（gifクレートの
//! RGBAへの変換と同じ規則: 局所パレットがなければ大域パレット、透明色の番号はアルファ0、パレットの外の
//! 番号は透明な黒）。RGBAで読ませると、gifクレートは索引を復号する中間の領域を範囲の大きさ÷4まで
//! 広げて縮めず、デコーダーの中に見えない確保が残るため。索引の出力では、gifクレートは範囲の画素を
//! 渡した領域へ直接書き、範囲に比例する確保をしない（インターレースも行ごとに同じ領域へ書く）。
//!
//! デコーダーは要求をまたいで持つ（再生の続きを読み直さないため）が、入力のファイルの記述子は
//! 持たない。読み手（`Source`）は、要求に付いてきた記述子をその要求の間だけ借り（[`GifFrames::lend`]）、
//! 返したら閉じる。デコーダーが要求をまたいで持つのは、読み込み済みのバイト列（gifクレートの読み取りの
//! バッファー、8 KiB）と復号の状態（キャンバスと、キャンバス1枚分までの範囲の索引）と、ファイルの中の
//! 読む位置。入力のファイルの中身は、この読み取りのバッファーと、gifクレートが集めるXMPとICCの
//! アプリケーション拡張（それぞれ `memory_limit`＝50 MBまで）を除いて持たない。記述子は本体のものと同じ開いたファイル
//! （読み取り位置を共有する）なので、位置は自分で持ち、`pread` で読む。

use super::{Image, Refused, check_bytes};
use ::gif::DisposalMethod;
use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::{self, Read},
    os::unix::fs::{FileExt, MetadataExt},
    rc::Rc,
};

/// ファイルの同一性（`fstat`）。要求をまたいでデコーダーを使い続けてよいか（同じファイルか）を
/// 確かめる。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl Identity {
    pub(crate) fn of(file: &File) -> Result<Self, Refused> {
        let meta = file.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        })
    }
}

/// デコーダーの読み手。記述子は要求の間だけ持つ（[`GifFrames::lend`]）。
#[derive(Default)]
struct Source {
    file: RefCell<Option<File>>,
    /// 次に読むファイルの中の位置。
    position: Cell<u64>,
}

/// gifクレートのデコーダーの下に置く、`Source` を読む口。
struct Reader(Rc<Source>);

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let position = self.0.position.get();
        let read = match self.0.file.borrow().as_ref() {
            Some(file) => file.read_at(buf, position)?,
            // 記述子を返した後には読まない（デコーダーは要求の外で動かない）。
            None => return Err(io::Error::new(io::ErrorKind::NotConnected, "no input")),
        };
        self.0.position.set(position + read as u64);
        Ok(read)
    }
}

/// gifクレートの失敗。読み取りの失敗（途中で終わるものを除く）は読めない、ほかは壊れている。
fn gif_error(error: ::gif::DecodingError) -> Refused {
    match error {
        ::gif::DecodingError::Io(io) if io.kind() != io::ErrorKind::UnexpectedEof => Refused::Io,
        error => Refused::corrupt(error),
    }
}

/// gifクレートのデコーダー（索引で出す）を作る。キャンバスの寸法だけを読む。
fn decoder(source: &Rc<Source>) -> Result<::gif::Decoder<Reader>, Refused> {
    let mut options = ::gif::DecodeOptions::new();
    options.set_color_output(::gif::ColorOutput::Indexed);
    options.read_info(Reader(source.clone())).map_err(gif_error)
}

/// キャンバスの寸法を読む（ヘッダーだけ）。
pub(crate) fn canvas(file: File) -> Result<(u32, u32), Refused> {
    let source = Rc::new(Source::default());
    source.file.replace(Some(file));
    let decoder = decoder(&source)?;
    Ok((u32::from(decoder.width()), u32::from(decoder.height())))
}

/// 先頭フレーム（キャンバス全体の大きさ）を、RGBAで復号する（静止画の補助プロセス）。limitは展開上限で、
/// キャンバスがこれを超えれば上限のエラー。フレームがなければ「中身がない」。確保するのは、
/// デコーダーが持つ前の状態（キャンバス）と範囲の索引（合わせて展開上限の1.5倍まで。[`GifFrames`]）と、
/// 出力（キャンバス）で、展開上限の2.5倍まで。デコーダーは返す前に手放す。
///
/// 合成はアニメーションと同じBGRAの書き方のまま行い、書いた後にRGBAへ並べ替える（静止画の復号の
/// 出力はRGBA）。合成を書き先の並びで切り替えられる形（型の引数）にすると、再生の合成が1フレーム
/// あたり4〜6%遅くなった（3840×2160で約58 msから約61 ms。`decode-bench`）ので、そうしない。
pub(crate) fn first_frame(file: File, limit: u64) -> Result<Image, Refused> {
    let (mut frames, file) = GifFrames::open(file, limit)?;
    let (width, height) = frames.dimensions();
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(frames.frame_bytes())
        .map_err(|_| Refused::Limit)?;
    pixels.resize(frames.frame_bytes(), 0);
    frames
        .lend(file, |frames| frames.next_frame(Some(&mut pixels)))
        .ok_or(Refused::Empty)??;
    drop(frames);
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Image {
        width,
        height,
        pixels,
    })
}

/// 先頭から順にフレームを合成するデコーダー。
pub(crate) struct GifFrames {
    decoder: ::gif::Decoder<Reader>,
    source: Rc<Source>,
    identity: Identity,
    width: u32,
    height: u32,
    /// 1フレームの展開上限（フレームの範囲の領域の上限に使う）。
    limit: u64,
    /// 処分を反映した前の状態（RGBA。imageクレートの `non_disposed_frame`）。最初のフレームで作る。
    previous: Vec<u8>,
    /// フレームの範囲の索引（1画素1バイト）。使い回すが、持ち越すのはキャンバス1枚分の索引
    /// （幅×高さバイト）まで。それより大きい範囲を読んだら、合成の後に手放す。
    rect: Vec<u8>,
    /// 次に読むフレームの位置（ループの中の番号）。
    position: u64,
    /// 最後まで読んだか、失敗した（以後は読まない）。
    done: bool,
}

impl GifFrames {
    /// fileのGIFを先頭から開く。limitは1フレームの展開上限で、キャンバスがこれを超えれば上限の
    /// エラー。ヘッダーを読んだら記述子を返す（続けて読むときは [`GifFrames::lend`] で貸す）。
    pub(crate) fn open(file: File, limit: u64) -> Result<(Self, File), Refused> {
        let identity = Identity::of(&file)?;
        let source = Rc::new(Source::default());
        source.file.replace(Some(file));
        let opened = decoder(&source).and_then(|decoder| {
            let (width, height) = (u32::from(decoder.width()), u32::from(decoder.height()));
            check_bytes(width, height, limit)?;
            Ok((decoder, width, height))
        });
        let file = source.file.take().ok_or(Refused::Io)?;
        let (decoder, width, height) = opened?;
        Ok((
            Self {
                decoder,
                source,
                identity,
                width,
                height,
                limit,
                previous: Vec::new(),
                rect: Vec::new(),
                position: 0,
                done: false,
            },
            file,
        ))
    }

    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 1フレームの大きさ（バイト）。
    pub(crate) fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// 次に読むフレームの位置。
    pub(crate) fn position(&self) -> u64 {
        self.position
    }

    /// fileをこの要求の間だけ読み手に貸して、readを呼ぶ（返ったら記述子を閉じる）。
    pub(crate) fn lend<T>(&mut self, file: File, read: impl FnOnce(&mut Self) -> T) -> T {
        self.source.file.replace(Some(file));
        let result = read(self);
        self.source.file.take();
        result
    }

    /// 次のフレームを合成し、outがあれば（キャンバス全体の大きさ）BGRAで書く（Noneは読み飛ばす）。
    /// 遅延（ミリ秒）を返す。最後まで読んだらNone。最初の失敗の後は何も返さない。記述子を借りている
    /// 間（[`GifFrames::lend`]）だけ呼ぶ。
    pub(crate) fn next_frame(&mut self, out: Option<&mut [u8]>) -> Option<Result<u32, Refused>> {
        if self.done {
            return None;
        }
        let result = self.read(out);
        self.done = !matches!(result, Some(Ok(_)));
        self.position += u64::from(!self.done);
        result
    }

    fn read(&mut self, out: Option<&mut [u8]>) -> Option<Result<u32, Refused>> {
        let frame_bytes = self.frame_bytes();
        if out.as_ref().is_some_and(|out| out.len() != frame_bytes) {
            return Some(Err(Refused::Io));
        }
        let (left, top, width, height, dispose, delay, transparent) =
            match self.decoder.next_frame_info() {
                Ok(Some(frame)) => (
                    frame.left as usize,
                    frame.top as usize,
                    frame.width as usize,
                    frame.height as usize,
                    frame.dispose,
                    u32::from(frame.delay) * 10,
                    frame.transparent,
                ),
                Ok(None) => return None,
                Err(error) => return Some(Err(gif_error(error))),
            };
        // 前の状態（キャンバス）とフレームの範囲の索引の合計は、展開上限の1.5倍まで（範囲は
        // キャンバスより大きくてもよい。外にはみ出た画素は使わない）。imageクレートが通す範囲
        // （前の状態＋範囲のRGBA×4バイト＋合成先 ≤ 展開上限の3倍）は、すべてこの中に入る。
        let rect_bytes = width * height;
        if (frame_bytes as u64 + rect_bytes as u64).saturating_mul(2) > self.limit.saturating_mul(3)
        {
            return Some(Err(Refused::Limit));
        }
        // 局所パレットがなければ大域パレット（どちらもなければ、gifクレートが上で失敗を返す）。
        let colors = match self.decoder.palette() {
            Ok(palette) => colors(palette, transparent),
            Err(error) => return Some(Err(gif_error(error))),
        };
        if self.previous.is_empty() {
            // 最初のフレームの前は透明な黒（imageクレートと同じく、背景色は使わない）。
            self.previous = vec![0; frame_bytes];
        }
        self.rect.clear();
        self.rect.reserve_exact(rect_bytes);
        self.rect.resize(rect_bytes, 0);
        if let Err(error) = self.decoder.read_into_buffer(&mut self.rect) {
            return Some(Err(gif_error(error)));
        }
        self.compose(out, [left, top, width, height], &colors, dispose);
        // キャンバス1枚分の索引より大きい範囲の領域は、持ち越さない。
        if self.rect.capacity() > frame_bytes / 4 {
            self.rect = Vec::new();
        }
        Some(Ok(delay))
    }

    /// フレームの範囲（rectの索引をcolorsで引いた色）を前の状態に重ね、outへBGRAで書き、処分の方法で
    /// 前の状態を更新する。
    fn compose(
        &mut self,
        mut out: Option<&mut [u8]>,
        rect: [usize; 4],
        colors: &Colors,
        dispose: DisposalMethod,
    ) {
        let [left, top, width, height] = rect;
        let canvas = self.width as usize;
        let row = canvas * 4;
        for y in 0..self.height as usize {
            let previous = &mut self.previous[y * row..(y + 1) * row];
            // この行のうち、フレームの範囲に入る画素（[x0, x1)）。
            let (x0, x1) = if (top..top + height).contains(&y) && left < canvas {
                (left, (left + width).min(canvas))
            } else {
                (0, 0)
            };
            let current = (x0 < x1).then(|| {
                let start = (y - top) * width + (x0 - left);
                &self.rect[start..start + (x1 - x0)]
            });
            match out.as_deref_mut() {
                Some(out) => {
                    let out = &mut out[y * row..(y + 1) * row];
                    // 範囲の外は前の状態のまま。
                    bgra(&previous[..x0 * 4], &mut out[..x0 * 4]);
                    bgra(&previous[x1 * 4..], &mut out[x1 * 4..]);
                    if let Some(current) = current {
                        let out = Some(&mut out[x0 * 4..x1 * 4]);
                        blend(current, colors, &mut previous[x0 * 4..x1 * 4], out, dispose);
                    }
                }
                None => {
                    if let Some(current) = current {
                        blend(
                            current,
                            colors,
                            &mut previous[x0 * 4..x1 * 4],
                            None,
                            dispose,
                        );
                    }
                }
            }
        }
    }
}

/// 索引ごとの色（RGBA）。
type Colors = [[u8; 4]; 256];

/// paletteの索引ごとの色（gifクレートのRGBAへの変換と同じ: 透明色の番号はアルファ0、ほかは255。
/// パレットの外の番号は、gifクレートが書かずに残す0（透明な黒）。
fn colors(palette: &[u8], transparent: Option<u8>) -> Colors {
    let mut colors = [[0; 4]; 256];
    for (index, (color, rgb)) in colors
        .iter_mut()
        .zip(palette.as_chunks::<3>().0)
        .enumerate()
    {
        let alpha = if transparent == Some(index as u8) {
            0
        } else {
            0xff
        };
        *color = [rgb[0], rgb[1], rgb[2], alpha];
    }
    colors
}

/// フレームの画素（索引current、色はcolors）を前の状態previousに重ねてoutへBGRAで書き、previousを
/// 処分の方法で更新する（imageクレートの `blend_and_dispose_pixel`）。
fn blend(
    current: &[u8],
    colors: &Colors,
    previous: &mut [u8],
    out: Option<&mut [u8]>,
    dispose: DisposalMethod,
) {
    let previous = previous.as_chunks_mut::<4>().0;
    let mut write = out.map(|out| out.as_chunks_mut::<4>().0.iter_mut());
    for (index, previous) in current.iter().zip(previous) {
        let current = colors[usize::from(*index)];
        // 透明な画素は前の状態を見せる。
        let pixel = if current[3] == 0 { *previous } else { current };
        if let Some(out) = write.as_mut().and_then(Iterator::next) {
            *out = [pixel[2], pixel[1], pixel[0], pixel[3]];
        }
        match dispose {
            DisposalMethod::Any | DisposalMethod::Keep => *previous = pixel,
            DisposalMethod::Background => *previous = [0; 4],
            DisposalMethod::Previous => {}
        }
    }
}

/// RGBAをBGRAに並べ替えながら写す。
fn bgra(from: &[u8], to: &mut [u8]) {
    for (to, from) in to
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(from.as_chunks::<4>().0)
    {
        *to = [from[2], from[1], from[0], from[3]];
    }
}
