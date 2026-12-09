//! People (M5): the faces of the photos grouped into people. The coordinator hands the
//! pictures not looked at yet to one low-priority thread ([`analyze`]: the preview through
//! crate::faces), stores what it found ([`store`]) and groups:
//! - a new face joins the person it is most like, when at least [`JOIN`] alike (cosine
//!   similarity with the mean of the person's faces);
//! - the faces left alone are grouped among themselves now and then ([`group_loose`]); a group
//!   of [`MIN_FACES`] or more becomes a person.
//!
//! Thresholds measured on 248 labelled faces of 18 people from the maintainer's photos: at 0.40
//! the groups were 100% pure (no face with another person) with 93% of the faces in them.
//! People are shared by the NAS (the faces are the same whoever looks); each user names or
//! hides them for themselves, and sees only the people of the photos they read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{AssetFaces, FaceEntry, FaceMove, PERSON_NAME_MAX, People, PersonEntry, PersonPatch};

use crate::faces::{self, Face, Models};

/// Bumped when the faces are found differently (other models): every picture is looked at again.
pub const RECIPE: i64 = 1;
/// How alike a face must be to join a person.
pub const JOIN: f32 = 0.40;
/// Faces it takes to make a person.
pub const MIN_FACES: usize = 3;
/// Pictures per batch of the faces thread.
pub const BATCH: usize = 8;
/// Loose faces grouped again after this many new ones (and when nothing is left to look at).
pub const REGROUP_EVERY: usize = 500;
/// Side of a face's picture (`face/{id}/thumb`).
const THUMB: usize = 192;

/// Where rynasd keeps the face models (`--faces-dir`).
pub static DIR: OnceLock<String> = OnceLock::new();

fn dir() -> PathBuf {
    PathBuf::from(DIR.get().map(String::as_str).unwrap_or(rynas_api_types::photos::faces::DIR))
}

fn model_paths() -> (PathBuf, PathBuf) {
    let d = dir();
    (d.join(rynas_api_types::photos::faces::DETECTOR), d.join(rynas_api_types::photos::faces::RECOGNIZER))
}

/// The models are there.
pub fn enabled() -> bool {
    let (a, b) = model_paths();
    a.is_file() && b.is_file()
}

type Loaded = Option<(Arc<Models>, Option<std::time::SystemTime>)>;
static MODELS: Mutex<Loaded> = Mutex::new(None);

/// The models, loaded once (again when the files changed).
pub fn models() -> Result<Arc<Models>, String> {
    let (a, b) = model_paths();
    let stamp = std::fs::metadata(&b).and_then(|m| m.modified()).ok();
    let mut g = MODELS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((m, s)) = g.as_ref()
        && *s == stamp
    {
        return Ok(m.clone());
    }
    let m = Arc::new(Models::load(&a, &b)?);
    *g = Some((m.clone(), stamp));
    Ok(m)
}

/// The pictures to look at: photos with their preview made, not looked at with these models.
pub fn pending(c: &Connection, limit: usize) -> Result<Vec<[u8; 32]>, String> {
    let mut st = c
        .prepare_cached(
            "SELECT DISTINCT a.hash_b3 FROM asset a LEFT JOIN face_scan s ON s.hash = a.hash_b3
             WHERE a.kind IN ('photo', 'live') AND a.hash_b3 IS NOT NULL AND a.thumb_rev = ?1
               AND (s.hash IS NULL OR s.rev != ?2) LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map(params![crate::thumb::RECIPE, RECIPE, limit as i64], |r| r.get::<_, Vec<u8>>(0))
        .map_err(|e| e.to_string())?;
    Ok(rows.filter_map(Result::ok).filter_map(|h| <[u8; 32]>::try_from(h.as_slice()).ok()).collect())
}

/// Pictures looked at and to look at.
pub fn progress(c: &Connection) -> Result<(u32, u32), String> {
    c.query_row(
        "SELECT COUNT(*), COUNT(s.hash) FROM (SELECT DISTINCT hash_b3 FROM asset WHERE kind IN ('photo', 'live') AND hash_b3 IS NOT NULL) a
         LEFT JOIN face_scan s ON s.hash = a.hash_b3 AND s.rev = ?1",
        params![RECIPE],
        |r| Ok((r.get::<_, i64>(1)? as u32, r.get::<_, i64>(0)? as u32)),
    )
    .map_err(|e| e.to_string())
}

/// The preview of `hash` decoded (RGB, width, height).
fn preview(cache: &Path, hash: &[u8; 32]) -> Result<(Vec<u8>, usize, usize), String> {
    let data = std::fs::read(crate::thumb::cache_path(cache, crate::thumb::Which::Preview, hash)).map_err(|e| format!("preview: {e}"))?;
    let mut d = jpeg_decoder::Decoder::new(&data[..]);
    let px = d.decode().map_err(|e| format!("preview: {e}"))?;
    let info = d.info().ok_or("preview: no frame")?;
    let (w, h) = (usize::from(info.width), usize::from(info.height));
    let rgb = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => px,
        jpeg_decoder::PixelFormat::L8 => px.iter().flat_map(|v| [*v, *v, *v]).collect(),
        f => return Err(format!("preview: pixel format {f:?}")),
    };
    Ok((rgb, w, h))
}

