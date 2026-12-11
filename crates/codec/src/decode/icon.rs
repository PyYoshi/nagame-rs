//! アイコンの入れ物（ICNS・ICO）から、表示する1枚を選ぶ。
//! ICNSは大きさの違う画像を複数持つ。最も大きいものを選び、PNG・JPEG 2000は `decode` が
//! それぞれのデコーダーで復号し、旧形式（RLE圧縮の色と、別要素のマスク）はここで展開する。
//! ICOはimageクレートが読むが、RGBA以外のPNGの要素を拒否するため、PNGの要素だけここで選ぶ。

use super::{MAX_SIDE, Refused};
use std::io::{Read, Seek, SeekFrom};

/// 展開できない旧形式のアイコン。
fn corrupt() -> Refused {
    Refused::Corrupt("icon data corrupt".into())
}

/// ICNSの先頭にある識別子。
pub const ICNS: &[u8] = b"icns";

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
/// JP2ファイル（ボックス構造）と、ボックスのないコードストリームの先頭。
const JP2: &[u8] = b"\0\0\0\x0cjP  \r\n\x87\n";
const J2K: &[u8] = b"\xff\x4f\xff\x51";
/// JPEG 2000で受け付けるタイルの数。ICNSの最大（1024×1024）を32ピクセルのタイルに分けた数。
const JP2_TILES: u64 = 1024;

/// 入れ物から選んだ1枚。幅と高さは画素を展開せずに読んだ値。
pub struct Icon<'a> {
    pub width: u32,
    pub height: u32,
    pub source: Source<'a>,
}

pub enum Source<'a> {
    Png(&'a [u8]),
    /// ヘッダーを読み終えたJPEG 2000。
    Jp2(Box<hayro_jpeg2000::Image<'a>>),
    Packed(Packed<'a>),
}

/// ICNSの旧形式。1辺 `side` の正方形で、色はチャンネルごとのRLE圧縮。
pub struct Packed<'a> {
    side: u32,
    color: &'a [u8],
    alpha: Alpha<'a>,
}

enum Alpha<'a> {
    /// `ARGB` の要素。アルファも色と同じ並びに圧縮して持つ。
    Packed,
    /// 24bitの要素。アルファは別要素（種類は `kind`）の8bitマスクで、なければ不透明。
    Mask {
        kind: &'static [u8; 4],
        data: Option<&'a [u8]>,
    },
}

/// ICNSの要素（4バイトの種類と中身）を先頭から順に返す。ファイルの末尾を越える要素で止まる。
fn elements(bytes: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    // 先頭の8バイトは識別子と全体の長さ。
    let mut rest = bytes.get(8..).unwrap_or_default();
    std::iter::from_fn(move || {
        let kind = rest.first_chunk::<4>()?;
        // 長さは種類と長さ自身の8バイトを含む。
        let length = u32::from_be_bytes(*rest.get(4..)?.first_chunk::<4>()?) as usize;
        let data = rest.get(8..length)?;
        rest = &rest[length..];
        Some((kind, data))
    })
}

/// 幅と高さが、どちらも1から `MAX_SIDE` までならその値。
fn sides(width: u32, height: u32) -> Option<[u32; 2]> {
    let valid = |side| (1..=MAX_SIDE).contains(&side);
    (valid(width) && valid(height)).then_some([width, height])
}

/// PNGの先頭のIHDRチャンクから幅と高さを読む。
fn png_size(data: &[u8]) -> Option<[u32; 2]> {
    let header = data.strip_prefix(PNG)?.get(4..16)?;
    let (width, height) = header.strip_prefix(b"IHDR")?.split_at(4);
    sides(
        u32::from_be_bytes(width.try_into().ok()?),
        u32::from_be_bytes(height.try_into().ok()?),
    )
}

/// 先頭のボックスの種類と中身を返し、`rest` をその次へ進める。長さ（ボックス全体）の0は
/// 末尾まで、1は続く8バイトが長さ。長さの合わないボックスはNone。
fn take_box<'a>(rest: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let length = u32::from_be_bytes(*rest.first_chunk::<4>()?) as usize;
    let kind = rest.get(4..8)?;
    let (header, length) = match length {
        0 => (8, rest.len()),
        1 => (
            16,
            u64::from_be_bytes(*rest.get(8..)?.first_chunk::<8>()?)
                .try_into()
                .ok()?,
        ),
        length => (8, length),
    };
    let content = rest.get(header..length)?;
    *rest = &rest[length..];
    Some((kind, content))
}

