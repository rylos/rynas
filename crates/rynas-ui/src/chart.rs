//! Tiny canvas renderer for live time series (no JS chart library).
//!
//! Charts redraw only their `<canvas>`: no DOM re-render. Points are placed by their server
//! timestamp and the right edge follows the (estimated) server clock one sample behind, so the
//! series scrolls continuously instead of jumping once per sample; lines are monotone cubics
//! over a gradient, with a head (dot and halo) riding the curve at the right edge of the plot
//! and a mini scale (top and half lines with their values) right of it. Colors come from CSS custom properties read with `getComputedStyle`, so they follow the
//! theme. HiDPI aware (devicePixelRatio). Static when the user prefers reduced motion.
//!
//! The scrolling costs little: grid, labels and curves are drawn on canvases off the page once
//! per sample, and a frame only copies them (the curves moved left by the time passed) and
//! draws the heads. Frames come as often as the motion needs, never while the chart is out of
//! view or the tab hidden, and stop once the edge reaches the newest sample it may show.

use std::sync::Arc;

use leptos::html::Canvas;
use leptos::prelude::*;
use rynas_api_types::MetricsSample;
use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use crate::live::use_live;
use crate::prefs::use_ui;
use crate::ui::reduced_motion;

pub type Getter = Arc<dyn Fn(&MetricsSample) -> f32 + Send + Sync>;

#[derive(Clone)]
pub struct Series {
    /// CSS custom property holding the color, e.g. "--c1".
    pub color: &'static str,
    pub fill: bool,
    pub get: Getter,
}

impl Series {
    pub fn new(color: &'static str, fill: bool, get: impl Fn(&MetricsSample) -> f32 + Send + Sync + 'static) -> Self {
        Series { color, fill, get: Arc::new(get) }
    }
}

#[derive(Clone, Copy)]
pub struct Opts {
    /// Fixed top of the scale (e.g. 100 for percentages); auto when None.
    pub max: Option<f32>,
    /// Number of samples across the width.
    pub points: usize,
    pub grid: bool,
    /// Formats the top-of-scale label; no label when None.
    pub label: Option<fn(f32) -> String>,
    /// Bytes: round the scale top in powers of 1024 (100 MiB/s, not 95,4 MiB/s).
    pub binary: bool,
}

fn hex_rgba(hex: &str, a: f32) -> String {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6 {
        let p = |i| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(128);
        format!("rgba({},{},{},{a})", p(0), p(2), p(4))
    } else {
        hex.trim().to_string()
    }
}

/// 1-2-5 rounding of the scale top.
fn nice(v: f32) -> f32 {
    if v <= 0.0 {
        return 1.0;
    }
    let e = 10f32.powf(v.log10().floor());
    let f = v / e;
    let n = if f <= 1.0 {
        1.0
    } else if f <= 2.0 {
        2.0
    } else if f <= 5.0 {
        5.0
    } else {
        10.0
    };
    n * e
}

/// [`nice`] in the 1024-based unit of the value: 100 MiB, 2 GiB.
fn nice_binary(v: f32) -> f32 {
    let mut unit = 1f32;
    while v / unit >= 1024.0 {
        unit *= 1024.0;
    }
    nice(v / unit) * unit
}

/// Samples across the width: always the full window, also while the history fills (the curve
/// comes in from the right and the left stays empty). A window that grows with the samples
/// squeezes the whole curve sideways until it is full, which looks like a stutter.
pub fn window_len(points: usize) -> usize {
    points.max(2)
}

/// Minutes covered by the chart, for the "Last N min" captions.
pub fn span_minutes(points: usize) -> usize {
    window_len(points).div_ceil(60).max(1)
}

