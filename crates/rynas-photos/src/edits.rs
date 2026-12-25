//! Edits (M3, D-PH-META): rating, description, date taken and place, kept in the index and
//! shared by everyone who reads the library; only who may write the library changes them. A
//! stack is one photo: its rating and description sit on its top, its date and place on every
//! member (so it stays together). The files are never touched here; the edited date and place
//! survive a new reading of the metadata (a trigger of schema 13 puts them back), and Reset
//! drops the edits and reads the files again. A turn (quarter turns clockwise) is kept on the
//! asset itself (`asset.turn`, every picture of a stack): the renditions, sizes and faces are
//! served turned; Reset puts it back upright.

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{AssetEdit, AssetInfo, DESCRIPTION_MAX, EditResult, MAX_IDS};

/// Why an edit is refused (400), with the field.
#[derive(Debug, PartialEq, Eq)]
pub struct Bad(pub &'static str, pub String);

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Largest time a date may be moved by: a century.
const MAX_SHIFT_MINUTES: i64 = 100 * 366 * 24 * 60;
/// Dates accepted: from 1826 (the oldest photograph) to 2200, local time.
const DATE_MIN: i64 = -4_544_000_000;
const DATE_MAX: i64 = 7_258_118_400;

/// Checks what a request asks before anything is written.
pub fn check(req: &AssetEdit) -> Result<(), Bad> {
    if req.ids.is_empty() || req.ids.len() > MAX_IDS {
        return Err(Bad("ids", format!("from 1 to {MAX_IDS} items at once")));
    }
    if req.rating.is_some_and(|r| r > 5) {
        return Err(Bad("rating", "0 to 5".into()));
    }
    if let Some(d) = &req.description
        && (d.chars().count() > DESCRIPTION_MAX || d.chars().any(|c| c.is_control() && c != '\n'))
    {
        return Err(Bad("description", format!("at most {DESCRIPTION_MAX} characters")));
    }
    if let Some(t) = req.taken {
        if !(DATE_MIN..=DATE_MAX).contains(&t.local) {
            return Err(Bad("taken", "a date between 1826 and 2200".into()));
        }
        if t.tz.is_some_and(|z| !(-14 * 60..=14 * 60).contains(&z)) {
            return Err(Bad("taken", "an offset from UTC between -14:00 and +14:00".into()));
        }
    }
    if req.shift_minutes.is_some_and(|s| s.abs() > MAX_SHIFT_MINUTES) {
        return Err(Bad("shift_minutes", "at most a century".into()));
    }
    if let Some(p) = req.place {
        match (p.lat, p.lon) {
            (None, None) => {}
            (Some(la), Some(lo)) if (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo) => {}
            _ => return Err(Bad("place", "a latitude from -90 to 90 and a longitude from -180 to 180, or neither".into())),
        }
    }
    if req.taken.is_some() && req.shift_minutes.is_some() {
        return Err(Bad("taken", "a date or a shift, not both".into()));
    }
    Ok(())
}

/// The stack tops of `ids` the user reads, each with whether they may write its library.
fn tops(c: &Connection, user: &str, ids: &[i64]) -> Result<Vec<(i64, bool)>, String> {
    let mut st = c
        .prepare_cached(
            "SELECT COALESCE(a.stack_id, a.id), r.write FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2
             WHERE a.id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &id in ids {
        if let Some((t, w)) = st.query_row(params![id, user], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))).optional().map_err(|e| e.to_string())?
            && seen.insert(t)
        {
            out.push((t, w));
        }
    }
    Ok(out)
}

