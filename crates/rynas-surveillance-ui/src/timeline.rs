//! The Timeline screen (V4, work package U; `docs/surveillance/01-architecture.md` §9.1): one
//! screen with the player (one camera, or 2×2 on one clock), the timeline lanes of the shown
//! cameras and the event list, for `/surveillance/timeline` and the rail's Events entry
//! (`/surveillance/events`, the list in front on narrow screens). Default range: the last 24
//! hours; a day from the calendar or ◀ ▶. Filters (cameras, kinds, unreviewed, locked) are
//! kept in the browser's local storage and never move the date or the playhead. Deep links:
//! `?cam=<id>&t=<ms>[&to=<ms>]`. Times are shown in the NAS's zone (offsets from the hour
//! marks the server sends).
//!
//! Bench hooks: `data-drawn-ms` on `.sv-tl` (from the mount to the first lanes painted with
//! footage), the players' `data-seek-ms` / `data-frames` ([`crate::playback`]), the scrub
//! thumbnail's `data-thumb-ms` / `data-thumb-src` ([`crate::scrub`]).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use leptos::html::{Canvas, Div};
use leptos::prelude::*;
use rynas_api_types::surveillance::{CameraList, Clip, ClipCause, DayLane, EventKind, Footage, NextClip, ReviewInput, ReviewRange, ReviewResult, TimelineDay};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use crate::api;
use crate::cameras::{err_note, loading, poll};
use crate::i18n::{t, tf};
use crate::lanes::{AXIS_H, Frame, Scale, merge};
use crate::playback::{Handler, PEv, Tile};
use crate::scrub::{self, Shown};
use crate::zone::{self, HOUR_MS, MIN_MS, Zone};

/// The screen's address.
pub const TIMELINE: &str = "/surveillance/timeline";
const FILTER_KEY: &str = "rynas.surveillance.timeline.filter";
/// The speeds offered (≥ 8: key frames only).
pub const SPEEDS: [f64; 6] = [0.5, 1.0, 2.0, 4.0, 8.0, 16.0];
/// Zoom levels after "fit": 6 h, 1 h, 10 min, 1 min.
pub const ZOOMS: [u64; 4] = [6 * HOUR_MS, HOUR_MS, 10 * MIN_MS, MIN_MS];
/// Smart speed outside events.
const FAST: f64 = 8.0;

/// A deep link at camera `cam`, time `t` (and a range end).
pub fn timeline_href(cam: Option<u64>, t: u64, to: Option<u64>) -> String {
    let mut q = Vec::new();
    if let Some(c) = cam {
        q.push(format!("cam={c}"));
    }
    q.push(format!("t={t}"));
    if let Some(to) = to {
        q.push(format!("to={to}"));
    }
    format!("{TIMELINE}?{}", q.join("&"))
}

/// A value of a query string (`?a=1&b=2`).
pub fn query(search: &str, key: &str) -> Option<String> {
    search.trim_start_matches('?').split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
}

/// What the screen shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Range {
    /// The default: up to now.
    Last24,
    /// A day in the NAS's zone (`YYYY-MM-DD`).
    Day(String),
    /// From a deep link or an event found beyond the day.
    Span(u64, u64),
}

impl Range {
    pub fn path(&self, cameras: &[u64]) -> String {
        let mut q = match self {
            Range::Last24 => Vec::new(),
            Range::Day(d) => vec![format!("day={d}")],
            Range::Span(a, b) => vec![format!("from={a}"), format!("to={b}")],
        };
        if !cameras.is_empty() {
            q.push(format!("cameras={}", join(cameras)));
        }
        if q.is_empty() { "/timeline/day".into() } else { format!("/timeline/day?{}", q.join("&")) }
    }
}

fn join(v: &[u64]) -> String {
    v.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

/// The kinds of the kinds filter: (key of its label, the query kinds it stands for).
pub const KIND_GROUPS: [(&str, &[&str]); 8] = [
    ("kind.motion", &["motion"]),
    ("kind.pir", &["pir"]),
    ("tl.k.line", &["line", "field"]),
    ("kind.tamper", &["tamper"]),
    ("kind.io", &["io"]),
    ("kind.other", &["other", "video_loss"]),
    ("kind.manual", &["manual"]),
    ("ev.continuous", &["continuous"]),
];

/// The query name of a kind.
pub fn kind_slug(k: EventKind) -> &'static str {
    match k {
        EventKind::Motion => "motion",
        EventKind::Pir => "pir",
        EventKind::Line => "line",
        EventKind::Field => "field",
        EventKind::Tamper => "tamper",
        EventKind::Io => "io",
        EventKind::VideoLoss => "video_loss",
        EventKind::Manual => "manual",
        EventKind::Other => "other",
    }
}

/// The filters (kept per browser).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Filter {
    #[serde(default)]
    pub cameras: Vec<u64>,
    #[serde(default)]
    pub kinds: Vec<String>,
    #[serde(default)]
    pub unreviewed: bool,
    #[serde(default)]
    pub locked: bool,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    /// The [`rynas_api_types::surveillance::ClipFilter`] query keys (empty when nothing is set).
    pub fn query(&self) -> String {
        let mut q = Vec::new();
        if !self.cameras.is_empty() {
            q.push(format!("cameras={}", join(&self.cameras)));
        }
        if !self.kinds.is_empty() {
            q.push(format!("kinds={}", self.kinds.join(",")));
        }
        if self.unreviewed {
            q.push("unreviewed=1".into());
        }
        if self.locked {
            q.push("locked=1".into());
        }
        q.join("&")
    }

    /// The clip passes the filter (`reviewed`: also reviewed here meanwhile).
    pub fn matches(&self, c: &Clip, reviewed: bool) -> bool {
        if !self.cameras.is_empty() && !self.cameras.contains(&c.camera_id) {
            return false;
        }
        if self.unreviewed && (c.reviewed || reviewed) {
            return false;
        }
        if self.locked && !c.locked {
            return false;
        }
        if self.kinds.is_empty() {
            return true;
        }
        let has = |k: &str| self.kinds.iter().any(|x| x == k);
        match c.cause {
            ClipCause::Manual if has("manual") => true,
            ClipCause::Continuous if has("continuous") => true,
            _ => c.kinds.iter().chain([&c.kind]).any(|k| *k != EventKind::Manual && has(kind_slug(*k))) && c.cause == ClipCause::Event,
        }
    }

    pub fn load() -> Filter {
        storage().and_then(|s| s.get_item(FILTER_KEY).ok().flatten()).and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        if let (Some(s), Ok(v)) = (storage(), serde_json::to_string(self)) {
            let _ = s.set_item(FILTER_KEY, &v);
        }
    }
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn now() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map(|p| p.now()).unwrap_or_else(js_sys::Date::now)
}

fn wall_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// A camera the user may play back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cam {
    pub id: u64,
    pub name: String,
    pub export: bool,
}

/// Which dialog is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    None,
    Calendar,
    Export,
    Lock,
    Keys,
}

/// The view below the player on narrow screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Lanes,
    Events,
}

/// The visible window `[from, to)` of a day at zoom level `zoom` around `center`.
pub fn window_of(from: u64, to: u64, zoom: usize, center: u64) -> (u64, u64) {
    let len = to.saturating_sub(from).max(1);
    let w = match zoom {
        0 => return (from, to),
        z => ZOOMS[(z - 1).min(ZOOMS.len() - 1)].min(len),
    };
    let start = center.saturating_sub(w / 2).clamp(from, to.saturating_sub(w).max(from));
    (start, start + w)
}

/// The next (`dir > 0`) or previous clip start from `t` among `clips`.
pub fn next_clip<'a>(clips: impl Iterator<Item = &'a Clip>, t: u64, dir: i32) -> Option<&'a Clip> {
    if dir > 0 {
        clips.filter(|c| c.start_ms > t + 1000).min_by_key(|c| (c.start_ms, c.id))
    } else {
        clips.filter(|c| c.start_ms + 2000 < t).max_by_key(|c| (c.start_ms, c.id))
    }
}

// --- the players ---------------------------------------------------------------------------------

thread_local! {
    static DECK: RefCell<Vec<Tile>> = const { RefCell::new(Vec::new()) };
}

fn tiles() -> Vec<Tile> {
    DECK.with(|d| d.borrow().clone())
}

fn tile_of(cam: u64) -> Option<Tile> {
    DECK.with(|d| d.borrow().iter().find(|t| t.cam() == cam).cloned())
}