thread_local! {
    /// Smoothed `client clock - server clock` in ms, learned from live samples.
    static CLOCK: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// A sample with server time `ts_ms` arrived now: refine the clock offset. Samples that arrive
/// early pull the offset quickly, late ones (network jitter, history backfill) barely move it.
pub fn note_sample(ts_ms: u64) {
    let d = js_sys::Date::now() - ts_ms as f64;
    CLOCK.with(|c| {
        let next = match c.get() {
            None => d,
            Some(off) if d < off => off + 0.5 * (d - off),
            Some(off) if d > off + 3000.0 => off,
            Some(off) => off + 0.05 * (d - off),
        };
        c.set(Some(next));
    });
}

/// The server's clock was set back: the offset is learned anew from the next sample.
pub fn forget_clock() {
    CLOCK.with(|c| c.set(None));
}

/// Current server time as estimated from the samples.
fn server_now() -> f64 {
    js_sys::Date::now() - CLOCK.with(|c| c.get()).unwrap_or(0.0)
}

/// Snapshot taken when a sample arrives; frames only redraw it at a new time.
#[derive(Default)]
struct Snap {
    ts: Vec<f64>,
    data: Vec<Vec<f32>>,
    colors: Vec<String>,
    grid: String,
    label: String,
    /// prefers-reduced-motion: no scrolling, the newest sample sits on the right edge.
    still: bool,
    /// Size of the canvas in CSS pixels and the device pixel ratio, read with each new sample
    /// or layout change: never in the animation loop, where each read forces a layout.
    w: f64,
    h: f64,
    dpr: f64,
}

impl Snap {
    /// Sample spacing in ms: the median of the recent gaps, rounded to 10 ms (1 s when unknown).
    /// Stable from one sample to the next, so the horizontal scale never twitches.
    fn step_ms(&self) -> f64 {
        // the newest gaps: the server samples every 10 s while nobody watches and every second
        // once a dashboard listens, so the step follows within a few seconds
        let mut gaps: Vec<f64> = self.ts.windows(2).rev().take(9).map(|w| w[1] - w[0]).collect();
        if gaps.is_empty() {
            return 1000.0;
        }
        gaps.sort_by(f64::total_cmp);
        ((gaps[gaps.len() / 2] / 10.0).round() * 10.0).clamp(250.0, 60_000.0)
    }
}

/// What a frame would otherwise build again for values that stay the same for a whole sample:
/// the scale labels with the room they take (formatted and measured once per scale top; the
/// live chart clears them with each new sample, so a language or theme change shows within a
/// second), the fill gradients (per colour and plot height) and the two pictures a frame of a
/// live chart is made of ([`draw_live`]).
#[derive(Default)]
struct Marks {
    /// (scale top, the two labels, room right of the plot)
    labels: Option<(f32, [String; 2], f64)>,
    grads: Vec<(String, f64, web_sys::CanvasGradient)>,
    /// The page canvas's context, asked for once.
    ctx: Option<CanvasRenderingContext2d>,
    /// Grid and labels: they do not scroll.
    back: Option<Layer>,
    /// What `back` holds: canvas size, plot geometry and labels' scale top (`None`: draw again).
    back_for: Option<(u32, u32, Geom, f32)>,
    /// The curves, drawn once per sample and scale step and moved sideways by each frame.
    front: Option<Layer>,
    /// What `front` holds (`None`: draw again).
    plot: Option<Plot>,
}

impl Marks {
    /// A new snapshot (sample, theme, language or layout): everything is drawn again once.
    fn stale(&mut self) {
        self.labels = None;
        self.back_for = None;
        self.plot = None;
    }
}

/// A canvas off the page that frames copy from, with its context.
struct Layer {
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
}

impl Layer {
    fn new() -> Option<Layer> {
        let canvas = document().create_element("canvas").ok()?.dyn_into::<HtmlCanvasElement>().ok()?;
        let ctx = context(&canvas)?;
        Some(Layer { canvas, ctx })
    }

    /// Cleared at `bw` × `bh` device pixels, its context drawing in CSS pixels with x = `ox` at
    /// the left edge.
    fn reset(&self, bw: u32, bh: u32, dpr: f64, ox: f64) {
        if self.canvas.width() != bw || self.canvas.height() != bh {
            self.canvas.set_width(bw);
            self.canvas.set_height(bh);
        }
        let _ = self.ctx.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        self.ctx.clear_rect(0.0, 0.0, bw as f64, bh as f64);
        let _ = self.ctx.set_transform(dpr, 0.0, 0.0, dpr, -ox * dpr, 0.0);
    }
}

/// The curves as drawn on their layer for server time `t0` at the right edge of the plot: a
/// frame shows that picture `(t - t0) * k` CSS px further left instead of tracing every piece
/// again (the curves only scroll between two samples).
struct Plot {
    t0: f64,
    /// CSS px per ms of server time.
    k: f64,
    /// Scale top, geometry and pixel ratio it was drawn for: a change of any draws it again.
    top: f32,
    g: Geom,
    dpr: f64,
    /// x of the layer's left edge (in the frame of `t0`) and its width, CSS px.
    ox: f64,
    lw: f64,
    curves: Vec<Curve>,
}

/// Tangents of the monotone cubic through `pts` (x increasing), Fritsch–Carlson: zero at local
/// extremes, a weighted harmonic mean of the neighbouring slopes elsewhere, the one-sided slope
/// at both ends. Each piece then stays between its two points: the curve passes through every
/// sample and never overshoots above a peak or below the baseline. The tangent at a point
/// depends on its two neighbours only, so a new sample reshapes the last piece alone.
pub fn tangents(pts: &[(f64, f64)]) -> Vec<f64> {
    let n = pts.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let d: Vec<f64> = pts
        .windows(2)
        .map(|w| {
            let h = w[1].0 - w[0].0;
            if h > 0.0 { (w[1].1 - w[0].1) / h } else { 0.0 }
        })
        .collect();
    let mut m = vec![0.0; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for k in 1..n - 1 {
        let (d0, d1) = (d[k - 1], d[k]);
        if d0 * d1 <= 0.0 {
            continue;
        }
        let (h0, h1) = (pts[k].0 - pts[k - 1].0, pts[k + 1].0 - pts[k].0);
        let (w1, w2) = (2.0 * h1 + h0, h1 + 2.0 * h0);
        m[k] = (w1 + w2) / (w1 / d0 + w2 / d1);
    }
    m
}

/// Bézier control points of piece `k` (from `pts[k]` to `pts[k + 1]`) for tangents `m`.
pub fn controls(pts: &[(f64, f64)], m: &[f64], k: usize) -> [(f64, f64); 2] {
    let ((x0, y0), (x1, y1)) = (pts[k], pts[k + 1]);
    let h = (x1 - x0) / 3.0;
    [(x0 + h, y0 + m[k] * h), (x1 - h, y1 - m[k + 1] * h)]
}

/// Smooth path through the points: monotone cubic with the tangents `m` ([`tangents`]).
fn trace(ctx: &CanvasRenderingContext2d, pts: &[(f64, f64)], m: &[f64]) {
    let Some(&(x0, y0)) = pts.first() else { return };
    ctx.move_to(x0, y0);
    for k in 0..pts.len() - 1 {
        let [(ax, ay), (bx, by)] = controls(pts, m, k);
        let (x, y) = pts[k + 1];
        ctx.bezier_curve_to(ax, ay, bx, by, x, y);
    }
}

/// Height at `x` of the curve [`trace`] draws through `pts` with tangents `m` (clamped to the
/// points). The control points sit at a third and two thirds of each piece's width, so x is
/// linear in the Bézier parameter and y follows directly.
pub fn curve_y(pts: &[(f64, f64)], m: &[f64], x: f64) -> f64 {
    let n = pts.len();
    if n < 2 {
        return pts.first().map_or(0.0, |p| p.1);
    }
    let mut k = n - 2;
    while k > 0 && pts[k].0 > x {
        k -= 1;
    }
    let ((x0, y0), (x1, y1)) = (pts[k], pts[k + 1]);
    if x1 <= x0 {
        return y1;
    }
    let u = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
    let [(_, c0), (_, c1)] = controls(pts, m, k);
    let v = 1.0 - u;
    v * v * v * y0 + 3.0 * v * v * u * c0 + 3.0 * v * u * u * c1 + u * u * u * y1
}

/// Peak of the samples drawn (NaN and negative values count as 0).
fn peak(snap: &Snap) -> f32 {
    snap.data.iter().flatten().fold(0f32, |a, &b| if b > a { b } else { a })
}

/// Top of the scale: fixed, or the 1-2-5 rounding above the peak with hysteresis around the
/// current top `cur` (0 = none yet). It grows as soon as the peak gets within 10 % of the top,
/// and shrinks only once the peak fell under 40 % of it, so the axis does not breathe with
/// every sample nor bounce when a spike scrolls out.
pub fn next_top(peak: f32, cur: f32, fixed: Option<f32>, binary: bool) -> f32 {
    if let Some(m) = fixed {
        return m;
    }
    let want = if binary { nice_binary(peak * 1.1) } else { nice(peak * 1.1) };
    if cur <= 0.0 || want > cur || peak < cur * 0.4 { want } else { cur }
}

/// Animated scale: eases from `from` to `to` over [`SCALE_MS`] starting at `start` (ms).
#[derive(Clone, Copy, Default)]
struct Scale {
    from: f32,
    to: f32,
    start: f64,
}

const SCALE_MS: f64 = 600.0;

impl Scale {
    fn at(self, now: f64) -> f32 {
        let p = ((now - self.start) / SCALE_MS).clamp(0.0, 1.0);
        let e = 1.0 - (1.0 - p).powi(3);
        self.from + (self.to - self.from) * e as f32
    }
    fn moving(self, now: f64) -> bool {
        self.from != self.to && now - self.start < SCALE_MS
    }
    /// New target: start from the value shown now (no jump when it changes mid-animation).
    fn retarget(&mut self, to: f32, now: f64, animate: bool) {
        if to == self.to && self.to > 0.0 {
            return;
        }
        self.from = if animate && self.to > 0.0 { self.at(now) } else { to };
        self.to = to;
        self.start = now;
    }
}

/// Room for the head (radius 3.5 and a 6 px halo ring around it) at the top and right edges.
const HALO: f64 = 7.0;

/// Room around the curves on their layer: half the line with its round caps, the start dot.
const PAD: f64 = 4.0;

/// The font of the scale labels.
const FONT: &str = "500 10.5px Inter, system-ui, sans-serif";

/// The 2D context of a canvas.
fn context(canvas: &HtmlCanvasElement) -> Option<CanvasRenderingContext2d> {
    canvas.get_context("2d").ok().flatten().and_then(|c| c.dyn_into::<CanvasRenderingContext2d>().ok())
}

/// Sizes `canvas` for the snapshot in device pixels (only when that changed: a new size clears
/// it) and returns them; `None` while it has no size yet.
fn fit(canvas: &HtmlCanvasElement, snap: &Snap) -> Option<(u32, u32)> {
    if snap.w <= 0.0 || snap.h <= 0.0 {
        return None;
    }
    let (bw, bh) = ((snap.w * snap.dpr).round() as u32, (snap.h * snap.dpr).round() as u32);
    if canvas.width() != bw || canvas.height() != bh {
        canvas.set_width(bw);
        canvas.set_height(bh);
    }
    Some((bw, bh))
}

/// Where things go: the plot is `0..pw` wide, its baseline at `base` and its top line `h` above
/// it; the scale labels sit right of `pw`.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Geom {
    pw: f64,
    base: f64,
    h: f64,
}

impl Geom {
    /// For a canvas of the snapshot's size with `right` CSS px kept right of the plot.
    fn new(snap: &Snap, right: f64) -> Geom {
        let base = snap.h - 2.0;
        Geom { pw: (snap.w - right).max(1.0), base, h: (base - HALO).max(1.0) }
    }

    /// y of the grid line at fraction `f` of the scale, on a pixel row (sharp at 1 px).
    fn line_y(self, f: f64) -> f64 {
        (self.base - self.h * f).round() + 0.5
    }
}

/// Room right of the plot for the labels of `label_top` (formatted and measured with `ctx` once
/// per value, kept in `slot`), in 8 px steps so the plot does not change width with every new
/// label; just the head's room without labels.
fn label_room(ctx: &CanvasRenderingContext2d, o: Opts, label_top: f32, slot: &mut Option<(f32, [String; 2], f64)>) -> f64 {
    let Some(f) = o.label else { return HALO };
    if slot.as_ref().is_none_or(|(at, _, _)| *at != label_top) {
        ctx.set_font(FONT);
        let l = [f(label_top), f(label_top * 0.5)];
        let w = l.iter().filter_map(|s| ctx.measure_text(s).ok()).fold(0.0, |a: f64, m| a.max(m.width()));
        *slot = Some((label_top, l, ((w + 10.0) / 8.0).ceil() * 8.0));
    }
    slot.as_ref().map_or(HALO, |s| s.2)
}

/// What does not scroll: the grid (baseline, dashed top and half lines) and the mini scale right
/// of the plot with the values of the top and half lines.
fn paint_back(ctx: &CanvasRenderingContext2d, snap: &Snap, o: Opts, g: Geom, labels: Option<&[String; 2]>) {
    if o.grid {
        ctx.set_stroke_style_str(&snap.grid);
        ctx.set_line_width(1.0);
        ctx.begin_path();
        ctx.move_to(0.0, g.line_y(0.0));
        ctx.line_to(g.pw, g.line_y(0.0));
        ctx.stroke();
        let _ = ctx.set_line_dash(&js_sys::Array::of2(&2.into(), &4.into()));
        ctx.begin_path();
        for f in [1.0, 0.5] {
            ctx.move_to(0.0, g.line_y(f));
            ctx.line_to(g.pw, g.line_y(f));
        }
        ctx.stroke();
        let _ = ctx.set_line_dash(&js_sys::Array::new());
    }
    if let Some(l) = labels {
        ctx.set_font(FONT);
        ctx.set_fill_style_str(&snap.label);
        ctx.set_text_baseline("middle");
        for (s, f) in l.iter().zip([1.0, 0.5]) {
            let _ = ctx.fill_text(s, g.pw + 8.0, g.line_y(f));
        }
        ctx.set_text_baseline("alphabetic");
    }
}

/// One series placed for a server time: its points (CSS px), their tangents ([`tangents`]), its
/// colour and the colour of its head's halo.
struct Curve {
    pts: Vec<(f64, f64)>,
    m: Vec<f64>,
    color: String,
    halo: String,
    fill: bool,
}

/// The series of the snapshot placed with server time `t` at the right edge of the plot and the
/// scale top at `top` (series with fewer than two samples are left out).
fn curves(series: &[Series], snap: &Snap, o: Opts, t: f64, top: f32, g: Geom) -> Vec<Curve> {
    let top = top.max(f32::MIN_POSITIVE);
    let span = (window_len(o.points) - 1) as f64 * snap.step_ms();
    series
        .iter()
        .zip(&snap.data)
        .zip(&snap.colors)
        .filter_map(|((s, vals), color)| {
            let n = vals.len().min(snap.ts.len());
            if n < 2 {
                return None;
            }
            let ts = &snap.ts[snap.ts.len() - n..];
            let pts: Vec<(f64, f64)> = ts
                .iter()
                .zip(&vals[vals.len() - n..])
                // clamped to the plot: never below the baseline, never above the top
                .map(|(&x, &v)| (g.pw - (t - x) / span * g.pw, g.base - (clamp_value(v, top) / top) as f64 * g.h))
                .collect();
            let m = tangents(&pts);
            Some(Curve { pts, m, color: color.clone(), halo: hex_rgba(color, 0.35), fill: s.fill })
        })
        .collect()
}

/// Fill and line of each curve, with a dot where a series that starts inside the plot begins
/// (just after start-up). The fill is a gradient from the colour to almost nothing, kept in
/// `grads` per colour and plot height.
fn paint_curves(ctx: &CanvasRenderingContext2d, curves: &[Curve], g: Geom, grads: &mut Vec<(String, f64, web_sys::CanvasGradient)>) {
    for c in curves {
        let (x0, y0) = c.pts[0];
        let xn = c.pts[c.pts.len() - 1].0;
        if c.fill {
            let grad = match grads.iter().find(|(col, b, _)| *col == c.color && *b == g.base) {
                Some((_, _, gr)) => gr.clone(),
                None => {
                    let gr = ctx.create_linear_gradient(0.0, HALO, 0.0, g.base);
                    let _ = gr.add_color_stop(0.0, &hex_rgba(&c.color, 0.38));
                    let _ = gr.add_color_stop(1.0, &hex_rgba(&c.color, 0.03));
                    // another height (a resize) leaves the old ones unused
                    grads.retain(|(_, b, _)| *b == g.base);
                    grads.push((c.color.clone(), g.base, gr.clone()));
                    gr
                }
            };
            ctx.begin_path();
            trace(ctx, &c.pts, &c.m);
            ctx.line_to(xn, g.base);
            ctx.line_to(x0, g.base);
            ctx.close_path();
            ctx.set_fill_style_canvas_gradient(&grad);
            ctx.fill();
        }
        ctx.begin_path();
        trace(ctx, &c.pts, &c.m);
        ctx.set_stroke_style_str(&c.color);
        ctx.set_line_width(2.0);
        ctx.set_line_join("round");
        ctx.set_line_cap("round");
        ctx.stroke();
        if x0 > 4.0 {
            ctx.begin_path();
            let _ = ctx.arc(x0, y0, 2.5, 0.0, std::f64::consts::TAU);
            ctx.set_fill_style_str(&c.color);
            ctx.fill();
        }
    }
}

/// The heads: a dot in a soft halo on each curve at the right edge of the plot (or where the
/// curve ends before it), `shift` CSS px left of where the curves were placed. Returns the
/// steepest slope under a head (vertical px per px of scroll): how fast a head climbs.
fn paint_heads(ctx: &CanvasRenderingContext2d, curves: &[Curve], pw: f64, shift: f64) -> f64 {
    let mut steep = 0f64;
    for c in curves {
        let Some(&(xn, _)) = c.pts.last() else { continue };
        // the head in the curve's own frame
        let at = (xn - shift).min(pw) + shift;
        let y = curve_y(&c.pts, &c.m, at);
        steep = steep.max((y - curve_y(&c.pts, &c.m, at - 1.0)).abs());
        ctx.begin_path();
        let _ = ctx.arc(at - shift, y, 3.5, 0.0, std::f64::consts::TAU);
        ctx.set_fill_style_str(&c.color);
        ctx.fill();
        ctx.set_stroke_style_str(&c.halo);
        ctx.set_line_width(6.0);
        ctx.stroke();
    }
    steep
}

/// Draws the snapshot straight onto `canvas` with server time `t` at the right edge and the
/// scale top at `top`: a chart drawn once per change ([`StillChart`]).
fn draw_still(canvas: &HtmlCanvasElement, series: &[Series], snap: &Snap, o: Opts, t: f64, top: f32) {
    let (Some((bw, bh)), Some(ctx)) = (fit(canvas, snap), context(canvas)) else { return };
    let dpr = snap.dpr;
    let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, bw as f64 / dpr, bh as f64 / dpr);
    let mut labels = None;
    let g = Geom::new(snap, label_room(&ctx, o, top, &mut labels));
    paint_back(&ctx, snap, o, g, labels.as_ref().map(|l| &l.1));
    let cs = curves(series, snap, o, t, top, g);
    ctx.save();
    ctx.begin_path();
    ctx.rect(0.0, 0.0, g.pw, snap.h);
    ctx.clip();
    paint_curves(&ctx, &cs, g, &mut Vec::new());
    ctx.restore();
    paint_heads(&ctx, &cs, g.pw, 0.0);
}