/// A picture looked at: its faces with their boxes as fractions of the picture.
pub struct Found {
    pub w: usize,
    pub h: usize,
    pub faces: Vec<Face>,
}

/// Looks at one picture (the faces thread).
pub fn analyze(cache: &Path, hash: &[u8; 32]) -> Result<Found, String> {
    let m = models()?;
    let (rgb, w, h) = preview(cache, hash)?;
    Ok(Found { w, h, faces: m.faces(&rgb, w, h)? })
}

fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

fn normalized(v: &[f32]) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / n).collect()
}

/// A person's mean, for the comparisons of one batch.
struct Mean {
    id: i64,
    sum: Vec<f32>,
    unit: Vec<f32>,
}

fn means(c: &Connection) -> Result<Vec<Mean>, String> {
    let mut st = c.prepare_cached("SELECT id, centroid FROM person").map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            let sum = from_blob(&r.get::<_, Vec<u8>>(1)?);
            Ok(Mean { id: r.get(0)?, unit: normalized(&sum), sum })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

fn best<'a>(means: &'a mut [Mean], e: &[f32]) -> Option<&'a mut Mean> {
    means.iter_mut().map(|m| (faces::similarity(&m.unit, e), m)).filter(|(s, _)| *s >= JOIN).max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, m)| m)
}

/// Stores what was found in one picture (or why it failed) and puts its faces with the people
/// they look like. Returns the faces stored.
pub fn store(c: &Connection, hash: &[u8; 32], found: Result<Found, String>) -> Result<usize, String> {
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM face WHERE hash = ?1", params![&hash[..]]).map_err(|e| e.to_string())?;
    let n = match found {
        Err(e) => {
            tx.execute(
                "INSERT INTO face_scan (hash, rev, faces, error) VALUES (?1, ?2, 0, ?3)
                 ON CONFLICT (hash) DO UPDATE SET rev = ?2, faces = 0, error = ?3",
                params![&hash[..], RECIPE, e],
            )
            .map_err(|e| e.to_string())?;
            0
        }
        Ok(f) => {
            let mut ms = means(&tx)?;
            let (w, h) = (f.w.max(1) as f64, f.h.max(1) as f64);
            for face in &f.faces {
                let person = best(&mut ms, &face.embedding).map(|m| {
                    m.sum.iter_mut().zip(&face.embedding).for_each(|(a, b)| *a += b);
                    m.unit = normalized(&m.sum);
                    m.id
                });
                tx.execute(
                    "INSERT INTO face (hash, x, y, w, h, score, embedding, person_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        &hash[..],
                        f64::from(face.bbox[0]) / w,
                        f64::from(face.bbox[1]) / h,
                        f64::from(face.bbox[2]) / w,
                        f64::from(face.bbox[3]) / h,
                        f64::from(face.score),
                        to_blob(&face.embedding),
                        person
                    ],
                )
                .map_err(|e| e.to_string())?;
                if let Some(id) = person {
                    let m = ms.iter().find(|m| m.id == id).ok_or("person gone")?;
                    tx.execute("UPDATE person SET centroid = ?2, faces = faces + 1 WHERE id = ?1", params![id, to_blob(&m.sum)]).map_err(|e| e.to_string())?;
                }
            }
            tx.execute(
                "INSERT INTO face_scan (hash, rev, faces, error) VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT (hash) DO UPDATE SET rev = ?2, faces = ?3, error = NULL",
                params![&hash[..], RECIPE, f.faces.len() as i64],
            )
            .map_err(|e| e.to_string())?;
            f.faces.len()
        }
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(n)
}