/// `POST assets/edit`.
pub fn edit(c: &Connection, user: &str, req: &AssetEdit) -> Result<Result<EditResult, Bad>, String> {
    if let Err(b) = check(req) {
        return Ok(Err(b));
    }
    let all = tops(c, user, &req.ids)?;
    let read_only = all.iter().filter(|(_, w)| !w).count() as u32;
    let tops: Vec<i64> = all.into_iter().filter(|(_, w)| *w).map(|(t, _)| t).collect();
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let at = now();
    let e = |x: rusqlite::Error| x.to_string();
    {
        let mut ensure = tx.prepare_cached("INSERT OR IGNORE INTO asset_edit (asset_id, by_user, updated) VALUES (?1, ?2, ?3)").map_err(e)?;
        let mut touch = tx.prepare_cached("UPDATE asset_edit SET by_user = ?2, updated = ?3 WHERE asset_id = ?1").map_err(e)?;
        let mut members = tx.prepare_cached("SELECT id, taken_at_utc FROM asset WHERE id = ?1 OR stack_id = ?1").map_err(e)?;
        let mut drop_edits = tx.prepare_cached("DELETE FROM asset_edit WHERE asset_id = ?1").map_err(e)?;
        let mut unturn = tx.prepare_cached("UPDATE asset SET turn = 0 WHERE id = ?1 AND turn != 0").map_err(e)?;
        let mut turn = tx
            .prepare_cached("UPDATE asset SET turn = (turn + ?2) % 4 WHERE (id = ?1 OR stack_id = ?1) AND kind != 'video'")
            .map_err(e)?;
        let mut reread = tx
            .prepare_cached(
                "INSERT INTO job (kind, asset_id) VALUES ('meta', ?1)
                 ON CONFLICT (asset_id, kind) DO UPDATE SET state = 'queued', attempts = 0, not_before = 0",
            )
            .map_err(e)?;
        for &t in &tops {
            let ms: Vec<(i64, Option<i64>)> = members.query_map(params![t], |r| Ok((r.get(0)?, r.get(1)?))).and_then(|it| it.collect()).map_err(e)?;
            if req.reset {
                for (m, _) in &ms {
                    drop_edits.execute(params![m]).map_err(e)?;
                    reread.execute(params![m]).map_err(e)?;
                    unturn.execute(params![m]).map_err(e)?;
                }
                continue;
            }
            // every picture of the stack, as they show the same scene; videos are not turned
            if let Some(q) = req.turn.map(|d| crate::thumb::quarter(i64::from(d))).filter(|q| *q != 0) {
                turn.execute(params![t, q]).map_err(e)?;
            }
            if req.rating.is_some() || req.description.is_some() {
                ensure.execute(params![t, user, at]).map_err(e)?;
                touch.execute(params![t, user, at]).map_err(e)?;
                // 0 and "" are kept: they hide what the file's XMP says
                if let Some(r) = req.rating {
                    tx.execute("UPDATE asset_edit SET rating = ?2 WHERE asset_id = ?1", params![t, r]).map_err(e)?;
                }
                if let Some(d) = &req.description {
                    tx.execute("UPDATE asset_edit SET description = ?2 WHERE asset_id = ?1", params![t, d.trim()]).map_err(e)?;
                }
            }
            for (m, utc) in &ms {
                let new_utc = match (req.taken, req.shift_minutes) {
                    (Some(tk), _) => Some((tk.local - i64::from(tk.tz.unwrap_or(0)) * 60, tk.tz)),
                    (None, Some(s)) => utc.map(|u| (u + s * 60, None)),
                    _ => None,
                };
                if new_utc.is_none() && req.place.is_none() {
                    continue;
                }
                ensure.execute(params![m, user, at]).map_err(e)?;
                touch.execute(params![m, user, at]).map_err(e)?;
                if let Some((u, tz)) = new_utc {
                    if req.taken.is_some() {
                        tx.execute("UPDATE asset_edit SET taken_utc = ?2, taken_tz = ?3 WHERE asset_id = ?1", params![m, u, tz]).map_err(e)?;
                    } else {
                        // a shift keeps the zone the photo had
                        tx.execute(
                            "UPDATE asset_edit SET taken_utc = ?2, taken_tz = (SELECT taken_tz FROM asset WHERE id = ?1) WHERE asset_id = ?1",
                            params![m, u],
                        )
                        .map_err(e)?;
                    }
                }
                if let Some(p) = req.place {
                    tx.execute("UPDATE asset_edit SET place = 1, lat = ?2, lon = ?3 WHERE asset_id = ?1", params![m, p.lat, p.lon]).map_err(e)?;
                }
                // the trigger copies the edited date and place into the asset
                tx.execute("UPDATE asset SET taken_src = taken_src WHERE id = ?1", params![m]).map_err(e)?;
                if req.place.is_some() {
                    crate::geo::set_place(&tx, *m)?;
                }
            }
        }
        // rows left with nothing in them
        tx.execute(
            "DELETE FROM asset_edit WHERE rating IS NULL AND description IS NULL AND taken_utc IS NULL AND place = 0",
            [],
        )
        .map_err(e)?;
    }
    tx.commit().map_err(e)?;
    Ok(Ok(EditResult { edited: tops.len() as u32, read_only }))
}