/// One frame of a live chart with server time `t` at the right edge, the scale top at `top`
/// (eased) and the mini scale for `label_top`, a round value where the scale is going. The
/// grid with the labels and the curves are drawn on layers off the page once per sample, scale
/// step or size; a frame clears the canvas, copies the two layers (the curves moved left by the
/// time passed, at sub-pixel offsets) and draws the heads: it traces no curve and draws no text.
/// Returns how steep the curves are under the heads (vertical px per px of scroll) and the
/// scroll speed (CSS px per ms), which set the frame rate; `None` when nothing was drawn.
#[allow(clippy::too_many_arguments)]
fn draw_live(canvas: &HtmlCanvasElement, series: &[Series], snap: &Snap, o: Opts, t: f64, top: f32, label_top: f32, mk: &mut Marks) -> Option<(f64, f64)> {
    let (bw, bh) = fit(canvas, snap)?;
    if mk.ctx.is_none() {
        mk.ctx = context(canvas);
    }
    if mk.back.is_none() {
        mk.back = Layer::new();
    }
    if mk.front.is_none() {
        mk.front = Layer::new();
    }
    let Marks { labels, grads, ctx, back, back_for, front, plot } = mk;
    let (ctx, back, front) = (ctx.as_ref()?, back.as_ref()?, front.as_ref()?);
    let dpr = snap.dpr;
    // the canvas in CSS px, exactly its device pixels: the layers are copied 1:1
    let (cw, ch) = (bw as f64 / dpr, bh as f64 / dpr);
    let g = Geom::new(snap, label_room(&back.ctx, o, label_top, labels));
    if *back_for != Some((bw, bh, g, label_top)) {
        back.reset(bw, bh, dpr, 0.0);
        paint_back(&back.ctx, snap, o, g, labels.as_ref().map(|l| &l.1));
        *back_for = Some((bw, bh, g, label_top));
    }
    // a clock that went back (its offset refined) would uncover the layer's left edge
    if plot.as_ref().is_none_or(|p| p.top != top || p.g != g || p.dpr != dpr || t < p.t0) {
        let cs = curves(series, snap, o, t, top, g);
        let span = (window_len(o.points) - 1) as f64 * snap.step_ms();
        // what can scroll into view before the next sample: the plot and the stretch to the
        // newest sample right of it (what is left of the plot only moves further away)
        let right = cs.iter().filter_map(|c| c.pts.last()).fold(g.pw, |a, p| a.max(p.0)) + PAD;
        let lbw = ((right + PAD) * dpr).ceil().max(1.0) as u32;
        front.reset(lbw, bh, dpr, -PAD);
        paint_curves(&front.ctx, &cs, g, grads);
        *plot = Some(Plot { t0: t, k: g.pw / span, top, g, dpr, ox: -PAD, lw: lbw as f64 / dpr, curves: cs });
    }
    let p = plot.as_ref()?;
    let shift = (t - p.t0) * p.k;
    let _ = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
    ctx.clear_rect(0.0, 0.0, cw, ch);
    let _ = ctx.draw_image_with_html_canvas_element_and_dw_and_dh(&back.canvas, 0.0, 0.0, cw, ch);
    ctx.save();
    ctx.begin_path();
    // past the head is the stretch to the next sample: it shows as the head gets there
    ctx.rect(0.0, 0.0, g.pw, ch);
    ctx.clip();
    let _ = ctx.draw_image_with_html_canvas_element_and_dw_and_dh(&front.canvas, p.ox - shift, 0.0, p.lw, ch);
    ctx.restore();
    Some((paint_heads(ctx, &p.curves, g.pw, shift), p.k))
}