/// JP2ファイルのコードストリーム（`jp2c` ボックスの中身）。ボックスのないコードストリームは
/// そのまま返す。長さの合わないボックスや、2つ目のコードストリームを持つものはNone
/// （デコーダーが別のコードストリームを選ぶ余地を残さない）。パレット（`pclr`）と成分の対応
/// （`cmap`）を持つものもNone。対応の項目ごとに全ピクセル分の成分が複製され、項目の数に
/// 上限がない。
fn codestream(data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(J2K) {
        return Some(data);
    }
    let (mut rest, mut found) = (data, None);
    while !rest.is_empty() {
        let (kind, mut content) = take_box(&mut rest)?;
        match kind {
            b"jp2c" if found.replace(content).is_some() => return None,
            b"jp2h" => {
                while !content.is_empty() {
                    if let (b"pclr" | b"cmap", _) = take_box(&mut content)? {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// ヘッダーのマーカーを `at` から辿り、ヘッダーを終えるマーカー `end` の位置を返す。符号化の
/// 指定（COD・COC）が独自のプリシンクトを持つか、コードブロックが1,024ピクセル（32×32）より
/// 小さければNone。どちらも、ピクセル数に比例する管理用の確保を何倍にも増やせる（2×2の
/// プリシンクトで、上限と照合する量の約19倍）。進行順の変更（POC）、まとめたパケットヘッダー（PPM・PPT）、
/// 多すぎる量子化の段階幅、ここにないマーカーもNone。区切りの進め方はデコーダー（hayro-jpeg2000）に合わせる。
/// デコーダーはCOD・COC・RGNの長さを見ず、量子化（QCD・QCC）は方式で決まる分だけ読む。
fn coding_header(stream: &[u8], mut at: usize, end: u8) -> Option<usize> {
    let plain = |style: u8, [width, height]: [u8; 2]| {
        style & 1 == 0 && u16::from(width) + u16::from(height) >= 6
    };
    loop {
        let [0xff, marker] = *stream.get(at..)?.first_chunk::<2>()? else {
            return None;
        };
        if marker == end {
            return Some(at);
        }
        // マーカーに続く部分。先頭の2バイトは、この2バイトを含む長さ。
        let body = stream.get(at + 2..)?;
        let length = || Some(usize::from(u16::from_be_bytes(*body.first_chunk::<2>()?)));
        // 量子化の方式（下位5ビット）ごとに、残り `rest` バイトのうちデコーダーが読む量。
        // 段階幅（方式0は1バイト、方式2は2バイト）は、使われる最大の97個（1＋3×階層数。
        // 階層数は32まで）を超えたらNone。デコーダーは書かれた数だけ読み、全タイルへ複製する。
        let steps = |style: u8, rest: usize| match style & 0x1f {
            0 if rest <= 97 => Some(rest),
            1 => Some(2),
            2 if rest / 2 <= 97 => Some(rest / 2 * 2),
            _ => None,
        };
        at += 2 + match marker {
            0x30..=0x3f => 0,
            // COD。長さ、指定、進行順、レイヤー数（2バイト）、色変換、階層数、コードブロックの
            // 幅と高さ（2を引いた指数）、符号化の方式、変換。
            0x52 => {
                let body = body.first_chunk::<12>()?;
                plain(body[2], [body[8], body[9]]).then_some(12)?
            }
            // COC。長さ、成分、指定の後は、CODの階層数から後ろと同じ。
            0x53 => {
                let body = body.first_chunk::<9>()?;
                plain(body[3], [body[5], body[6]]).then_some(9)?
            }
            0x5c => 3 + steps(*body.get(2)?, length()?.checked_sub(3)?)?,
            0x5d => 4 + steps(*body.get(3)?, length()?.checked_sub(4)?)?,
            // RGN。長さ、成分、方式、ずらす量。
            0x5e => 5,
            // TLM・PLT・CRG・COM。符号化に関わらないので、長さの分だけ飛ばす。
            0x55 | 0x58 | 0x63 | 0x64 => length().filter(|length| *length >= 2)?,
            _ => return None,
        };
    }
}

/// コードストリームの主ヘッダー（`at` から）と、すべてのタイルパートのヘッダーが単純な符号化の
/// 指定だけを持つか。タイルパートのヘッダーは、主ヘッダーの指定を上書きできる。
fn plain_coding(stream: &[u8], at: usize) -> Option<()> {
    const SOT: u8 = 0x90;
    const SOD: u8 = 0x93;
    let mut at = coding_header(stream, at, SOT)?;
    // タイルパートは、SOT（識別子と10バイト。6バイト目からタイルパート全体の長さで、0は
    // 末尾まで）、ヘッダー、SOD、データの順。データの後にSOTがなければ、そこで終わる。
    while stream.get(at..)?.starts_with(&[0xff, SOT]) {
        let length = u32::from_be_bytes(*stream.get(at + 6..)?.first_chunk::<4>()?) as usize;
        let end = match length {
            0 => stream.len(),
            length => at.checked_add(length)?,
        };
        let data = coding_header(stream, at + 12, SOD)? + 2;
        if data > end || end > stream.len() {
            return None;
        }
        at = end;
    }
    Some(())
}

/// JPEG 2000の幅と高さ。単純な構成のものだけを受け付ける。コードストリームの先頭（SIZ）の
/// 原点のずれ、成分の間引き、5つ以上の成分、細かいタイルは、報告される幅と高さが小さいまま、
/// デコーダーが確保する量だけを大きくできる（255分の1に間引いた1ピクセルのタイルなど）。
/// 符号化の指定は `coding_header` を参照。
fn jp2_size(data: &[u8]) -> Option<[u32; 2]> {
    // SOCとSIZの識別子に続いて、長さ（2バイト）、機能（2バイト）、基準グリッドの幅と高さ、
    // 画像の原点、タイルの幅と高さ、タイルの原点（各4バイト）、成分の数（2バイト）。
    let stream = codestream(data)?;
    let siz = stream.strip_prefix(J2K)?;
    let word = |at: usize| Some(u32::from_be_bytes(*siz.get(at..)?.first_chunk::<4>()?));
    let [width, height] = sides(word(4)?, word(8)?)?;
    let [tile_width, tile_height] = [word(20)?, word(24)?];
    let origin = [word(12)?, word(16)?, word(28)?, word(32)?];
    let components = usize::from(u16::from_be_bytes(*siz.get(36..)?.first_chunk::<2>()?));
    // 成分ごとに、深さと横・縦の間引き（各1バイト）。その後にヘッダーの残りが続く。
    let sampling = siz.get(38..38 + 3 * components)?.as_chunks::<3>().0;
    let tiles = u64::from(width.div_ceil(tile_width.max(1)))
        * u64::from(height.div_ceil(tile_height.max(1)));
    let plain = origin == [0; 4]
        && tile_width > 0
        && tile_height > 0
        && tiles <= JP2_TILES
        && (1..=4).contains(&components)
        && sampling.iter().all(|[_, x, y]| [*x, *y] == [1, 1])
        && plain_coding(stream, J2K.len() + 38 + 3 * components).is_some();
    plain.then_some([width, height])
}

/// ICNSから表示する1枚を選ぶ。最も大きい画像で、同じ大きさならPNG、JPEG 2000、ARGB、
/// 24bitとマスクの順。1・4・8bitの旧形式（`ICN#`・`icl8` など）は対象にしない。
pub fn icns(bytes: &[u8]) -> Result<Icon<'_>, Refused> {
    if !bytes.starts_with(ICNS) {
        return Err(Refused::Empty);
    }
    let (_, mut icon) = elements(bytes)
        .filter_map(|(kind, data)| candidate(kind, data))
        .max_by_key(|(preference, icon)| {
            (u64::from(icon.width) * u64::from(icon.height), *preference)
        })
        .ok_or(Refused::Empty)?;
    // マスクは選んだ1枚の分だけ探す。大きさが合わないものは使わない。
    if let Source::Packed(packed) = &mut icon.source
        && let Alpha::Mask { kind, data } = &mut packed.alpha
    {
        let length = (packed.side * packed.side) as usize;
        *data = elements(bytes)
            .find(|(candidate, data)| candidate == kind && data.len() == length)
            .map(|(_, data)| data);
    }
    Ok(icon)
}

/// 要素が表示できる画像なら、同じ大きさの中での優先度と画像。PNGとJPEG 2000は、要素の種類では
/// なく中身の先頭で見分ける（同じ種類の要素にどちらも入る）。
fn candidate<'a>(kind: &[u8; 4], data: &'a [u8]) -> Option<(u8, Icon<'a>)> {
    if let Some([width, height]) = png_size(data) {
        let source = Source::Png(data);
        return Some((
            3,
            Icon {
                width,
                height,
                source,
            },
        ));
    }
    if data.starts_with(JP2) || data.starts_with(J2K) {
        let [width, height] = jp2_size(data)?;
        let image = hayro_jpeg2000::Image::new(data, &Default::default()).ok()?;
        if [image.width(), image.height()] != [width, height] {
            return None;
        }
        let source = Source::Jp2(Box::new(image));
        return Some((
            2,
            Icon {
                width,
                height,
                source,
            },
        ));
    }
    let (side, mask) = match kind {
        b"ic04" => (16, None),
        b"ic05" => (32, None),
        b"icsb" => (18, None),
        b"icsB" => (36, None),
        b"sb24" => (24, None),
        b"SB24" => (48, None),
        b"is32" => (16, Some(b"s8mk")),
        b"il32" => (32, Some(b"l8mk")),
        b"ih32" => (48, Some(b"h8mk")),
        b"it32" => (128, Some(b"t8mk")),
        _ => return None,
    };
    let (preference, color, alpha) = match mask {
        None => (1, data.strip_prefix(b"ARGB")?, Alpha::Packed),
        Some(mask) => {
            // 128ピクセルの要素だけ、圧縮データの前に0が4バイト入る。
            let color = match kind {
                b"it32" => data.strip_prefix(&[0; 4]).unwrap_or(data),
                _ => data,
            };
            let alpha = Alpha::Mask {
                kind: mask,
                data: None,
            };
            (0, color, alpha)
        }
    };
    let source = Source::Packed(Packed { side, color, alpha });
    Some((
        preference,
        Icon {
            width: side,
            height: side,
            source,
        },
    ))
}

impl Packed<'_> {
    /// RGBAへ展開する。
    pub fn unpack(&self) -> Result<image::RgbaImage, Refused> {
        let mut pixels = vec![[255u8; 4]; (self.side * self.side) as usize];
        match self.alpha {
            Alpha::Packed => {
                let mut input = self.color;
                for channel in [3, 0, 1, 2] {
                    input = unpack_channel(input, &mut pixels, channel)?;
                }
            }
            // 1ピクセル4バイト以上あれば、圧縮していないARGBの並び（アルファは使わない）。
            // 圧縮したデータは、繰り返しを使わずに128バイトずつ写す最悪の場合でも1ピクセル
            // 約3バイトで、4バイトに届かない（libicnsと同じ判定）。
            Alpha::Mask { data: mask, .. } => {
                if self.color.len() >= pixels.len() * 4 {
                    for (pixel, source) in pixels.iter_mut().zip(self.color.as_chunks::<4>().0) {
                        pixel[..3].copy_from_slice(&source[1..]);
                    }
                } else {
                    let mut input = self.color;
                    for channel in 0..3 {
                        input = unpack_channel(input, &mut pixels, channel)?;
                    }
                }
                for (pixel, alpha) in pixels.iter_mut().zip(mask.unwrap_or_default()) {
                    pixel[3] = *alpha;
                }
            }
        }
        image::RgbaImage::from_raw(self.side, self.side, pixels.into_flattened())
            .ok_or_else(corrupt)
    }
}

/// 1チャンネル分のRLEを全ピクセルへ展開し、残りの入力を返す。制御バイトの最上位ビットが
/// 立っていれば次の1バイトを（制御バイト−125）回繰り返し、そうでなければ続く
/// （制御バイト＋1）バイトをそのまま写す。チャンネルの終わりを越える分は、入力を読み進めた
/// うえで捨てる。入力が途中で終わるものはエラーにする。
fn unpack_channel<'a>(
    mut input: &'a [u8],
    pixels: &mut [[u8; 4]],
    channel: usize,
) -> Result<&'a [u8], Refused> {
    let mut pixels = pixels.iter_mut();
    while pixels.len() > 0 {
        let (&control, rest) = input.split_first().ok_or_else(corrupt)?;
        if control & 0x80 != 0 {
            let (&value, rest) = rest.split_first().ok_or_else(corrupt)?;
            for pixel in pixels.by_ref().take(usize::from(control) - 125) {
                pixel[channel] = value;
            }
            input = rest;
        } else {
            let (literal, rest) = rest
                .split_at_checked(usize::from(control) + 1)
                .ok_or_else(corrupt)?;
            // zipは先の列から取り出す。ピクセルを後に置き、余分に進めない。
            for (value, pixel) in literal.iter().zip(pixels.by_ref()) {
                pixel[channel] = *value;
            }
            input = rest;
        }
    }
    Ok(input)
}

/// ICOでimageクレートが選ぶ要素（色深度が最大、次に面積が最大）の中身を、先頭から `limit`
/// バイトまで読む。ICOでなければNone。ファイル全体は読まない。
pub fn ico_entry(file: &mut (impl Read + Seek), limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    // 予約（0）、種類（1がアイコン）、要素の数。続いて16バイトの要素が並ぶ。
    let mut header = [0; 6];
    if file.read_exact(&mut header).is_err() || header[..4] != [0, 0, 1, 0] {
        return Ok(None);
    }
    let mut entries = vec![0; 16 * usize::from(u16::from_le_bytes([header[4], header[5]]))];
    if file.read_exact(&mut entries).is_err() {
        return Ok(None);
    }
    // 幅と高さは1バイトで、0は256。色深度は6バイト目から、データの位置は12バイト目から。
    let score = |entry: &[u8; 16]| {
        let side = |value: u8| if value == 0 { 256 } else { u32::from(value) };
        (
            u16::from_le_bytes([entry[6], entry[7]]),
            side(entry[0]) * side(entry[1]),
        )
    };
    // 同点は最後の要素、次に先頭に近い要素（imageクレートと同じ選び方）。
    let Some((last, others)) = entries.as_chunks::<16>().0.split_last() else {
        return Ok(None);
    };
    let best = others.iter().fold(last, |best, entry| {
        if score(entry) > score(best) {
            entry
        } else {
            best
        }
    });
    let offset = u32::from_le_bytes([best[12], best[13], best[14], best[15]]);
    file.seek(SeekFrom::Start(offset.into()))?;
    let mut data = Vec::new();
    file.take(limit).read_to_end(&mut data)?;
    Ok(Some(data))
}

/// ICOで選ばれる要素（`ico_entry`）がPNGなら、その1枚。imageクレートはRGBA以外のPNGを
/// 拒否するが、RGBやパレットのPNGを入れたICOがある。PNGでなければNoneを返し、imageクレートに
/// 任せる（BMPとマスクの処理を持つ）。
pub fn ico(entry: &[u8]) -> Option<Icon<'_>> {
    let [width, height] = png_size(entry)?;
    let source = Source::Png(entry);
    Some(Icon {
        width,
        height,
        source,
    })
}