/// Groups the faces that joined nobody: each joins the most alike group (its mean) when at
/// least [`JOIN`] alike, else starts one; groups of [`MIN_FACES`] become people. Returns the
/// people made.
pub fn group_loose(c: &Connection) -> Result<usize, String> {
    // someone is in a picture once: a "person" of a single picture (a collage, a crowd of alike
    // faces, made by older versions) goes back to loose faces, unless a user named them or
    // placed a face there by hand
    c.execute_batch(
        "UPDATE face SET person_id = NULL WHERE person_id IN (
             SELECT person_id FROM face WHERE person_id IS NOT NULL GROUP BY person_id
             HAVING COUNT(DISTINCT hash) < 2 AND SUM(manual) = 0
                AND person_id NOT IN (SELECT person_id FROM person_name WHERE name != ''));
         DELETE FROM person WHERE id NOT IN (SELECT person_id FROM face WHERE person_id IS NOT NULL);",
    )
    .map_err(|e| e.to_string())?;
    let loose: Vec<(i64, Vec<f32>, Vec<u8>)> = {
        let mut st = c.prepare_cached("SELECT id, embedding, hash FROM face WHERE person_id IS NULL AND manual = 0 ORDER BY score DESC, id").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, from_blob(&r.get::<_, Vec<u8>>(1)?), r.get(2)?))).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    // first against the people as they are now (a person made meanwhile, a merge)
    let mut ms = means(c)?;
    let mut groups: Vec<(Vec<f32>, Vec<f32>, Vec<usize>)> = Vec::new();
    let mut joined: Vec<(i64, i64)> = Vec::new();
    for (i, (id, e, _)) in loose.iter().enumerate() {
        if let Some(m) = best(&mut ms, e) {
            m.sum.iter_mut().zip(e).for_each(|(a, b)| *a += b);
            m.unit = normalized(&m.sum);
            joined.push((*id, m.id));
            continue;
        }
        let g = groups.iter_mut().map(|g| (faces::similarity(&g.1, e), g)).filter(|(s, _)| *s >= JOIN).max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, g)| g);
        match g {
            Some(g) => {
                g.0.iter_mut().zip(e).for_each(|(a, b)| *a += b);
                g.1 = normalized(&g.0);
                g.2.push(i);
            }
            None => groups.push((e.clone(), e.clone(), vec![i])),
        }
    }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    for (face, person) in &joined {
        tx.execute("UPDATE face SET person_id = ?2 WHERE id = ?1", params![face, person]).map_err(|e| e.to_string())?;
    }
    for m in &ms {
        tx.execute("UPDATE person SET centroid = ?2, faces = (SELECT COUNT(*) FROM face WHERE person_id = ?1) WHERE id = ?1", params![m.id, to_blob(&m.sum)])
            .map_err(|e| e.to_string())?;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut made = 0;
    // in enough pictures, not just enough faces
    let pictures = |m: &[usize]| m.iter().map(|i| loose[*i].2.as_slice()).collect::<std::collections::HashSet<_>>().len();
    for (sum, _, members) in groups.iter().filter(|g| pictures(&g.2) >= MIN_FACES) {
        tx.execute("INSERT INTO person (centroid, faces, created) VALUES (?1, ?2, ?3)", params![to_blob(sum), members.len() as i64, now]).map_err(|e| e.to_string())?;
        let pid = tx.last_insert_rowid();
        for i in members {
            tx.execute("UPDATE face SET person_id = ?2 WHERE id = ?1", params![loose[*i].0, pid]).map_err(|e| e.to_string())?;
        }
        made += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(made)
}

/// Faces of pictures no library has any more go, and people left without faces.
pub fn sweep(c: &Connection) -> Result<(), String> {
    c.execute_batch(
        "DELETE FROM face WHERE hash NOT IN (SELECT hash_b3 FROM asset WHERE hash_b3 IS NOT NULL);
         DELETE FROM face_scan WHERE hash NOT IN (SELECT hash_b3 FROM asset WHERE hash_b3 IS NOT NULL);
         DELETE FROM person WHERE id NOT IN (SELECT person_id FROM face WHERE person_id IS NOT NULL);",
    )
    .map_err(|e| e.to_string())
}

/// `GET people` for `user`.
pub fn list(c: &Connection, user: &str, hidden: bool) -> Result<People, String> {
    let mut st = c
        .prepare_cached(
            "SELECT f.person_id, COUNT(DISTINCT COALESCE(a.stack_id, a.id)), MAX(f.w * f.h * f.score), f.id,
                    COALESCE(n.name, ''), COALESCE(n.hidden, 0)
             FROM face f
             JOIN asset a ON a.hash_b3 = f.hash
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
             LEFT JOIN person_name n ON n.person_id = f.person_id AND n.user = ?1
             WHERE f.person_id IS NOT NULL
             GROUP BY f.person_id
             ORDER BY (COALESCE(n.name, '') = ''), 2 DESC
             LIMIT 2000",
        )
        .map_err(|e| e.to_string())?;
    let people = st
        .query_map(params![user], |r| {
            Ok(PersonEntry { id: r.get(0)?, items: r.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32, cover: r.get(3)?, name: r.get(4)?, hidden: r.get::<_, i64>(5)? != 0 })
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter(|p| hidden || !p.hidden)
        .collect();
    let (scanned, total) = progress(c)?;
    Ok(People { people, enabled: enabled(), scanned, total })
}

/// The user sees person `id` (a face of theirs in a photo they read).
fn sees(c: &Connection, user: &str, id: i64) -> Result<bool, String> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM face f JOIN asset a ON a.hash_b3 = f.hash
                        JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1 WHERE f.person_id = ?2)",
        params![user, id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// `PATCH person/{id}`: `Ok(false)` when the user does not see them; `Err` for a bad name.
pub fn patch(c: &Connection, user: &str, id: i64, p: &PersonPatch) -> Result<Result<bool, String>, String> {
    if !sees(c, user, id)? {
        return Ok(Ok(false));
    }
    if let Some(n) = &p.name
        && (n.chars().count() > PERSON_NAME_MAX || n.chars().any(char::is_control))
    {
        return Ok(Err(format!("a name of at most {PERSON_NAME_MAX} characters, no control characters")));
    }
    c.execute("INSERT INTO person_name (person_id, user) VALUES (?1, ?2) ON CONFLICT DO NOTHING", params![id, user]).map_err(|e| e.to_string())?;
    if let Some(n) = &p.name {
        c.execute("UPDATE person_name SET name = ?3 WHERE person_id = ?1 AND user = ?2", params![id, user, n.trim()]).map_err(|e| e.to_string())?;
    }
    if let Some(h) = p.hidden {
        c.execute("UPDATE person_name SET hidden = ?3 WHERE person_id = ?1 AND user = ?2", params![id, user, h]).map_err(|e| e.to_string())?;
    }
    Ok(Ok(true))
}

/// `POST people/merge`: every person must be one the user sees. The names others gave stay
/// on `into`, or come from the merged person when they had none for `into`.
pub fn merge(c: &Connection, user: &str, into: i64, from: &[i64]) -> Result<bool, String> {
    if from.is_empty() || from.contains(&into) || !sees(c, user, into)? {
        return Ok(false);
    }
    for f in from {
        if !sees(c, user, *f)? {
            return Ok(false);
        }
    }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    for f in from {
        tx.execute(
            "INSERT INTO person_name (person_id, user, name, hidden) SELECT ?1, user, name, hidden FROM person_name WHERE person_id = ?2 AND name != ''
             ON CONFLICT (person_id, user) DO UPDATE SET name = CASE WHEN person_name.name = '' THEN excluded.name ELSE person_name.name END",
            params![into, f],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("UPDATE face SET person_id = ?1 WHERE person_id = ?2", params![into, f]).map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM person WHERE id = ?1", params![f]).map_err(|e| e.to_string())?;
    }
    // the mean again from every face
    let sum = {
        let mut st = tx.prepare_cached("SELECT embedding FROM face WHERE person_id = ?1").map_err(|e| e.to_string())?;
        let mut sum = vec![0f32; faces::DIM];
        let rows = st.query_map(params![into], |r| r.get::<_, Vec<u8>>(0)).map_err(|e| e.to_string())?;
        let mut n = 0i64;
        for b in rows.flatten() {
            sum.iter_mut().zip(from_blob(&b)).for_each(|(a, x)| *a += x);
            n += 1;
        }
        (sum, n)
    };
    tx.execute("UPDATE person SET centroid = ?2, faces = ?3 WHERE id = ?1", params![into, to_blob(&sum.0), sum.1]).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(true)
}

/// `GET asset/{id}/faces`: `None` when the user does not read the photo.
pub fn asset_faces(c: &Connection, user: &str, asset: i64) -> Result<Option<AssetFaces>, String> {
    let hash: Option<(Vec<u8>, i64)> = c
        .query_row(
            "SELECT a.hash_b3, a.turn FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.id = ?1",
            params![asset, user],
            |r| Ok(r.get::<_, Option<Vec<u8>>>(0)?.map(|h| (h, r.get::<_, i64>(1).unwrap_or(0)))),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .flatten();
    let Some((hash, turn)) = hash else {
        // a photo without its hash yet has no faces; one the user does not read is not there
        let reads: bool = c
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.id = ?1)",
                params![asset, user],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        return Ok(reads.then(AssetFaces::default));
    };
    let mut st = c
        .prepare_cached(
            "SELECT f.id, f.x, f.y, f.w, f.h, f.person_id, COALESCE(n.name, '') FROM face f
             LEFT JOIN person_name n ON n.person_id = f.person_id AND n.user = ?2
             WHERE f.hash = ?1 ORDER BY f.x",
        )
        .map_err(|e| e.to_string())?;
    let faces = st
        .query_map(params![hash, user], |r| {
            let [x, y, w, h] = turn_box([r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?], turn);
            Ok(FaceEntry { id: r.get(0)?, x, y, w, h, person: r.get(5)?, name: r.get(6)? })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(Some(AssetFaces { faces }))
}

/// A box (x, y, w, h as fractions of the upright picture) on the picture turned by `turn`
/// quarter turns clockwise: the faces are found on the upright preview.
pub fn turn_box(b: [f64; 4], turn: i64) -> [f64; 4] {
    let mut b = b;
    for _ in 0..crate::thumb::quarter(turn) {
        let [x, y, w, h] = b;
        b = [1.0 - y - h, x, h, w];
    }
    b
}

/// The mean and the count of a person again from their faces.
fn refresh(c: &Connection, person: i64) -> Result<(), String> {
    let mut sum = vec![0f32; faces::DIM];
    let mut n = 0i64;
    {
        let mut st = c.prepare_cached("SELECT embedding FROM face WHERE person_id = ?1").map_err(|e| e.to_string())?;
        let rows = st.query_map(params![person], |r| r.get::<_, Vec<u8>>(0)).map_err(|e| e.to_string())?;
        for b in rows {
            sum.iter_mut().zip(from_blob(&b.map_err(|e| e.to_string())?)).for_each(|(a, x)| *a += x);
            n += 1;
        }
    }
    if n == 0 {
        c.execute("DELETE FROM person WHERE id = ?1", params![person]).map_err(|e| e.to_string())?;
    } else {
        c.execute("UPDATE person SET centroid = ?2, faces = ?3 WHERE id = ?1", params![person, to_blob(&sum), n]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `PATCH face/{id}`: `None` when the user does not read the face's photo or does not see the
/// person it goes to; else where the face is now. A person left without faces goes.
pub fn move_face(c: &Connection, user: &str, id: i64, m: &FaceMove) -> Result<Option<Option<i64>>, String> {
    if face_box(c, user, id)?.is_none() {
        return Ok(None);
    }
    if !m.new_person
        && let Some(p) = m.person
        && !sees(c, user, p)?
    {
        return Ok(None);
    }
    let old: Option<i64> = c.query_row("SELECT person_id FROM face WHERE id = ?1", params![id], |r| r.get(0)).map_err(|e| e.to_string())?;
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let to = if m.new_person {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        tx.execute("INSERT INTO person (centroid, faces, created) VALUES (?1, 0, ?2)", params![to_blob(&vec![0f32; faces::DIM]), now]).map_err(|e| e.to_string())?;
        Some(tx.last_insert_rowid())
    } else {
        m.person
    };
    tx.execute("UPDATE face SET person_id = ?2, manual = 1 WHERE id = ?1", params![id, to]).map_err(|e| e.to_string())?;
    for p in [old, to].into_iter().flatten() {
        refresh(&tx, p)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Some(to))
}

/// Names people from another photo app's (M8 import): each `(name, photos here)` goes to the
/// person here whose faces are in most of those photos, when in at least [`MIN_FACES`] of them
/// and in at least half; never over a name the user gave, and one name per person (the one with
/// more photos wins). Returns the people named.
pub fn name_from(c: &Connection, user: &str, people: &[(String, Vec<i64>)]) -> Result<u32, String> {
    use std::collections::HashMap;
    let mut best: HashMap<i64, (usize, &str)> = HashMap::new();
    {
        let mut st = c
            .prepare_cached("SELECT DISTINCT f.person_id FROM face f JOIN asset a ON a.hash_b3 = f.hash WHERE a.id = ?1 AND f.person_id IS NOT NULL")
            .map_err(|e| e.to_string())?;
        for (name, ids) in people {
            let mut votes: HashMap<i64, usize> = HashMap::new();
            for id in ids {
                for p in st.query_map(params![id], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())? {
                    *votes.entry(p.map_err(|e| e.to_string())?).or_default() += 1;
                }
            }
            let Some((p, n)) = votes.into_iter().max_by_key(|(id, n)| (*n, std::cmp::Reverse(*id))) else { continue };
            if n < MIN_FACES || n * 2 < ids.len() {
                continue;
            }
            if best.get(&p).is_none_or(|(m, _)| n > *m) {
                best.insert(p, (n, name.as_str()));
            }
        }
    }
    let mut named = 0;
    for (p, (_, name)) in best {
        let has: bool = c
            .query_row("SELECT EXISTS (SELECT 1 FROM person_name WHERE person_id = ?1 AND user = ?2 AND name != '')", params![p, user], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if has {
            continue;
        }
        let name: String = name.chars().filter(|c| !c.is_control()).take(PERSON_NAME_MAX).collect();
        c.execute(
            "INSERT INTO person_name (person_id, user, name) VALUES (?1, ?2, ?3) ON CONFLICT (person_id, user) DO UPDATE SET name = excluded.name",
            params![p, user, name],
        )
        .map_err(|e| e.to_string())?;
        named += 1;
    }
    Ok(named)
}

/// `GET face/{id}/thumb`, under the index lock: where the face is; `None` when the user reads
/// no photo with it. The picture is cut by [`face_thumb`].
pub fn face_box(c: &Connection, user: &str, id: i64) -> Result<Option<FaceBox>, String> {
    // the turn of a photo of it the user reads (the same picture is seldom turned two ways)
    let row: Option<(Vec<u8>, f64, f64, f64, f64, i64)> = c
        .query_row(
            "SELECT f.hash, f.x, f.y, f.w, f.h,
                    (SELECT MAX(a.turn) FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.hash_b3 = f.hash)
             FROM face f
             WHERE f.id = ?1 AND EXISTS (SELECT 1 FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?2 WHERE a.hash_b3 = f.hash)",
            params![id, user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get::<_, Option<i64>>(5)?.unwrap_or(0))),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((hash, x, y, w, h, turn)) = row else { return Ok(None) };
    let hash: [u8; 32] = hash.as_slice().try_into().map_err(|_| "bad hash".to_string())?;
    Ok(Some(FaceBox { hash, x, y, w, h, turn: crate::thumb::quarter(turn) }))
}

/// Where a face is: its picture and its box as fractions of it, and how the photo is turned.
#[derive(Clone, Copy)]
pub struct FaceBox {
    hash: [u8; 32],
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    turn: u8,
}

/// A face's square picture, cut from its picture's preview (outside the index lock), turned
/// as the photo shows.
pub fn face_thumb(cache: &Path, b: &FaceBox) -> Result<Vec<u8>, String> {
    let FaceBox { hash, x, y, w, h, turn } = *b;
    let (rgb, pw, ph) = preview(cache, &hash)?;
    let (pwf, phf) = (pw as f64, ph as f64);
    let side = (w * pwf).max(h * phf) * 1.6;
    let (cx, cy) = ((x + w / 2.0) * pwf, (y + h / 2.0) * phf);
    let side = side.min(pwf).min(phf).max(8.0);
    let x0 = (cx - side / 2.0).clamp(0.0, pwf - side) as usize;
    let y0 = (cy - side / 2.0).clamp(0.0, phf - side) as usize;
    let s = side as usize;
    let mut crop = Vec::with_capacity(s * s * 3);
    for row in y0..y0 + s {
        crop.extend_from_slice(&rgb[(row * pw + x0) * 3..(row * pw + x0 + s) * 3]);
    }
    let small = faces::resize(&crop, s, s, THUMB, THUMB);
    let (small, _, _) = crate::thumb::orient(small, THUMB as u32, THUMB as u32, crate::thumb::turn_orientation(turn));
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85).encode(&small, THUMB as u16, THUMB as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The condition of `person:` in a search: the photos with a face of the person, by id or by
/// the user's name for them.
pub fn search_cond(value: &str, user_sql: &str) -> String {
    match value.parse::<i64>() {
        Ok(id) => format!("a.hash_b3 IN (SELECT hash FROM face WHERE person_id = {id})"),
        Err(_) => format!(
            "a.hash_b3 IN (SELECT f.hash FROM face f JOIN person_name n ON n.person_id = f.person_id AND n.user = {user_sql} WHERE n.name LIKE {} ESCAPE '\\')",
            crate::search::sql_str(&format!("%{}%", crate::search::like_escape(value)))
        ),
    }
}

/// `POST upload/check`: of `hashes` (BLAKE3 hex), those in a library `user` reads; anything
/// that is not 64 hex digits is left out.
pub fn known(c: &Connection, user: &str, hashes: &[String]) -> Result<Vec<String>, String> {
    let mut st = c
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1 WHERE a.hash_b3 = ?2)",
        )
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for h in hashes {
        let h = h.to_ascii_lowercase();
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let bytes: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
        if st.query_row(params![user, bytes], |r| r.get::<_, bool>(0)).map_err(|e| e.to_string())? {
            out.push(h);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(e: [f32; 3]) -> Face {
        let mut v = vec![0f32; faces::DIM];
        v[..3].copy_from_slice(&e);
        Face { score: 0.95, bbox: [10.0, 10.0, 50.0, 50.0], landmarks: [[0.0; 2]; 5], embedding: normalized(&v) }
    }

    #[test]
    fn boxes_turn_with_the_photo() {
        // a face at the top left: a quarter clockwise puts it at the top right
        let b = [0.1, 0.2, 0.3, 0.4];
        let near = |a: [f64; 4], e: [f64; 4]| a.iter().zip(e).all(|(x, y)| (x - y).abs() < 1e-9);
        assert!(near(turn_box(b, 1), [0.4, 0.1, 0.4, 0.3]));
        assert!(near(turn_box(b, 2), [0.6, 0.4, 0.3, 0.4]));
        assert!(near(turn_box(b, -1), turn_box(b, 3)));
        assert!(near(turn_box(b, 4), b));
    }

    #[test]
    fn faces_join_and_group_into_people() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        let h = |n: u8| [n; 32];
        // three alike faces in three pictures, one other face: one person, one loose face
        for (n, e) in [(1u8, [1.0, 0.1, 0.0]), (2, [1.0, 0.0, 0.1]), (3, [0.9, 0.1, 0.1]), (4, [0.0, 1.0, 0.0])] {
            store(&c, &h(n), Ok(Found { w: 100, h: 100, faces: vec![face(e)] })).unwrap();
        }
        assert_eq!(c.query_row("SELECT COUNT(*) FROM face WHERE person_id IS NULL", [], |r| r.get::<_, i64>(0)).unwrap(), 4);
        assert_eq!(group_loose(&c).unwrap(), 1);
        let pid: i64 = c.query_row("SELECT id FROM person", [], |r| r.get(0)).unwrap();
        assert_eq!(c.query_row("SELECT faces FROM person", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
        // a new alike face joins the person at once
        store(&c, &h(5), Ok(Found { w: 100, h: 100, faces: vec![face([1.0, 0.05, 0.05])] })).unwrap();
        assert_eq!(c.query_row("SELECT person_id FROM face WHERE hash = ?1", params![&h(5)[..]], |r| r.get::<_, i64>(0)).unwrap(), pid);
        // a failure is remembered, not retried with the same models
        store(&c, &h(6), Err("preview: gone".into())).unwrap();
        assert_eq!(c.query_row("SELECT rev FROM face_scan WHERE hash = ?1", params![&h(6)[..]], |r| r.get::<_, i64>(0)).unwrap(), RECIPE);
        // no asset holds these pictures: the sweep removes faces and people
        sweep(&c).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM person", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(search_cond("12", "'ann'").contains("person_id = 12"));
        assert!(search_cond("Ann's", "'ann'").contains("'%Ann''s%'"));
    }

    #[test]
    fn a_person_takes_pictures_not_just_faces() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        // a collage: three alike faces in one picture make nobody
        store(&c, &[1; 32], Ok(Found { w: 100, h: 100, faces: vec![face([1.0, 0.1, 0.0]), face([1.0, 0.0, 0.1]), face([0.9, 0.1, 0.1])] })).unwrap();
        assert_eq!(group_loose(&c).unwrap(), 0);
        // such a person made before goes back to loose faces
        c.execute("INSERT INTO person (id, centroid, faces, created) VALUES (7, x'00', 3, 0)", []).unwrap();
        c.execute("UPDATE face SET person_id = 7", []).unwrap();
        group_loose(&c).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM person", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        // unless a user named them
        c.execute("INSERT INTO person (id, centroid, faces, created) VALUES (8, x'00', 3, 0)", []).unwrap();
        c.execute("UPDATE face SET person_id = 8", []).unwrap();
        c.execute("INSERT INTO person_name (person_id, user, name) VALUES (8, 'alice', 'Poster')", []).unwrap();
        group_loose(&c).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM face WHERE person_id = 8", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
    }

    #[test]
    fn faces_move_by_hand_and_stay_there() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        let h = |n: u8| [n; 32];
        for (n, e) in [(1u8, [1.0, 0.1, 0.0]), (2, [1.0, 0.0, 0.1]), (3, [0.9, 0.1, 0.1]), (4, [0.0, 1.0, 0.0])] {
            c.execute(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3) VALUES (?1, ?2, ?3, 1, ?1, 1, 1, 'photo', ?4)",
                params![i64::from(n), lib as i64, format!("{n}.jpg"), &h(n)[..]],
            )
            .unwrap();
            store(&c, &h(n), Ok(Found { w: 100, h: 100, faces: vec![face(e)] })).unwrap();
        }
        group_loose(&c).unwrap();
        let pid: i64 = c.query_row("SELECT id FROM person", [], |r| r.get(0)).unwrap();
        let faces = asset_faces(&c, "alice", 1).unwrap().unwrap().faces;
        assert_eq!((faces.len(), faces[0].person), (1, Some(pid)));
        assert!(asset_faces(&c, "bob", 1).unwrap().is_none(), "bob does not read the photo");
        let f1 = faces[0].id;
        // not this person: nobody, and the grouping leaves it alone
        assert_eq!(move_face(&c, "alice", f1, &FaceMove { person: None, new_person: false }).unwrap(), Some(None));
        group_loose(&c).unwrap();
        assert_eq!(c.query_row("SELECT person_id FROM face WHERE id = ?1", params![f1], |r| r.get::<_, Option<i64>>(0)).unwrap(), None);
        assert_eq!(c.query_row("SELECT faces FROM person WHERE id = ?1", params![pid], |r| r.get::<_, i64>(0)).unwrap(), 2);
        // a person of its own, then back
        let mine = move_face(&c, "alice", f1, &FaceMove { person: None, new_person: true }).unwrap().unwrap().unwrap();
        assert_ne!(mine, pid);
        assert_eq!(move_face(&c, "alice", f1, &FaceMove { person: Some(pid), new_person: false }).unwrap(), Some(Some(pid)));
        assert_eq!(c.query_row("SELECT COUNT(*) FROM person WHERE id = ?1", params![mine], |r| r.get::<_, i64>(0)).unwrap(), 0, "left empty, gone");
        assert_eq!(c.query_row("SELECT faces FROM person WHERE id = ?1", params![pid], |r| r.get::<_, i64>(0)).unwrap(), 3);
        // others cannot move it, nor to a person they do not see
        assert_eq!(move_face(&c, "bob", f1, &FaceMove { person: None, new_person: false }).unwrap(), None);
        assert_eq!(move_face(&c, "alice", f1, &FaceMove { person: Some(9999), new_person: false }).unwrap(), None);
    }

    #[test]
    fn names_come_from_another_app_by_the_faces() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        let lib = crate::db::add_personal(&c, "alice", "/home/alice/Photos").unwrap();
        let h = |n: u8| [n; 32];
        // photos 1-4: the same face; photo 5: another one
        for (n, e) in [(1u8, [1.0, 0.1, 0.0]), (2, [1.0, 0.0, 0.1]), (3, [0.9, 0.1, 0.1]), (4, [1.0, 0.05, 0.05]), (5, [0.0, 1.0, 0.0])] {
            c.execute(
                "INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, hash_b3) VALUES (?1, ?2, ?3, 1, ?1, 1, 1, 'photo', ?4)",
                params![i64::from(n), lib as i64, format!("{n}.jpg"), &h(n)[..]],
            )
            .unwrap();
            store(&c, &h(n), Ok(Found { w: 100, h: 100, faces: vec![face(e)] })).unwrap();
        }
        group_loose(&c).unwrap();
        let pid: i64 = c.query_row("SELECT id FROM person", [], |r| r.get(0)).unwrap();
        let people = vec![
            ("Giada".to_string(), vec![1, 2, 3, 5]),
            // too few photos to tell
            ("Bruno".to_string(), vec![5]),
        ];
        assert_eq!(name_from(&c, "alice", &people).unwrap(), 1);
        let name = |u: &str| c.query_row("SELECT name FROM person_name WHERE person_id = ?1 AND user = ?2", params![pid, u], |r| r.get::<_, String>(0)).ok();
        assert_eq!(name("alice").as_deref(), Some("Giada"));
        assert_eq!(name("bob"), None, "names are per user");
        // a name the user gave stays
        patch(&c, "alice", pid, &PersonPatch { name: Some("Giada M.".into()), hidden: None }).unwrap().unwrap();
        assert_eq!(name_from(&c, "alice", &people).unwrap(), 0);
        assert_eq!(name("alice").as_deref(), Some("Giada M."));
    }
}