/// A sample as plotted: inside 0..=top (NaN as 0).
fn clamp_value(v: f32, top: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, top) }
}

/// Server time shown at the right edge, 2 samples behind the clock and never past the
/// second-newest sample. The monotone cubic piece before that sample already has both of its
/// tangents (they need the neighbours on both sides), so a new sample only reshapes the piece
/// off-screen: what is visible never changes shape, it just scrolls in at constant speed.
/// Static (newest sample on the right edge) with reduced motion.
fn edge_time(snap: &Snap) -> f64 {
    let Some(&last) = snap.ts.last() else { return 0.0 };
    let step = snap.step_ms();
    if snap.still {
        return last;
    }
    (server_now() - 2.0 * step).clamp(last - 3.0 * step, last - step)
}

/// The right edge reached the newest sample it may show ([`edge_time`]): nothing moves until the
/// next sample. Always so with reduced motion or without samples.
fn at_newest(snap: &Snap, t: f64) -> bool {
    snap.still || snap.ts.last().is_none_or(|&last| t >= last - snap.step_ms())
}

/// How far the fastest thing on screen moves from one frame to the next, in device pixels:
/// little enough for the motion to look continuous.
const MOVE_PX: f64 = 0.25;

/// Milliseconds between frames for content moving `px_per_ms` device pixels per ms: each frame
/// moves it [`MOVE_PX`], at 60 frames a second at most and 4 at least. The window of 300
/// samples scrolls about a pixel a second, so a flat chart needs a few frames a second; a head
/// climbing a steep piece moves much faster and gets up to 60.
pub fn frame_ms(px_per_ms: f64) -> f64 {
    (MOVE_PX / px_per_ms.max(1e-9)).clamp(16.0, 250.0)
}

