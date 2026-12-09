//! 2枚の画像の画素ごとの不一致度と、その着色・差分のまとまりの抽出。
//! 画素は表示用と同じBGRAで受け取り、BGRAで返す。GPUIに依存しない。
//! 指標と配色の選定理由はdocs/compare.mdを参照。

/// 比較する画像の画素（BGRA、行は幅×4バイトで詰めて並ぶ）。
#[derive(Clone, Copy)]
pub struct Pixels<'a> {
    pub bgra: &'a [u8],
    pub width: u32,
    pub height: u32,
}

/// 画素ごとの不一致度（0: 同じ、255: 最大）。枠は2枚の幅・高さの大きい方で、左上を揃える。
pub struct Field {
    pub width: u32,
    pub height: u32,
    pub magnitude: Vec<u8>,
    /// 不一致度ごとの画素数。しきい値を変えても、数え直さずに差分の画素数を求める。
    pub histogram: [u64; 256],
}

/// YIQ色差の最大値（pixelmatchと同じ定数）。不一致度はこの値に対する比の平方根で、
/// pixelmatch・Playwrightの `threshold` と同じ尺度になる。
const MAX_DELTA: f32 = 35215.;

/// 差分のまとまりを数える升目の1辺（画素）。隣り合う升目の差分を1つのまとまりにする。
const TILE: u32 = 8;

/// 外接矩形をまとめる間隔（画素）。文字列の変更は行や語ごとの矩形に分かれるので、これ以下の
/// 間隔なら1つにする。離れた部品は別の矩形のまま残る。
const MERGE: u32 = 16;

/// まとまりの結合を試みる上限。これを超える画像は差分が全体に散っており、枠は役に立たない。
const COMPONENT_LIMIT: usize = 1024;

/// 白へ合成した色（RGBの順、0〜255）。
fn over_white(p: [u8; 4]) -> [f32; 3] {
    let a = f32::from(p[3]) / 255.;
    let blend = |c: u8| 255. + (f32::from(c) - 255.) * a;
    // 入力はBGRA。
    [blend(p[2]), blend(p[1]), blend(p[0])]
}

/// 2画素の不一致度。半透明は白へ合成してからYIQの重み付き色差を取り、合成後が同じでも
/// アルファが違えば差とする（どちらも完全に透明なら、隠れたRGBが違っても同じ）。
/// 0以外の差は1以上になるよう切り上げる。
pub fn magnitude(a: [u8; 4], b: [u8; 4]) -> u8 {
    if a == b {
        return 0;
    }
    let (p, q) = (over_white(a), over_white(b));
    let (r, g, b_) = (p[0] - q[0], p[1] - q[1], p[2] - q[2]);
    let y = 0.298_895_3 * r + 0.586_622_5 * g + 0.114_482_23 * b_;
    let i = 0.595_978 * r - 0.274_176_1 * g - 0.321_801_9 * b_;
    let q_ = 0.211_470_17 * r - 0.522_617_1 * g + 0.311_146_94 * b_;
    let delta = 0.5053 * y * y + 0.299 * i * i + 0.1957 * q_ * q_;
    let colour = ((delta / MAX_DELTA).sqrt() * 255.).ceil().min(255.) as u8;
    colour.max(a[3].abs_diff(b[3]))
}

/// 基準と現在の不一致度を求める。寸法が違う場合、どちらかの画像に無い範囲（枠のうち片方に
/// しか無い範囲と、どちらにも無い隅）は最大値にする。
/// 中止された場合と、画素列の長さが寸法と合わない場合はNone。
pub fn compare(
    base: Pixels<'_>,
    current: Pixels<'_>,
    cancelled: impl Fn() -> bool,
) -> Option<Field> {
    let valid =
        |p: &Pixels<'_>| p.bgra.len() as u64 == u64::from(p.width) * u64::from(p.height) * 4;
    if !valid(&base) || !valid(&current) {
        return None;
    }
    let width = base.width.max(current.width);
    let height = base.height.max(current.height);
    let shared_width = base.width.min(current.width) as usize;
    let shared_height = base.height.min(current.height);
    let mut magnitude = vec![0u8; width as usize * height as usize];
    let mut histogram = [0u64; 256];
    for y in 0..height {
        if y % 64 == 0 && cancelled() {
            return None;
        }
        let row = &mut magnitude[y as usize * width as usize..][..width as usize];
        if y >= shared_height {
            row.fill(255);
            histogram[255] += u64::from(width);
            continue;
        }
        let a = &base.bgra[y as usize * base.width as usize * 4..][..shared_width * 4];
        let b = &current.bgra[y as usize * current.width as usize * 4..][..shared_width * 4];
        // スクリーンショットの大半の行は同じなので、行ごとに先に比べる。
        if a == b {
            histogram[0] += shared_width as u64;
        } else {
            let pairs = a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0);
            for (x, (p, q)) in pairs.enumerate() {
                let m = self::magnitude(*p, *q);
                row[x] = m;
                histogram[usize::from(m)] += 1;
            }
        }
        row[shared_width..].fill(255);
        histogram[255] += (width as usize - shared_width) as u64;
    }
    Some(Field {
        width,
        height,
        magnitude,
        histogram,
    })
}