/// The whole screen's state: signals only, so it is `Copy`.
#[derive(Clone, Copy)]
pub struct Tl {
    pub range: RwSignal<Range>,
    pub filter: RwSignal<Filter>,
    pub day: RwSignal<Option<Result<Arc<TimelineDay>, api::Err>>>,
    pub zone: Memo<Zone>,
    pub cams: RwSignal<Vec<Cam>>,
    pub main: RwSignal<Option<u64>>,
    /// The sync view's cameras (2–4: a 2×2 grid).
    pub grid: RwSignal<Vec<u64>>,
    pub playhead: RwSignal<Option<u64>>,
    pub playing: RwSignal<bool>,
    pub speed: RwSignal<f64>,
    /// Smart speed; `None`: on for continuous and manual footage.
    pub smart: RwSignal<Option<bool>>,
    /// Smart speed plays faster now.
    pub fast: RwSignal<bool>,
    pub zoom: RwSignal<usize>,
    pub center: RwSignal<Option<u64>>,
    pub real_time: RwSignal<bool>,
    pub sel: RwSignal<(Option<u64>, Option<u64>)>,
    /// The clip picked in the list (the one `R` marks).
    pub selected: RwSignal<Option<u64>>,
    pub toast: RwSignal<Option<String>>,
    pub ended: RwSignal<bool>,
    pub dialog: RwSignal<Dialog>,
    pub tab: RwSignal<Tab>,
    /// Clips marked reviewed since the day was loaded.
    pub reviewed: RwSignal<HashSet<u64>>,
    /// Asks the event list to load again.
    pub list_gen: RwSignal<u32>,
    /// A seek waiting for the day it falls in.
    pub pending: RwSignal<Option<(u64, Option<u64>)>>,
    pub width: RwSignal<f64>,
    pub hover: RwSignal<Option<(f64, Option<u64>)>>,
    pub thumb: RwSignal<Option<Shown>>,
    load_gen: StoredValue<u32>,
    toast_gen: StoredValue<u32>,
    watched: StoredValue<HashMap<u64, u64>>,
    last_tick: StoredValue<Option<u64>>,
}

impl Tl {
    fn new() -> Tl {
        let day: RwSignal<Option<Result<Arc<TimelineDay>, api::Err>>> = RwSignal::new(None);
        Tl {
            range: RwSignal::new(Range::Last24),
            filter: RwSignal::new(Filter::load()),
            day,
            zone: Memo::new(move |_| day.with(|d| match d {
                Some(Ok(d)) => Zone::from_hours(&d.hours, d.day.as_deref(), d.from_ms),
                _ => Zone::default(),
            })),
            cams: RwSignal::new(Vec::new()),
            main: RwSignal::new(None),
            grid: RwSignal::new(Vec::new()),
            playhead: RwSignal::new(None),
            playing: RwSignal::new(true),
            speed: RwSignal::new(1.0),
            smart: RwSignal::new(None),
            fast: RwSignal::new(false),
            zoom: RwSignal::new(0),
            center: RwSignal::new(None),
            real_time: RwSignal::new(false),
            sel: RwSignal::new((None, None)),
            selected: RwSignal::new(None),
            toast: RwSignal::new(None),
            ended: RwSignal::new(false),
            dialog: RwSignal::new(Dialog::None),
            tab: RwSignal::new(Tab::Lanes),
            reviewed: RwSignal::new(HashSet::new()),
            list_gen: RwSignal::new(0),
            pending: RwSignal::new(None),
            width: RwSignal::new(0.0),
            hover: RwSignal::new(None),
            thumb: RwSignal::new(None),
            load_gen: StoredValue::new(0),
            toast_gen: StoredValue::new(0),
            watched: StoredValue::new(HashMap::new()),
            last_tick: StoredValue::new(None),
        }
    }

    /// The loaded day, if any.
    pub fn loaded(&self) -> Option<Arc<TimelineDay>> {
        self.day.with(|d| d.as_ref().and_then(|d| d.as_ref().ok().cloned()))
    }

    pub fn loaded_untracked(&self) -> Option<Arc<TimelineDay>> {
        self.day.with_untracked(|d| d.as_ref().and_then(|d| d.as_ref().ok().cloned()))
    }

    pub fn is_reviewed(&self, c: &Clip) -> bool {
        c.reviewed || self.reviewed.with_untracked(|r| r.contains(&c.id))
    }

    pub fn cam_name(&self, id: u64) -> String {
        self.cams
            .with_untracked(|c| c.iter().find(|c| c.id == id).map(|c| c.name.clone()))
            .or_else(|| self.loaded_untracked().and_then(|d| d.lanes.iter().find(|l| l.camera_id == id).map(|l| l.camera.clone())))
            .unwrap_or_else(|| format!("#{id}"))
    }

    pub fn may_export(&self, id: u64) -> bool {
        self.cams.with_untracked(|c| c.iter().any(|c| c.id == id && c.export))
    }

    /// The cameras in the player (the grid, else the main one).
    pub fn shown_cams(&self) -> Vec<u64> {
        let g = self.grid.get();
        if g.len() >= 2 { g } else { self.main.get().into_iter().collect() }
    }

    pub fn show_toast(&self, text: String) {
        // called after answers too: the page may be gone
        let Some(g) = self.toast_gen.try_get_value().map(|g| g + 1) else { return };
        self.toast_gen.set_value(g);
        self.toast.set(Some(text));
        let (toast, gen_) = (self.toast, self.toast_gen);
        set_timeout(
            move || {
                if gen_.try_get_value() == Some(g) {
                    toast.try_set(None);
                }
            },
            Duration::from_millis(3500),
        );
    }