/// Frames due further apart than this (ms) wait on a timer instead of a frame callback each
/// display frame.
const SLEEP_MS: f64 = 40.0;

/// How long after a chart appears its animation loop starts (ms): under the first page's
/// requests and layouts, animated canvases are what the main thread can least afford.
const LOOP_START_MS: u64 = 1200;

/// What the animation loop of a [`LiveChart`] reads: handles, so it is `Copy`.
#[derive(Clone, Copy)]
struct Loop {
    series: StoredValue<Vec<Series>>,
    snap: StoredValue<Snap>,
    scale: StoredValue<Scale>,
    running: StoredValue<bool>,
    /// The canvas is in the viewport (IntersectionObserver).
    visible: StoredValue<bool>,
    /// The loop ran before: a restart (back in view, tab shown again) begins at once.
    started: StoredValue<bool>,
    /// When the last frame was drawn (browser clock, ms) and how long after it the next is due.
    pace: StoredValue<(f64, f64)>,
    /// The timer the loop sleeps on until a frame due later than [`SLEEP_MS`].
    sleep: StoredValue<Option<TimeoutHandle>>,
    /// Labels, gradients, layers kept between frames (JS objects: local).
    marks: StoredValue<Marks, LocalStorage>,
    opts: Opts,
}

impl Loop {
    /// Draw the current snapshot once and set the pace of the frames after it. Returns whether
    /// the picture still moves before the next sample ([`at_newest`]). Nothing is drawn while
    /// the tab is hidden: showing it draws again.
    fn draw_now(self, canvas: &HtmlCanvasElement) -> bool {
        let Some(sc) = self.scale.try_get_value() else { return false };
        if document().hidden() {
            return true;
        }
        let now = js_sys::Date::now();
        let Some((t, moves, dpr)) = self.snap.try_with_value(|sn| {
            let t = edge_time(sn);
            (t, !at_newest(sn, t), sn.dpr)
        }) else {
            return false;
        };
        let drawn = self
            .marks
            .try_update_value(|mk| self.series.with_value(|ss| self.snap.with_value(|sn| draw_live(canvas, ss, sn, self.opts, t, sc.at(now), sc.to, mk))))
            .flatten();
        if let Some((steep, k)) = drawn {
            // the fastest thing on screen: the scroll, or a head climbing a steeper piece
            self.pace.set_value((now, frame_ms(k * dpr * steep.max(1.0))));
        }
        moves
    }

