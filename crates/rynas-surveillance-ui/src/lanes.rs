//! The timeline's lanes (V4, work package U): the time scale with compressed quiet time
//! (§9.1.2: breaks longer than 10 minutes without footage on the union of the shown lanes are
//! drawn as a thin "quiet" break, so a day of events fits on one screen), the axis ticks from
//! the NAS zone's hour marks, and the drawing of the lanes on one `<canvas>`: spans coloured
//! by kind (one palette for both themes, CSS custom properties `--sv-k-*`), density bars of
//! the one-minute buckets, continuous pale, manual outlined, gaps hatched, locks as a padlock
//! band, unreviewed dots, the range selection and the playhead.

use std::collections::HashMap;

use rynas_api_types::surveillance::{Clip, DayLane, EventKind, Footage, HourMark, LockInfo};
use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use crate::zone::{HOUR_MS, MIN_MS, Zone, hhmm};

/// Quiet time at least this long becomes a break.
pub const QUIET_MIN_MS: u64 = 10 * MIN_MS;
/// Width of one break.
pub const BREAK_PX: f64 = 36.0;
/// Height of the time axis above the lanes.
pub const AXIS_H: f64 = 20.0;

/// One linear piece of the scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub t0: u64,
    pub t1: u64,
    pub x0: f64,
    pub x1: f64,
    /// A compressed quiet break.
    pub quiet: bool,
}

/// Time → x of the visible window, piecewise linear.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scale {
    pub pieces: Vec<Piece>,
    pub width: f64,
}

