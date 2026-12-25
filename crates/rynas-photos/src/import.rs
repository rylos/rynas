//! Import from Synology Photos (M8, D-PH-MIGRATE): the JSON that
//! `tools/import/synology-photos-export.sh` writes on the Synology NAS (read from its database,
//! read only) brings the asking user's albums and favorites over, as the Synology user of the
//! same name had them. Each photo is found among the photos the user sees here: by its path
//! below the old app's root (a folder of its personal space, or of the shared `photo` folder),
//! else by its name and size when only one photo has them. Albums of the same name are
//! completed rather than made twice, so the import can run again after more photos arrive.

use std::collections::HashMap;

use rusqlite::{Connection, params};
use rynas_api_types::photos::{ALBUM_NAME_MAX, AlbumCreate, AlbumKind, ImportResult, MAX_IDS};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Export {
    pub format: String,
    #[serde(default)]
    users: Vec<User>,
    #[serde(default)]
    folders: Vec<Folder>,
    #[serde(default)]
    files: Vec<File>,
    #[serde(default)]
    albums: Vec<Album>,
    #[serde(default)]
    favorites: Vec<Favorite>,
    #[serde(default)]
    people: Vec<Person>,
}

/// A named person of the old app: its user (0 for the shared space) and the files they are in.
#[derive(Debug, Deserialize)]
struct Person {
    #[serde(default)]
    user: i64,
    name: String,
    #[serde(default)]
    files: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct User {
    id: i64,
    name: String,
}

#[derive(Debug, Deserialize)]
struct Folder {
    id: i64,
    name: String,
}

#[derive(Debug, Deserialize)]
struct File {
    id: i64,
    folder: Option<i64>,
    name: String,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    item: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Album {
    user: i64,
    name: String,
    #[serde(default)]
    items: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct Favorite {
    file: i64,
    user: i64,
}

/// The photos the user sees, to find the export's ones in.
struct Here {
    /// Path inside its library → (asset, size).
    by_path: HashMap<String, Vec<(i64, i64)>>,
    /// (lowercase name, size) → assets.
    by_name: HashMap<(String, i64), Vec<i64>>,
}

fn here(c: &Connection, user: &str) -> Result<Here, String> {
    let mut st = c
        .prepare("SELECT a.id, a.rel_path, a.size FROM asset a JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1")
        .map_err(|e| e.to_string())?;
    let rows = st.query_map(params![user], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))).map_err(|e| e.to_string())?;
    let mut h = Here { by_path: HashMap::new(), by_name: HashMap::new() };
    for r in rows {
        let (id, rel, size) = r.map_err(|e| e.to_string())?;
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_lowercase();
        h.by_name.entry((name, size)).or_default().push(id);
        h.by_path.entry(rel).or_default().push((id, size));
    }
    Ok(h)
}

impl Here {
    /// The asset here of an exported file at `path` (below the old root, no leading `/`).
    fn find(&self, path: &str, name: &str, size: Option<i64>) -> Option<i64> {
        let size_ok = |s: i64| size.is_none_or(|z| z == s);
        // the same path inside a library
        if let Some(v) = self.by_path.get(path)
            && let Some((id, _)) = v.iter().find(|(_, s)| size_ok(*s))
        {
            return Some(*id);
        }
        let size = size?;
        match self.by_name.get(&(name.to_lowercase(), size)) {
            Some(v) if v.len() == 1 => Some(v[0]),
            _ => None,
        }
    }
}

/// `POST import/synology-photos`.
pub fn import(c: &Connection, user: &str, x: &Export) -> Result<Result<ImportResult, String>, String> {
    if x.format != "synology-photos-1" {
        return Ok(Err("not an export of tools/import/synology-photos-export.sh".into()));
    }
    let mut res = ImportResult { people: x.people.len() as u32, ..Default::default() };
    let Some(me) = x.users.iter().find(|u| u.name.eq_ignore_ascii_case(user)).map(|u| u.id) else {
        return Ok(Ok(res));
    };
    res.user_found = true;
    let folders: HashMap<i64, &str> = x.folders.iter().map(|f| (f.id, f.name.as_str())).collect();
    let here = here(c, user)?;
    let path_of = |f: &File| {
        let dir = f.folder.and_then(|d| folders.get(&d)).map_or("", |d| d.trim_matches('/'));
        if dir.is_empty() { f.name.clone() } else { format!("{dir}/{}", f.name) }
    };
    let by_file: HashMap<i64, &File> = x.files.iter().map(|f| (f.id, f)).collect();
    // an album item is a photo with its versions (a RAW, a live clip): its first file counts
    let mut by_item: HashMap<i64, &File> = HashMap::new();
    for f in &x.files {
        if let Some(i) = f.item {
            by_item.entry(i).or_insert(f);
        }
    }
    let found = |f: &File| here.find(&path_of(f), &f.name, f.size);

    for a in x.albums.iter().filter(|a| a.user == me) {
        let ids: Vec<i64> = a.items.iter().filter_map(|i| by_item.get(i)).filter_map(|f| found(f)).collect();
        res.photos_missing += (a.items.len() - ids.len()) as u32;
        // as an album of Photos may be named, also to find the one made by an import before
        let name: String = a.name.chars().filter(|c| !c.is_control()).collect();
        let name: String = name.trim().chars().take(ALBUM_NAME_MAX).collect();
        let name = name.trim_end();
        if name.is_empty() {
            continue;
        }
        let existing: Option<i64> = c
            .query_row("SELECT id FROM album WHERE owner = ?1 AND kind = 'manual' AND name = ?2", params![user, name], |r| r.get(0))
            .ok();
        let id = match existing {
            Some(id) => {
                res.albums_updated += 1;
                id
            }
            None => {
                let created = match crate::albums::create(c, user, &AlbumCreate { name: name.to_string(), kind: AlbumKind::Manual, ..Default::default() }) {
                    Ok(a) => a,
                    Err(crate::albums::Refused::Bad(_, m)) => return Ok(Err(m)),
                    Err(e) => return Err(format!("{e:?}")),
                };
                res.albums_created += 1;
                created.id
            }
        };
        for some in ids.chunks(MAX_IDS) {
            res.photos_added += crate::albums::add(c, user, id, some).map_err(|e| format!("{e:?}"))?.changed;
        }
    }

    let favs: Vec<i64> = x.favorites.iter().filter(|f| f.user == me).filter_map(|f| by_file.get(&f.file)).filter_map(|f| found(f)).collect();
    for some in favs.chunks(MAX_IDS) {
        let r = crate::marks::mark(c, user, &rynas_api_types::photos::MarkRequest { ids: some.to_vec(), favorite: Some(true), archived: None })?;
        res.favorites += r.marked;
    }

    // the names of people: the user's own and those of the shared space (user 0)
    let named: Vec<(String, Vec<i64>)> = x
        .people
        .iter()
        .filter(|p| (p.user == me || p.user == 0) && !p.name.trim().is_empty())
        .map(|p| (p.name.trim().to_string(), p.files.iter().filter_map(|f| by_file.get(f)).filter_map(|f| found(f)).collect()))
        .collect();
    res.people = named.len() as u32;
    res.people_named = crate::people::name_from(c, user, &named)?;
    Ok(Ok(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn albums_and_favorites_come_over() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:marco', 'personal', 'marco', '/r'), (2, 'shared:photo', 'shared', 'photo', '/p');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'marco', 1), (2, 'marco', 0);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc) VALUES
               (10, 1, 'PhotoLibrary/2024/08/IMG_1.jpg', 1, 10, 100, 1, 'photo', 1),
               (11, 1, 'Moved/IMG_2.jpg', 1, 11, 200, 1, 'photo', 1),
               (12, 2, 'Viaggi/IMG_3.jpg', 1, 12, 300, 1, 'photo', 1),
               (13, 2, 'a/DUP.jpg', 1, 13, 400, 1, 'photo', 1),
               (14, 2, 'b/DUP.jpg', 1, 14, 400, 1, 'photo', 1);",
        )
        .unwrap();
        let json = r#"{"format":"synology-photos-1",
          "users":[{"id":1,"name":"Marco"},{"id":0,"name":"/volume1/photo"},{"id":3,"name":"Paola"}],
          "folders":[{"id":5,"user":1,"name":"/PhotoLibrary/2024/08"},{"id":6,"user":1,"name":"/Old"},{"id":7,"user":0,"name":"/Viaggi"},{"id":8,"user":0,"name":"/c"}],
          "files":[{"id":1,"user":1,"folder":5,"name":"IMG_1.jpg","size":100,"item":1},
                   {"id":2,"user":1,"folder":6,"name":"IMG_2.jpg","size":200,"item":2},
                   {"id":3,"user":0,"folder":7,"name":"IMG_3.jpg","size":300,"item":3},
                   {"id":4,"user":0,"folder":8,"name":"DUP.jpg","size":400,"item":4},
                   {"id":5,"user":1,"folder":6,"name":"GONE.jpg","size":9,"item":5}],
          "albums":[{"id":1,"user":1,"name":"Croazia","type":0,"items":[1,2,3,4,5]},{"id":2,"user":3,"name":"Di Paola","items":[1]}],
          "favorites":[{"file":3,"user":1},{"file":1,"user":3}],
          "people":[{"id":1,"user":1,"name":"Giada","files":[1]}]}"#;
        let x: Export = serde_json::from_str(json).unwrap();
        let r = import(&c, "marco", &x).unwrap().unwrap();
        // 1 by its path, 2 by its unique name and size, 3 in the shared space; DUP is ambiguous, GONE missing
        assert_eq!(r, ImportResult { user_found: true, albums_created: 1, albums_updated: 0, photos_added: 3, photos_missing: 2, favorites: 1, people: 1, people_named: 0 });
        let albums = crate::albums::list(&c, "marco").unwrap().albums;
        assert_eq!((albums.len(), albums[0].name.as_str(), albums[0].items), (1, "Croazia", 3));
        // again: completed, nothing twice
        let r = import(&c, "marco", &x).unwrap().unwrap();
        assert_eq!((r.albums_created, r.albums_updated, r.photos_added), (0, 1, 0));
        // more photos than one request takes, in an album whose name Photos would refuse
        let long = format!("A\t{}", "x".repeat(ALBUM_NAME_MAX));
        let mut big: Export = serde_json::from_str(json).unwrap();
        big.albums = vec![Album { user: 1, name: long, items: vec![1; MAX_IDS + 1] }];
        big.favorites = (0..=MAX_IDS).map(|_| Favorite { file: 1, user: 1 }).collect();
        for made in [1, 0] {
            let r = import(&c, "marco", &big).unwrap().unwrap();
            assert_eq!((r.albums_created, r.albums_updated, r.photos_added), (made, 1 - made, made));
        }
        // someone with no user in the export, a file of another kind
        assert!(!import(&c, "eve", &x).unwrap().unwrap().user_found);
        let bad: Export = serde_json::from_str(r#"{"format":"x"}"#).unwrap();
        assert!(import(&c, "marco", &bad).unwrap().is_err());
    }
}
