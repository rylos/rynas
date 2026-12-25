//! Stacks (D-PH-STACK), computed per folder after the metadata stage:
//!
//! - **RAW+JPEG**: a photo and a RAW with the same base name (`DSC_1.JPG`, `DSC_1.NEF`), the
//!   photo first (`stack_kind = 'raw'`);
//! - **live photo**: a photo and a video with the same base name (`IMG_1.HEIC`, `IMG_1.MOV`)
//!   taken within a day, the photo first and of kind `live`, the video only reached through it
//!   (`'live'`); pairing by Apple's content identifier comes with the maker notes;
//! - **edit**: an Apple edit and its original (`IMG_E1234`, `IMG_1234`), the edit first;
//!   Pixel variants (`PXL_….RAW-01.ORIGINAL.dng`) join their photo by base name;
//! - **burst**: photos of one burst named as such (`…_BURST<id>…`, the `COVER` one first;
//!   `YYYYMMDD_HHMMSS_NNN`), the first one on top (`'burst'`). A burst takes in the RAW and live
//!   stacks of its photos. Numbers in sequence and close times alone never make a stack.
//!
//! `stack_id` is the id of the stack's first asset (itself included); the timeline shows an
//! asset only when `stack_id` is NULL or its own id. Stacks are recomputed from scratch for
//! the whole library when `library.stacks_dirty` is set.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::scan::Media;

/// An asset as the grouping sees it.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub rel: String,
    pub taken: i64,
}

/// What an asset becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assign {
    pub id: i64,
    pub kind: &'static str,
    pub stack_id: Option<i64>,
    pub stack_kind: Option<&'static str>,
}

/// The files of one folder with one base name.
struct Unit {
    /// Indexes in the items, the first one on top.
    members: Vec<usize>,
    /// The unit has a photo (or RAW) and a video.
    live: bool,
    /// The unit is a stack of its own (RAW+JPEG, live, an edit and its original).
    stacked: bool,
    /// Its `stack_kind`: `raw`, `live` or `edit`.
    kind: Option<&'static str>,
    image: bool,
    stem: String,
}

fn split(rel: &str) -> (&str, &str) {
    match rel.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", rel),
    }
}

/// The base name that pairs files: lower case without the extension; an Apple edit
/// (`IMG_E1234`) joins its original (`IMG_1234`); a Pixel variant (`PXL_….RAW-01.ORIGINAL.dng`,
/// `PXL_….PORTRAIT-01.COVER.jpg`) joins its photo.
fn stem(name: &str) -> String {
    let mut s = name.rsplit_once('.').map_or(name, |(s, _)| s).to_lowercase();
    if s.starts_with("pxl_")
        && let Some(i) = s.find('.')
    {
        s.truncate(i);
    }
    if let Some(n) = s.strip_prefix("img_e")
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        s = format!("img_{n}");
    }
    s
}

/// An Apple edit (`IMG_E1234.HEIC`), kept next to its original by the phone's export.
fn apple_edit(name: &str) -> bool {
    let s = name.rsplit_once('.').map_or(name, |(s, _)| s);
    s.len() > 5 && s[..5].eq_ignore_ascii_case("img_e") && s[5..].bytes().all(|b| b.is_ascii_digit())
}

/// A photo and a video pair as a live photo only when taken within a day of each other (the
/// video's date is UTC, the photo's may be a wall clock): two unrelated files sharing a
/// camera counter (`IMG_0001` from two years) stay apart.
const LIVE_GAP_S: i64 = 86_400;

/// The burst id of a phone's burst name: the digits after `_burst`.
fn burst_id(stem: &str) -> Option<&str> {
    let at = stem.find("_burst")? + "_burst".len();
    let n = stem[at..].bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| &stem[at..at + n])
}

/// `YYYYMMDD_HHMMSS_NNN`: the second it belongs to.
fn numbered_second(stem: &str) -> Option<&str> {
    let b = stem.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    (b.len() == 19 && digits(0..8) && b[8] == b'_' && digits(9..15) && b[15] == b'_' && digits(16..19)).then(|| &stem[..15])
}