    /// Start the animation loop unless it runs already, the chart is out of view, the tab is
    /// hidden or the user prefers reduced motion. It stops by itself on any of these, and while
    /// nothing moves until the next sample. A loop asleep until a later frame is woken: a new
    /// sample may start a rescale (which runs at the display's frame rate) or bring a steeper
    /// piece under a head.
    fn kick(self, canvas: HtmlCanvasElement) {
        let still = self.snap.try_with_value(|s| s.still).unwrap_or(true);
        if still || !self.visible.try_get_value().unwrap_or(false) || document().hidden() {
            return;
        }
        if self.running.try_get_value().unwrap_or(true) {
            if let Some(Some(h)) = self.sleep.try_update_value(Option::take) {
                h.clear();
                request_animation_frame(move || frame(canvas, self));
            }
            return;
        }
        self.running.set_value(true);
        if self.started.get_value() {
            request_animation_frame(move || frame(canvas, self));
        } else {
            self.started.set_value(true);
            // the page is still arriving (requests, layouts): the loop starts once that is done;
            // until then each new sample draws through the chart's effect
            set_timeout(move || frame(canvas, self), std::time::Duration::from_millis(LOOP_START_MS));
        }
    }
}

fn frame(canvas: HtmlCanvasElement, l: Loop) {
    // the component is gone (stored values disposed), the canvas left the page or the viewport,
    // the tab is hidden or the user asked for reduced motion: stop (a new sample, the chart
    // coming back into view or the tab shown again starts the loop again)
    if !canvas.is_connected()
        || l.snap.try_with_value(|sn| sn.still).unwrap_or(true)
        || !l.visible.try_get_value().unwrap_or(false)
        || document().hidden()
    {
        l.running.try_set_value(false);
        return;
    }
    // not laid out yet when the sample arrived (just mounted): measure until it is
    if l.snap.with_value(|sn| sn.w <= 0.0) {
        let (w, h) = (canvas.client_width() as f64, canvas.client_height() as f64);
        l.snap.update_value(|sn| {
            sn.w = w;
            sn.h = h;
            sn.dpr = window().device_pixel_ratio().max(1.0);
        });
    }
    let now = js_sys::Date::now();
    // a rescale runs at the display frame rate
    let moving = l.scale.get_value().moving(now);
    let (at, due) = l.pace.get_value();
    if (moving || now - at >= due) && !l.draw_now(&canvas) && !moving {
        // the right edge reached the newest sample: nothing moves until the next one, whose
        // redraw starts the loop again
        l.running.set_value(false);
        return;
    }
    let (at, due) = l.pace.get_value();
    let wait = if moving { 0.0 } else { at + due - js_sys::Date::now() };
    if wait > SLEEP_MS {
        // the next frame is far: no frame callbacks until shortly before it
        let c = canvas.clone();
        if let Ok(h) = set_timeout_with_handle(
            move || {
                l.sleep.try_set_value(None);
                request_animation_frame(move || frame(c, l));
            },
            std::time::Duration::from_millis((wait - 16.0) as u64),
        ) {
            l.sleep.set_value(Some(h));
            return;
        }
    }
    request_animation_frame(move || frame(canvas, l));
}