/// `GET asset/{id}/xmp`: the sidecar of photo `id` to write next to it: the editor's sidecar it
/// already has, where only what the user edited in Photos is replaced, else `<name>.xmp` with
/// the photo's values as they are now. `None` when the user may not change the photo, or its
/// sidecar is not one Photos can write into.
pub fn sidecar(c: &Connection, user: &str, id: i64) -> Result<Option<rynas_api_types::photos::XmpSidecar>, String> {
    use crate::xmp;
    use std::os::fd::AsFd;
    // stars and description are the stack's (its top's edit), date and place the file's own
    let row = c
        .query_row(
            "SELECT a.rel_path, l.kind, l.name, l.root, COALESCE(t.rating, a.rating), COALESCE(t.description, a.description),
                    a.taken_at_utc, a.taken_tz, a.lat, a.lon,
                    t.rating IS NOT NULL, t.description IS NOT NULL, e.taken_utc IS NOT NULL, COALESCE(e.place, 0) = 1
             FROM asset a JOIN library l ON l.id = a.library_id
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 AND r.write = 1
             LEFT JOIN asset_edit e ON e.asset_id = a.id
             LEFT JOIN asset_edit t ON t.asset_id = COALESCE(a.stack_id, a.id)
             WHERE a.id = ?1",
            params![id, user],
            |r| {
                let tz: Option<i32> = r.get(7)?;
                let values = xmp::Values {
                    rating: r.get::<_, Option<i64>>(4)?.and_then(|v| u8::try_from(v).ok()),
                    description: r.get(5)?,
                    taken: r.get::<_, Option<i64>>(6)?.map(|t| (t, tz)),
                    gps: r.get::<_, Option<f64>>(8)?.zip(r.get::<_, Option<f64>>(9)?),
                };
                let edited: [bool; 4] = [r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?];
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, values, edited))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((rel, kind, library, Some(root), mut values, edited)) = row else { return Ok(None) };
    // the sidecar an editor wrote, read as the daemon reads the library
    let dir = crate::fsafe::open_root(std::path::Path::new(&root)).map_err(|e| e.to_string())?;
    let mut existing = None;
    for s in xmp::sidecars(&rel) {
        let f = match crate::fsafe::open_beneath(dir.as_fd(), &s) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // there, but not to be read: never written over
            Err(_) => return Ok(None),
        };
        let mut text = String::new();
        let read = std::io::Read::read_to_string(&mut std::io::Read::take(f, xmp::MAX_XMP as u64 + 1), &mut text);
        if read.is_err() || text.len() > xmp::MAX_XMP {
            return Ok(None);
        }
        existing = Some((s, text));
        break;
    }
    let (target, text, exists, ours) = match existing {
        Some((s, t)) if t.contains(xmp::TOOLKIT) => (s, xmp::write(None, &values), true, true),
        Some((s, t)) => {
            let [rating, description, taken, place] = edited;
            let mut props = Vec::new();
            if rating { props.push(xmp::RATING) } else { values.rating = None }
            if description { props.push(xmp::DESCRIPTION) } else { values.description = None }
            if taken { props.push(xmp::TAKEN) } else { values.taken = None }
            if place { props.push(xmp::PLACE) } else { values.gps = None }
            (s, xmp::merge(&t, &values, &props), true, false)
        }
        None => (format!("{rel}.xmp"), xmp::write(None, &values), false, false),
    };
    let Some(text) = text else { return Ok(None) };
    let (folder, name) = target.rsplit_once('/').map_or(("", target.as_str()), |(d, n)| (d, n));
    let base = if kind == "personal" { "/home/Photos".to_string() } else { format!("/{library}") };
    let dir = if folder.is_empty() { base } else { format!("{base}/{folder}") };
    Ok(Some(rynas_api_types::photos::XmpSidecar { dir, name: name.to_string(), text, exists, ours }))
}