    /// Loads the day of the current range (quietly: keeps what is shown until it comes).
    pub fn load(&self, quiet: bool) {
        // called after answers too: the page may be gone
        let Some(g) = self.load_gen.try_get_value().map(|g| g + 1) else { return };
        self.load_gen.set_value(g);
        let path = self.range.with_untracked(|r| r.path(&self.filter.with_untracked(|f| f.cameras.clone())));
        if !quiet {
            self.day.set(None);
        }
        let tl = *self;
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<TimelineDay>(&path).await;
            if tl.load_gen.try_get_value() != Some(g) {
                return;
            }
            match r {
                Ok(d) => {
                    let same = tl.day.with_untracked(|o| matches!(o, Some(Ok(o)) if **o == d));
                    if !same {
                        if !quiet {
                            tl.reviewed.set(HashSet::new());
                        }
                        tl.day.set(Some(Ok(Arc::new(d))));
                    }
                }
                Err(e) if !quiet => tl.day.set(Some(Err(e))),
                Err(_) => {}
            }
        });
    }

    pub fn set_range(&self, r: Range) {
        if self.range.get_untracked() != r {
            self.range.set(r);
            self.zoom.set(0);
            self.center.set(None);
            self.load(false);
            self.list_gen.update(|g| *g += 1);
        }
    }

    pub fn set_filter(&self, f: Filter) {
        if self.filter.get_untracked() == f {
            return;
        }
        let cams_changed = self.filter.with_untracked(|o| o.cameras != f.cameras);
        f.save();
        self.filter.set(f);
        if cams_changed {
            self.load(true);
        }
        self.list_gen.update(|g| *g += 1);
    }

    /// The lanes drawn: the loaded day's, in order.
    pub fn lanes(&self) -> Vec<DayLane> {
        self.loaded().map(|d| d.lanes.clone()).unwrap_or_default()
    }

    /// Plays from `t` (on camera `cam`, else the main one).
    pub fn seek(&self, t: u64, cam: Option<u64>) {
        if let Some(c) = cam
            && self.main.get_untracked() != Some(c)
            && !self.grid.with_untracked(|g| g.len() >= 2 && g.contains(&c))
        {
            self.main.set(Some(c));
        }
        self.playhead.set(Some(t));
        self.last_tick.set_value(Some(t));
        self.ended.set(false);
        let play = self.playing.get_untracked();
        for tile in tiles() {
            tile.seek(t, false);
            tile.set_playing(play);
        }
    }

    /// Key frames while dragging the playhead.
    pub fn scrub(&self, t: u64) {
        self.playhead.set(Some(t));
        self.ended.set(false);
        for tile in tiles() {
            tile.seek(t, true);
        }
    }

    pub fn set_playing(&self, on: bool) {
        self.playing.set(on);
        if on && self.ended.get_untracked() {
            return;
        }
        for tile in tiles() {
            tile.set_playing(on);
        }
    }

    pub fn toggle_play(&self) {
        self.set_playing(!self.playing.get_untracked());
    }

    pub fn set_speed(&self, x: f64) {
        self.speed.set(x);
        for tile in tiles() {
            tile.set_rate(x);
        }
    }

    /// One speed slower (`-1`) or faster (`1`).
    pub fn speed_step(&self, dir: i32) {
        let s = self.speed.get_untracked();
        let i = SPEEDS.iter().position(|x| (*x - s).abs() < 1e-3).unwrap_or(1) as i32;
        self.set_speed(SPEEDS[(i + dir).clamp(0, SPEEDS.len() as i32 - 1) as usize]);
    }

    pub fn skip(&self, ms: i64) {
        let Some(t) = self.playhead.get_untracked() else { return };
        let mut to = (t as i64 + ms).max(0) as u64;
        // back into a time without footage: the end of the footage before it (a seek into a
        // hole plays from the next footage, which would undo a step back)
        if ms < 0
            && let (Some(cam), Some(d)) = (self.main.get_untracked(), self.loaded_untracked())
            && let Some(lane) = d.lanes.iter().find(|l| l.camera_id == cam)
            && !lane.spans.iter().any(|s| s.start_ms <= to && to < s.end_ms)
            && let Some(prev) = lane.spans.iter().filter(|s| s.end_ms <= to).max_by_key(|s| s.end_ms)
        {
            to = prev.end_ms.saturating_sub(ms.unsigned_abs()).max(prev.start_ms);
        }
        self.seek(to, None);
    }

    pub fn step_frame(&self, dir: i32) {
        self.playing.set(false);
        for tile in tiles() {
            tile.step(dir);
        }
    }

    /// The clips of the loaded day the filter keeps.
    pub fn shown_clips(&self) -> Vec<Clip> {
        let Some(d) = self.loaded_untracked() else { return Vec::new() };
        let f = self.filter.get_untracked();
        let lanes: HashSet<u64> = d.lanes.iter().map(|l| l.camera_id).collect();
        d.clips.iter().filter(|c| lanes.contains(&c.camera_id) && f.matches(c, self.reviewed.with_untracked(|r| r.contains(&c.id)))).cloned().collect()
    }

    /// Next or previous event (filters respected), across days through `events/next`.
    pub fn next_event(&self, dir: i32, unreviewed: bool) {
        let at = self.playhead.get_untracked().unwrap_or_else(wall_ms);
        let clips = self.shown_clips();
        let found = next_clip(clips.iter().filter(|c| !unreviewed || !self.is_reviewed(c)), at, dir).cloned();
        if let Some(c) = found {
            self.selected.set(Some(c.id));
            self.seek(c.start_ms, Some(c.camera_id));
            return;
        }
        let mut f = self.filter.get_untracked();
        f.unreviewed |= unreviewed;
        let q = f.query();
        let path = format!("/events/next?t={at}&dir={}{}{q}", if dir > 0 { "next" } else { "prev" }, if q.is_empty() { "" } else { "&" });
        let tl = *self;
        leptos::task::spawn_local(async move {
            let r = api::sv_get::<NextClip>(&path).await;
            // the page may be gone
            if tl.load_gen.try_get_value().is_none() {
                return;
            }
            match r {
                Ok(NextClip { clip: Some(c) }) => {
                    tl.selected.set(Some(c.id));
                    let in_day = tl.loaded_untracked().is_some_and(|d| c.start_ms >= d.from_ms && c.start_ms < d.to_ms);
                    if in_day {
                        tl.seek(c.start_ms, Some(c.camera_id));
                    } else {
                        tl.pending.set(Some((c.start_ms, Some(c.camera_id))));
                        let date = tl.zone.get_untracked().date(c.start_ms);
                        tl.set_range(Range::Day(date));
                    }
                }
                Ok(_) => tl.show_toast(t("tl.no_more_events").to_string()),
                Err(e) => tl.show_toast(t(e.key()).to_string()),
            }
        });
    }

    /// Marks clips reviewed.
    pub fn review(&self, ids: Vec<u64>) {
        let ids: Vec<u64> = ids.into_iter().filter(|i| !self.reviewed.with_untracked(|r| r.contains(i))).collect();
        if ids.is_empty() {
            return;
        }
        self.reviewed.update(|r| r.extend(ids.iter().copied()));
        let tl = *self;
        leptos::task::spawn_local(async move {
            let body = ReviewInput { ids: ids.clone(), range: None, reviewed: true };
            if let Err(e) = api::send::<_, ReviewResult>("POST", &format!("{}/events/review", api::BASE), Some(&body)).await {
                tl.reviewed.try_update(|r| {
                    for i in &ids {
                        r.remove(i);
                    }
                });
                tl.show_toast(t(e.key()).to_string());
            }
        });
    }

    /// Marks every clip shown (the range and the filter) reviewed.
    pub fn review_all(&self) {
        let Some(d) = self.loaded_untracked() else { return };
        let f = self.filter.get_untracked();
        let ids: Vec<u64> = self.shown_clips().iter().map(|c| c.id).filter(|i| !self.reviewed.with_untracked(|r| r.contains(i))).collect();
        self.reviewed.update(|r| r.extend(ids.iter().copied()));
        let tl = *self;
        let filter = rynas_api_types::surveillance::ClipFilter { cameras: f.cameras, kinds: f.kinds, unreviewed: f.unreviewed, locked: f.locked };
        leptos::task::spawn_local(async move {
            let body = ReviewInput { ids: Vec::new(), range: Some(ReviewRange { from_ms: d.from_ms, to_ms: d.to_ms, filter }), reviewed: true };
            match api::send::<_, ReviewResult>("POST", &format!("{}/events/review", api::BASE), Some(&body)).await {
                Ok(r) => {
                    tl.show_toast(tf("tl.reviewed_n", &[("n", &r.changed.to_string())]));
                    tl.list_gen.update(|g| *g += 1);
                }
                Err(e) => {
                    tl.reviewed.try_update(|r| r.retain(|i| !ids.contains(i)));
                    tl.show_toast(t(e.key()).to_string());
                }
            }
        });
    }

    /// The clip on screen: the main camera's clip under the playhead.
    pub fn playing_clip(&self) -> Option<Clip> {
        let t = self.playhead.get()?;
        let cam = self.main.get()?;
        let d = self.loaded()?;
        d.clips.iter().find(|c| c.camera_id == cam && c.start_ms <= t && t <= c.end_ms.unwrap_or(d.now_ms)).cloned()
    }

    /// The range an export, a lock or a download covers: the selection, else the clip on screen.
    pub fn action_range(&self) -> Option<(u64, u64)> {
        match self.sel.get() {
            (Some(a), Some(b)) if a != b => Some((a.min(b), a.max(b))),
            _ => self.playing_clip().map(|c| (c.start_ms, c.end_ms.unwrap_or_else(wall_ms))),
        }
    }

    /// One day earlier (`-1`) or later (`1`).
    pub fn shift_day(&self, n: i64) {
        let z = self.zone.get_untracked();
        let now = self.loaded_untracked().map(|d| d.now_ms).unwrap_or_else(wall_ms);
        let today = z.date(now);
        let cur = match self.range.get_untracked() {
            Range::Last24 => today.clone(),
            Range::Day(d) => d,
            Range::Span(a, b) => z.date(a / 2 + b / 2),
        };
        let Some(next) = zone::add_days(&cur, n) else { return };
        if next > today {
            if self.range.get_untracked() != Range::Last24 {
                self.set_range(Range::Last24);
            }
            return;
        }
        self.set_range(Range::Day(next));
    }

    pub fn zoom_by(&self, d: i32) {
        let z = (self.zoom.get_untracked() as i32 + d).clamp(0, ZOOMS.len() as i32) as usize;
        if d > 0 && self.zoom.get_untracked() == 0 {
            self.center.set(self.playhead.get_untracked());
        }
        self.zoom.set(z);
    }

    /// Makes lane `i` (0-based) the main camera, keeping the time.
    pub fn lane_main(&self, i: usize) {
        let lanes = self.lanes();
        if let Some(l) = lanes.get(i) {
            self.make_main(l.camera_id);
        }
    }

    pub fn make_main(&self, cam: u64) {
        self.grid.set(Vec::new());
        if self.main.get_untracked() != Some(cam) {
            self.main.set(Some(cam));
        }
    }

    /// Adds or removes a camera of the sync view.
    pub fn toggle_grid_cam(&self, cam: u64) {
        let main = self.main.get_untracked();
        self.grid.update(|g| {
            if g.is_empty()
                && let Some(m) = main
            {
                g.push(m);
            }
            if let Some(i) = g.iter().position(|c| *c == cam) {
                g.remove(i);
            } else if g.len() < 4 {
                g.push(cam);
            }
            if g.len() < 2 {
                g.clear();
            }
        });
        if let Some(first) = self.grid.with_untracked(|g| g.first().copied()) {
            self.main.set(Some(first));
        }
    }

    /// `G`: the sync view of the first (up to 4) lanes, or back to one camera.
    pub fn toggle_grid(&self) {
        if self.grid.with_untracked(|g| g.len() >= 2) {
            self.grid.set(Vec::new());
            return;
        }
        let main = self.main.get_untracked();
        let mut v: Vec<u64> = main.into_iter().collect();
        for l in self.lanes() {
            if v.len() < 4 && !v.contains(&l.camera_id) {
                v.push(l.camera_id);
            }
        }
        if v.len() >= 2 {
            self.grid.set(v);
        }
    }

    pub fn first_footage(&self) -> Option<u64> {
        let d = self.loaded_untracked()?;
        d.lanes.iter().flat_map(|l| l.spans.iter().map(|s| s.start_ms)).min()
    }

    pub fn last_footage(&self) -> Option<u64> {
        let d = self.loaded_untracked()?;
        d.lanes.iter().flat_map(|l| l.spans.iter().map(|s| s.end_ms)).max().map(|e| e.saturating_sub(10_000))
    }

    /// The deep link of the time on screen (with the selection's end).
    pub fn link_here(&self) -> Option<String> {
        let t = self.playhead.get_untracked()?;
        let (a, b) = self.sel.get_untracked();
        let (t, to) = match (a, b) {
            (Some(a), Some(b)) if a != b => (a.min(b), Some(a.max(b))),
            _ => (t, None),
        };
        let origin = web_sys::window()?.location().origin().ok()?;
        Some(format!("{origin}{}", timeline_href(self.main.get_untracked(), t, to)))
    }

    fn on_play(&self, cam: u64, ev: PEv) {
        let leader = self.shown_cams_now().first().copied();
        match ev {
            PEv::First => {}
            PEv::Jump { to_ms, .. } => {
                if leader == Some(cam) {
                    let z = self.zone.get_untracked();
                    self.show_toast(format!("→ {} {}", zone::time_m(&z, to_ms), self.cam_name(cam)));
                }
            }
            PEv::End { .. } => {
                if leader == Some(cam) {
                    self.ended.set(true);
                }
            }
            PEv::Error(code) => {
                if leader == Some(cam) {
                    use rynas_api_types::surveillance::PlayErrorCode as C;
                    let key = match code {
                        C::NoFootage => {
                            self.ended.set(true);
                            "tl.err.no_footage"
                        }
                        C::UnsupportedCodec => "live.err.unsupported_codec",
                        C::Unavailable => "tl.err.unavailable",
                        C::Forbidden => "err.forbidden",
                    };
                    self.show_toast(t(key).to_string());
                }
            }
            PEv::Closed => {
                let tl = *self;
                let wait = tile_of(cam).map_or(2, |t| t.retry_s());
                set_timeout(
                    move || {
                        if let (Some(tile), Some(Some(t))) = (tile_of(cam), tl.playhead.try_get_untracked()) {
                            tile.seek(t, false);
                            tile.set_playing(tl.playing.get_untracked());
                        }
                    },
                    Duration::from_secs(wait),
                );
            }
        }
    }

    /// The action range, read without tracking.
    pub fn action_range_untracked(&self) -> Option<(u64, u64)> {
        untrack(|| self.action_range())
    }

    /// The cameras in the player, read without tracking.
    pub fn shown_cams_now(&self) -> Vec<u64> {
        let g = self.grid.get_untracked();
        if g.len() >= 2 { g } else { self.main.get_untracked().into_iter().collect() }
    }

    /// Every 250 ms: the players' clock, sync, smart speed, auto-review.
    fn tick(&self) {
        let cams = self.shown_cams_now();
        let Some(leader) = cams.first().and_then(|c| tile_of(*c)) else { return };
        let Some(t) = leader.tick() else { return };
        let speed = self.speed.get_untracked();
        // smart speed: faster outside event spans of the main camera
        let day = self.loaded_untracked();
        let lane = day.as_ref().and_then(|d| d.lanes.iter().find(|l| Some(l.camera_id) == cams.first().copied()).cloned());
        let smart = self.smart.get_untracked().unwrap_or_else(|| lane.as_ref().is_some_and(|l| l.spans.iter().any(|s| s.footage != Footage::Event)));
        let in_event = lane.as_ref().is_some_and(|l| l.spans.iter().any(|s| s.footage == Footage::Event && s.start_ms <= t && t <= s.end_ms))
            || day.as_ref().is_some_and(|d| d.clips.iter().any(|c| Some(c.camera_id) == cams.first().copied() && c.cause == ClipCause::Event && c.start_ms <= t && t <= c.end_ms.unwrap_or(d.now_ms)));
        let eff = if smart && !in_event && self.playing.get_untracked() { speed.max(FAST) } else { speed };
        let fast = eff > speed;
        if self.fast.get_untracked() != fast {
            self.fast.set(fast);
        }
        for c in &cams {
            if let Some(tile) = tile_of(*c)
                && (tile.rate() - eff).abs() > 1e-3
            {
                tile.set_rate(eff);
            }
        }
        // the other tiles follow the first within 100 ms
        for c in cams.iter().skip(1) {
            let Some(tile) = tile_of(*c) else { continue };
            if let Some(ft) = tile.tick() {
                let diff = ft as f64 - t as f64;
                if diff.abs() > 1500.0 {
                    tile.nudge(t);
                } else if diff.abs() > 100.0 {
                    tile.trim_rate(eff * (1.0 - (diff / 2000.0).clamp(-0.15, 0.15)));
                } else {
                    tile.trim_rate(eff);
                }
            }
        }
        // the watched time of the clip on screen: reviewed at half of it or 5 s
        let prev = self.last_tick.get_value();
        self.last_tick.set_value(Some(t));
        if self.playing.get_untracked()
            && let (Some(p), Some(d)) = (prev, &day)
            && t > p
            && t - p < 2000
            && let Some(c) = d.clips.iter().find(|c| Some(c.camera_id) == cams.first().copied() && c.start_ms <= t && t <= c.end_ms.unwrap_or(d.now_ms))
            && !self.is_reviewed(c)
        {
            let len = c.end_ms.unwrap_or(d.now_ms).saturating_sub(c.start_ms);
            let mut seen = 0;
            self.watched.update_value(|w| {
                let v = w.entry(c.id).or_insert(0);
                *v += t - p;
                seen = *v;
            });
            if seen >= 5000 || seen * 2 >= len {
                self.review(vec![c.id]);
            }
        }
        if self.playhead.get_untracked() != Some(t) {
            self.playhead.set(Some(t));
        }
        if self.zoom.get_untracked() > 0 && self.playing.get_untracked() {
            // the zoomed window follows playback
            if let Some(d) = &day {
                let (a, b) = window_of(d.from_ms, d.to_ms, self.zoom.get_untracked(), self.center.get_untracked().unwrap_or(t));
                if t < a || t > b {
                    self.center.set(Some(t));
                }
            }
        }
    }
}

