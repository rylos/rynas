//! The timeline (M2, `docs/research/photos-timeline.md`): the months with their days' counts
//! and aspect ratio sums ([`timeline`]), one month column by column ([`month`]) and one asset's
//! details ([`asset`]). Only assets of libraries the user reads, only the top of a stack, only
//! assets whose metadata is read (`taken_at_utc` set).
//!
//! Times are the photos' own local time: `taken_at_utc` plus `taken_tz` when the offset is
//! known, the camera's wall clock otherwise (`crate::meta`).

use std::collections::{BTreeMap, HashMap};

use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{AssetInfo, Bucket, LibraryKind, Month, Space, StackMember, Timeline, View, flag};

/// Largest offset a local time can have from UTC (UTC+14), with a margin: a month's rows are
/// read by `taken_at_utc` this much around the month, then picked by local time.
const MAX_OFFSET: i64 = 15 * 3600;

/// The `kind` of the libraries a space shows, `None` for all.
fn space_kind(space: Space) -> Option<&'static str> {
    match space {
        Space::All => None,
        Space::Mine => Some("personal"),
        Space::Shared => Some("shared"),
    }
}

/// Days since 1970-01-01 → (year, month, day) (H. Hinnant's `civil_from_days`).
pub fn civil(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((y + i64::from(m <= 2)) as i32, m, d)
}