/// The edits part of an asset's details.
pub fn fill(c: &Connection, user: &str, id: i64, stack: Option<i64>, info: &mut AssetInfo) -> Result<(), String> {
    let top = stack.unwrap_or(id);
    // an edit, else what the file's XMP says
    let (rating, description): (Option<i64>, Option<String>) = c
        .query_row(
            "SELECT COALESCE(e.rating, a.rating), COALESCE(e.description, a.description)
             FROM asset a LEFT JOIN asset_edit e ON e.asset_id = a.id WHERE a.id = ?1",
            params![top],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or((None, None));
    info.rating = rating.unwrap_or(0).clamp(0, 5) as u8;
    info.description = description.filter(|d| !d.is_empty());
    info.edited = c
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM asset_edit WHERE asset_id = ?1 OR asset_id IN (SELECT id FROM asset WHERE stack_id = ?1))
                 OR EXISTS (SELECT 1 FROM asset WHERE (id = ?1 OR stack_id = ?1) AND turn != 0)",
            params![top],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    info.editable = c
        .query_row(
            "SELECT COALESCE((SELECT r.write FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.id = ?1), 0)",
            params![id, user],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())?
        != 0;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::photos::{PlaceEdit, TakenEdit};

    fn index() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        std::mem::forget(dir);
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'shared:Foto', 'shared', 'Foto', '/x');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1), (1, 'bob', 0);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc, taken_tz, lat, lon) VALUES
               (10, 1, 'a/IMG_1.jpg', 1, 10, 1, 1, 'photo', 1717200000, 120, 45.0, 9.0),
               (11, 1, 'a/IMG_2.jpg', 1, 11, 1, 1, 'photo', 1717300000, NULL, NULL, NULL),
               (12, 1, 'a/IMG_2.dng', 1, 12, 1, 1, 'photo', 1717300000, NULL, NULL, NULL);
             UPDATE asset SET stack_id = 11, stack_kind = 'raw' WHERE id IN (11, 12);",
        )
        .unwrap();
        c
    }

    fn req(ids: &[i64]) -> AssetEdit {
        AssetEdit { ids: ids.to_vec(), ..Default::default() }
    }

    fn info(c: &Connection, user: &str, id: i64) -> AssetInfo {
        crate::timeline::asset(c, user, id).unwrap().unwrap()
    }

    #[test]
    fn rating_and_description() {
        let c = index();
        let r = edit(&c, "ann", &AssetEdit { rating: Some(4), description: Some(" Al mare ".into()), ..req(&[12]) }).unwrap().unwrap();
        assert_eq!(r, EditResult { edited: 1, read_only: 0 });
        // on the top: the member asked opens the same
        let i = info(&c, "bob", 11);
        assert_eq!((i.rating, i.description.as_deref(), i.editable, i.edited), (4, Some("Al mare"), false, true));
        assert!(info(&c, "ann", 11).editable);
        // the description is searched
        let n = |q: &str| crate::timeline::timeline(&c, "ann", rynas_api_types::photos::Space::All, crate::timeline::Scope::Rows(crate::search::parse(q).unwrap().0)).unwrap().buckets.iter().map(|b| b.n).sum::<u32>();
        assert_eq!(n("mare"), 1);
        assert_eq!(n("rating:4"), 1);
        assert_eq!(n("rating:5"), 0);
        // bob reads but may not write
        assert_eq!(edit(&c, "bob", &AssetEdit { rating: Some(1), ..req(&[10]) }).unwrap().unwrap(), EditResult { edited: 0, read_only: 1 });
        edit(&c, "ann", &AssetEdit { rating: Some(0), description: Some(String::new()), ..req(&[11]) }).unwrap().unwrap();
        let i = info(&c, "ann", 11);
        // kept as edits: they hide what the file says
        assert_eq!((i.rating, i.description, i.edited), (0, None, true));
        assert_eq!(n("mare"), 0);
        // the file's own XMP shows while nothing is edited
        c.execute("UPDATE asset SET rating = 3, description = 'Spiaggia' WHERE id = 10", []).unwrap();
        let i = info(&c, "ann", 10);
        assert_eq!((i.rating, i.description.as_deref(), i.edited), (3, Some("Spiaggia"), false));
        assert_eq!(n("spiaggia"), 1);
        assert_eq!(n("rating:3"), 1);
        edit(&c, "ann", &AssetEdit { rating: Some(0), ..req(&[10]) }).unwrap().unwrap();
        assert_eq!(info(&c, "ann", 10).rating, 0);
        assert_eq!(n("rating:3"), 0);
    }

    #[test]
    fn an_editors_sidecar_keeps_what_was_not_edited() {
        let c = index();
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("a")).unwrap();
        c.execute("UPDATE library SET root = ?1", [d.path().to_str().unwrap()]).unwrap();
        edit(&c, "ann", &AssetEdit { rating: Some(4), ..req(&[10]) }).unwrap().unwrap();
        // no sidecar yet: every value of the photo
        let s = sidecar(&c, "ann", 10).unwrap().unwrap();
        assert_eq!((s.dir.as_str(), s.name.as_str(), s.exists, s.ours), ("/Foto/a", "IMG_1.jpg.xmp", false, false));
        assert!(s.text.contains("xmp:Rating=\"4\"") && s.text.contains("exif:GPSLatitude="));
        assert!(sidecar(&c, "bob", 10).unwrap().is_none(), "reads only");
        // an editor's, with its own date and place: only the stars change
        let p = d.path().join("a/IMG_1.xmp");
        let editor = "<x:xmpmeta><rdf:RDF><rdf:Description xmp:Rating=\"1\" exif:DateTimeOriginal=\"2001-02-03T04:05:06\" exif:GPSLatitude=\"1,2.0N\"/></rdf:RDF></x:xmpmeta>";
        std::fs::write(&p, editor).unwrap();
        let s = sidecar(&c, "ann", 10).unwrap().unwrap();
        assert_eq!((s.name.as_str(), s.exists, s.ours), ("IMG_1.xmp", true, false));
        assert!(s.text.contains("exif:DateTimeOriginal=\"2001-02-03T04:05:06\"") && s.text.contains("exif:GPSLatitude=\"1,2.0N\""), "{}", s.text);
        assert_eq!((s.text.matches("xmp:Rating=").count(), s.text.contains("xmp:Rating=\"4\"")), (1, true), "{}", s.text);
        // one that is not text is never written over
        std::fs::write(&p, [0xFF, 0xFE, 0x3C, 0x00]).unwrap();
        assert!(sidecar(&c, "ann", 10).unwrap().is_none());
    }

    #[test]
    fn date_and_place_survive_a_new_reading() {
        let c = index();
        let t = TakenEdit { local: 1_600_000_000, tz: Some(60) };
        edit(&c, "ann", &AssetEdit { taken: Some(t), place: Some(PlaceEdit { lat: Some(41.9), lon: Some(12.5) }), ..req(&[11]) }).unwrap().unwrap();
        let row = |id: i64| c.query_row("SELECT taken_at_utc, taken_tz, taken_src, lat FROM asset WHERE id = ?1", [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<f64>>(3)?))).unwrap();
        // every member of the stack
        for id in [11, 12] {
            assert_eq!(row(id), (1_600_000_000 - 3600, Some(60), Some("edit".into()), Some(41.9)));
        }
        // the indexer writes the file's own values again: the edit stays
        c.execute("UPDATE asset SET taken_at_utc = 1, taken_tz = NULL, taken_src = 'exif', lat = NULL, lon = NULL WHERE id = 11", []).unwrap();
        assert_eq!(row(11), (1_600_000_000 - 3600, Some(60), Some("edit".into()), Some(41.9)));
        // a shift moves the dates and keeps the zone
        edit(&c, "ann", &AssetEdit { shift_minutes: Some(-60), ..req(&[10]) }).unwrap().unwrap();
        assert_eq!(row(10).0, 1717200000 - 3600);
        assert_eq!(row(10).1, Some(120));
        // reset: the edits go and the metadata are read again
        edit(&c, "ann", &AssetEdit { reset: true, ..req(&[11]) }).unwrap().unwrap();
        let jobs: i64 = c.query_row("SELECT COUNT(*) FROM job WHERE kind = 'meta' AND asset_id IN (11, 12) AND state = 'queued'", [], |r| r.get(0)).unwrap();
        assert_eq!(jobs, 2);
        let left: i64 = c.query_row("SELECT COUNT(*) FROM asset_edit WHERE asset_id IN (11, 12)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
        // removing the place
        edit(&c, "ann", &AssetEdit { place: Some(PlaceEdit::default()), ..req(&[10]) }).unwrap().unwrap();
        assert_eq!(row(10).3, None);
    }

    #[test]
    fn turns_add_up_on_the_whole_stack_and_reset_undoes_them() {
        let c = index();
        c.execute("UPDATE asset SET width = 4000, height = 3000, orientation = 1 WHERE id IN (11, 12)", []).unwrap();
        let turn = |id: i64| c.query_row("SELECT turn FROM asset WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).unwrap();
        let r = edit(&c, "ann", &AssetEdit { turn: Some(1), ..req(&[12]) }).unwrap().unwrap();
        assert_eq!(r.edited, 1);
        assert_eq!((turn(11), turn(12)), (1, 1));
        let i = info(&c, "ann", 11);
        // shown a quarter turned: portrait
        assert_eq!((i.turn, i.width, i.height, i.edited), (1, Some(3000), Some(4000), true));
        // counterclockwise twice from there: three quarters
        edit(&c, "ann", &AssetEdit { turn: Some(-1), ..req(&[11]) }).unwrap().unwrap();
        edit(&c, "ann", &AssetEdit { turn: Some(-1), ..req(&[11]) }).unwrap().unwrap();
        assert_eq!(turn(11), 3);
        // the timeline's shape and version follow
        let m = crate::timeline::month(&c, "ann", rynas_api_types::photos::Space::All, crate::timeline::Scope::Rows("1".into()), "2024-06").unwrap().unwrap().0;
        let k = m.id.iter().position(|&x| x == 11).unwrap();
        assert_eq!(m.r[k], 750);
        // a reader may not turn
        assert_eq!(edit(&c, "bob", &AssetEdit { turn: Some(1), ..req(&[10]) }).unwrap().unwrap().edited, 0);
        assert_eq!(turn(10), 0);
        edit(&c, "ann", &AssetEdit { reset: true, ..req(&[11]) }).unwrap().unwrap();
        assert_eq!((turn(11), turn(12)), (0, 0));
        assert!(!info(&c, "ann", 11).edited);
    }

    #[test]
    fn refusals() {
        let bad = |r: AssetEdit| check(&r).unwrap_err().0;
        assert_eq!(bad(req(&[])), "ids");
        assert_eq!(bad(AssetEdit { rating: Some(6), ..req(&[1]) }), "rating");
        assert_eq!(bad(AssetEdit { description: Some("x".repeat(DESCRIPTION_MAX + 1)), ..req(&[1]) }), "description");
        assert_eq!(bad(AssetEdit { taken: Some(TakenEdit { local: 0, tz: Some(15 * 60) }), ..req(&[1]) }), "taken");
        assert_eq!(bad(AssetEdit { place: Some(PlaceEdit { lat: Some(91.0), lon: Some(0.0) }), ..req(&[1]) }), "place");
        assert_eq!(bad(AssetEdit { place: Some(PlaceEdit { lat: Some(1.0), lon: None }), ..req(&[1]) }), "place");
        assert_eq!(bad(AssetEdit { taken: Some(TakenEdit { local: 0, tz: None }), shift_minutes: Some(1), ..req(&[1]) }), "taken");
        assert!(check(&AssetEdit { description: Some("riga 1\nriga 2".into()), ..req(&[1]) }).is_ok());
    }
}