/// The stacks of `items` (one library): one [`Assign`] per item.
pub fn group(items: &[Item]) -> Vec<Assign> {
    let media: Vec<Media> = items.iter().map(|i| crate::scan::media(split(&i.rel).1).unwrap_or(Media::Photo)).collect();
    // folder -> base name -> items
    let mut by_dir: BTreeMap<&str, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
    for (i, it) in items.iter().enumerate() {
        let (dir, name) = split(&it.rel);
        by_dir.entry(dir).or_default().entry(stem(name)).or_default().push(i);
    }
    let mut out: Vec<Assign> =
        items.iter().zip(&media).map(|(it, m)| Assign { id: it.id, kind: m.kind(), stack_id: None, stack_kind: None }).collect();
    for (_, stems) in by_dir {
        let mut units = Vec::new();
        for (stem, mut idx) in stems {
            idx.sort_by(|a, b| items[*a].rel.cmp(&items[*b].rel));
            let of = |m: Media| idx.iter().copied().filter(|i| media[*i] == m).collect::<Vec<_>>();
            let (photos, raws, videos) = (of(Media::Photo), of(Media::Raw), of(Media::Video));
            let image = !photos.is_empty() || !raws.is_empty();
            let near = |a: usize, b: usize| (items[a].taken - items[b].taken).abs() <= LIVE_GAP_S;
            let live = image && photos.first().or(raws.first()).is_some_and(|&p| videos.iter().any(|&v| near(p, v)));
            // a video too far from the photo is a clip of its own, out of the photo's unit
            let videos: Vec<usize> = if image && !live { Vec::new() } else { videos };
            // an Apple edit and its original: the edit on top
            let mut photos = photos;
            let is_edit = |i: usize| apple_edit(split(&items[i].rel).1);
            let edited = photos.len() >= 2 && photos.iter().any(|&i| is_edit(i));
            if edited {
                photos.sort_by_key(|&i| !is_edit(i));
            }
            let raw = !photos.is_empty() && !raws.is_empty();
            let kind = if live { Some("live") } else if raw { Some("raw") } else if edited { Some("edit") } else { None };
            let members: Vec<usize> = photos.into_iter().chain(raws).chain(videos).collect();
            units.push(Unit { members, live, stacked: kind.is_some(), kind, image, stem });
        }
        for u in &units {
            let top = u.members[0];
            if u.live {
                out[top].kind = "live";
            }
            if u.stacked {
                for &m in &u.members {
                    out[m].stack_id = Some(items[top].id);
                    out[m].stack_kind = u.kind;
                }
            }
        }
        for burst in bursts(&units) {
            let top = items[units[burst[0]].members[0]].id;
            for &u in &burst {
                for &m in &units[u].members {
                    out[m].stack_id = Some(top);
                    out[m].stack_kind = Some("burst");
                }
            }
        }
    }
    out
}

/// The bursts among the units of one folder: lists of unit indexes, the top one first.
fn bursts(units: &[Unit]) -> Vec<Vec<usize>> {
    let mut named: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, u) in units.iter().enumerate().filter(|(_, u)| u.image) {
        if let Some(id) = burst_id(&u.stem) {
            named.entry(format!("b{id}")).or_default().push(i);
        } else if let Some(s) = numbered_second(&u.stem) {
            named.entry(format!("s{s}")).or_default().push(i);
        }
    }
    let mut out: Vec<Vec<usize>> = Vec::new();
    for (_, mut g) in named {
        if g.len() < 2 {
            continue;
        }
        // the cover first, then by name
        g.sort_by_key(|u| (!units[*u].stem.contains("cover"), units[*u].stem.clone()));
        out.push(g);
    }
    // No stack from numbers in sequence and close times alone: separate shots of one moment
    // are not a burst (the optional "sequence" and "time & place" stacks of other libraries
    // are off by default for that reason). The camera's burst id (Apple `BurstUUID`) comes
    // with the maker notes later.
    out
}