/// (year, month, day) → days since 1970-01-01 (H. Hinnant's `days_from_civil`).
pub fn days(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM` → (first second, first second of the next month), local time.
pub fn month_range(m: &str) -> Option<(i64, i64)> {
    let (y, mo) = m.split_once('-')?;
    if y.len() != 4 || mo.len() != 2 {
        return None;
    }
    let (y, mo): (i32, u32) = (y.parse().ok()?, mo.parse().ok()?);
    if !(1..=12).contains(&mo) || !(1000..=9999).contains(&y) {
        return None;
    }
    let (ny, nm) = if mo == 12 { (y + 1, 1) } else { (y, mo + 1) };
    Some((days(y, mo, 1) * 86_400, days(ny, nm, 1) * 86_400))
}

/// Width, height and orientation of a row: the file's own, or else those of its thumbnail
/// (made upright, so orientation 1); a file whose metadata has no size (most pictures saved
/// by messaging apps) is not shown as a square. The orientation is 6 when the picture shows
/// with width and height swapped (its file's orientation and its turn in Photos together),
/// else 1: all [`ratio`] needs.
pub(crate) const SHAPE: &str = "CASE WHEN a.width > 0 AND a.height > 0 THEN a.width ELSE a.thumb_w END,
                CASE WHEN a.width > 0 AND a.height > 0 THEN a.height ELSE a.thumb_h END,
                CASE WHEN COALESCE(a.width > 0 AND a.height > 0 AND COALESCE(a.orientation, 1) BETWEEN 5 AND 8, 0) <> a.turn % 2 THEN 6 ELSE 1 END";

pub(crate) fn ratio(w: Option<i64>, h: Option<i64>, o: Option<i64>) -> u32 {
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let (w, h) = crate::thumb::upright(w as u32, h as u32, o.unwrap_or(1) as u8);
            ((u64::from(w) * 1000 / u64::from(h)) as u32).clamp(50, 20_000)
        }
        _ => 1000,
    }
}

/// The renditions' version: "" until made with the current recipe; a turned photo's has its
/// quarter turns after a `t` (its URLs change with it).
pub(crate) fn version(hash: Option<&[u8]>, rev: Option<i64>, turn: i64) -> String {
    match hash {
        Some(h) if h.len() >= 6 && rev == Some(crate::thumb::RECIPE) => {
            let t = crate::thumb::quarter(turn);
            let mut v = format!("{}{}", crate::thumb::hex(&h[..6]), crate::thumb::RECIPE);
            if t != 0 {
                v.push_str(&format!("t{t}"));
            }
            v
        }
        _ => String::new(),
    }
}

pub(crate) fn flags(kind: &str, stack_kind: Option<&str>) -> u8 {
    let mut f = match kind {
        "video" => flag::VIDEO,
        "live" => flag::LIVE,
        _ => 0,
    };
    f |= match stack_kind {
        Some("raw") => flag::RAW,
        Some("burst") => flag::BURST,
        Some("edit") => flag::EDIT,
        _ => 0,
    };
    f
}

/// One 64-bit mix of a value (splitmix64's finalizer): a month's version is the wrapping sum of
/// its rows' mixes, so the order rows come in does not matter.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A row as its month shows it: what the month's version is made of.
struct Seen<'a> {
    id: i64,
    t: i64,
    ratio: u32,
    stack: Option<i64>,
    rev: Option<i64>,
    size: i64,
    mtime: i64,
    kind: &'a str,
    favorite: i64,
    turn: i64,
    hash: Option<&'a [u8]>,
}

impl Seen<'_> {
    /// What it adds to the version (a stack member too: it changes its top's count).
    fn version(&self) -> u64 {
        let mut hv = mix(self.id as u64) ^ mix(self.t as u64).rotate_left(7) ^ mix(u64::from(self.ratio)).rotate_left(13);
        hv ^= mix(self.stack.unwrap_or(0) as u64).rotate_left(19) ^ mix(self.rev.unwrap_or(-1) as u64).rotate_left(23);
        hv ^= mix(self.size as u64 ^ (self.mtime as u64).rotate_left(32)).rotate_left(29);
        hv ^= mix(self.kind.len() as u64 + u64::from(self.kind.as_bytes().first().copied().unwrap_or(0))).rotate_left(37);
        hv ^= mix(self.favorite as u64 + 0x5f).rotate_left(47) ^ mix(self.turn as u64 + 0x3d).rotate_left(53);
        if let Some(hb) = self.hash {
            let mut b = [0u8; 8];
            let n = hb.len().min(8);
            b[..n].copy_from_slice(&hb[..n]);
            hv ^= mix(u64::from_le_bytes(b)).rotate_left(41);
        }
        mix(hv)
    }
}

/// The rows a user reads in a space (`?1` user, `?2` library kind or NULL), with the user's
/// marks of each row's stack top as `k` (a stack follows its top's marks).
const ROWS: &str = "FROM asset a
     LEFT JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
     JOIN library l ON l.id = a.library_id AND (?2 IS NULL OR l.kind = ?2)
     LEFT JOIN mark k ON k.user = ?1 AND k.asset_id = COALESCE(a.stack_id, a.id)";

/// The condition on `k` of a view.
fn view_filter(view: View) -> &'static str {
    match view {
        View::Timeline => "COALESCE(k.archived, 0) = 0",
        View::Favorites => "k.favorite = 1",
        View::Archive => "k.archived = 1",
    }
}

/// What a timeline shows: one of the user's views, or the rows of a condition on `a` and `k`
/// (an album, a search: archived photos too).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    View(View),
    /// Rows the user reads that match the condition.
    Rows(String),
    /// An album's rows: the condition decides alone who sees what (a shared album shows its
    /// members what the users who put it in still read).
    Album(String),
}

impl From<View> for Scope {
    fn from(v: View) -> Self {
        Scope::View(v)
    }
}

impl Scope {
    fn cond(&self) -> String {
        match self {
            Scope::View(v) => format!("r.user IS NOT NULL AND {}", view_filter(*v)),
            Scope::Rows(c) => format!("r.user IS NOT NULL AND ({c})"),
            Scope::Album(c) => c.clone(),
        }
    }
}

/// `GET timeline`: the months with photos, newest first.
pub fn timeline(c: &Connection, user: &str, space: Space, scope: impl Into<Scope>) -> Result<Timeline, String> {
    let scope = scope.into();
    #[derive(Default)]
    struct Acc {
        n: u32,
        v: u64,
        days: BTreeMap<u32, (u32, u64)>,
    }
    let mut months: BTreeMap<(i32, u32), Acc> = BTreeMap::new();
    let sql = format!(
        "SELECT a.id, a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60, {SHAPE},
                a.stack_id, CASE WHEN a.motion_length > 0 THEN 'live' ELSE a.kind END, a.thumb_rev, substr(a.hash_b3, 1, 8), a.size, a.mtime, COALESCE(k.favorite, 0), a.turn
         {ROWS} WHERE a.taken_at_utc IS NOT NULL AND ({})",
        scope.cond()
    );
    let mut st = c.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = st.query(params![user, space_kind(space)]).map_err(|e| e.to_string())?;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = r.get(0).map_err(|e| e.to_string())?;
        let t: i64 = r.get(1).map_err(|e| e.to_string())?;
        let (w, h, o): (Option<i64>, Option<i64>, Option<i64>) = (r.get(2).ok().flatten(), r.get(3).ok().flatten(), r.get(4).ok().flatten());
        let stack: Option<i64> = r.get(5).ok().flatten();
        let kind: String = r.get(6).unwrap_or_default();
        let rev: Option<i64> = r.get(7).ok().flatten();
        let hash: Option<Vec<u8>> = r.get(8).ok().flatten();
        let (size, mtime): (i64, i64) = (r.get(9).unwrap_or(0), r.get(10).unwrap_or(0));
        let (favorite, turn): (i64, i64) = (r.get(11).unwrap_or(0), r.get(12).unwrap_or(0));
        let (y, m, d) = civil(t.div_euclid(86_400));
        let acc = months.entry((y, m)).or_default();
        let seen = Seen { id, t, ratio: ratio(w, h, o), stack, rev, size, mtime, kind: &kind, favorite, turn, hash: hash.as_deref() };
        acc.v = acc.v.wrapping_add(seen.version());
        if stack.is_none_or(|s| s == id) {
            acc.n += 1;
            let day = acc.days.entry(d).or_default();
            day.0 += 1;
            day.1 += u64::from(ratio(w, h, o));
        }
    }
    let buckets = months
        .into_iter()
        .rev()
        .filter(|(_, a)| a.n > 0)
        .map(|((y, m), a)| Bucket {
            m: format!("{y:04}-{m:02}"),
            n: a.n,
            v: format!("{:016x}", a.v),
            days: a.days.into_iter().rev().map(|(d, (n, r))| [d, n, r.min(u64::from(u32::MAX)) as u32]).collect(),
        })
        .collect();
    Ok(Timeline { buckets })
}

/// `GET timeline/{YYYY-MM}`: one month, newest first, and its version as [`timeline`] gives it;
/// `None` for a malformed month.
pub fn month(c: &Connection, user: &str, space: Space, scope: impl Into<Scope>, m: &str) -> Result<Option<(Month, String)>, String> {
    let scope = scope.into();
    let Some((start, end)) = month_range(m) else { return Ok(None) };
    let sql = format!(
        "SELECT a.id, a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60 AS lt, {SHAPE},
                CASE WHEN a.motion_length > 0 THEN 'live' ELSE a.kind END, a.stack_kind, a.duration_ms, a.thumbhash, a.thumb_rev, a.hash_b3, a.stack_id, COALESCE(k.favorite, 0), a.turn, a.size, a.mtime
         {ROWS}
         WHERE a.taken_at_utc >= ?3 AND a.taken_at_utc < ?4 AND ({})",
        scope.cond()
    );
    let mut st = c.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = st.query(params![user, space_kind(space), start - MAX_OFFSET, end + MAX_OFFSET]).map_err(|e| e.to_string())?;
    struct Row {
        id: i64,
        t: i64,
        r: u32,
        f: u8,
        dur: u32,
        th: String,
        tv: String,
    }
    let mut out: Vec<Row> = Vec::new();
    let mut stacks: HashMap<i64, u32> = HashMap::new();
    let mut v = 0u64;
    let b64 = base64::engine::general_purpose::STANDARD;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = r.get(0).map_err(|e| e.to_string())?;
        let t: i64 = r.get(1).map_err(|e| e.to_string())?;
        let stack: Option<i64> = r.get(11).ok().flatten();
        if let Some(s) = stack {
            *stacks.entry(s).or_default() += 1;
        }
        if t < start || t >= end {
            continue;
        }
        let kind: String = r.get(5).unwrap_or_default();
        let ratio = ratio(r.get(2).ok().flatten(), r.get(3).ok().flatten(), r.get(4).ok().flatten());
        let rev: Option<i64> = r.get(9).ok().flatten();
        let hash: Option<Vec<u8>> = r.get(10).ok().flatten();
        let (favorite, turn): (i64, i64) = (r.get(12).unwrap_or(0), r.get(13).unwrap_or(0));
        let (size, mtime): (i64, i64) = (r.get(14).unwrap_or(0), r.get(15).unwrap_or(0));
        v = v.wrapping_add(Seen { id, t, ratio, stack, rev, size, mtime, kind: &kind, favorite, turn, hash: hash.as_deref() }.version());
        if stack.is_some_and(|s| s != id) {
            continue;
        }
        let sk: Option<String> = r.get(6).ok().flatten();
        let th: Option<Vec<u8>> = r.get(8).ok().flatten();
        let th = if turn != 0 { th.map(|b| crate::thumb::turn_thumbhash(&b, turn).unwrap_or(b)) } else { th };
        out.push(Row {
            id,
            t,
            r: ratio,
            f: flags(&kind, sk.as_deref()) | if favorite != 0 { flag::FAVORITE } else { 0 },
            dur: r.get::<_, Option<i64>>(7).ok().flatten().unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32,
            th: th.map(|b| b64.encode(b)).unwrap_or_default(),
            tv: version(hash.as_deref(), rev, turn),
        });
    }
    out.sort_by(|a, b| b.t.cmp(&a.t).then(b.id.cmp(&a.id)));
    let mut mo = Month::default();
    for row in out {
        mo.sk.push(stacks.get(&row.id).copied().unwrap_or(1).max(1));
        mo.id.push(row.id);
        mo.t.push(row.t);
        mo.r.push(row.r);
        mo.f.push(row.f);
        mo.dur.push(row.dur);
        mo.th.push(row.th);
        mo.tv.push(row.tv);
    }
    Ok(Some((mo, format!("{v:016x}"))))
}

/// `GET memories?day=MM-DD`: the years before `this_year` with photos taken on that month and
/// day (local time), newest first, each with its newest photo; `None` for a malformed day.
pub fn memories(c: &Connection, user: &str, day: &str, this_year: i32) -> Result<Option<rynas_api_types::photos::Memories>, String> {
    use rynas_api_types::photos::{Memories, MemoryYear};
    let ok = day.len() == 5 && day.as_bytes()[2] == b'-' && day[..2].parse::<u32>().is_ok_and(|m| (1..=12).contains(&m)) && day[3..].parse::<u32>().is_ok_and(|d| (1..=31).contains(&d));
    if !ok {
        return Ok(None);
    }
    let sql = format!(
        "SELECT strftime('%Y', a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60, 'unixepoch') AS y, COUNT(*),
                MAX(a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60), a.id, a.hash_b3, a.thumb_rev, a.turn
         {ROWS}
         WHERE r.user IS NOT NULL AND a.taken_at_utc IS NOT NULL AND (a.stack_id IS NULL OR a.stack_id = a.id) AND COALESCE(k.archived, 0) = 0
           AND strftime('%m-%d', a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60, 'unixepoch') = ?3
         GROUP BY y HAVING CAST(y AS INTEGER) < ?4 ORDER BY y DESC LIMIT 30"
    );
    let mut st = c.prepare_cached(&sql).map_err(|e| e.to_string())?;
    // the other columns are those of the row MAX() picked (SQLite)
    let years = st
        .query_map(params![user, Option::<&str>::None, day, this_year], |r| {
            let hash: Option<Vec<u8>> = r.get(4)?;
            Ok(MemoryYear {
                year: r.get::<_, String>(0)?.parse().unwrap_or(0),
                count: r.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32,
                cover: r.get(3)?,
                cover_v: version(hash.as_deref(), r.get(5)?, r.get(6)?),
            })
        })
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| e.to_string())?;
    Ok(Some(Memories { years }))
}

/// `GET map/points`: the photos with a location the user reads, newest first.
pub fn map_points(c: &Connection, user: &str) -> Result<rynas_api_types::photos::MapPoints, String> {
    let sql = format!(
        "SELECT a.id, a.hash_b3, a.thumb_rev, a.lat, a.lon, a.turn
         {ROWS}
         WHERE r.user IS NOT NULL AND a.lat IS NOT NULL AND a.lon IS NOT NULL AND (a.lat != 0 OR a.lon != 0)
           AND (a.stack_id IS NULL OR a.stack_id = a.id) AND COALESCE(k.archived, 0) = 0
         ORDER BY a.taken_at_utc DESC, a.id DESC"
    );
    let mut st = c.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = st.query(params![user, Option::<&str>::None]).map_err(|e| e.to_string())?;
    let mut out = rynas_api_types::photos::MapPoints::default();
    let round = |x: f64| (x * 1e5).round() / 1e5;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let hash: Option<Vec<u8>> = r.get(1).map_err(|e| e.to_string())?;
        let (lat, lon): (f64, f64) = (r.get(3).map_err(|e| e.to_string())?, r.get(4).map_err(|e| e.to_string())?);
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            continue;
        }
        out.ids.push(r.get(0).map_err(|e| e.to_string())?);
        out.v.push(version(hash.as_deref(), r.get(2).map_err(|e| e.to_string())?, r.get(5).map_err(|e| e.to_string())?));
        out.lat.push(round(lat));
        out.lon.push(round(lon));
    }
    Ok(out)
}

/// `GET asset/{id}`: `None` when the user does not read it.
pub fn asset(c: &Connection, user: &str, id: i64) -> Result<Option<AssetInfo>, String> {
    let found = c
        .prepare_cached(
            "SELECT l.name, l.kind, a.rel_path, a.size, a.mime, a.kind, a.width, a.height, a.orientation,
                    a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60, a.taken_tz, a.taken_src, a.duration_ms,
                    a.camera_make, a.camera_model, a.lens, a.iso, a.fnum, a.exposure, a.focal, a.lat, a.lon,
                    a.preview_w, a.preview_h, a.hash_b3, a.thumb_rev, a.stack_id,
                    COALESCE(k.favorite, 0), COALESCE(k.archived, 0), COALESCE(a.motion_length, 0), a.turn
             FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             JOIN library l ON l.id = a.library_id
             LEFT JOIN mark k ON k.user = ?2 AND k.asset_id = COALESCE(a.stack_id, a.id)
             WHERE a.id = ?1",
        )
        .and_then(|mut st| {
            st.query_row(params![id, user], |r| {
                let (w, h, o): (Option<i64>, Option<i64>, Option<i64>) = (r.get(6)?, r.get(7)?, r.get(8)?);
                let turn = crate::thumb::quarter(r.get(30)?);
                // the size as shown: the file's orientation, then the turn
                let shown = |w: u32, h: u32| if turn % 2 == 1 { (h, w) } else { (w, h) };
                let up = match (w, h) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => {
                        let (w, h) = crate::thumb::upright(w as u32, h as u32, o.unwrap_or(1) as u8);
                        Some(shown(w, h))
                    }
                    _ => None,
                };
                let preview = match (r.get::<_, Option<i64>>(22)?, r.get::<_, Option<i64>>(23)?) {
                    (Some(w), Some(h)) => Some(shown(w as u32, h as u32)),
                    _ => None,
                };
                let kind: String = r.get(5)?;
                let lkind: String = r.get(1)?;
                let hash: Option<Vec<u8>> = r.get(24)?;
                let info = AssetInfo {
                    id,
                    library: r.get(0)?,
                    library_kind: if lkind == "shared" { LibraryKind::Shared } else { LibraryKind::Personal },
                    path: r.get(2)?,
                    size: r.get::<_, i64>(3)?.max(0) as u64,
                    mime: r.get(4)?,
                    video: kind == "video",
                    width: up.map(|u| u.0),
                    height: up.map(|u| u.1),
                    taken: r.get(9)?,
                    tz: r.get(10)?,
                    taken_src: r.get(11)?,
                    duration_ms: r.get::<_, Option<i64>>(12)?.map(|d| d.clamp(0, i64::from(u32::MAX)) as u32),
                    camera_make: r.get(13)?,
                    camera_model: r.get(14)?,
                    lens: r.get(15)?,
                    iso: r.get::<_, Option<i64>>(16)?.map(|v| v.clamp(0, i64::from(u32::MAX)) as u32),
                    fnum: r.get(17)?,
                    exposure: r.get(18)?,
                    focal: r.get(19)?,
                    lat: r.get(20)?,
                    lon: r.get(21)?,
                    stack: Vec::new(),
                    preview_w: preview.map(|p| p.0),
                    preview_h: preview.map(|p| p.1),
                    v: version(hash.as_deref(), r.get(25)?, i64::from(turn)),
                    turn,
                    favorite: r.get::<_, i64>(27)? != 0,
                    archived: r.get::<_, i64>(28)? != 0,
                    motion: r.get::<_, i64>(29)? > 0 || kind == "live",
                    ..Default::default()
                };
                Ok((info, r.get::<_, Option<i64>>(26)?))
            })
            .optional()
        })
        .map_err(|e| e.to_string())?;
    let Some((mut info, stack)) = found else { return Ok(None) };
    crate::edits::fill(c, user, id, stack, &mut info)?;
    info.place = crate::geo::name_of(c, id)?;
    if let Some(s) = stack {
        let mut st = c
            .prepare_cached("SELECT id, rel_path, kind, mime FROM asset WHERE stack_id = ?1 AND id != ?2 ORDER BY id = ?1 DESC, rel_path")
            .map_err(|e| e.to_string())?;
        info.stack = st
            .query_map(params![s, id], |r| Ok(StackMember { id: r.get(0)?, path: r.get(1)?, video: r.get::<_, String>(2)? == "video", mime: r.get(3)? }))
            .and_then(|it| it.collect::<Result<Vec<_>, _>>())
            .map_err(|e| e.to_string())?;
    }
    Ok(Some(info))
}

/// Where a live or motion photo's clip is, for a user who reads it: (library root, path
/// inside it, mime, the clip's offset and length inside that file (`None`: the whole file)).
#[allow(clippy::type_complexity)]
pub fn motion(c: &Connection, user: &str, id: i64) -> Result<Option<(String, String, Option<String>, Option<(u64, u64)>)>, String> {
    let inside: Option<(String, String, i64, i64)> = c
        .prepare_cached(
            "SELECT l.root, a.rel_path, a.motion_offset, a.motion_length FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             JOIN library l ON l.id = a.library_id
             WHERE a.id = ?1 AND l.root IS NOT NULL AND a.motion_length > 0",
        )
        .and_then(|mut st| st.query_row(params![id, user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional())
        .map_err(|e| e.to_string())?;
    if let Some((root, rel, off, len)) = inside {
        return Ok(Some((root, rel, Some("video/mp4".into()), Some((off.max(0) as u64, len.max(0) as u64)))));
    }
    // a live photo: the video of its stack
    c.prepare_cached(
        "SELECT l.root, v.rel_path, v.mime FROM asset a
         JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
         JOIN asset v ON v.stack_id = a.stack_id AND v.kind = 'video' AND v.library_id = a.library_id
         JOIN library l ON l.id = v.library_id
         WHERE a.id = ?1 AND a.stack_id IS NOT NULL AND l.root IS NOT NULL
         ORDER BY v.id LIMIT 1",
    )
    .and_then(|mut st| st.query_row(params![id, user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, None))).optional())
    .map_err(|e| e.to_string())
}

/// Where an original is: (library root, path inside it, mime), for a user who reads it.
pub fn original(c: &Connection, user: &str, id: i64) -> Result<Option<(String, String, Option<String>)>, String> {
    c.prepare_cached(
        "SELECT l.root, a.rel_path, a.mime FROM asset a
         JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
         JOIN library l ON l.id = a.library_id
         WHERE a.id = ?1 AND l.root IS NOT NULL",
    )
    .and_then(|mut st| st.query_row(params![id, user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional())
    .map_err(|e| e.to_string())
}

/// The byte range a `Range: bytes=a-b` header asks of `size` bytes (one range only, what
/// players send); `None` when it is not satisfiable or not understood.
pub fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (s, e) = spec.split_once('-')?;
    let (start, end) = match (s.trim(), e.trim()) {
        ("", "") => return None,
        ("", suffix) => (size.saturating_sub(suffix.parse().ok()?), size.checked_sub(1)?),
        (s, "") => (s.parse().ok()?, size.checked_sub(1)?),
        (s, e) => (s.parse().ok()?, e.parse::<u64>().ok()?.min(size.checked_sub(1)?)),
    };
    (start <= end && end < size).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_round_trip() {
        for d in [-800_000, -1, 0, 1, 59, 60, 10_957, 19_723, 20_000, 2_932_896] {
            let (y, m, dd) = civil(d);
            assert_eq!(days(y, m, dd), d, "{d}");
        }
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_723), (2024, 1, 1));
        assert_eq!(month_range("2024-02"), Some((days(2024, 2, 1) * 86_400, days(2024, 3, 1) * 86_400)));
        assert_eq!(month_range("2024-12").map(|r| r.1), Some(days(2025, 1, 1) * 86_400));
        for bad in ["2024-13", "2024-00", "24-01", "2024-1", "x", "2024-01-01"] {
            assert_eq!(month_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn ratios_and_ranges() {
        assert_eq!(ratio(Some(4000), Some(3000), Some(1)), 1333);
        assert_eq!(ratio(Some(4000), Some(3000), Some(6)), 750);
        assert_eq!(ratio(None, Some(3000), None), 1000);
        assert_eq!(parse_range("bytes=0-1", 10), Some((0, 1)));
        assert_eq!(parse_range("bytes=5-", 10), Some((5, 9)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=8-100", 10), Some((8, 9)));
        assert_eq!(parse_range("bytes=10-", 10), None);
        assert_eq!(parse_range("bytes=0-1,3-4", 10), None);
    }

    fn db() -> Connection {
        let c = crate::db::open(std::path::Path::new(":memory:")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:bob', 'personal', 'bob', '/r/bob'), (2, 'shared:Foto', 'shared', 'Foto', '/r/foto');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'bob', 1), (2, 'bob', 0), (2, 'ann', 0);",
        )
        .unwrap();
        c
    }

    #[allow(clippy::too_many_arguments)]
    fn add(c: &Connection, id: i64, lib: i64, at: i64, tz: Option<i64>, wh: (i64, i64), stack: Option<i64>, kind: &str) {
        c.execute(
            "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, width, height, orientation, taken_at_utc, taken_tz, stack_id)
             VALUES (?1, ?2, ?3, 1, ?1, 10, 0, ?4, ?5, ?6, 1, ?7, ?8, ?9)",
            params![id, lib, format!("p/{id}.jpg"), kind, wh.0, wh.1, at, tz, stack],
        )
        .unwrap();
    }

    #[test]
    fn months_days_spaces_and_stacks() {
        let c = db();
        let d = |y, m, dd, h: i64| days(y, m, dd) * 86_400 + h * 3600;
        // 31 Jan 23:30 UTC, taken at UTC+1: 1 February local
        add(&c, 1, 1, d(2024, 1, 31, 23) + 1800, Some(60), (4000, 3000), None, "photo");
        add(&c, 2, 1, d(2024, 1, 10, 12), None, (3000, 4000), None, "video");
        // a RAW+JPEG stack: one item, stack size 2
        add(&c, 3, 2, d(2024, 1, 10, 9), None, (4000, 3000), Some(3), "photo");
        add(&c, 4, 2, d(2024, 1, 10, 9), None, (4000, 3000), Some(3), "photo");
        // not read yet: left out
        c.execute("INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind) VALUES (5, 1, 'n.jpg', 1, 5, 1, 0, 'photo')", []).unwrap();
        let t = timeline(&c, "bob", Space::All, View::Timeline).unwrap();
        let ms: Vec<_> = t.buckets.iter().map(|b| (b.m.as_str(), b.n, b.days.clone())).collect();
        assert_eq!(ms, vec![("2024-02", 1, vec![[1, 1, 1333]]), ("2024-01", 2, vec![[10, 2, 750 + 1333]])]);
        let mine = timeline(&c, "bob", Space::Mine, View::Timeline).unwrap();
        assert_eq!(mine.buckets.iter().map(|b| b.n).sum::<u32>(), 2);
        let ann = timeline(&c, "ann", Space::All, View::Timeline).unwrap();
        assert_eq!(ann.buckets.len(), 1);
        assert!(timeline(&c, "eve", Space::All, View::Timeline).unwrap().buckets.is_empty());

        let m = month(&c, "bob", Space::All, View::Timeline, "2024-01").unwrap().unwrap().0;
        assert_eq!(m.id, vec![2, 3]);
        assert_eq!(m.f, vec![flag::VIDEO, 0]);
        assert_eq!(m.sk, vec![1, 2]);
        assert_eq!(m.r, vec![750, 1333]);
        let feb = month(&c, "bob", Space::All, View::Timeline, "2024-02").unwrap().unwrap().0;
        assert_eq!((feb.id.clone(), feb.t[0]), (vec![1], d(2024, 2, 1, 0) + 1800));
        assert!(month(&c, "bob", Space::All, View::Timeline, "2024-13").unwrap().is_none());

        // a change in the month changes its version, not the other month's
        let before = t.buckets.clone();
        c.execute("UPDATE asset SET width = 1000 WHERE id = 2", []).unwrap();
        let after = timeline(&c, "bob", Space::All, View::Timeline).unwrap().buckets;
        assert_eq!(before[0].v, after[0].v);
        assert_ne!(before[1].v, after[1].v);
        // a month has the version the list gives it, whatever its rows hold
        c.execute("UPDATE asset SET hash_b3 = randomblob(32), thumb_rev = 3, turn = 1 WHERE id <> 2", []).unwrap();
        for user in ["ann", "bob"] {
            for b in timeline(&c, user, Space::All, View::Timeline).unwrap().buckets {
                assert_eq!(month(&c, user, Space::All, View::Timeline, &b.m).unwrap().unwrap().1, b.v, "{user} {}", b.m);
            }
        }

        let a = asset(&c, "bob", 3).unwrap().unwrap();
        assert_eq!((a.library.as_str(), a.library_kind, a.stack.iter().map(|s| s.id).collect::<Vec<_>>()), ("Foto", LibraryKind::Shared, vec![4]));
        assert!(asset(&c, "ann", 1).unwrap().is_none());
        assert_eq!(original(&c, "bob", 1).unwrap().map(|o| o.1), Some("p/1.jpg".to_string()));
    }
}
