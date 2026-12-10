//! GIFのフレーム列。**段階4（アニメーションの補助プロセス）までの一時的なもの**で、本体の
//! `animation::Stream`（再生）と保存の読み直しが、本体の中で呼ぶ（補助プロセスで守られない、
//! 残っている唯一の復号）。段階4で、位置と枚数を指定して引く補助プロセスの要求に置き換えて消す。
//! GIFの先頭フレームだけを使う所（見開き・比較・先読みの判定）は、静止画の補助プロセスを通る。

use super::{Refused, check_bytes, image_error, limits};
use crate::Failure;
use image::{AnimationDecoder, Frame, ImageDecoder};
use std::{fs::File, io::BufReader, path::Path};

/// GIFのフレームを先頭から順に、回転済みBGRAで返す。各フレームはキャンバス全体の大きさ。
/// GIFの差分描画と「前の状態に戻す」処理は前のフレームに依存するため、途中から読めない。
/// 最初の失敗の後は何も返さない。
pub struct GifFrames {
    frames: image::Frames<'static>,
    turns: u8,
    limit: u64,
    done: bool,
}

impl Iterator for GifFrames {
    type Item = Result<Frame, Failure>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = match self.frames.next()? {
            Ok(frame) => {
                let (width, height) = frame.buffer().dimensions();
                check_bytes(width, height, self.limit).map(|()| convert(frame, self.turns))
            }
            Err(error) => Err(image_error(error)),
        };
        self.done = result.is_err();
        Some(result.map_err(|refused| failure(refused, self.limit)))
    }
}

/// pathのGIFを開く。turnsは時計回りの90°の回数、limitは1フレームの展開上限（デコーダー内部では
/// キャンバスと作業用に約3枚分を確保する）。
pub fn gif_frames(path: &Path, turns: u8, limit: u64) -> Result<GifFrames, Failure> {
    let open = || {
        let file = File::open(path)?;
        let mut decoder =
            image::codecs::gif::GifDecoder::new(BufReader::new(file)).map_err(image_error)?;
        decoder
            .set_limits(limits(limit.saturating_mul(3)))
            .map_err(image_error)?;
        Ok::<_, Refused>(decoder)
    };
    let decoder = open().map_err(|refused| failure(refused, limit))?;
    Ok(GifFrames {
        frames: decoder.into_frames(),
        turns,
        limit,
        done: false,
    })
}

/// 本体の中で起きた失敗を、補助プロセスの失敗と同じ種類にする（詳細の文も同じく切り詰める）。
fn failure(refused: Refused, limit: u64) -> Failure {
    crate::still::refused(refused, limit)
}

/// 時計回りにturns×90°回転し、RGBAをBGRAへ並べ替える。遅延は元の値を保つ。
fn convert(frame: Frame, turns: u8) -> Frame {
    let delay = frame.delay();
    let pixels = frame.into_buffer();
    let mut pixels = match turns % 4 {
        1 => image::imageops::rotate90(&pixels),
        2 => image::imageops::rotate180(&pixels),
        3 => image::imageops::rotate270(&pixels),
        _ => pixels,
    };
    for pixel in pixels.as_flat_samples_mut().samples.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Frame::from_parts(pixels, 0, 0, delay)
}
