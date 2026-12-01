//! The justified grid (`docs/research/photos-timeline.md`): rows of one height whose photos
//! keep their aspect ratio and fill the width, greedy, the last row of a day left at the target
//! height; and the height of a day before its photos are loaded, from its count and its sum of
//! aspect ratios (the timeline gives both), so the whole library is laid out at once.

/// The grid's measures, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// Width the rows fill.
    pub width: f64,
    /// Target row height.
    pub row: f64,
    /// Space between photos and between rows.
    pub gap: f64,
    /// Height of a day's header line.
    pub day_header: f64,
    /// Square cells, the whole picture inside each (else the justified rows).
    pub square: bool,
}

impl Geometry {
    /// The measures for a grid `width` wide: lower rows on a phone.
    pub fn for_width(width: f64, square: bool) -> Self {
        let row = if width < 768.0 { 112.0 } else if square { 180.0 } else { 220.0 };
        Self { width: width.max(100.0), row, gap: 3.0, day_header: 40.0, square }
    }

    /// Square cells: how many fit across (cells near the target size).
    pub fn columns(&self) -> usize {
        (((self.width + self.gap) / (self.row + self.gap)).round() as usize).max(1)
    }

    /// Square cells: their side, the columns filling the width exactly.
    pub fn cell(&self) -> f64 {
        let c = self.columns() as f64;
        (self.width - self.gap * (c - 1.0)) / c
    }
}

/// Rows of `n` square cells (`Geometry::square`): full rows, the last one left aligned.
pub fn squares(n: usize, g: &Geometry) -> Vec<Row> {
    let (c, side) = (g.columns(), g.cell());
    (0..n).step_by(c).map(|start| Row { start, end: (start + c).min(n), height: side }).collect()
}

/// One row: photos `start..end` of the day, `height` high.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
    pub height: f64,
}

/// Rows of photos with aspect ratios `ratios` (width / height). A row is closed when its photos
/// at the target height reach the width; it is then scaled to fill the width exactly, never to
/// more than 1.5 times the target (a panorama alone keeps a sane height). The last row stays
/// at the target height, left aligned.
pub fn justify(ratios: &[f64], g: &Geometry) -> Vec<Row> {
    let mut rows = Vec::new();
    let (mut start, mut sum) = (0, 0.0);
    for (i, r) in ratios.iter().enumerate() {
        sum += r.clamp(0.05, 20.0);
        let n = (i + 1 - start) as f64;
        let natural = sum * g.row + g.gap * (n - 1.0);
        if natural >= g.width {
            let height = ((g.width - g.gap * (n - 1.0)) / sum).min(g.row * 1.5);
            rows.push(Row { start, end: i + 1, height });
            start = i + 1;
            sum = 0.0;
        }
    }
    if start < ratios.len() {
        rows.push(Row { start, end: ratios.len(), height: g.row });
    }
    rows
}

/// Height of laid out `rows` (gaps between them included, none after the last).
pub fn rows_height(rows: &[Row], g: &Geometry) -> f64 {
    rows.iter().map(|r| r.height).sum::<f64>() + g.gap * rows.len().saturating_sub(1) as f64
}

/// Height of a day with `n` photos whose aspect ratios sum to `rsum_milli` / 1000, before
/// they are loaded: its header and as many full rows as the width needs.
pub fn estimate_day(n: u32, rsum_milli: u32, g: &Geometry) -> f64 {
    if n == 0 {
        return 0.0;
    }
    if g.square {
        // exact: the cells do not depend on the photos' shapes
        let rows = (n as usize).div_ceil(g.columns()) as f64;
        return g.day_header + rows * g.cell() + g.gap * (rows - 1.0);
    }
    let natural = f64::from(rsum_milli) / 1000.0 * g.row + g.gap * f64::from(n.saturating_sub(1));
    let rows = (natural / g.width).ceil().max(1.0);
    g.day_header + rows * g.row + g.gap * (rows - 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g() -> Geometry {
        Geometry { width: 1000.0, row: 200.0, gap: 0.0, day_header: 40.0, square: false }
    }

    #[test]
    fn squares_fill_the_width() {
        let g = Geometry { gap: 4.0, square: true, ..g() };
        // (1000 + 4) / 204 = 4.9 → 5 columns of (1000 - 16) / 5 = 196.8
        assert_eq!(g.columns(), 5);
        assert!((g.cell() - 196.8).abs() < 1e-9);
        let rows = squares(12, &g);
        assert_eq!(rows.iter().map(|r| (r.start, r.end)).collect::<Vec<_>>(), vec![(0, 5), (5, 10), (10, 12)]);
        // the estimate is the layout
        assert!((estimate_day(12, 0, &g) - (40.0 + rows_height(&rows, &g))).abs() < 1e-9);
    }

    #[test]
    fn rows_fill_the_width() {
        // five 3:2 photos at 200 px: 300 px each, three reach 900 < 1000, four reach 1200
        let rows = justify(&[1.5; 5], &g());
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].start, rows[0].end), (0, 4));
        assert!((rows[0].height - 1000.0 / 6.0).abs() < 1e-9);
        assert_eq!((rows[1].start, rows[1].end, rows[1].height), (4, 5, 200.0));
        // with gaps the row still fills the width exactly
        let gg = Geometry { gap: 4.0, ..g() };
        let r = justify(&[1.5; 8], &gg)[0];
        let n = (r.end - r.start) as f64;
        assert!((1.5 * n * r.height + 4.0 * (n - 1.0) - 1000.0).abs() < 1e-9);
    }

    #[test]
    fn panoramas_keep_a_sane_height() {
        let rows = justify(&[6.0, 0.75], &g());
        assert_eq!(rows[0].end, 1);
        assert!(rows[0].height <= 300.0);
        assert!(justify(&[], &g()).is_empty());
    }

    #[test]
    fn estimates_match_the_layout_for_even_photos() {
        let ratios = [1.5; 7];
        let rows = justify(&ratios, &g());
        let laid = 40.0 + rows_height(&rows, &g());
        let est = estimate_day(7, 10_500, &g());
        // 7 × 1.5 × 200 = 2100 px → 3 rows of 200 (the real rows are a little lower)
        assert_eq!(est, 40.0 + 600.0);
        assert!((est - laid).abs() < 250.0, "{est} {laid}");
        assert_eq!(estimate_day(0, 0, &g()), 0.0);
    }
}