/// A live chart bound to the metrics history. It scrolls continuously and its head rides the
/// curve into each new sample: requestAnimationFrame, only while the chart is in view, the tab
/// visible and something moves, as often as the motion needs ([`frame_ms`]: a few frames a
/// second on a flat curve, up to 60 while a head climbs a steep piece or the scale changes),
/// each frame copying layers drawn once per sample ([`draw_live`]); static with reduced motion.
#[component]
pub fn LiveChart(
    series: Vec<Series>,
    #[prop(optional)] max: Option<f32>,
    #[prop(default = 300)] points: usize,
    #[prop(default = true)] grid: bool,
    #[prop(optional)] label: Option<fn(f32) -> String>,
    /// The values are bytes (see [`Opts::binary`]).
    #[prop(optional)] binary: bool,
    #[prop(default = "chart")] class: &'static str,
    /// Accessible description of the chart.
    aria: Signal<String>,
) -> impl IntoView {
    use wasm_bindgen::closure::Closure;

    let live = use_live();
    let ui = use_ui();
    let node = NodeRef::<Canvas>::new();
    let l = Loop {
        series: StoredValue::new(series),
        snap: StoredValue::new(Snap::default()),
        scale: StoredValue::new(Scale::default()),
        running: StoredValue::new(false),
        visible: StoredValue::new(true),
        started: StoredValue::new(false),
        pace: StoredValue::new((0.0, 0.0)),
        sleep: StoredValue::new(None),
        marks: StoredValue::new_local(Marks::default()),
        opts: Opts { max, points, grid, label, binary },
    };
    let (series, snap, scale, opts) = (l.series, l.snap, l.scale, l.opts);
    // the theme's colours (for `dark`): reading them forces a style recalculation of the page,
    // so once per theme and not once per sample
    let theme = StoredValue::new(None::<(bool, Vec<String>, String, String)>);
    type Watch = (web_sys::IntersectionObserver, Closure<dyn Fn(js_sys::Array)>);
    let watch = StoredValue::new_local(None::<Watch>);
    on_cleanup(move || {
        if let Some(Some((ob, _))) = watch.try_update_value(Option::take) {
            ob.disconnect();
        }
        if let Some(Some(h)) = l.sleep.try_update_value(Option::take) {
            h.clear();
        }
    });
    // the tab shown again: drawn at once (a hidden tab draws nothing) and the loop goes on
    let shown = window_event_listener(leptos::ev::visibilitychange, move |_| {
        if !document().hidden()
            && let Some(c) = node.get_untracked()
        {
            if l.visible.try_get_value() == Some(true) {
                l.draw_now(&c);
            }
            l.kick(c);
        }
    });
    on_cleanup(move || shown.remove());

    // new sample, theme or layout change: refresh the snapshot and redraw once
    Effect::new(move || {
        live.tick.track();
        let dark = ui.dark.get();
        ui.layout_tick.track();
        ui.sidebar_collapsed.track();
        let Some(canvas) = node.get() else { return };
        if watch.with_value(Option::is_none) {
            // out of view (scrolled away, a collapsed card): no frames at all until it is back
            let c = canvas.clone();
            let cb = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
                let Some(on) = entries.iter().last().and_then(|e| e.dyn_into::<web_sys::IntersectionObserverEntry>().ok()).map(|e| e.is_intersecting()) else {
                    return;
                };
                if l.visible.try_update_value(|v| *v = on).is_some() && on {
                    l.draw_now(&c);
                    l.kick(c.clone());
                }
            });
            if let Ok(ob) = web_sys::IntersectionObserver::new(cb.as_ref().unchecked_ref()) {
                ob.observe(&canvas);
                watch.set_value(Some((ob, cb)));
            }
        }
        if !theme.with_value(|t| t.as_ref().is_some_and(|t| t.0 == dark)) {
            let style = window().get_computed_style(&canvas).ok().flatten();
            let var = |name: &str| style.as_ref().and_then(|s| s.get_property_value(name).ok()).unwrap_or_default();
            let colors: Vec<String> = series.with_value(|ss| ss.iter().map(|s| var(s.color)).collect());
            // an empty value means the styles were not applied yet: ask again next time
            if colors.iter().all(|c| !c.is_empty()) {
                theme.set_value(Some((dark, colors, var("--chart-grid"), var("--text-subtle"))));
            }
        }
        let (colors, grid, label) = theme.with_value(|t| t.as_ref().map(|t| (t.1.clone(), t.2.clone(), t.3.clone()))).unwrap_or_default();
        let (w, h, dpr) = (canvas.client_width() as f64, canvas.client_height() as f64, window().device_pixel_ratio().max(1.0));
        let next = series.with_value(|ss| {
            live.history.with_value(|hist| {
                // two extra samples on the left: the line enters from the edge while scrolling and
                // the first visible piece already has both of its tangents
                let skip = hist.len().saturating_sub(points + 2);
                Snap {
                    ts: hist.iter().skip(skip).map(|m| m.ts_ms as f64).collect(),
                    data: ss.iter().map(|s| hist.iter().skip(skip).map(|m| (s.get)(m)).collect()).collect(),
                    colors,
                    grid,
                    label,
                    still: reduced_motion(),
                    w,
                    h,
                    dpr,
                }
            })
        });
        let now = js_sys::Date::now();
        let (top, still) = (next_top(peak(&next), scale.get_value().to, opts.max, opts.binary), next.still);
        scale.update_value(|s| s.retarget(top, now, !still));
        snap.set_value(next);
        // the labels and layers again, once per sample and not per frame: the language or the
        // number format may have changed too
        l.marks.update_value(Marks::stale);
        // out of view or in a hidden tab: drawn when it comes back
        if l.visible.get_value() {
            l.draw_now(&canvas);
        }
        l.kick(canvas);
    });

    view! { <canvas node_ref=node class=class role="img" aria-label=aria></canvas> }
}