impl Field {
    /// 不一致度がしきい値を超える画素の数。
    pub fn differing(&self, threshold: u8) -> u64 {
        self.histogram[usize::from(threshold) + 1..].iter().sum()
    }

    pub fn total(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// 最大の不一致度。
    pub fn max(&self) -> u8 {
        self.histogram.iter().rposition(|&n| n > 0).unwrap_or(0) as u8
    }

    /// 保持しているバイト数（メモリー台帳用）。
    pub fn bytes(&self) -> u64 {
        self.magnitude.len() as u64
    }
}

/// 不一致度（0〜255）の色表（RGB）。間は線形に補う。小さな差は寒色、大きな差は暖色。
/// 差分マップの着色と、比較バーのしきい値の凡例が同じ表を使う。
pub const COLOUR_STOPS: [(u8, [u8; 3]); 5] = [
    (0, [48, 96, 255]),
    (64, [0, 200, 255]),
    (128, [64, 220, 64]),
    (192, [255, 200, 0]),
    (255, [255, 32, 32]),
];

/// 不一致度の色（BGR）。
fn colour(m: u8) -> [u8; 3] {
    let upper = COLOUR_STOPS
        .iter()
        .position(|(at, _)| m <= *at)
        .unwrap_or(4)
        .max(1);
    let (from, a) = COLOUR_STOPS[upper - 1];
    let (to, b) = COLOUR_STOPS[upper];
    let t = f32::from(m - from) / f32::from(to - from);
    let mix = |index: usize| {
        let (a, b) = (f32::from(a[index]), f32::from(b[index]));
        (a + (b - a) * t).round() as u8
    };
    [mix(2), mix(1), mix(0)]
}

/// 不一致度を色にした画像（BGRA、target[0]×target[1]）を作る。targetは枠の寸法以下に丸める。
/// しきい値を超える画素は不透明、それ以外は透明にする。透明な画素にも色を書くのは、GPUの
/// 線形補間が縁で透明側のRGBを混ぜるため（0だと縁が暗くにじむ）。
/// 縮小は平均ではなく最大値で間引く。平均では、全体表示で1画素の差が消える。
pub fn render(
    field: &Field,
    target: [u32; 2],
    threshold: u8,
    cancelled: impl Fn() -> bool,
) -> Option<(Vec<u8>, [u32; 2])> {
    let width = target[0].clamp(1, field.width.max(1)) as usize;
    let height = target[1].clamp(1, field.height.max(1)) as usize;
    let (source_width, source_height) = (field.width as usize, field.height as usize);
    if source_width == 0 || source_height == 0 {
        return None;
    }
    // 各出力画素が受け持つ元画素の範囲を、割り当て表で決める（どの元画素もちょうど1つの
    // 出力画素に入る）。
    let columns: Vec<usize> = (0..source_width)
        .map(|x| x * width / source_width)
        .collect();
    let mut peaks = vec![0u8; width * height];
    for y in 0..source_height {
        if y % 64 == 0 && cancelled() {
            return None;
        }
        let row = &field.magnitude[y * source_width..][..source_width];
        let out = &mut peaks[(y * height / source_height) * width..][..width];
        if width == source_width {
            for (peak, &m) in out.iter_mut().zip(row) {
                *peak = (*peak).max(m);
            }
        } else {
            for (&column, &m) in columns.iter().zip(row) {
                out[column] = out[column].max(m);
            }
        }
    }
    let table: Vec<[u8; 3]> = (0..=255u8).map(colour).collect();
    let mut pixels = Vec::with_capacity(width * height * 4);
    for &m in &peaks {
        let [b, g, r] = table[usize::from(m)];
        pixels.extend_from_slice(&[b, g, r, if m > threshold { 255 } else { 0 }]);
    }
    Some((pixels, [width as u32, height as u32]))
}

/// しきい値を超える画素のまとまりごとの外接矩形（[x, y, 幅, 高さ]、枠の画素）。上から順。
/// 隣り合う升目（斜めを含む）と、間隔が `MERGE` 以下の矩形を1つにまとめる。
/// まとまりがlimitを超える場合はSome(None)（差分が全体に散っていて、枠では場所を示せない）。
/// 中止された場合はNone。中止は升目の行ごとと、矩形をまとめる1巡ごとに確かめる。
pub fn regions(
    field: &Field,
    threshold: u8,
    limit: usize,
    cancelled: impl Fn() -> bool,
) -> Option<Option<Vec<[u32; 4]>>> {
    let columns = field.width.div_ceil(TILE) as usize;
    let rows = field.height.div_ceil(TILE) as usize;
    // 升目ごとの、差分画素の外接矩形（左・上・右・下、両端を含む）。
    let mut tiles: Vec<Option<[u32; 4]>> = vec![None; columns * rows];
    for y in 0..field.height {
        if y % TILE == 0 && cancelled() {
            return None;
        }
        let row = &field.magnitude[y as usize * field.width as usize..][..field.width as usize];
        if row.iter().all(|&m| m <= threshold) {
            continue;
        }
        for (x, _) in row.iter().enumerate().filter(|(_, m)| **m > threshold) {
            let x = x as u32;
            let tile = &mut tiles[(y / TILE) as usize * columns + (x / TILE) as usize];
            *tile = Some(match *tile {
                Some([l, t, r, b]) => [l.min(x), t.min(y), r.max(x), b.max(y)],
                None => [x, y, x, y],
            });
        }
    }
    let mut boxes: Vec<[u32; 4]> = Vec::new();
    let mut stack = Vec::new();
    for start in 0..tiles.len() {
        if start % columns == 0 && cancelled() {
            return None;
        }
        let Some(mut bounds) = tiles[start].take() else {
            continue;
        };
        if boxes.len() == COMPONENT_LIMIT {
            return Some(None);
        }
        stack.push(start);
        while let Some(index) = stack.pop() {
            let (column, row) = (index % columns, index / columns);
            for near_row in row.saturating_sub(1)..(row + 2).min(rows) {
                for near_column in column.saturating_sub(1)..(column + 2).min(columns) {
                    if let Some([l, t, r, b]) = tiles[near_row * columns + near_column].take() {
                        bounds = [
                            bounds[0].min(l),
                            bounds[1].min(t),
                            bounds[2].max(r),
                            bounds[3].max(b),
                        ];
                        stack.push(near_row * columns + near_column);
                    }
                }
            }
        }
        boxes.push(bounds);
    }
    // 重なる矩形と近い矩形をまとめる（文字列の変更は、行や語ごとに分かれた矩形になる）。
    let near = |a: &[u32; 4], b: &[u32; 4]| {
        a[0] <= b[2] + MERGE && b[0] <= a[2] + MERGE && a[1] <= b[3] + MERGE && b[1] <= a[3] + MERGE
    };
    let mut merged = true;
    while merged {
        if cancelled() {
            return None;
        }
        merged = false;
        let mut index = 0;
        while index < boxes.len() {
            let mut other = index + 1;
            while other < boxes.len() {
                if near(&boxes[index], &boxes[other]) {
                    let b = boxes.swap_remove(other);
                    let a = &mut boxes[index];
                    *a = [
                        a[0].min(b[0]),
                        a[1].min(b[1]),
                        a[2].max(b[2]),
                        a[3].max(b[3]),
                    ];
                    merged = true;
                } else {
                    other += 1;
                }
            }
            index += 1;
        }
    }
    if boxes.len() > limit {
        return Some(None);
    }
    boxes.sort_by_key(|b| (b[1], b[0]));
    Some(Some(
        boxes
            .into_iter()
            .map(|[l, t, r, b]| [l, t, r - l + 1, b - t + 1])
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    fn field(width: u32, height: u32, points: &[(u32, u32, u8)]) -> Field {
        let mut magnitude = vec![0u8; (width * height) as usize];
        let mut histogram = [0u64; 256];
        histogram[0] = u64::from(width * height);
        for &(x, y, m) in points {
            magnitude[(y * width + x) as usize] = m;
            histogram[0] -= 1;
            histogram[usize::from(m)] += 1;
        }
        Field {
            width,
            height,
            magnitude,
            histogram,
        }
    }

    #[test]
    fn magnitude_follows_the_pixelmatch_scale_in_bgra_order() {
        assert_eq!(magnitude(BLACK, BLACK), 0);
        // 最小の差も0にならない。
        assert_eq!(magnitude([10, 10, 10, 255], [11, 10, 10, 255]), 1);
        // 黒と白の色差は 0.5053 × 255² ≒ 32857。√(32857 / 35215) × 255 ≒ 246.3。
        assert_eq!(magnitude(BLACK, WHITE), 247);
        assert_eq!(magnitude(WHITE, BLACK), 247);
        // BGRAの赤（色差 ≒ 10410）と青（≒ 3676）。色順を取り違えると入れ替わる。
        assert_eq!(magnitude([0, 0, 255, 255], BLACK), 139);
        assert_eq!(magnitude([255, 0, 0, 255], BLACK), 83);
    }

    #[test]
    fn alpha_differences_count_even_when_the_blended_colour_matches() {
        // 透明な白と不透明な白は、白へ合成すると同じ色になる。
        assert_eq!(magnitude([255, 255, 255, 0], WHITE), 255);
        assert_eq!(magnitude([255, 255, 255, 254], WHITE), 1);
        // どちらも完全に透明なら、隠れたRGBが違っても同じ。
        assert_eq!(magnitude([0, 0, 0, 0], [255, 255, 255, 0]), 0);
        // 半透明の黒（白へ合成すると灰色）と不透明の白。色差とアルファの差の大きい方。
        assert_eq!(magnitude([0, 0, 0, 128], WHITE), 127);
    }

    #[test]
    fn compare_aligns_top_left_and_marks_uncovered_areas() {
        // 基準は2×2、現在は3×1。枠は3×2で、右下(2, 1)はどちらの画像にも無い。
        let base = [BLACK, WHITE, BLACK, BLACK].concat();
        let current = [BLACK, BLACK, WHITE].concat();
        let field = compare(
            Pixels {
                bgra: &base,
                width: 2,
                height: 2,
            },
            Pixels {
                bgra: &current,
                width: 3,
                height: 1,
            },
            || false,
        )
        .unwrap();
        assert_eq!((field.width, field.height), (3, 2));
        assert_eq!(field.magnitude, [0, 247, 255, 255, 255, 255]);
        assert_eq!(field.histogram.iter().sum::<u64>(), field.total());
        assert_eq!(field.differing(0), 5);
        assert_eq!(field.differing(247), 4);
        assert_eq!(field.differing(255), 0);
        assert_eq!(field.max(), 255);
        assert_eq!(field.bytes(), 6);
    }

    #[test]
    fn compare_stops_when_cancelled_or_given_mismatched_buffers() {
        let pixels = Pixels {
            bgra: &BLACK,
            width: 1,
            height: 1,
        };
        assert!(compare(pixels, pixels, || true).is_none());
        let short = Pixels {
            bgra: &BLACK,
            width: 2,
            height: 1,
        };
        assert!(compare(pixels, short, || false).is_none());
        let same = compare(pixels, pixels, || false).unwrap();
        assert_eq!((same.differing(0), same.max()), (0, 0));
    }

    #[test]
    fn render_colours_pixels_above_the_threshold_in_bgra() {
        let field = field(3, 1, &[(1, 0, 40), (2, 0, 255)]);
        let (pixels, size) = render(&field, [3, 1], 40, || false).unwrap();
        assert_eq!(size, [3, 1]);
        // しきい値以下は透明で、色は色表の値（黒ではない）。
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[7], 0);
        assert_ne!(&pixels[4..7], &[0, 0, 0]);
        // 最大の差は赤（BGRAなので赤は3バイト目）。小さな差は青が強い。
        assert_eq!(&pixels[8..12], &[32, 32, 255, 255]);
        assert_eq!(&pixels[0..3], &[255, 96, 48]);
        let (pixels, _) = render(&field, [3, 1], 39, || false).unwrap();
        assert_eq!(pixels[7], 255);
        assert!(render(&field, [3, 1], 0, || true).is_none());
    }

    #[test]
    fn render_keeps_a_single_differing_pixel_at_any_reduction() {
        let field = field(100, 80, &[(37, 61, 200)]);
        // 縮小先と、(37, 61) が入る出力画素（手計算。例えば50×79では 37×50/100 = 18.5、
        // 61×79/80 ≒ 60.2 の切り捨て）。
        for (target, (x, y)) in [
            ([100, 80], (37, 61)),
            ([50, 79], (18, 60)),
            ([10, 10], (3, 7)),
            ([7, 3], (2, 2)),
            ([1, 1], (0, 0)),
        ] {
            let (pixels, size) = render(&field, target, 0, || false).unwrap();
            assert_eq!(size, target);
            let opaque: Vec<usize> = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
                .filter(|(_, p)| p[3] == 255)
                .map(|(index, _)| index)
                .collect();
            assert_eq!(opaque, [(y * target[0] + x) as usize], "{target:?}");
        }
        // 枠より大きい寸法は枠に丸める（拡大は表示側の補間が担う）。
        let (_, size) = render(&field, [400, 400], 0, || false).unwrap();
        assert_eq!(size, [100, 80]);
    }

    #[test]
    fn regions_bound_clusters_and_give_up_on_scattered_differences() {
        // 升目の境界をまたぐ塊（7,7〜9,8）と、離れた1画素。
        let field_ = field(
            200,
            100,
            &[(7, 7, 9), (8, 8, 9), (9, 8, 9), (150, 90, 9), (60, 40, 3)],
        );
        let found = |field: &Field, threshold, limit| regions(field, threshold, limit, || false);
        assert_eq!(
            found(&field_, 3, 8),
            Some(Some(vec![[7, 7, 3, 2], [150, 90, 1, 1]]))
        );
        assert_eq!(found(&field_, 0, 8).flatten().map(|r| r.len()), Some(3));
        assert_eq!(found(&field_, 9, 8), Some(Some(vec![])));
        // 升目は隣り合わないが、間隔が16画素以下の矩形はまとめる。17画素なら分ける。
        let near = field(200, 100, &[(10, 10, 9), (26, 10, 9), (43, 10, 9)]);
        assert_eq!(
            found(&near, 0, 8),
            Some(Some(vec![[10, 10, 17, 1], [43, 10, 1, 1]]))
        );
        // 上限を超えるまとまりは返さない。
        let scattered: Vec<_> = (0..5).map(|i| (i * 40, 50, 9)).collect();
        assert_eq!(found(&field(200, 100, &scattered), 0, 4), Some(None));
        assert_eq!(
            found(&field(200, 100, &scattered), 0, 5)
                .flatten()
                .map(|r| r.len()),
            Some(5)
        );
        // 中止されたらNone（上限を超えた場合と区別する）。
        assert_eq!(regions(&field_, 3, 8, || true), None);
    }

    #[test]
    fn regions_give_up_before_merging_too_many_clusters() {
        // 16画素おきの1画素は升目が隣り合わず、それぞれが1つのまとまりになる。間隔が16画素
        // なので、まとめると全体を囲む1つの矩形になる。
        let grid = |count: u32| {
            let points: Vec<_> = (0..count).map(|i| (i % 32 * 16, i / 32 * 16, 9)).collect();
            field(512, 528, &points)
        };
        // まとまりが1024（32×32）までなら、まとめて1つの矩形を返す。
        assert_eq!(
            regions(&grid(1024), 0, 64, || false),
            Some(Some(vec![[0, 0, 497, 497]]))
        );
        // 1024を超える（1025）と、まとめれば1つになる場合も、まとめずに枠を出さない。
        assert_eq!(regions(&grid(1025), 0, 64, || false), Some(None));
        // まとめた後の矩形がlimitを超える場合も枠を出さない。
        let scattered = field(200, 100, &[(0, 0, 9), (100, 0, 9), (0, 90, 9)]);
        assert_eq!(regions(&scattered, 0, 2, || false), Some(None));
        assert_eq!(
            regions(&scattered, 0, 3, || false)
                .flatten()
                .map(|r| r.len()),
            Some(3)
        );
    }
}