/// ICOで選ばれる要素（`ico_entry`）が非圧縮の32bitのBMPで、アルファに0以外があれば、上の行から
/// 並べた各ピクセルのアルファ。imageクレートは32bitでもANDマスクのビットが立つピクセルを透明に
/// するため、マスクをアルファの2値化で作ったアイコンは半透明の縁や影が消える。
/// Windowsと主要ブラウザーは、32bitでアルファがあればマスクを使わない。
pub fn ico_alpha(entry: &[u8]) -> Option<Vec<u8>> {
    // BITMAPINFOHEADER。大きさ（40）、幅、高さ（マスクの分を含む2倍）、プレーン数、色深度、圧縮。
    let field = |at: usize| Some(u32::from_le_bytes(*entry.get(at..)?.first_chunk::<4>()?));
    let (width, height) = (field(4)? as usize, field(8)? as usize / 2);
    if field(0)? != 40 || field(12)? >> 16 != 32 || field(16)? != 0 || width == 0 {
        return None;
    }
    // 行は下から上へ並ぶ。1ピクセルはBGRAの4バイトで、行の詰め物はない。
    let pixels = entry
        .get(40..)?
        .get(..width.checked_mul(height)?.checked_mul(4)?)?;
    let alpha: Vec<u8> = pixels
        .chunks_exact(width * 4)
        .rev()
        .flat_map(|row| row.iter().skip(3).step_by(4).copied())
        .collect();
    alpha.iter().any(|alpha| *alpha != 0).then_some(alpha)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 要素を並べたICNS。
    pub fn icns_file(elements: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, data) in elements {
            body.extend_from_slice(*kind);
            body.extend_from_slice(&(data.len() as u32 + 8).to_be_bytes());
            body.extend_from_slice(data);
        }
        let mut file = ICNS.to_vec();
        file.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
        file.extend(body);
        file
    }

    /// 要素（幅、高さ、色深度、中身）を並べたICO。
    pub fn ico_file(entries: &[(u8, u8, u16, &[u8])]) -> Vec<u8> {
        let mut file = vec![0, 0, 1, 0];
        file.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        let mut offset = 6 + 16 * entries.len();
        for (width, height, depth, data) in entries {
            file.extend_from_slice(&[*width, *height, 0, 0, 1, 0]);
            file.extend_from_slice(&depth.to_le_bytes());
            file.extend_from_slice(&(data.len() as u32).to_le_bytes());
            file.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += data.len();
        }
        for (.., data) in entries {
            file.extend_from_slice(data);
        }
        file
    }

    pub fn png(image: impl Into<image::DynamicImage>) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .into()
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    /// ICOに入れる2×2のBMP。画素（16バイト）は下の行から並び、ANDマスクが後に続く。
    /// マスクは下の行の2ピクセルを透明にする。
    pub fn bitmap(depth: u16, pixels: &[u8; 16]) -> Vec<u8> {
        let mut data = 40u32.to_le_bytes().to_vec();
        data.extend_from_slice(&2u32.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&depth.to_le_bytes());
        data.extend_from_slice(&[0; 24]);
        data.extend_from_slice(pixels);
        data.extend_from_slice(&[0xc0, 0, 0, 0, 0, 0, 0, 0]);
        data
    }

    /// ICOで選ばれる要素の中身。ICOでなければ空。
    fn entry(file: &[u8]) -> Vec<u8> {
        ico_entry(&mut std::io::Cursor::new(file), u64::MAX)
            .unwrap()
            .unwrap_or_default()
    }

    /// 基準グリッド・タイル・成分（深さ、横と縦の間引き）を指定した、JPEG 2000の先頭。
    fn siz(grid: [u32; 2], origin: [u32; 4], tile: [u32; 2], components: &[[u8; 3]]) -> Vec<u8> {
        let words = [
            grid[0], grid[1], origin[0], origin[1], tile[0], tile[1], origin[2], origin[3],
        ];
        let mut data = [J2K, &[0, 0, 0, 0]].concat();
        data.extend(words.iter().flat_map(|word| word.to_be_bytes()));
        data.extend_from_slice(&(components.len() as u16).to_be_bytes());
        data.extend(components.iter().flatten());
        data
    }

    /// マーカーと、長さを前に付けた中身。
    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        [
            &[0xff, marker],
            &(body.len() as u16 + 2).to_be_bytes(),
            body,
        ]
        .concat()
    }

    /// 符号化の指定（COD）。指定、コードブロックの幅と高さ（2を引いた指数）、プリシンクト。
    fn cod(style: u8, block: [u8; 2], precincts: &[u8]) -> Vec<u8> {
        let fixed = [style, 0, 0, 1, 0, 5, block[0], block[1], 0, 1];
        segment(0x52, &[&fixed, precincts].concat())
    }

    /// タイルパート。SOT（`length` はタイルパート全体の長さ）、ヘッダー、SOD、1バイトのデータ。
    fn tile_part(length: u32, header: &[u8]) -> Vec<u8> {
        let sot = [&[0, 0], &length.to_be_bytes()[..], &[0, 1]].concat();
        [&segment(0x90, &sot), header, &[0xff, 0x93, 0]].concat()
    }

    /// `siz` に、主ヘッダーの残り（`main`）とタイルパートを続けたコードストリーム。
    fn coded(siz: &[u8], main: &[u8], tile_parts: &[u8]) -> Vec<u8> {
        [siz, main, tile_parts, &[0xff, 0xd9]].concat()
    }

    /// 64×64のコードブロックで符号化した、タイルパート1つのコードストリーム。
    fn j2k(grid: [u32; 2], origin: [u32; 4], tile: [u32; 2], components: &[[u8; 3]]) -> Vec<u8> {
        let main = [cod(0, [4, 4], &[]), segment(0x5c, &[0x40, 0x48])].concat();
        coded(
            &siz(grid, origin, tile, components),
            &main,
            &tile_part(0, &[]),
        )
    }

    fn solid(width: u32, height: u32) -> Vec<u8> {
        png(image::RgbaImage::new(width, height))
    }

    fn unpacked(file: &[u8]) -> Result<Vec<u8>, Refused> {
        match icns(file)?.source {
            Source::Packed(packed) => Ok(packed.unpack()?.into_raw()),
            _ => panic!("expected a packed icon"),
        }
    }

    #[test]
    fn icns_picks_the_largest_image_and_prefers_png_at_the_same_size() {
        let (small, large, wide) = (solid(16, 16), solid(64, 64), solid(40, 20));
        let argb = [b"ARGB".as_slice(), &[0xff, 9].repeat(4 * 8)].concat();
        let rle = [0xff, 9].repeat(3 * 8);
        let file = icns_file(&[
            (b"TOC ", &[0; 16]),
            (b"ic07", &large),
            (b"icp4", &small),
            (b"il32", &rle),
            (b"info", b"bplist00"),
        ]);
        let icon = icns(&file).unwrap();
        assert_eq!([icon.width, icon.height], [64, 64]);
        assert!(matches!(icon.source, Source::Png(data) if data == large));
        // 大きさは要素の種類ではなく中身から読む。
        let file = icns_file(&[(b"icp4", &wide), (b"is32", &rle)]);
        let icon = icns(&file).unwrap();
        assert_eq!([icon.width, icon.height], [40, 20]);
        // 同じ32ピクセルなら、PNG、ARGB、24bitの順に選ぶ。
        let png32 = solid(32, 32);
        let all = [
            (b"il32", rle.as_slice()),
            (b"ic11", png32.as_slice()),
            (b"ic05", argb.as_slice()),
        ];
        assert!(matches!(
            icns(&icns_file(&all)).unwrap().source,
            Source::Png(_)
        ));
        let packed = [all[2], all[0]];
        let file = icns_file(&packed);
        let icon = icns(&file).unwrap();
        assert!(matches!(
            icon.source,
            Source::Packed(Packed {
                alpha: Alpha::Packed,
                ..
            })
        ));
        // 表示できる要素がない、ICNSではない、要素の長さが壊れている。
        assert!(icns(&icns_file(&[(b"icl8", &[0; 1024]), (b"ic05", b"RGBA")])).is_err());
        assert!(icns(b"icns").is_err());
        assert!(icns(&png32).is_err());
        let mut cut = icns_file(&[(b"ic07", &large)]);
        cut.truncate(cut.len() - 1);
        assert!(icns(&cut).is_err());
        assert!(icns(b"icns\0\0\0\x10ic07\0\0\0\x04").is_err());
    }

    #[test]
    fn packed_icons_unpack_runs_literals_masks_and_argb() {
        // 16×16。赤は10を256個（130個の繰り返しを2回。2回目は終わりを越える分を捨てる）、
        // 緑は20を3個そのまま並べ、残りを30の繰り返し、青は40。
        let mut color = vec![0xff, 10, 0xff, 10];
        color.extend_from_slice(&[2, 20, 20, 20, 0xff, 30, 0xfa, 30]);
        color.extend_from_slice(&[0xff, 40, 0xfb, 40]);
        let mut mask = vec![255; 256];
        mask[1] = 77;
        let pixels = unpacked(&icns_file(&[(b"s8mk", &mask), (b"is32", &color)])).unwrap();
        assert_eq!(pixels.len(), 16 * 16 * 4);
        assert_eq!(pixels[..8], [10, 20, 40, 255, 10, 20, 40, 77]);
        assert_eq!(pixels[12..16], [10, 30, 40, 255]);
        assert_eq!(pixels[255 * 4..], [10, 30, 40, 255]);
        // マスクがない、または大きさが合わなければ不透明。
        let opaque = unpacked(&icns_file(&[(b"s8mk", &mask[1..]), (b"is32", &color)])).unwrap();
        assert_eq!(opaque[4..8], [10, 20, 40, 255]);
        // 写す並びがチャンネルの終わりを越えたら、越えた分も読み進めてから次のチャンネルへ移る。
        // 赤は255個の10の後、4バイトを写す指定（11から14）で、最後の1ピクセルに11だけを使う。
        let mut over = vec![0xff, 10, 0xfa, 10, 3, 11, 12, 13, 14];
        over.extend_from_slice(&[0xff, 30, 0xfb, 30, 0xff, 40, 0xfb, 40]);
        let pixels = unpacked(&icns_file(&[(b"is32", &over)])).unwrap();
        assert_eq!(pixels[254 * 4..], [10, 30, 40, 255, 11, 30, 40, 255]);
        // 入力が途中で終わるものは拒否する。
        let short = &color[..color.len() - 1];
        assert!(unpacked(&icns_file(&[(b"is32", short)])).is_err());
        assert!(unpacked(&icns_file(&[(b"is32", &[5, 1, 2])])).is_err());
        // 圧縮していない並び（ARGBで、アルファは使わない）。
        let raw = [9, 1, 2, 3].repeat(256);
        let pixels = unpacked(&icns_file(&[(b"is32", &raw), (b"s8mk", &mask)])).unwrap();
        assert_eq!(pixels[..8], [1, 2, 3, 255, 1, 2, 3, 77]);
        // 128ピクセルの要素は、0の4バイトの後に圧縮データが続く。
        let plane = |value: u8| [0xff, value].repeat(127);
        let large = [vec![0; 4], plane(1), plane(2), plane(3)].concat();
        let pixels = unpacked(&icns_file(&[(b"it32", &large)])).unwrap();
        assert_eq!(pixels.len(), 128 * 128 * 4);
        assert_eq!(pixels[pixels.len() - 4..], [1, 2, 3, 255]);
        // ARGBはアルファ、赤、緑、青の順に圧縮して持つ。
        let channel = |value: u8| [0xff, value, 0xfb, value];
        let argb = [b"ARGB".to_vec(), [50, 60, 70, 80].map(channel).concat()].concat();
        let pixels = unpacked(&icns_file(&[(b"ic04", &argb)])).unwrap();
        assert_eq!(pixels[..4], [60, 70, 80, 50]);
        assert_eq!(pixels[255 * 4..], [60, 70, 80, 50]);
    }

    #[test]
    fn ico_follows_the_image_crate_choice_and_reads_bitmap_alpha() {
        let (small, large) = (solid(16, 16), solid(48, 32));
        // 色深度が同じなら面積が大きい要素。幅と高さの0は256。
        let file = ico_file(&[
            (16, 16, 32, &small),
            (48, 32, 32, &large),
            (16, 16, 8, &small),
        ]);
        let chosen = entry(&file);
        let icon = ico(&chosen).unwrap();
        assert_eq!([icon.width, icon.height], [48, 32]);
        assert!(matches!(icon.source, Source::Png(data) if data.starts_with(&large)));
        let file = ico_file(&[(0, 0, 32, &large), (48, 48, 32, &small)]);
        assert_eq!(ico(&entry(&file)).unwrap().width, 48);
        // 色深度が高い要素を、大きい要素より先に選ぶ。同点は最後の要素。
        let file = ico_file(&[(48, 32, 8, &large), (16, 16, 32, &small)]);
        assert_eq!(ico(&entry(&file)).unwrap().width, 16);
        let file = ico_file(&[(16, 16, 32, &small), (16, 16, 32, &large)]);
        assert_eq!(ico(&entry(&file)).unwrap().width, 48);

        // アルファは下の行から1、2、3、4。
        let pixels = [0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4];
        let file = ico_file(&[(2, 2, 32, &bitmap(32, &pixels))]);
        assert!(ico(&entry(&file)).is_none());
        assert_eq!(ico_alpha(&entry(&file)).unwrap(), [3, 4, 1, 2]);
        // アルファがすべて0、32bit以外、PNG、途中で切れたデータはimageクレートの結果を使う。
        let file = ico_file(&[(2, 2, 32, &bitmap(32, &[0; 16]))]);
        assert!(ico_alpha(&entry(&file)).is_none());
        let file = ico_file(&[(2, 2, 24, &bitmap(24, &pixels))]);
        assert!(ico_alpha(&entry(&file)).is_none());
        assert!(ico_alpha(&entry(&ico_file(&[(16, 16, 32, &small)]))).is_none());
        let file = ico_file(&[(2, 2, 32, &bitmap(32, &pixels)[..50])]);
        assert!(ico_alpha(&entry(&file)).is_none());
        assert!(entry(b"\0\0\x01\0\x02\0").is_empty() && entry(b"\0\0\x02\0").is_empty());
        // 最後以外の要素どうしが同点なら先頭に近い要素。読むのは指定したバイト数まで。
        let file = ico_file(&[
            (48, 32, 32, &large),
            (48, 32, 32, &small),
            (16, 16, 8, &small),
        ]);
        assert!(entry(&file).starts_with(&large));
        let head = ico_entry(&mut std::io::Cursor::new(&file), 24).unwrap();
        assert_eq!(head.as_deref(), Some(&large[..24]));
        // 幅や高さが0、または上限を超えるPNGは選ばない。
        let png_header = |width: u32, height: u32| {
            let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
            [PNG, &[0, 0, 0, 13], b"IHDR", &size, &[8, 6, 0, 0, 0]].concat()
        };
        assert_eq!(png_size(&png_header(MAX_SIDE, 1)), Some([MAX_SIDE, 1]));
        for [width, height] in [[u32::MAX, u32::MAX], [MAX_SIDE + 1, 1], [0, 16], [16, 0]] {
            let header = png_header(width, height);
            assert!(ico(&entry(&ico_file(&[(0, 0, 32, &header)]))).is_none());
            let file = icns_file(&[(b"ic10", &header), (b"icp4", &small)]);
            assert_eq!(icns(&file).unwrap().width, 16);
        }
    }

    #[test]
    fn jpeg_2000_is_accepted_only_in_a_plain_layout() {
        let rgba = [[7, 1, 1]; 4];
        let plain = j2k([512, 256], [0; 4], [512, 256], &rgba);
        assert_eq!(jp2_size(&plain), Some([512, 256]));
        // JP2ファイルでは `jp2c` ボックスの中身を読む。長さ0は末尾まで、1は64bitの長さ。
        let boxed = |kind: &[u8; 4], data: &[u8]| {
            [
                &(data.len() as u32 + 8).to_be_bytes(),
                kind.as_slice(),
                data,
            ]
            .concat()
        };
        let head = [JP2, &boxed(b"ftyp", b"jp2 \0\0\0\0jp2 ")].concat();
        let file = [
            head.clone(),
            boxed(b"jp2h", &[0; 14]),
            boxed(b"jp2c", &plain),
        ]
        .concat();
        assert_eq!(jp2_size(&file), Some([512, 256]));
        let open = [head.as_slice(), &[0, 0, 0, 0], b"jp2c", &plain].concat();
        assert_eq!(jp2_size(&open), Some([512, 256]));
        let long = (plain.len() as u64 + 16).to_be_bytes();
        let wide = [head.as_slice(), &[0, 0, 0, 1], b"jp2c", &long, &plain].concat();
        assert_eq!(jp2_size(&wide), Some([512, 256]));
        // 2つ目のコードストリーム、末尾を越えるボックス、コードストリームのないファイル。
        assert_eq!(
            jp2_size(&[file.clone(), boxed(b"jp2c", &plain)].concat()),
            None
        );
        assert_eq!(jp2_size(&file[..file.len() - 1]), None);
        assert_eq!(jp2_size(&head), None);
        // 報告される大きさを保ったまま、デコーダーの確保量だけを増やせる構成は受け付けない。
        let tiles = |tile| jp2_size(&j2k([1024, 1024], [0; 4], tile, &rgba));
        assert_eq!(tiles([32, 32]), Some([1024, 1024]));
        assert_eq!(tiles([32, 31]), None);
        assert_eq!(tiles([1, 1]), None);
        assert_eq!(tiles([0, 1024]), None);
        let thinned = [[7, 255, 255]; 3];
        assert_eq!(
            jp2_size(&j2k([16320, 16320], [0; 4], [1, 1], &thinned)),
            None
        );
        assert_eq!(jp2_size(&j2k([64, 64], [0; 4], [64, 64], &thinned)), None);
        assert_eq!(
            jp2_size(&j2k([64, 64], [0; 4], [64, 64], &[[7, 1, 1]; 5])),
            None
        );
        assert_eq!(jp2_size(&j2k([64, 64], [0; 4], [64, 64], &[])), None);
        for origin in [[1, 0, 0, 0], [0, 1, 0, 0], [0, 0, 1, 0], [0, 0, 0, 1]] {
            assert_eq!(jp2_size(&j2k([64, 64], origin, [64, 64], &rgba)), None);
        }
        assert_eq!(
            jp2_size(&j2k([MAX_SIDE + 1, 1], [0; 4], [MAX_SIDE + 1, 1], &rgba)),
            None
        );
        assert_eq!(jp2_size(&j2k([0, 64], [0; 4], [64, 64], &rgba)), None);
        // SIZの途中や、タイルパートの前で終わるコードストリーム。
        let header = siz([512, 256], [0; 4], [512, 256], &rgba);
        assert_eq!(jp2_size(&header), None);
        assert_eq!(jp2_size(&header[..header.len() - 1]), None);
        // 受け付けない要素は候補にせず、ほかの画像を選ぶ。
        let bomb = j2k([16320, 16320], [0; 4], [1, 1], &thinned);
        let file = icns_file(&[(b"ic08", &bomb), (b"icp4", &solid(16, 16))]);
        assert!(matches!(icns(&file).unwrap().source, Source::Png(_)));
        assert!(icns(&icns_file(&[(b"ic08", &bomb)])).is_err());
    }

    #[test]
    fn jpeg_2000_headers_must_keep_the_plain_coding() {
        let header = siz([64, 64], [0; 4], [64, 64], &[[7, 1, 1]; 4]);
        let qcd = segment(0x5c, &[0x40, 0x48]);
        let accepts = |main: &[&[u8]], tile_parts: &[u8]| {
            jp2_size(&coded(&header, &main.concat(), tile_parts)).is_some()
        };
        let part = tile_part(0, &[]);
        // コードブロックは1,024ピクセル以上（32×32、4×1024）。プリシンクトは既定だけ。
        assert!(accepts(&[&cod(0, [3, 3], &[]), &qcd], &part));
        assert!(accepts(&[&cod(6, [0, 8], &[]), &qcd], &part));
        assert!(!accepts(&[&cod(0, [2, 3], &[]), &qcd], &part));
        assert!(!accepts(&[&cod(0, [0, 0], &[]), &qcd], &part));
        assert!(!accepts(&[&cod(1, [4, 4], &[0x11; 6]), &qcd], &part));
        // 成分ごとの指定（COC）も同じ。
        let coc =
            |style: u8, block: [u8; 2]| segment(0x53, &[0, style, 5, block[0], block[1], 0, 1]);
        let plain = cod(0, [4, 4], &[]);
        assert!(accepts(&[&plain, &coc(0, [3, 3]), &qcd], &part));
        assert!(!accepts(&[&plain, &coc(0, [2, 2]), &qcd], &part));
        assert!(!accepts(&[&plain, &coc(1, [4, 4]), &qcd], &part));
        // 符号化に関わらないマーカー（COM・TLM・CRG・RGN・QCC、長さのない0x30）は読み飛ばす。
        let extras = [
            segment(0x64, b"\0\x01comment"),
            segment(0x55, &[0; 4]),
            segment(0x63, &[0; 4]),
            segment(0x5e, &[0, 0, 0]),
            segment(0x5d, &[1, 0x42, 0x48, 0, 0x48, 0]),
            vec![0xff, 0x30],
        ]
        .concat();
        assert!(accepts(&[&plain, &qcd, &extras], &part));
        // 進行順の変更（POC）、まとめたパケットヘッダー（PPM）、知らないマーカー。
        for marker in [0x5f, 0x60, 0x57, 0x70] {
            assert!(!accepts(&[&plain, &qcd, &segment(marker, &[0; 7])], &part));
        }
        // タイルパートのヘッダーも調べる。長さのあるタイルパートは、その次のタイルパートまで。
        let fine = cod(0, [5, 3], &[]);
        let fine_part = tile_part(12 + fine.len() as u32 + 3, &fine);
        let small = cod(0, [1, 1], &[]);
        let precincts = cod(1, [4, 4], &[0; 6]);
        assert!(accepts(&[&plain, &qcd], &tile_part(0, &fine)));
        assert!(accepts(
            &[&plain, &qcd],
            &[fine_part.clone(), part.clone()].concat()
        ));
        assert!(!accepts(&[&plain, &qcd], &tile_part(0, &small)));
        assert!(!accepts(&[&plain, &qcd], &tile_part(0, &precincts)));
        assert!(!accepts(
            &[&plain, &qcd],
            &tile_part(0, &segment(0x61, &[0; 3]))
        ));
        for bad in [&small, &precincts] {
            let parts = [fine_part.clone(), tile_part(0, bad)].concat();
            assert!(!accepts(&[&plain, &qcd], &parts));
        }
        // タイルパートの長さがヘッダーより短い、または末尾を越える。SOTやSODがない。
        assert!(!accepts(&[&plain, &qcd], &tile_part(13, &[])));
        assert!(!accepts(&[&plain, &qcd], &tile_part(99, &[])));
        assert!(accepts(&[&plain, &qcd], &tile_part(15, &[])));
        assert!(!accepts(&[&plain, &qcd], &[]));
        assert!(!accepts(&[&plain, &qcd], &part[..12]));
        // デコーダーが読む量は、書かれた長さと違うことがある。1組だけ読む量子化（方式1）の
        // 長い中身や、CODの長さの外に置いた指定を、読み飛ばさずに調べる。
        let hidden = segment(0x5c, &[&[0x41, 0x48, 0][..], &precincts, &qcd].concat());
        assert!(!accepts(&[&plain, &hidden], &part));
        let mut short = plain.clone();
        short[3] = 4;
        assert!(accepts(&[&short, &qcd], &part));
        let mut long = [plain.clone(), precincts.clone()].concat();
        long[3] = (plain.len() + precincts.len() - 2) as u8;
        assert!(!accepts(&[&long, &qcd], &part));
        // 量子化の段階幅は97個まで（方式0は1バイト、方式2は2バイトずつ）。成分ごとの指定も同じ。
        let steps = |style: u8, bytes: usize| [&[style][..], &vec![0x48; bytes]].concat();
        for (style, most, over) in [(0x40, 97, 98), (0x42, 194, 196)] {
            assert!(accepts(
                &[&plain, &segment(0x5c, &steps(style, most))],
                &part
            ));
            assert!(!accepts(
                &[&plain, &segment(0x5c, &steps(style, over))],
                &part
            ));
            let component = |bytes| segment(0x5d, &[&[0][..], &steps(style, bytes)].concat());
            assert!(accepts(&[&plain, &qcd, &component(most)], &part));
            assert!(!accepts(&[&plain, &qcd, &component(over)], &part));
            assert!(!accepts(&[&plain, &qcd], &tile_part(0, &component(over))));
        }
        // 量子化の方式が不明、長さが足りない。
        assert!(!accepts(&[&plain, &segment(0x5c, &[0x43, 0x48])], &part));
        assert!(!accepts(&[&plain, &[0xff, 0x5c, 0, 2, 0x40]], &part));

        // JP2ファイルでは、パレットと成分の対応を持つものを受け付けない。
        let boxed = |kind: &[u8; 4], data: &[u8]| {
            [&(data.len() as u32 + 8).to_be_bytes(), &kind[..], data].concat()
        };
        let stream = coded(&header, &[plain, qcd].concat(), &part);
        let file = |header: &[u8]| {
            let head = [JP2, &boxed(b"ftyp", b"jp2 \0\0\0\0jp2 ")].concat();
            [head, boxed(b"jp2h", header), boxed(b"jp2c", &stream)].concat()
        };
        let image_header = boxed(b"ihdr", &[0; 14]);
        let colour = boxed(b"colr", &[1, 0, 0, 0, 0, 0, 16]);
        assert!(jp2_size(&file(&[image_header.clone(), colour].concat())).is_some());
        for kind in [b"pclr", b"cmap"] {
            let header = [image_header.clone(), boxed(kind, &[0; 4])].concat();
            assert_eq!(jp2_size(&file(&header)), None);
        }
        // ヘッダーの中の、長さの合わないボックス。
        assert_eq!(
            jp2_size(&file(&[0, 0, 0, 99, b'i', b'h', b'd', b'r'])),
            None
        );
        assert_eq!(jp2_size(&file(&[0, 0, 0, 4])), None);
    }
}
