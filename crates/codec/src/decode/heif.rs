//! HEIF系（AVIF・HEIC・HEIF）。libheifで復号する。

use super::{Image, MAX_SIDE, Refused, check_bytes, check_size};
use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};

/// 準備で作って持ち続けるlibheif。作るときにプラグイン（AV1・HEVCのデコーダー）を読み込み、
/// 破棄するまで外さない（権限を絞った後はプラグインのディレクトリーを読めない）。
pub(crate) struct Heif {
    lib: LibHeif,
}

impl Heif {
    pub(crate) fn new() -> Self {
        Self {
            lib: LibHeif::new(),
        }
    }

    /// AV1とHEVCのデコーダーの名前（読み込めたかの確認と、NAGAME_PROFILEのログ用）。
    pub(crate) fn decoders(&self) -> Vec<String> {
        use libheif_rs::CompressionFormat::{Av1, Hevc};
        [Av1, Hevc]
            .into_iter()
            .flat_map(|format| self.lib.decoder_descriptors(1, Some(format)))
            .map(|decoder| decoder.id().to_owned())
            .collect()
    }

    /// 主画像の、変換（回転・反転・切り抜き）を反映した幅と高さ。
    pub(crate) fn dimensions(&self, bytes: &[u8]) -> Result<[u32; 2], Refused> {
        let context = HeifContext::read_from_bytes(bytes).map_err(Refused::corrupt)?;
        let handle = context.primary_image_handle().map_err(Refused::corrupt)?;
        Ok([handle.width(), handle.height()])
    }

    /// 主画像を8bitのRGBAへ復号する。libheifはコンテナーのirot・imir（回転・反転）を適用し、
    /// 高ビット深度もここで要求した8bitのRGBAへ変換する。HDRのトーンマッピングは行わない。
    /// tilesは、グリッドのタイルを並べて復号するスレッドの数（コーデックが作るスレッドは含まない。
    /// libheif 1.17のAPIでは設定できない）。
    pub(crate) fn decode(&self, bytes: &[u8], limit: u64, tiles: usize) -> Result<Image, Refused> {
        let mut context = HeifContext::read_from_bytes(bytes).map_err(Refused::corrupt)?;
        // 1は別のスレッドを1本作る（0は呼んだスレッドで復号する）。libheifの既定と同じく、作った
        // スレッドでタイルを復号する（本数はmin(P, 4)。`still::tiles`）。
        context.set_max_decoding_threads(tiles.max(1) as u32);
        let handle = context.primary_image_handle().map_err(Refused::corrupt)?;
        check_bytes(handle.width(), handle.height(), limit)?;
        let image = self
            .lib
            .decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)
            .map_err(Refused::corrupt)?;
        let plane = image
            .planes()
            .interleaved
            .ok_or_else(|| Refused::corrupt("no RGBA plane"))?;
        let (width, height) = (image.width(), image.height());
        check_size(width, height)?;
        if width > MAX_SIDE || height > MAX_SIDE {
            return Err(Refused::Large);
        }
        check_bytes(width, height, limit)?;
        let row = width as usize * 4;
        if plane.stride < row || plane.data.len() < plane.stride * (height as usize - 1) + row {
            return Err(Refused::corrupt("short RGBA plane"));
        }
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(row * height as usize)
            .map_err(|_| Refused::Limit)?;
        for source in plane.data.chunks(plane.stride).take(height as usize) {
            pixels.extend_from_slice(&source[..row]);
        }
        Ok(Image {
            width,
            height,
            pixels,
        })
    }
}

/// 先頭のftypボックスがHEIF系のブランドを含めば、その形式名。HEIFの規格では、静止画は
/// `mif1`（または `mif2`）、画像列は `msf1` をブランドに含める。libheifは `1pic` だけの
/// ファイルも読む。
pub(super) fn name(head: &[u8]) -> Option<&'static str> {
    if head.len() < 16 || &head[4..8] != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if size < 16 {
        return None;
    }
    // 主ブランド、マイナーバージョン（4バイト）、互換ブランドの並び。
    let major = head[8..].first_chunk::<4>()?;
    let brands: Vec<&[u8; 4]> = std::iter::once(major)
        .chain(head[16..size.min(head.len())].as_chunks::<4>().0)
        .collect();
    let has = |names: &[&[u8; 4]]| brands.iter().any(|brand| names.contains(brand));
    if has(&[b"avif", b"avis"]) {
        Some("AVIF")
    } else if has(&[
        b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs",
    ]) {
        Some("HEIC")
    } else if has(&[b"mif1", b"mif2", b"msf1", b"1pic"]) {
        Some("HEIF")
    } else {
        None
    }
}