/// Sorted, merged intervals.
pub fn merge(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    v.retain(|(a, b)| b > a);
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The quiet stretches (≥ [`QUIET_MIN_MS`]) of `[t0, t1)` outside `busy` (sorted, merged).
pub fn quiet(t0: u64, t1: u64, busy: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut q = Vec::new();
    let mut cur = t0;
    for &(a, b) in busy {
        let (a, b) = (a.max(t0), b.min(t1));
        if b <= a {
            continue;
        }
        if a > cur && a - cur >= QUIET_MIN_MS {
            q.push((cur, a));
        }
        cur = cur.max(b);
    }
    if t1 > cur && t1 - cur >= QUIET_MIN_MS {
        q.push((cur, t1));
    }
    q
}

impl Scale {
    pub fn linear(t0: u64, t1: u64, width: f64) -> Scale {
        let t1 = t1.max(t0 + 1);
        Scale { pieces: vec![Piece { t0, t1, x0: 0.0, x1: width, quiet: false }], width }
    }

    /// `[t0, t1)` over `width` px; with `compress`, the quiet stretches outside `busy`
    /// (sorted, merged) take [`BREAK_PX`] each.
    pub fn new(t0: u64, t1: u64, width: f64, busy: &[(u64, u64)], compress: bool) -> Scale {
        let t1 = t1.max(t0 + 1);
        if !compress {
            return Scale::linear(t0, t1, width);
        }
        let q = quiet(t0, t1, busy);
        let qsum: u64 = q.iter().map(|(a, b)| b - a).sum();
        let active = (t1 - t0).saturating_sub(qsum);
        if q.is_empty() || active == 0 {
            return Scale::linear(t0, t1, width);
        }
        let bpx = BREAK_PX.min(width * 0.4 / q.len() as f64);
        let ppm = (width - bpx * q.len() as f64) / active as f64;
        let mut pieces = Vec::with_capacity(q.len() * 2 + 1);
        let (mut t, mut x) = (t0, 0.0);
        for (a, b) in q {
            if a > t {
                let w = (a - t) as f64 * ppm;
                pieces.push(Piece { t0: t, t1: a, x0: x, x1: x + w, quiet: false });
                x += w;
            }
            pieces.push(Piece { t0: a, t1: b, x0: x, x1: x + bpx, quiet: true });
            x += bpx;
            t = b;
        }
        if t1 > t {
            pieces.push(Piece { t0: t, t1, x0: x, x1: width, quiet: false });
        }
        if let Some(l) = pieces.last_mut() {
            l.x1 = width;
        }
        Scale { pieces, width }
    }

    pub fn t0(&self) -> u64 {
        self.pieces.first().map(|p| p.t0).unwrap_or(0)
    }

    pub fn t1(&self) -> u64 {
        self.pieces.last().map(|p| p.t1).unwrap_or(0)
    }

    /// x of `t` (clamped to the window).
    pub fn x(&self, t: u64) -> f64 {
        let i = self.pieces.partition_point(|p| p.t1 <= t).min(self.pieces.len().saturating_sub(1));
        let Some(p) = self.pieces.get(i) else { return 0.0 };
        let t = t.clamp(p.t0, p.t1);
        p.x0 + (t - p.t0) as f64 / (p.t1 - p.t0).max(1) as f64 * (p.x1 - p.x0)
    }

    /// The time at `x`.
    pub fn t(&self, x: f64) -> u64 {
        let i = self.pieces.partition_point(|p| p.x1 <= x).min(self.pieces.len().saturating_sub(1));
        let Some(p) = self.pieces.get(i) else { return 0 };
        let f = ((x - p.x0) / (p.x1 - p.x0).max(1e-6)).clamp(0.0, 1.0);
        p.t0 + (f * (p.t1 - p.t0) as f64) as u64
    }

    /// The quiet break at `x`, if any.
    pub fn break_at(&self, x: f64) -> Option<&Piece> {
        self.pieces.iter().find(|p| p.quiet && p.x0 <= x && x < p.x1)
    }

    /// ms per px of the linear parts.
    fn ms_per_px(&self) -> f64 {
        let (ms, px) = self.pieces.iter().filter(|p| !p.quiet).fold((0.0, 0.0), |(m, x), p| (m + (p.t1 - p.t0) as f64, x + (p.x1 - p.x0)));
        if px > 0.0 { ms / px } else { 1.0 }
    }
}

/// One label of the axis.
#[derive(Debug, Clone, PartialEq)]
pub struct Tick {
    pub x: f64,
    pub label: String,
}

/// The axis labels: local hours from `hours` when an hour or more apart, else local multiples
/// of 1–30 minutes; at least `min_px` apart.
pub fn ticks(scale: &Scale, zone: &Zone, hours: &[HourMark], min_px: f64) -> Vec<Tick> {
    let mpp = scale.ms_per_px();
    let step = [MIN_MS, 2 * MIN_MS, 5 * MIN_MS, 10 * MIN_MS, 15 * MIN_MS, 30 * MIN_MS, HOUR_MS, 2 * HOUR_MS, 3 * HOUR_MS, 6 * HOUR_MS, 12 * HOUR_MS]
        .into_iter()
        .find(|s| *s as f64 / mpp >= min_px)
        .unwrap_or(12 * HOUR_MS);
    let mut out: Vec<Tick> = Vec::new();
    let mut push = |x: f64, label: String| {
        if out.last().is_none_or(|l| x - l.x >= min_px) && x >= 0.0 && x <= scale.width {
            out.push(Tick { x, label });
        }
    };
    let (t0, t1) = (scale.t0(), scale.t1());
    if step >= HOUR_MS {
        let every = (step / HOUR_MS) as u8;
        for h in hours.iter().filter(|h| h.t_ms >= t0 && h.t_ms < t1 && h.hour % every.max(1) == 0) {
            if scale.pieces.iter().any(|p| !p.quiet && p.t0 <= h.t_ms && h.t_ms < p.t1) {
                push(scale.x(h.t_ms), format!("{:02}", h.hour));
            }
        }
        return out;
    }
    for p in scale.pieces.iter().filter(|p| !p.quiet) {
        let off = zone.offset(p.t0);
        let l0 = p.t0 as i64 + off;
        let s = step as i64;
        let mut l = l0.div_euclid(s) * s;
        if l < l0 {
            l += s;
        }
        while ((l - off).max(0) as u64) < p.t1 {
            let t = (l - off).max(0) as u64;
            push(scale.x(t), hhmm(l));
            l += s;
        }
    }
    out
}

/// The CSS custom property of a kind's colour.
pub fn kind_var(k: EventKind) -> &'static str {
    match k {
        EventKind::Line | EventKind::Field => "--sv-k-line",
        EventKind::Pir => "--sv-k-pir",
        EventKind::Io => "--sv-k-io",
        EventKind::Motion => "--sv-k-motion",
        EventKind::Tamper => "--sv-k-tamper",
        EventKind::Manual => "--sv-k-manual",
        EventKind::VideoLoss | EventKind::Other => "--sv-k-other",
    }
}