/// A still chart of series the page keeps itself (not the metrics history, e.g. one process's
/// CPU): drawn again when `data` changes, with the newest sample on the right edge and no
/// animation loop. `data`: timestamps (ms) and one value list per entry of `colors`.
#[component]
pub fn StillChart(
    colors: &'static [&'static str],
    data: Signal<(Vec<f64>, Vec<Vec<f32>>)>,
    #[prop(optional)] max: Option<f32>,
    #[prop(default = 150)] points: usize,
    #[prop(optional)] label: Option<fn(f32) -> String>,
    #[prop(optional)] binary: bool,
    aria: Signal<String>,
) -> impl IntoView {
    let ui = use_ui();
    let node = NodeRef::<Canvas>::new();
    let opts = Opts { max, points, grid: true, label, binary };
    let series = StoredValue::new(colors.iter().map(|c| Series::new(c, true, |_| 0.0)).collect::<Vec<_>>());
    let theme = StoredValue::new(None::<(bool, Vec<String>, String, String)>);
    let top = StoredValue::new(0f32);
    Effect::new(move || {
        let (ts, vals) = data.get();
        let dark = ui.dark.get();
        ui.layout_tick.track();
        let Some(canvas) = node.get() else { return };
        if !theme.with_value(|t| t.as_ref().is_some_and(|t| t.0 == dark)) {
            let style = window().get_computed_style(&canvas).ok().flatten();
            let var = |name: &str| style.as_ref().and_then(|s| s.get_property_value(name).ok()).unwrap_or_default();
            let cs: Vec<String> = colors.iter().map(|c| var(c)).collect();
            if cs.iter().all(|c| !c.is_empty()) {
                theme.set_value(Some((dark, cs, var("--chart-grid"), var("--text-subtle"))));
            }
        }
        let (colors, grid, label) = theme.with_value(|t| t.as_ref().map(|t| (t.1.clone(), t.2.clone(), t.3.clone()))).unwrap_or_default();
        let (w, h, dpr) = (canvas.client_width() as f64, canvas.client_height() as f64, window().device_pixel_ratio().max(1.0));
        let snap = Snap { ts, data: vals, colors, grid, label, still: true, w, h, dpr };
        let t = next_top(peak(&snap), top.get_value(), opts.max, opts.binary);
        top.set_value(t);
        let edge = snap.ts.last().copied().unwrap_or(0.0);
        // drawn once per change: nothing to keep between draws
        series.with_value(|ss| draw_still(&canvas, ss, &snap, opts, edge, t));
    });
    view! { <canvas node_ref=node class="chart" role="img" aria-label=aria></canvas> }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Points along the drawn curve (8 per piece), as the canvas would trace them.
    fn curve(pts: &[(f64, f64)]) -> Vec<(f64, f64)> {
        let m = tangents(pts);
        let mut out = vec![pts[0]];
        for k in 0..pts.len() - 1 {
            let [(ax, ay), (bx, by)] = controls(pts, &m, k);
            let ((x0, y0), (x1, y1)) = (pts[k], pts[k + 1]);
            for i in 1..=8 {
                let t = i as f64 / 8.0;
                let u = 1.0 - t;
                let b = |p0: f64, a: f64, b: f64, p1: f64| u * u * u * p0 + 3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t * p1;
                out.push((b(x0, ax, bx, x1), b(y0, ay, by, y1)));
            }
        }
        out
    }

    #[test]
    fn monotone_cubic_never_overshoots() {
        // a lone spike on a flat zero baseline, uneven spacing, a step and a plateau
        let ys = [0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 3.0, 50.0, 50.0, 49.0, 0.0, 80.0, 0.0];
        let xs = [0.0, 1.0, 2.0, 3.0, 4.5, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 10.2, 11.0];
        let pts: Vec<(f64, f64)> = xs.iter().copied().zip(ys).collect();
        let c = curve(&pts);
        for w in pts.windows(2) {
            let (lo, hi) = (w[0].1.min(w[1].1), w[0].1.max(w[1].1));
            for &(x, y) in c.iter().filter(|(x, _)| *x >= w[0].0 && *x <= w[1].0) {
                assert!(y >= lo - 1e-9 && y <= hi + 1e-9, "y {y} at x {x} outside {lo}..{hi}");
            }
        }
        // it goes through every sample
        for p in &pts {
            assert!(c.iter().any(|q| (q.0 - p.0).abs() < 1e-9 && (q.1 - p.1).abs() < 1e-9));
        }
    }

    #[test]
    fn head_rides_the_drawn_curve() {
        let pts: Vec<(f64, f64)> = [3.0, 7.0, 2.0, 9.0, 4.0].iter().enumerate().map(|(i, &y)| (i as f64 * 10.0, y)).collect();
        let m = tangents(&pts);
        // on every sample, and on the traced points in between
        for p in &pts {
            assert!((curve_y(&pts, &m, p.0) - p.1).abs() < 1e-9);
        }
        for q in curve(&pts) {
            assert!((curve_y(&pts, &m, q.0) - q.1).abs() < 1e-9, "at x {}", q.0);
        }
        // outside the points: clamped to the ends
        assert_eq!(curve_y(&pts, &m, 99.0), 4.0);
        assert_eq!(curve_y(&pts, &m, -5.0), 3.0);
        assert_eq!(curve_y(&pts[..1], &m, 5.0), 3.0);
    }

    #[test]
    fn new_sample_only_reshapes_the_last_piece() {
        let a: Vec<(f64, f64)> = [3.0, 7.0, 2.0, 9.0, 4.0].iter().enumerate().map(|(i, &y)| (i as f64, y)).collect();
        let mut b = a.clone();
        b.push((5.0, 0.0));
        let (ma, mb) = (tangents(&a), tangents(&b));
        // every piece but the one ending at the old last point keeps its control points
        for k in 0..a.len() - 2 {
            assert_eq!(controls(&a, &ma, k), controls(&b, &mb, k));
        }
    }

    #[test]
    fn frames_follow_the_motion() {
        // a 400 px plot over 299 s scrolls about 1.3 px a second: a few frames a second
        let flat = frame_ms(400.0 / 299_000.0);
        assert!(flat > 150.0 && flat < 250.0, "{flat}");
        // a head climbing a piece 40 times steeper: 60 frames a second, never more
        assert_eq!(frame_ms(40.0 * 400.0 / 299_000.0), 16.0);
        assert_eq!(frame_ms(1.0), 16.0);
        // nothing moving: the slowest pace, no division by zero
        assert_eq!(frame_ms(0.0), 250.0);
    }

    #[test]
    fn stops_at_the_newest_sample() {
        let snap = Snap { ts: vec![0.0, 1000.0, 2000.0, 3000.0], ..Snap::default() };
        // the edge may go up to one step before the newest sample, then waits for the next one
        assert!(!at_newest(&snap, 1500.0));
        assert!(at_newest(&snap, 2000.0));
        assert!(at_newest(&Snap::default(), 0.0));
        let still = Snap { ts: vec![0.0, 1000.0], still: true, ..Snap::default() };
        assert!(at_newest(&still, 0.0));
    }

    #[test]
    fn scale_hysteresis() {
        // first value: the 1-2-5 rounding above the peak
        assert_eq!(next_top(7.0, 0.0, None, false), 10.0);
        // a little lower or higher: unchanged
        assert_eq!(next_top(5.0, 10.0, None, false), 10.0);
        assert_eq!(next_top(8.5, 10.0, None, false), 10.0);
        // near the top: grows right away
        assert_eq!(next_top(9.5, 10.0, None, false), 20.0);
        // a spike scrolled out: shrinks only when well below
        assert_eq!(next_top(4.5, 10.0, None, false), 10.0);
        assert_eq!(next_top(3.0, 10.0, None, false), 5.0);
        // fixed scales stay fixed
        assert_eq!(next_top(250.0, 100.0, Some(100.0), false), 100.0);
        // bytes: round in MiB, not in decimal units
        assert_eq!(next_top(90.0 * 1048576.0, 0.0, None, true), 100.0 * 1048576.0);
        assert_eq!(next_top(700.0, 0.0, None, true), 1000.0);
        assert_eq!(clamp_value(-3.0, 100.0), 0.0);
        assert_eq!(clamp_value(f32::NAN, 100.0), 0.0);
        assert_eq!(clamp_value(130.0, 100.0), 100.0);
    }
}