// --- the screen ----------------------------------------------------------------------------------

/// The Timeline screen; `list`: opened from the rail's Events (the list in front on narrow
/// screens).
#[component]
pub fn TimelineSection(list: bool) -> impl IntoView {
    let mounted = now();
    let tl = Tl::new();
    if list {
        tl.tab.set(Tab::Events);
    }
    // deep link
    let search = web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default();
    let link_cam = query(&search, "cam").and_then(|v| v.parse::<u64>().ok());
    let link_t = query(&search, "t").and_then(|v| v.parse::<u64>().ok());
    let link_to = query(&search, "to").and_then(|v| v.parse::<u64>().ok());
    if let Some(t0) = link_t {
        if wall_ms().saturating_sub(t0) > 23 * HOUR_MS || link_to.is_some_and(|b| b > wall_ms()) {
            let end = link_to.unwrap_or(t0).max(t0);
            tl.range.set(Range::Span(t0.saturating_sub(12 * HOUR_MS), (end + 12 * HOUR_MS).min(wall_ms().max(end))));
        }
        tl.pending.set(Some((t0, link_cam)));
        if let Some(b) = link_to {
            tl.sel.set((Some(t0), Some(b)));
        }
    } else if let Some(c) = link_cam {
        tl.main.set(Some(c));
    }
    // the kept filter may name a camera deleted since: the server refuses the whole day for it,
    // and the filter's own list no longer shows it to be unticked
    let filtered = tl.filter.with_untracked(|f| !f.cameras.is_empty());
    if !filtered {
        tl.load(false);
    }
    leptos::task::spawn_local(async move {
        if let Ok(l) = api::sv_get::<CameraList>("/cameras").await {
            let mut v: Vec<Cam> = l.cameras.into_iter().filter(|c| c.rights.playback).map(|c| Cam { id: c.id, name: c.name, export: c.rights.export }).collect();
            // removed cameras kept for their recordings (playback and export only)
            v.extend(l.removed.into_iter().filter(|c| c.rights.playback).map(|c| Cam { id: c.id, name: tf("tl.lane.removed", &[("name", &c.name)]), export: c.rights.export }));
            let known: Vec<u64> = v.iter().map(|c| c.id).collect();
            if tl.cams.try_set(v).is_some() {
                // the page is gone
                return;
            }
            if filtered && tl.filter.with_untracked(|f| f.cameras.iter().any(|c| !known.contains(c))) {
                tl.filter.update(|f| f.cameras.retain(|c| known.contains(c)));
                tl.filter.with_untracked(Filter::save);
            }
        }
        if filtered {
            tl.load(false);
        }
    });
    // a range ending now is asked again while somebody watches
    poll(Duration::from_secs(30), move || {
        let live = tl.loaded_untracked().is_some_and(|d| d.to_ms + MIN_MS >= d.now_ms);
        if live {
            tl.load(true);
        }
    });
    // position the playhead when a day comes
    Effect::new(move |_| {
        let Some(d) = tl.loaded() else { return };
        let pending = tl.pending.get_untracked();
        if let Some((t0, cam)) = pending {
            tl.pending.set(None);
            tl.seek(t0, cam.or_else(|| tl.main.get_untracked()).or_else(|| d.lanes.first().map(|l| l.camera_id)));
            return;
        }
        let main_ok = tl.main.get_untracked().is_some_and(|m| d.lanes.iter().any(|l| l.camera_id == m));
        let inside = tl.playhead.get_untracked().is_some_and(|t| t >= d.from_ms && t <= d.to_ms);
        if main_ok && inside {
            return;
        }
        // the newest clip the filter keeps, else the first lane
        let newest = tl.shown_clips().into_iter().filter(|c| !main_ok || Some(c.camera_id) == tl.main.get_untracked()).max_by_key(|c| c.start_ms);
        let cam = if main_ok { tl.main.get_untracked() } else { newest.as_ref().map(|c| c.camera_id).or_else(|| d.lanes.first().map(|l| l.camera_id)) };
        if !main_ok {
            tl.main.set(cam);
        }
        if !inside {
            match newest.or_else(|| tl.shown_clips().into_iter().max_by_key(|c| c.start_ms)) {
                Some(c) => tl.seek(c.start_ms, cam),
                None => {
                    tl.playhead.set(None);
                    tl.ended.set(false);
                }
            }
        }
    });
    poll(Duration::from_millis(250), move || tl.tick());
    let keys = window_event_listener(leptos::ev::keydown, move |e| crate::shortcuts::key(tl, &e));
    on_cleanup(move || {
        keys.remove();
        for tile in DECK.with(|d| std::mem::take(&mut *d.borrow_mut())) {
            tile.close();
        }
    });

    let root = NodeRef::<Div>::new();
    let player_box = NodeRef::<Div>::new();
    let new_count = Memo::new(move |_| {
        tl.reviewed.track();
        tl.day.track();
        tl.filter.track();
        tl.shown_clips().iter().filter(|c| !tl.is_reviewed(c)).count()
    });
    view! {
        <div class="sv-tl" node_ref=root class:sv-tab-events=move || tl.tab.get() == Tab::Events>
            <Header tl=tl/>
            {move || match tl.day.get() {
                None => loading(),
                Some(Err(e)) => err_note(&e, Some(Callback::new(move |_| tl.load(false)))),
                Some(Ok(d)) if d.lanes.is_empty() => view! {
                    <div class="sv-empty">
                        <p class="sv-empty-title">{t("tl.empty.cams")}</p>
                        <p class="sv-empty-text">{t("tl.empty.cams.text")}</p>
                    </div>
                }
                .into_any(),
                Some(Ok(_)) => ().into_any(),
            }}
            <Show when=move || tl.loaded().is_some_and(|d| !d.lanes.is_empty())>
                <div class="sv-tl-body">
                    <div class="sv-tl-main">
                        <div class="sv-tl-player" node_ref=player_box>
                            <PlayerArea tl=tl/>
                        </div>
                        <Controls tl=tl player_box=player_box/>
                        <div class="sv-tl-tabs" role="tablist">
                            <button type="button" role="tab" class="sv-tab sv-tab-lanes" aria-selected=move || (tl.tab.get() == Tab::Lanes).to_string() on:click=move |_| tl.tab.set(Tab::Lanes)>
                                {move || t("nav.timeline")}
                            </button>
                            <button type="button" role="tab" class="sv-tab sv-tab-list" aria-selected=move || (tl.tab.get() == Tab::Events).to_string() on:click=move |_| tl.tab.set(Tab::Events)>
                                {move || {
                                    let n = new_count.get();
                                    if n > 0 { tf("tl.tab.events_new", &[("n", &n.to_string())]) } else { t("nav.events").to_string() }
                                }}
                            </button>
                        </div>
                        <LanesView tl=tl root=root mounted=mounted/>
                    </div>
                    <aside class="sv-tl-side" aria-label=move || t("nav.events")>
                        <crate::events::EventList tl=tl new_count=new_count/>
                    </aside>
                </div>
            </Show>
            <crate::calendar::CalendarDialog tl=tl/>
            <crate::export::ExportDialog tl=tl/>
            <crate::export::LockDialog tl=tl/>
            <crate::shortcuts::KeysDialog tl=tl/>
        </div>
    }
}