/// The class of a kind's colour (cards, dots).
pub fn kind_class(k: EventKind) -> &'static str {
    match k {
        EventKind::Line | EventKind::Field => "sv-k-line",
        EventKind::Pir => "sv-k-pir",
        EventKind::Io => "sv-k-io",
        EventKind::Motion => "sv-k-motion",
        EventKind::Tamper => "sv-k-tamper",
        EventKind::Manual => "sv-k-manual",
        EventKind::VideoLoss | EventKind::Other => "sv-k-other",
    }
}

/// The strongest kind of a clip (its colour).
pub fn clip_kind(c: &Clip) -> EventKind {
    c.kinds.iter().copied().chain([c.kind]).filter(|k| *k != EventKind::Manual).max_by_key(|k| k.strength()).unwrap_or(EventKind::Other)
}

/// What one drawing needs.
pub struct Frame<'a> {
    pub lanes: &'a [&'a DayLane],
    pub from_ms: u64,
    pub clips: &'a HashMap<u64, &'a Clip>,
    pub locks: &'a [LockInfo],
    pub scale: &'a Scale,
    pub zone: &'a Zone,
    pub hours: &'a [HourMark],
    /// Clips the filter leaves out are drawn faint.
    pub shown: &'a dyn Fn(&Clip) -> bool,
    pub lane_h: f64,
    pub playhead: Option<u64>,
    pub selection: (Option<u64>, Option<u64>),
    pub hover_x: Option<f64>,
    pub main: Option<u64>,
}

fn css(style: &web_sys::CssStyleDeclaration, name: &str, fallback: &str) -> String {
    let v = style.get_property_value(name).unwrap_or_default();
    let v = v.trim();
    if v.is_empty() { fallback.to_string() } else { v.to_string() }
}

/// The 2D context of `canvas`, sized to `w` × `h` CSS px at the device's pixel ratio.
fn context(canvas: &HtmlCanvasElement, w: f64, h: f64) -> Option<CanvasRenderingContext2d> {
    let dpr = web_sys::window().map(|w| w.device_pixel_ratio()).unwrap_or(1.0).max(1.0);
    let (pw, ph) = ((w * dpr).round() as u32, (h * dpr).round() as u32);
    if canvas.width() != pw {
        canvas.set_width(pw);
    }
    if canvas.height() != ph {
        canvas.set_height(ph);
    }
    let _ = canvas.style().set_property("height", &format!("{h}px"));
    let ctx: CanvasRenderingContext2d = canvas.get_context("2d").ok()??.dyn_into().ok()?;
    let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, w, h);
    Some(ctx)
}