/// Recomputes the stacks of `library` and clears its `stacks_dirty`.
pub fn recompute(c: &mut Connection, library: i64) -> Result<usize, String> {
    let tx = c.transaction().map_err(|e| e.to_string())?;
    let items: Vec<Item> = {
        let mut st = tx
            .prepare(
                "SELECT id, rel_path, COALESCE(taken_at_utc, mtime) FROM asset WHERE library_id = ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![library], |r| {
                Ok(Item { id: r.get(0)?, rel: r.get(1)?, taken: r.get(2)? })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    let mut changed = 0;
    {
        let mut st = tx
            .prepare(
                "UPDATE asset SET kind = ?2, stack_id = ?3, stack_kind = ?4
                 WHERE id = ?1 AND (kind IS NOT ?2 OR stack_id IS NOT ?3 OR stack_kind IS NOT ?4)",
            )
            .map_err(|e| e.to_string())?;
        for a in group(&items) {
            changed += st.execute(params![a.id, a.kind, a.stack_id, a.stack_kind]).map_err(|e| e.to_string())?;
        }
    }
    hand_to_tops(&tx, "library_id = ?1", library).map_err(|e| e.to_string())?;
    tx.execute("UPDATE library SET stacks_dirty = 0 WHERE id = ?1", params![library]).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(changed)
}

/// The users' marks, the albums, the rating and the description sit on a stack's top
/// (crate::marks, crate::albums, crate::edits): a member that had them before it joined the
/// stack (or before another file became its top) hands them to the top, which would otherwise
/// leave its albums and lose its favorites the day its JPEG arrives. `members`: which ones, a
/// condition on `asset` with `param` as `?1`.
fn hand_to_tops(c: &Connection, members: &str, param: i64) -> rusqlite::Result<()> {
    let members = format!("SELECT id FROM asset WHERE {members} AND stack_id IS NOT NULL AND stack_id <> id");
    c.execute(
        &format!(
            "INSERT INTO mark (user, asset_id, favorite, archived)
                 SELECT k.user, a.stack_id, MAX(k.favorite), MAX(k.archived) FROM mark k JOIN asset a ON a.id = k.asset_id
                 WHERE k.asset_id IN ({members})
                 GROUP BY k.user, a.stack_id
             ON CONFLICT (user, asset_id) DO UPDATE SET favorite = MAX(favorite, excluded.favorite), archived = MAX(archived, excluded.archived)"
        ),
        params![param],
    )?;
    c.execute(&format!("DELETE FROM mark WHERE asset_id IN ({members})"), params![param])?;
    c.execute(
        &format!(
            "INSERT OR IGNORE INTO album_asset (album_id, asset_id, added, added_by)
                 SELECT x.album_id, a.stack_id, x.added, x.added_by FROM album_asset x JOIN asset a ON a.id = x.asset_id
                 WHERE x.asset_id IN ({members})"
        ),
        params![param],
    )?;
    c.execute(&format!("DELETE FROM album_asset WHERE asset_id IN ({members})"), params![param])?;
    c.execute(&format!("UPDATE album SET cover = (SELECT stack_id FROM asset WHERE asset.id = album.cover) WHERE cover IN ({members})"), params![param])?;
    c.execute(
        &format!(
            "INSERT INTO asset_edit (asset_id, rating, description, by_user, updated)
                 SELECT a.stack_id, e.rating, e.description, e.by_user, e.updated FROM asset_edit e JOIN asset a ON a.id = e.asset_id
                 WHERE e.asset_id IN ({members}) AND (e.rating IS NOT NULL OR e.description IS NOT NULL)
             ON CONFLICT (asset_id) DO UPDATE SET rating = COALESCE(rating, excluded.rating), description = COALESCE(description, excluded.description)"
        ),
        params![param],
    )?;
    // their date and place stay: every member has its own
    c.execute(
        &format!("UPDATE asset_edit SET rating = NULL, description = NULL WHERE (rating IS NOT NULL OR description IS NOT NULL) AND asset_id IN ({members})"),
        params![param],
    )?;
    Ok(())
}

/// Before the row of asset `id` goes, its file being gone: when it is the top of a stack, what
/// sits on it (see [`hand_to_tops`]) goes to another member, which the others follow until
/// [`recompute`] finds the new top. When the whole stack is gone it passes from one to the next
/// and goes with the last.
pub(crate) fn pass_on(c: &Connection, id: i64) -> rusqlite::Result<()> {
    // a picture rather than a live photo's clip
    let next: Option<i64> = c
        .prepare_cached("SELECT id FROM asset WHERE stack_id = ?1 AND id <> ?1 ORDER BY kind = 'video', id LIMIT 1")?
        .query_row(params![id], |r| r.get(0))
        .optional()?;
    let Some(next) = next else { return Ok(()) };
    c.prepare_cached("UPDATE asset SET stack_id = ?2 WHERE stack_id = ?1")?.execute(params![id, next])?;
    hand_to_tops(c, "id = ?1", id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, rel: &str, taken: i64, _camera: Option<&str>) -> Item {
        Item { id, rel: rel.into(), taken }
    }

    fn of(out: &[Assign], id: i64) -> (&'static str, Option<i64>, Option<&'static str>) {
        let a = out.iter().find(|a| a.id == id).unwrap();
        (a.kind, a.stack_id, a.stack_kind)
    }

    #[test]
    fn raw_live_and_singles() {
        let items = vec![
            item(1, "a/DSC_1.NEF", 0, None),
            item(2, "a/DSC_1.JPG", 0, None),
            item(3, "a/IMG_7.MOV", 0, None),
            item(4, "a/IMG_7.HEIC", 0, None),
            item(5, "a/IMG_8.JPG", 100, None),
            item(6, "b/IMG_7.JPG", 0, None),
            item(7, "a/clip.mp4", 0, None),
            item(8, "a/same.jpg", 0, None),
            item(9, "a/SAME.JPG", 0, None),
        ];
        let out = group(&items);
        assert_eq!(of(&out, 2), ("photo", Some(2), Some("raw")), "the JPEG on top");
        assert_eq!(of(&out, 1), ("photo", Some(2), Some("raw")));
        assert_eq!(of(&out, 4), ("live", Some(4), Some("live")), "the photo on top, kind live");
        assert_eq!(of(&out, 3), ("video", Some(4), Some("live")));
        assert_eq!(of(&out, 5), ("photo", None, None));
        assert_eq!(of(&out, 6), ("photo", None, None), "another folder");
        assert_eq!(of(&out, 7), ("video", None, None));
        // two photos with one name in two cases: not a stack
        assert_eq!(of(&out, 8), ("photo", None, None));
        assert_eq!(of(&out, 9), ("photo", None, None));
    }

    #[test]
    fn edits_variants_and_far_videos() {
        let items = vec![
            // an Apple edit joins its original
            item(1, "a/IMG_1234.HEIC", 0, None),
            item(2, "a/IMG_E1234.HEIC", 0, None),
            // a Pixel RAW and portrait variant join the photo
            item(3, "a/PXL_20240102_123456789.jpg", 0, None),
            item(4, "a/PXL_20240102_123456789.RAW-02.ORIGINAL.dng", 0, None),
            // a camera counter reused two years later: no live photo
            item(5, "a/IMG_0001.JPG", 0, None),
            item(6, "a/IMG_0001.MOV", 2 * 365 * 86_400, None),
            // a clip alone
            item(7, "a/clip.mp4", 0, None),
        ];
        let out = group(&items);
        // the edit on top
        assert_eq!((of(&out, 1).1, of(&out, 2).1, of(&out, 2).2), (Some(2), Some(2), Some("edit")));
        assert_eq!((of(&out, 3).1, of(&out, 4).1), (Some(3), Some(3)));
        assert_eq!(of(&out, 5), ("photo", None, None));
        assert_eq!(of(&out, 6), ("video", None, None));
        assert_eq!(of(&out, 7), ("video", None, None));
    }

    #[test]
    fn bursts() {
        let cam = Some("Canon EOS R6");
        let items = vec![
            // a phone's burst, the cover on top
            item(1, "p/00001IMG_00001_BURST20240102123456789.jpg", 10, None),
            item(2, "p/00000IMG_00000_BURST20240102123456789_COVER.jpg", 10, None),
            item(3, "p/00002IMG_00002_BURST20240102123456789.jpg", 10, None),
            // numbered in one second
            item(4, "p/20240102_123456_001.jpg", 20, None),
            item(5, "p/20240102_123456_002.jpg", 20, None),
            // a camera sequence within a second: separate shots, no stack
            item(6, "c/IMG_0100.JPG", 1000, cam),
            item(7, "c/IMG_0101.JPG", 1000, cam),
        ];
        let out = group(&items);
        for id in [1, 2, 3] {
            assert_eq!(of(&out, id).1, Some(2), "{id}");
            assert_eq!(of(&out, id).2, Some("burst"));
        }
        assert_eq!((of(&out, 4).1, of(&out, 5).1), (Some(4), Some(4)));
        for id in [6, 7] {
            assert_eq!(of(&out, id), ("photo", None, None), "{id}");
        }
    }

    #[test]
    fn recompute_writes_and_clears_dirty() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::db::open(&d.path().join("index.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/p").unwrap() as i64;
        for (i, (rel, kind)) in [("IMG_1.HEIC", "photo"), ("IMG_1.MOV", "video"), ("IMG_2.JPG", "photo")].iter().enumerate() {
            c.execute(
                "INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, ?2, 1, ?3, 1, 1, ?4)",
                params![lib, rel, i as i64, kind],
            )
            .unwrap();
        }
        c.execute("UPDATE library SET stacks_dirty = 1", []).unwrap();
        assert_eq!(recompute(&mut c, lib).unwrap(), 2);
        let (kind, stack): (String, i64) =
            c.query_row("SELECT kind, stack_id FROM asset WHERE rel_path = 'IMG_1.HEIC'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let heic: i64 = c.query_row("SELECT id FROM asset WHERE rel_path = 'IMG_1.HEIC'", [], |r| r.get(0)).unwrap();
        assert_eq!((kind.as_str(), stack), ("live", heic));
        let dirty: i64 = c.query_row("SELECT stacks_dirty FROM library", [], |r| r.get(0)).unwrap();
        assert_eq!(dirty, 0);
        // nothing changes the second time
        assert_eq!(recompute(&mut c, lib).unwrap(), 0);
    }

    #[test]
    fn marks_follow_the_stack_top() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::db::open(&d.path().join("index.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/p").unwrap() as i64;
        c.execute("INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, 'DSC_1.NEF', 1, 1, 1, 1, 'photo')", params![lib]).unwrap();
        let raw = c.last_insert_rowid();
        crate::marks::mark(&c, "alice", &rynas_api_types::photos::MarkRequest { ids: vec![raw], favorite: Some(true), archived: Some(true) }).unwrap();
        // its JPEG arrives later: a stack whose top may be the new file
        c.execute("INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind) VALUES (?1, 'DSC_1.JPG', 1, 2, 1, 1, 'photo')", params![lib]).unwrap();
        recompute(&mut c, lib).unwrap();
        let top: i64 = c.query_row("SELECT stack_id FROM asset WHERE id = ?1", params![raw], |r| r.get(0)).unwrap();
        let marks: Vec<(i64, i64, i64)> =
            c.prepare("SELECT asset_id, favorite, archived FROM mark").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(marks, vec![(top, 1, 1)], "the marks moved to the top, once");
    }

    #[test]
    fn albums_covers_and_ratings_follow_the_stack_top() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::db::open(&d.path().join("index.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/p").unwrap() as i64;
        let add = |c: &Connection, rel: &str, ino: i64| {
            c.execute(
                "INSERT INTO asset (library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc) VALUES (?1, ?2, 1, ?3, 1, 1, 'photo', 100)",
                params![lib, rel, ino],
            )
            .unwrap();
            c.last_insert_rowid()
        };
        let raw = add(&c, "DSC_1.NEF", 1);
        c.execute_batch(&format!(
            "INSERT INTO album (id, owner, name, kind, cover, created, updated) VALUES (3, 'alice', 'Mare', 'manual', {raw}, 0, 0);
             INSERT INTO album_asset (album_id, asset_id, added, added_by) VALUES (3, {raw}, 7, 'alice');
             INSERT INTO asset_edit (asset_id, rating, description, taken_utc, by_user, updated) VALUES ({raw}, 4, 'Alba', 100, 'alice', 0);"
        ))
        .unwrap();
        // its JPEG arrives later and is the top now
        let jpg = add(&c, "DSC_1.JPG", 2);
        recompute(&mut c, lib).unwrap();
        let a = crate::albums::get(&c, "alice", 3).unwrap().unwrap();
        assert_eq!((a.items, a.cover), (1, Some(jpg)), "the album still shows the photo, with its cover");
        let edit = |c: &Connection, id: i64| -> (Option<i64>, Option<String>, Option<i64>) {
            c.query_row("SELECT rating, description, taken_utc FROM asset_edit WHERE asset_id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
        };
        assert_eq!(edit(&c, jpg), (Some(4), Some("Alba".into()), None));
        assert_eq!(edit(&c, raw), (None, None, Some(100)), "the member keeps its own date");
        // what the top says already wins over a member's
        c.execute("UPDATE asset_edit SET rating = 2 WHERE asset_id = ?1", params![raw]).unwrap();
        recompute(&mut c, lib).unwrap();
        assert_eq!(edit(&c, jpg).0, Some(4));
    }
}