/// The header: range, ◀ ▶, calendar, filters, Live.
#[component]
fn Header(tl: Tl) -> impl IntoView {
    let label = move || {
        let z = tl.zone.get();
        match tl.range.get() {
            Range::Last24 => t("tl.last24").to_string(),
            Range::Day(d) => match tl.loaded() {
                Some(day) if day.day.as_deref() == Some(d.as_str()) => zone::fmt(&z, day.from_ms + HOUR_MS * 12, &[("weekday", "long"), ("day", "numeric"), ("month", "long"), ("year", "numeric")]),
                _ => d,
            },
            Range::Span(a, b) => format!("{} – {}", zone::day_time(&z, a), zone::day_time(&z, b)),
        }
    };
    let at_now = move || tl.range.get() == Range::Last24;
    let kinds_on = move |keys: &[&str]| tl.filter.with(|f| keys.iter().all(|k| f.kinds.iter().any(|x| x == k)));
    view! {
        <div class="sv-tl-head">
            <div class="sv-tl-range">
                <button type="button" class="sv-button sv-small sv-day-prev" aria-label=move || t("tl.day.prev") title=move || t("tl.day.prev") on:click=move |_| tl.shift_day(-1)>
                    <span aria-hidden="true">"◀"</span>
                </button>
                <button type="button" class="sv-button sv-small sv-range-label" aria-label=move || tf("tl.range.open", &[("range", &label())]) on:click=move |_| tl.dialog.set(Dialog::Calendar)>
                    <span aria-hidden="true">"📅 "</span>
                    {label}
                </button>
                <button type="button" class="sv-button sv-small sv-day-next" aria-label=move || t("tl.day.next") title=move || t("tl.day.next") disabled=at_now on:click=move |_| tl.shift_day(1)>
                    <span aria-hidden="true">"▶"</span>
                </button>
                <Show when=move || !at_now()>
                    <button type="button" class="sv-button sv-small sv-last24" on:click=move |_| tl.set_range(Range::Last24)>{move || t("tl.last24")}</button>
                </Show>
            </div>
            <div class="sv-tl-filters">
                <details class="sv-pop sv-filter-cams">
                    <summary class="sv-button sv-small">
                        {move || {
                            let n = tl.filter.with(|f| f.cameras.len());
                            if n == 0 { t("ev.all").to_string() } else { tf("tl.f.cams_n", &[("n", &n.to_string())]) }
                        }}
                    </summary>
                    <div class="sv-pop-body" role="group" aria-label=move || t("tl.f.cameras")>
                        {move || {
                            tl.cams
                                .get()
                                .into_iter()
                                .map(|c| {
                                    let id = c.id;
                                    view! {
                                        <label class="sv-check sv-check-inline">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || tl.filter.with(|f| f.cameras.contains(&id))
                                                on:change=move |ev| {
                                                    let on = event_target_checked(&ev);
                                                    let mut f = tl.filter.get_untracked();
                                                    f.cameras.retain(|x| *x != id);
                                                    if on {
                                                        f.cameras.push(id);
                                                    }
                                                    tl.set_filter(f);
                                                }
                                            />
                                            <span>{c.name}</span>
                                        </label>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                </details>
                <details class="sv-pop sv-filter-kinds">
                    <summary class="sv-button sv-small">
                        {move || {
                            let n = KIND_GROUPS.iter().filter(|(_, ks)| kinds_on(ks)).count();
                            if n == 0 { t("tl.f.all_kinds").to_string() } else { tf("tl.f.kinds_n", &[("n", &n.to_string())]) }
                        }}
                    </summary>
                    <div class="sv-pop-body" role="group" aria-label=move || t("tl.f.kinds")>
                        {KIND_GROUPS
                            .iter()
                            .map(|&(key, ks)| {
                                view! {
                                    <label class="sv-check sv-check-inline">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || kinds_on(ks)
                                            on:change=move |ev| {
                                                let on = event_target_checked(&ev);
                                                let mut f = tl.filter.get_untracked();
                                                f.kinds.retain(|x| !ks.contains(&x.as_str()));
                                                if on {
                                                    f.kinds.extend(ks.iter().map(|s| s.to_string()));
                                                }
                                                tl.set_filter(f);
                                            }
                                        />
                                        <span class=format!("sv-kdot {}", kind_dot(ks[0]))></span>
                                        <span>{move || t(key)}</span>
                                    </label>
                                }
                            })
                            .collect_view()}
                    </div>
                </details>
                <label class="sv-check sv-check-inline sv-f-unreviewed">
                    <input
                        type="checkbox"
                        prop:checked=move || tl.filter.with(|f| f.unreviewed)
                        on:change=move |ev| {
                            let mut f = tl.filter.get_untracked();
                            f.unreviewed = event_target_checked(&ev);
                            tl.set_filter(f);
                        }
                    />
                    <span>{move || t("tl.f.unreviewed")}</span>
                </label>
                <label class="sv-check sv-check-inline sv-f-locked">
                    <input
                        type="checkbox"
                        prop:checked=move || tl.filter.with(|f| f.locked)
                        on:change=move |ev| {
                            let mut f = tl.filter.get_untracked();
                            f.locked = event_target_checked(&ev);
                            tl.set_filter(f);
                        }
                    />
                    <span>{move || t("tl.f.locked")}</span>
                </label>
                <Show when=move || !tl.filter.with(Filter::is_empty)>
                    <button type="button" class="sv-button sv-small sv-ghost sv-f-clear" on:click=move |_| tl.set_filter(Filter::default())>{move || t("tl.f.clear")}</button>
                </Show>
            </div>
            <div class="sv-tl-head-end">
                <button type="button" class="sv-button sv-small sv-keys-open" aria-label=move || t("tl.keys.title") title=move || t("tl.keys.title") on:click=move |_| tl.dialog.set(Dialog::Keys)>
                    <span aria-hidden="true">"?"</span>
                </button>
                <button type="button" class="sv-button sv-small sv-go-live" on:click=move |_| go_live(tl)>
                    <span class="sv-rec-dot" aria-hidden="true">"●"</span>
                    {move || t("nav.live")}
                </button>
            </div>
        </div>
    }
}

fn kind_dot(slug: &str) -> &'static str {
    match slug {
        "motion" => "sv-k-motion",
        "pir" => "sv-k-pir",
        "line" => "sv-k-line",
        "tamper" => "sv-k-tamper",
        "io" => "sv-k-io",
        "manual" => "sv-k-manual",
        "continuous" => "sv-k-continuous",
        _ => "sv-k-other",
    }
}

/// Back to live: the main camera's single view.
pub fn go_live(tl: Tl) {
    match tl.main.get_untracked() {
        Some(c) => crate::navigate(&crate::live::single_href(c)),
        None => crate::navigate(crate::live::LIVE),
    }
}

/// The video: one tile, or 2–4 in a grid.
#[component]
fn PlayerArea(tl: Tl) -> impl IntoView {
    let cams = Memo::new(move |_| tl.shown_cams());
    view! {
        <div class="sv-pl" class:sv-pl-grid=move || cams.with(|c| c.len() >= 2)>
            <For each=move || cams.get() key=|c| *c let:cam>
                <TileView tl=tl cam=cam/>
            </For>
            <Show when=move || tl.playhead.get().is_none() && tl.loaded().is_some()>
                <div class="sv-ov"><span class="sv-ov-text">{move || t("tl.empty.range")}</span></div>
            </Show>
            <Show when=move || tl.ended.get()>
                <div class="sv-ov sv-pl-end" role="status">
                    <span class="sv-ov-text">
                        {move || t("tl.end")}
                        <button type="button" class="sv-button sv-small sv-end-live" on:click=move |_| go_live(tl)>{move || t("nav.live")}</button>
                    </span>
                </div>
            </Show>
            <Show when=move || tl.fast.get()>
                <span class="sv-badge-fast" role="status">{move || t("tl.fast")}</span>
            </Show>
            {move || tl.toast.get().map(|m| view! { <div class="sv-toast" role="status">{m}</div> })}
        </div>
    }
}

/// One camera's player tile.
#[component]
fn TileView(tl: Tl, cam: u64) -> impl IntoView {
    let host = NodeRef::<Div>::new();
    let made = StoredValue::new(false);
    Effect::new(move |_| {
        let Some(el) = host.get() else { return };
        if made.get_value() {
            return;
        }
        made.set_value(true);
        let Some(codecs) = crate::player::codecs() else {
            tl.show_toast(t("live.err.no_mse").to_string());
            return;
        };
        let h: Handler = Rc::new(move |c, ev| tl.on_play(c, ev));
        let label = tf("tl.video", &[("name", &tl.cam_name(cam))]);
        if let Some(tile) = Tile::open(cam, &codecs, &el, &label, h) {
            tile.set_rate(tl.speed.get_untracked());
            if let Some(t0) = tl.playhead.get_untracked() {
                tile.seek(t0, false);
                tile.set_playing(tl.playing.get_untracked());
            }
            DECK.with(|d| d.borrow_mut().push(tile));
        }
    });
    on_cleanup(move || {
        let gone = DECK.with(|d| {
            let mut d = d.borrow_mut();
            let i = d.iter().position(|t| t.cam() == cam);
            i.map(|i| d.remove(i))
        });
        if let Some(t) = gone {
            t.close();
        }
    });
    let grid = move || tl.grid.with(|g| g.len() >= 2);
    view! {
        <div
            class="sv-pl-tile"
            class:sv-pl-lead=move || grid() && tl.grid.with(|g| g.first() == Some(&cam))
            on:click=move |_| {
                if grid() {
                    tl.make_main(cam);
                }
            }
        >
            <div class="sv-pl-host" node_ref=host></div>
            <Show when=grid>
                <span class="sv-pl-name">{move || tl.cam_name(cam)}</span>
            </Show>
        </div>
    }
}

/// Transport controls under the player.
#[component]
fn Controls(tl: Tl, player_box: NodeRef<Div>) -> impl IntoView {
    let time = move || {
        let z = tl.zone.get();
        tl.playhead.get().map(|t0| format!("{} · {}", zone::day_short(&z, t0), zone::time_s(&z, t0))).unwrap_or_else(|| "–".into())
    };
    let smart_on = move || tl.smart.get().unwrap_or(false) || (tl.smart.get().is_none() && tl.fast.get());
    // memos: the playhead moves 4 times a second, these rarely change
    let download = Memo::new(move |_| {
        let cam = tl.main.get()?;
        let (a, b) = tl.action_range()?;
        tl.cams.track();
        tl.may_export(cam).then(|| format!("{}/view.mp4?camera={cam}&from={a}&to={b}&download=1", api::BASE))
    });
    let can_export = Memo::new(move |_| {
        tl.cams.track();
        tl.action_range().is_some() && tl.shown_cams().iter().any(|c| tl.may_export(*c))
    });
    view! {
        <div class="sv-ctl" role="toolbar" aria-label=move || t("tl.controls")>
            <div class="sv-ctl-group">
                <button type="button" class="sv-button sv-small sv-ev-prev" aria-label=move || t("tl.prev_event") title=move || t("tl.prev_event") on:click=move |_| tl.next_event(-1, false)>
                    <span aria-hidden="true">"⏮"</span>
                </button>
                <button type="button" class="sv-button sv-small sv-back10" aria-label=move || t("tl.back10") title=move || t("tl.back10") on:click=move |_| tl.skip(-10_000)>
                    <span aria-hidden="true">"−10s"</span>
                </button>
                <button
                    type="button"
                    class="sv-button sv-small sv-primary sv-play"
                    aria-label=move || if tl.playing.get() { t("tl.pause") } else { t("tl.play") }
                    on:click=move |_| tl.toggle_play()
                >
                    <span aria-hidden="true">{move || if tl.playing.get() { "❚❚" } else { "▶" }}</span>
                </button>
                <button type="button" class="sv-button sv-small sv-fwd10" aria-label=move || t("tl.fwd10") title=move || t("tl.fwd10") on:click=move |_| tl.skip(10_000)>
                    <span aria-hidden="true">"+10s"</span>
                </button>
                <button type="button" class="sv-button sv-small sv-ev-next" aria-label=move || t("tl.next_event") title=move || t("tl.next_event") on:click=move |_| tl.next_event(1, false)>
                    <span aria-hidden="true">"⏭"</span>
                </button>
            </div>
            <div class="sv-ctl-group sv-speeds" role="group" aria-label=move || t("tl.speed")>
                {SPEEDS
                    .iter()
                    .map(|x| {
                        let x = *x;
                        let label = if x < 1.0 { "0.5×".to_string() } else { format!("{}×", x as u32) };
                        view! {
                            <button
                                type="button"
                                class="sv-button sv-small sv-speed"
                                data-speed=x.to_string()
                                aria-pressed=move || ((tl.speed.get() - x).abs() < 1e-3).to_string()
                                on:click=move |_| tl.set_speed(x)
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                <button
                    type="button"
                    class="sv-button sv-small sv-smart"
                    aria-pressed=move || smart_on().to_string()
                    title=move || t("tl.smart.help")
                    on:click=move |_| {
                        let on = tl.smart.get_untracked().unwrap_or(tl.fast.get_untracked());
                        tl.smart.set(Some(!on));
                    }
                >
                    {move || t("tl.smart")}
                </button>
            </div>
            <span class="sv-ctl-time" aria-live="off">{time}</span>
            <div class="sv-ctl-group sv-ctl-end">
                {move || match download.get() {
                    Some(href) => view! {
                        <a class="sv-button sv-small sv-download" href=href download="">
                            <span aria-hidden="true">"⤓ "</span>
                            {t("ev.download")}
                        </a>
                    }
                    .into_any(),
                    None => view! {
                        <button type="button" class="sv-button sv-small sv-download" disabled=true>
                            <span aria-hidden="true">"⤓ "</span>
                            {t("ev.download")}
                        </button>
                    }
                    .into_any(),
                }}
                <button type="button" class="sv-button sv-small sv-export-open" disabled=move || !can_export.get() on:click=move |_| tl.dialog.set(Dialog::Export)>
                    {move || t("tl.export")}
                </button>
                <button type="button" class="sv-button sv-small sv-lock-open" disabled=move || !can_export.get() on:click=move |_| tl.dialog.set(Dialog::Lock)>
                    <span aria-hidden="true">"🔒 "</span>
                    {move || t("tl.lock")}
                </button>
                <button type="button" class="sv-button sv-small sv-copy-link" disabled=move || tl.playhead.get().is_none() on:click=move |_| copy_link(tl)>
                    {move || t("tl.copy_link")}
                </button>
                <button
                    type="button"
                    class="sv-button sv-small sv-grid-toggle"
                    aria-pressed=move || tl.grid.with(|g| g.len() >= 2).to_string()
                    disabled=move || tl.loaded().is_none_or(|d| d.lanes.len() < 2)
                    on:click=move |_| tl.toggle_grid()
                >
                    {move || t("tl.grid")}
                </button>
                <button
                    type="button"
                    class="sv-button sv-small sv-fullscreen"
                    aria-label=move || t("tl.fullscreen")
                    title=move || t("tl.fullscreen")
                    on:click=move |_| {
                        if let Some(el) = player_box.get() {
                            crate::playback::toggle_fullscreen(&el);
                        }
                    }
                >
                    <span aria-hidden="true">"⛶"</span>
                </button>
                <button type="button" class="sv-button sv-small sv-mute" disabled=true aria-label=move || t("tl.no_audio") title=move || t("tl.no_audio")>
                    <span aria-hidden="true">"🔇"</span>
                </button>
            </div>
        </div>
    }
}

/// "Copy link at this time".
pub fn copy_link(tl: Tl) {
    let Some(url) = tl.link_here() else { return };
    let clip = web_sys::window().and_then(|w| js_sys::Reflect::get(&w.navigator(), &JsValue::from_str("clipboard")).ok()).filter(|c| !c.is_undefined());
    let write = clip.as_ref().and_then(|c| js_sys::Reflect::get(c, &JsValue::from_str("writeText")).ok()).and_then(|f| f.dyn_into::<js_sys::Function>().ok());
    match (clip, write) {
        (Some(c), Some(f)) => {
            if let Ok(p) = f.call1(&c, &JsValue::from_str(&url))
                && let Ok(p) = p.dyn_into::<js_sys::Promise>()
            {
                leptos::task::spawn_local(async move {
                    match wasm_bindgen_futures::JsFuture::from(p).await {
                        Ok(_) => tl.show_toast(t("tl.link_copied").to_string()),
                        Err(_) => tl.show_toast(url),
                    }
                });
            }
        }
        _ => tl.show_toast(url),
    }
}

/// The lanes: names, the canvas, zoom tools, the scrub thumbnail.
#[component]
fn LanesView(tl: Tl, root: NodeRef<Div>, mounted: f64) -> impl IntoView {
    let canvas = NodeRef::<Canvas>::new();
    let bx = NodeRef::<Div>::new();
    let narrow = move || web_sys::window().and_then(|w| w.inner_width().ok()).and_then(|v| v.as_f64()).is_some_and(|w| w < 600.0);
    let lane_h = move || if narrow() { 26.0 } else { 30.0 };
    let drawn = StoredValue::new(false);
    // the visible window and its scale
    let view_win = Memo::new(move |_| {
        let d = tl.loaded()?;
        let c = tl.center.get().or_else(|| tl.playhead.get()).unwrap_or(d.to_ms);
        Some(window_of(d.from_ms, d.to_ms, tl.zoom.get(), c))
    });
    let busy = Memo::new(move |_| {
        let Some(d) = tl.loaded() else { return Vec::new() };
        merge(d.lanes.iter().flat_map(|l| l.spans.iter().map(|s| (s.start_ms, s.end_ms)).chain(l.gaps.iter().map(|g| (g.from_ms, g.to_ms)))).collect())
    });
    let scale = Memo::new(move |_| {
        let (a, b) = view_win.get()?;
        let w = tl.width.get();
        (w > 0.0).then(|| Scale::new(a, b, w, &busy.get(), !tl.real_time.get()))
    });
    // width: follow the box
    let measure = move || {
        if let Some(el) = bx.get_untracked() {
            let w = f64::from(el.client_width());
            if (w - tl.width.get_untracked()).abs() >= 1.0 {
                tl.width.set(w);
            }
        }
    };
    Effect::new(move |_| {
        if bx.get().is_some() {
            measure();
        }
    });
    Effect::new(move |_| {
        tl.tab.track();
        request_animation_frame(measure);
    });
    let rs = window_event_listener(leptos::ev::resize, move |_| measure());
    on_cleanup(move || rs.remove());
    // drawing
    Effect::new(move |_| {
        let Some(sc) = scale.get() else { return };
        let Some(cv) = canvas.get() else { return };
        let Some(d) = tl.loaded() else { return };
        let z = tl.zone.get();
        let f = tl.filter.get();
        let rev = tl.reviewed.get();
        let clips: HashMap<u64, &Clip> = d.clips.iter().map(|c| (c.id, c)).collect();
        let lanes: Vec<&DayLane> = d.lanes.iter().collect();
        let shown = |c: &Clip| f.matches(c, rev.contains(&c.id));
        let hover_x = tl.hover.get().map(|h| h.0);
        let frame = Frame {
            lanes: &lanes,
            from_ms: d.from_ms,
            clips: &clips,
            locks: &d.locks,
            scale: &sc,
            zone: &z,
            hours: &d.hours,
            shown: &shown,
            lane_h: lane_h(),
            playhead: tl.playhead.get(),
            selection: tl.sel.get(),
            hover_x,
            main: tl.main.get(),
        };
        crate::lanes::draw(&cv, &frame);
        if !drawn.get_value() && d.lanes.iter().any(|l| !l.spans.is_empty()) {
            drawn.set_value(true);
            if let Some(r) = root.get_untracked() {
                let _ = r.set_attribute("data-drawn-ms", &(now() - mounted).round().to_string());
            }
        }
    });
    // pointer: hover scrub, click, drag
    let drag: StoredValue<Option<(f64, f64)>> = StoredValue::new(None);
    let last_scrub = StoredValue::new(0.0f64);
    let at = move |ev: &web_sys::MouseEvent| -> Option<(f64, usize, u64)> {
        let el = bx.get_untracked()?;
        let r = el.get_bounding_client_rect();
        let (x, y) = (f64::from(ev.client_x()) - r.left(), f64::from(ev.client_y()) - r.top());
        let sc = scale.get_untracked()?;
        let lane = ((y - AXIS_H) / lane_h()).floor();
        let lane = if lane < 0.0 { usize::MAX } else { lane as usize };
        Some((x.clamp(0.0, sc.width), lane, sc.t(x.clamp(0.0, sc.width))))
    };
    let lane_cam = move |i: usize| tl.loaded_untracked().and_then(|d| d.lanes.get(i).map(|l| l.camera_id));
    let on_move = move |ev: web_sys::PointerEvent| {
        let Some((x, lane, t0)) = at(ev.as_ref()) else { return };
        let cam = lane_cam(lane);
        tl.hover.set(Some((x, cam)));
        if let Some((sx, _)) = drag.get_value() {
            if (x - sx).abs() > 4.0 && now() - last_scrub.get_value() > 120.0 {
                last_scrub.set_value(now());
                tl.scrub(t0);
            }
            return;
        }
        let thumb_cam = cam.or_else(|| tl.main.get_untracked());
        if let (Some(c), Some((a, b))) = (thumb_cam, view_win.get_untracked()) {
            let slots = (tl.width.get_untracked() / 6.0).max(1.0);
            let step = (((b - a) as f64 / slots / 1000.0).round() as u64 * 1000).max(1000);
            scrub::hover(c, t0, a, b, step, tl.thumb);
        }
    };
    let on_down = move |ev: web_sys::PointerEvent| {
        if ev.button() != 0 {
            return;
        }
        let Some((x, _, _)) = at(ev.as_ref()) else { return };
        drag.set_value(Some((x, now())));
        if let Some(el) = bx.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        let Some((sx, _)) = drag.get_value() else { return };
        drag.set_value(None);
        let Some((x, lane, t0)) = at(ev.as_ref()) else { return };
        if (x - sx).abs() <= 4.0 {
            // a click: that lane's camera (Shift: added to the grid) at that time
            if let Some(c) = lane_cam(lane) {
                if ev.shift_key() {
                    tl.toggle_grid_cam(c);
                } else if !tl.grid.with_untracked(|g| g.contains(&c)) {
                    tl.make_main(c);
                }
            }
        }
        tl.seek(t0, None);
    };
    // the browser took the gesture (a vertical scroll): no click; a scrub begun plays on
    let on_cancel = move |_: web_sys::PointerEvent| {
        let Some((_, since)) = drag.get_value() else { return };
        drag.set_value(None);
        if last_scrub.get_value() >= since
            && let Some(t0) = tl.playhead.get_untracked()
        {
            tl.seek(t0, None);
        }
    };
    let on_leave = move |_| {
        tl.hover.set(None);
        scrub::leave(tl.thumb);
    };
    let on_wheel = move |ev: web_sys::WheelEvent| {
        if ev.ctrl_key() {
            ev.prevent_default();
            tl.zoom_by(if ev.delta_y() < 0.0 { 1 } else { -1 });
        } else if tl.zoom.get_untracked() > 0 && (ev.shift_key() || ev.delta_x().abs() > ev.delta_y().abs()) {
            ev.prevent_default();
            let d = if ev.delta_x().abs() > ev.delta_y().abs() { ev.delta_x() } else { ev.delta_y() };
            if let (Some((a, b)), Some(c)) = (view_win.get_untracked(), view_win.get_untracked().map(|(a, b)| a / 2 + b / 2)) {
                let mpp = (b - a) as f64 / tl.width.get_untracked().max(1.0);
                tl.center.set(Some((c as f64 + d * mpp).max(0.0) as u64));
            }
        }
    };
    let tooltip = move || {
        let (x, cam) = tl.hover.get()?;
        let sc = scale.get()?;
        let z = tl.zone.get();
        if let Some(p) = sc.break_at(x) {
            return Some(tf("tl.quiet", &[("time", &zone::length(p.t1 - p.t0))]));
        }
        let t0 = sc.t(x);
        Some(match cam {
            Some(c) => format!("{} · {}", zone::time_s(&z, t0), tl.cam_name(c)),
            None => zone::time_s(&z, t0),
        })
    };
    let zoom_label = move || match tl.zoom.get() {
        0 => t("tl.zoom.fit").to_string(),
        z => zone::length(ZOOMS[(z - 1).min(ZOOMS.len() - 1)]),
    };
    view! {
        <div class="sv-tlv">
            <div class="sv-tl-tools">
                <div class="sv-ctl-group" role="group" aria-label=move || t("tl.zoom")>
                    <button type="button" class="sv-button sv-small sv-zoom-out" aria-label=move || t("tl.zoom.out") title=move || t("tl.zoom.out") disabled=move || tl.zoom.get() == 0 on:click=move |_| tl.zoom_by(-1)>
                        <span aria-hidden="true">"−"</span>
                    </button>
                    <span class="sv-zoom-label">{zoom_label}</span>
                    <button type="button" class="sv-button sv-small sv-zoom-in" aria-label=move || t("tl.zoom.in") title=move || t("tl.zoom.in") disabled=move || { tl.zoom.get() >= ZOOMS.len() } on:click=move |_| tl.zoom_by(1)>
                        <span aria-hidden="true">"+"</span>
                    </button>
                </div>
                <label class="sv-check sv-check-inline sv-real-time">
                    <input type="checkbox" prop:checked=move || tl.real_time.get() on:change=move |ev| tl.real_time.set(event_target_checked(&ev))/>
                    <span>{move || t("tl.real_time")}</span>
                </label>
                <div class="sv-ctl-group" role="group" aria-label=move || t("tl.range")>
                    <button type="button" class="sv-button sv-small sv-sel-in" on:click=move |_| crate::shortcuts::mark_in(tl)>{move || t("tl.sel.in")}</button>
                    <button type="button" class="sv-button sv-small sv-sel-out" on:click=move |_| crate::shortcuts::mark_out(tl)>{move || t("tl.sel.out")}</button>
                    <Show when=move || tl.sel.get().0.is_some()>
                        <button type="button" class="sv-button sv-small sv-ghost sv-sel-clear" on:click=move |_| tl.sel.set((None, None))>{move || t("tl.sel.clear")}</button>
                    </Show>
                </div>
                {move || {
                    let (a, b) = tl.sel.get();
                    let z = tl.zone.get();
                    a.map(|a| {
                        let text = match b {
                            Some(b) => format!("{} – {} ({})", zone::time_s(&z, a.min(b)), zone::time_s(&z, a.max(b)), zone::length(a.abs_diff(b))),
                            None => format!("{} –", zone::time_s(&z, a)),
                        };
                        view! { <span class="sv-sel-text">{text}</span> }
                    })
                }}
            </div>
            <div class="sv-lanes">
                <div class="sv-lane-names" style=move || format!("padding-top:{AXIS_H}px")>
                    {move || {
                        let h = lane_h();
                        tl.lanes()
                            .into_iter()
                            .enumerate()
                            .map(|(i, l)| {
                                let id = l.camera_id;
                                // a removed camera kept for its recordings: said in the name
                                let name = if l.removed { tf("tl.lane.removed", &[("name", &l.camera)]) } else { l.camera.clone() };
                                let label = tf("tl.lane.main", &[("name", &name)]);
                                view! {
                                    <button
                                        type="button"
                                        class="sv-lane-name"
                                        style=format!("height:{h}px")
                                        data-camera=id.to_string()
                                        aria-label=label.clone()
                                        title=label
                                        aria-pressed=move || (tl.main.get() == Some(id) || tl.grid.with(|g| g.contains(&id))).to_string()
                                        on:click=move |ev: leptos::ev::MouseEvent| {
                                            if ev.shift_key() { tl.toggle_grid_cam(id) } else { tl.make_main(id) }
                                        }
                                    >
                                        <span class="sv-lane-num" aria-hidden="true">{(i + 1).to_string()}</span>
                                        <span class="sv-lane-cam">{name}</span>
                                    </button>
                                }
                            })
                            .collect_view()
                    }}
                </div>
                <div
                    class="sv-lane-box"
                    node_ref=bx
                    on:pointermove=on_move
                    on:pointerdown=on_down
                    on:pointerup=on_up
                    on:pointercancel=on_cancel
                    on:pointerleave=on_leave
                    on:wheel=on_wheel
                    role="slider"
                    tabindex="0"
                    aria-label=move || t("tl.lanes")
                    aria-valuemin=move || view_win.get().map(|w| w.0.to_string()).unwrap_or_default()
                    aria-valuemax=move || view_win.get().map(|w| w.1.to_string()).unwrap_or_default()
                    aria-valuenow=move || tl.playhead.get().map(|t| t.to_string()).unwrap_or_default()
                    aria-valuetext=move || tl.playhead.get().map(|t0| zone::time_s(&tl.zone.get(), t0)).unwrap_or_default()
                >
                    <canvas class="sv-lane-canvas" node_ref=canvas></canvas>
                    <Show when=move || tl.hover.with(Option::is_some)>
                        <div
                            class="sv-scrub"
                            style=move || {
                                let x = tl.hover.get().map(|h| h.0).unwrap_or(0.0);
                                let w = tl.width.get();
                                format!("left:{}px", (x - 84.0).clamp(0.0, (w - 168.0).max(0.0)))
                            }
                        >
                            // a new <img> only for a new key frame: its load is the bench's mark
                            {move || {
                                tl.thumb.get().map(|s| {
                                    let s2 = s.clone();
                                    view! {
                                        <img
                                            class="sv-scrub-img"
                                            src=s.url.clone()
                                            alt=""
                                            data-thumb-src=s.src
                                            on:load=move |ev| {
                                                if let Some(img) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok()) {
                                                    scrub::loaded(&img, &s2);
                                                }
                                            }
                                        />
                                    }
                                })
                            }}
                            <span class="sv-scrub-time">{tooltip}</span>
                        </div>
                    </Show>
                </div>
            </div>
        </div>
    }
}