/// Draws everything; the canvas's CSS width is `f.scale.width`.
pub fn draw(canvas: &HtmlCanvasElement, f: &Frame) {
    let w = f.scale.width;
    let h = AXIS_H + f.lane_h * f.lanes.len() as f64;
    let Some(ctx) = context(canvas, w, h) else { return };
    let Some(style) = web_sys::window().and_then(|win| win.get_computed_style(canvas).ok().flatten()) else { return };
    let text = css(&style, "color", "#888");
    let track = css(&style, "--sv-track", "rgba(127,127,127,0.12)");
    let quiet_c = css(&style, "--sv-quiet", "rgba(127,127,127,0.22)");
    let lock_c = css(&style, "--sv-lock", "#c9a227");
    let play_c = css(&style, "--sv-playhead", "#e5484d");
    let sel_c = css(&style, "--sv-sel", "rgba(80,140,255,0.22)");
    let cont_c = css(&style, "--sv-k-continuous", "#6b8fb3");
    let mut colours: HashMap<&'static str, String> = HashMap::new();
    let mut colour = |k: EventKind| colours.entry(kind_var(k)).or_insert_with(|| css(&style, kind_var(k), "#e0a030")).clone();

    // lane tracks
    for (i, lane) in f.lanes.iter().enumerate() {
        let y = AXIS_H + i as f64 * f.lane_h;
        ctx.set_fill_style_str(&track);
        ctx.fill_rect(0.0, y + 2.0, w, f.lane_h - 4.0);
        if f.main == Some(lane.camera_id) {
            ctx.set_fill_style_str(&sel_c);
            ctx.fill_rect(0.0, y + 1.0, w, f.lane_h - 2.0);
        }
    }
    // quiet breaks across every lane, with their length in the axis when it fits
    ctx.set_font("10px sans-serif");
    for p in f.scale.pieces.iter().filter(|p| p.quiet) {
        ctx.set_fill_style_str(&quiet_c);
        ctx.fill_rect(p.x0 + 2.0, AXIS_H, p.x1 - p.x0 - 4.0, h - AXIS_H);
        ctx.set_stroke_style_str(&text);
        ctx.set_global_alpha(0.5);
        ctx.begin_path();
        let mid = (p.x0 + p.x1) / 2.0;
        let mut y = AXIS_H;
        while y < h {
            ctx.move_to(mid - 3.0, y);
            ctx.line_to(mid + 3.0, y + 4.0);
            ctx.line_to(mid - 3.0, y + 8.0);
            y += 8.0;
        }
        ctx.stroke();
        ctx.set_global_alpha(1.0);
    }
    // spans and density
    for (i, lane) in f.lanes.iter().enumerate() {
        let y = AXIS_H + i as f64 * f.lane_h + 3.0;
        let lh = f.lane_h - 6.0;
        let max_p = lane.density.iter().map(|d| d[1]).max().unwrap_or(1).max(1) as f64;
        for s in &lane.spans {
            let (x0, x1) = (f.scale.x(s.start_ms), f.scale.x(s.end_ms));
            if x1 < 0.0 || x0 > w {
                continue;
            }
            let wd = (x1 - x0).max(2.0);
            let clip = f.clips.get(&s.clip_id);
            let on = clip.is_none_or(|c| (f.shown)(c));
            ctx.set_global_alpha(if on { 1.0 } else { 0.25 });
            match s.footage {
                Footage::Continuous => {
                    ctx.set_fill_style_str(&cont_c);
                    ctx.set_global_alpha(if on { 0.35 } else { 0.12 });
                    ctx.fill_rect(x0, y + lh * 0.3, wd, lh * 0.7);
                }
                Footage::Manual => {
                    let c = colour(EventKind::Manual);
                    ctx.set_fill_style_str(&c);
                    ctx.set_global_alpha(if on { 0.2 } else { 0.08 });
                    ctx.fill_rect(x0, y, wd, lh);
                    ctx.set_global_alpha(if on { 1.0 } else { 0.3 });
                    ctx.set_stroke_style_str(&c);
                    ctx.set_line_width(1.5);
                    ctx.stroke_rect(x0 + 0.75, y + 0.75, (wd - 1.5).max(0.5), lh - 1.5);
                }
                Footage::Event => {
                    let c = colour(s.kind);
                    ctx.set_fill_style_str(&c);
                    ctx.set_global_alpha(if on { 0.45 } else { 0.15 });
                    ctx.fill_rect(x0, y, wd, lh);
                }
            }
            ctx.set_global_alpha(1.0);
        }
        // density: one bar per minute with pulses, its height the pulses' share
        for d in &lane.density {
            let t = f.from_ms + u64::from(d[0]) * MIN_MS;
            let span = lane.spans.iter().find(|s| s.start_ms <= t + MIN_MS && t <= s.end_ms);
            let on = span.and_then(|s| f.clips.get(&s.clip_id)).is_none_or(|c| (f.shown)(c));
            let (x0, x1) = (f.scale.x(t), f.scale.x(t + MIN_MS));
            if x1 < 0.0 || x0 > w {
                continue;
            }
            let k = span.map(|s| s.kind).filter(|k| *k != EventKind::Other).unwrap_or(EventKind::Motion);
            let bh = lh * (0.35 + 0.65 * (f64::from(d[1]) / max_p).min(1.0));
            ctx.set_fill_style_str(&colour(k));
            ctx.set_global_alpha(if on { 1.0 } else { 0.25 });
            ctx.fill_rect(x0, y + lh - bh, (x1 - x0).max(1.5), bh);
        }
        ctx.set_global_alpha(1.0);
        // gaps: hatched
        ctx.set_stroke_style_str(&text);
        ctx.set_line_width(1.0);
        for g in &lane.gaps {
            let (x0, x1) = (f.scale.x(g.from_ms), f.scale.x(g.to_ms));
            if x1 - x0 < 1.0 {
                continue;
            }
            ctx.save();
            ctx.begin_path();
            ctx.rect(x0, y, x1 - x0, lh);
            ctx.clip();
            ctx.set_global_alpha(0.5);
            ctx.begin_path();
            let mut x = x0 - lh;
            while x < x1 {
                ctx.move_to(x, y + lh);
                ctx.line_to(x + lh, y);
                x += 5.0;
            }
            ctx.stroke();
            ctx.restore();
        }
        // locks: a band at the top of the lane
        for l in f.locks.iter().filter(|l| l.cameras.is_empty() || l.cameras.contains(&lane.camera_id)) {
            let (x0, x1) = (f.scale.x(l.from_ms), f.scale.x(l.to_ms));
            ctx.set_fill_style_str(&lock_c);
            ctx.fill_rect(x0, y - 3.0, (x1 - x0).max(2.0), 3.0);
        }
        // unreviewed clips: a dot at their start
        for c in f.clips.values().filter(|c| c.camera_id == lane.camera_id && !c.reviewed && (f.shown)(c)) {
            let x = f.scale.x(c.start_ms);
            if (0.0..=w).contains(&x) {
                ctx.set_fill_style_str(&colour(clip_kind(c)));
                ctx.begin_path();
                let _ = ctx.arc(x + 3.0, y + 3.0, 2.5, 0.0, std::f64::consts::TAU);
                ctx.fill();
            }
        }
    }
    // axis
    ctx.set_fill_style_str(&text);
    ctx.set_font("11px sans-serif");
    for tk in ticks(f.scale, f.zone, f.hours, 44.0) {
        ctx.set_global_alpha(0.35);
        ctx.fill_rect(tk.x, AXIS_H - 4.0, 1.0, h - AXIS_H + 4.0);
        ctx.set_global_alpha(1.0);
        let _ = ctx.fill_text(&tk.label, (tk.x + 2.0).min(w - 30.0).max(0.0), 13.0);
    }
    // selection
    let (a, b) = f.selection;
    if let Some(a) = a {
        let xa = f.scale.x(a);
        let xb = b.map(|b| f.scale.x(b)).unwrap_or(xa);
        let (x0, x1) = (xa.min(xb), xa.max(xb));
        ctx.set_fill_style_str(&sel_c);
        ctx.fill_rect(x0, AXIS_H, (x1 - x0).max(2.0), h - AXIS_H);
        ctx.set_fill_style_str(&css(&style, "--accent", "#5b9cf5"));
        for x in [xa].into_iter().chain(b.map(|_| xb)) {
            ctx.fill_rect(x - 1.5, AXIS_H, 3.0, h - AXIS_H);
        }
    }
    // hover
    if let Some(x) = f.hover_x {
        ctx.set_fill_style_str(&text);
        ctx.set_global_alpha(0.5);
        ctx.fill_rect(x, AXIS_H, 1.0, h - AXIS_H);
        ctx.set_global_alpha(1.0);
    }
    // playhead
    if let Some(t) = f.playhead
        && t >= f.scale.t0()
        && t <= f.scale.t1()
    {
        let x = f.scale.x(t);
        ctx.set_fill_style_str(&play_c);
        ctx.fill_rect(x - 1.0, 0.0, 2.0, h);
        ctx.begin_path();
        ctx.move_to(x - 5.0, 0.0);
        ctx.line_to(x + 5.0, 0.0);
        ctx.line_to(x, 7.0);
        ctx.fill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_intervals() {
        assert_eq!(merge(vec![(5, 9), (1, 3), (2, 4), (9, 10), (7, 7)]), vec![(1, 4), (5, 10)]);
    }

    #[test]
    fn linear_scale() {
        let s = Scale::linear(1000, 2000, 100.0);
        assert_eq!(s.x(1500), 50.0);
        assert_eq!(s.t(25.0), 1250);
        assert_eq!(s.x(5000), 100.0);
        assert_eq!(s.x(0), 0.0);
    }

    #[test]
    fn quiet_time_is_compressed() {
        let h = HOUR_MS;
        // footage 0–1 h and 3–4 h of a 4 h window: one 2 h break
        let busy = merge(vec![(0, h), (3 * h, 4 * h)]);
        assert_eq!(quiet(0, 4 * h, &busy), vec![(h, 3 * h)]);
        let s = Scale::new(0, 4 * h, 436.0, &busy, true);
        assert_eq!(s.pieces.len(), 3);
        assert!(s.pieces[1].quiet);
        assert!((s.x(h) - 200.0).abs() < 1e-6);
        assert!((s.x(3 * h) - 236.0).abs() < 1e-6);
        assert_eq!(s.x(4 * h), 436.0);
        assert_eq!(s.t(436.0), 4 * h);
        assert!(s.break_at(210.0).is_some());
        assert!(s.break_at(100.0).is_none());
        // round trip on the linear parts
        for t in [0, h / 2, 3 * h + 17, 4 * h - 1] {
            assert!((s.t(s.x(t)) as i64 - t as i64).abs() < 40_000, "{t}");
        }
        // short quiet stays linear; no compression asked: linear
        assert_eq!(Scale::new(0, h, 100.0, &[(0, h / 2), (h / 2 + 60_000, h)], true).pieces.len(), 1);
        assert_eq!(Scale::new(0, 4 * h, 100.0, &busy, false).pieces.len(), 1);
        // nothing at all: linear
        assert_eq!(Scale::new(0, 4 * h, 100.0, &[], true).pieces.len(), 1);
    }

    #[test]
    fn ticks_follow_the_zone() {
        let z = Zone::default();
        let s = Scale::linear(0, HOUR_MS, 600.0);
        let t = ticks(&s, &z, &[], 44.0);
        // 600 px for an hour: every 5 minutes
        assert_eq!(t.first().map(|t| t.label.as_str()), Some("00:00"));
        assert_eq!(t.get(1).map(|t| t.label.as_str()), Some("00:05"));
        let hours: Vec<HourMark> = (0..24).map(|i| HourMark { t_ms: i * HOUR_MS, hour: i as u8 }).collect();
        let s = Scale::linear(0, 24 * HOUR_MS, 400.0);
        let t = ticks(&s, &z, &hours, 44.0);
        assert!(t.iter().all(|t| t.label.len() == 2));
        assert!(t.windows(2).all(|w| w[1].x - w[0].x >= 44.0));
    }

    #[test]
    fn strongest_kind_colours_a_clip() {
        let c = Clip { kind: EventKind::Motion, kinds: vec![EventKind::Motion, EventKind::Pir], ..Default::default() };
        assert_eq!(clip_kind(&c), EventKind::Pir);
        assert_eq!(clip_kind(&Clip { kind: EventKind::Manual, ..Default::default() }), EventKind::Other);
    }
}
