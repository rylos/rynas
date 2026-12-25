//! Offline reverse geocoding (M3, D-PH-GEO): the nearest place of GeoNames' cities500 (data
//! CC BY 4.0, GeoNames) within [`MAX_KM`], from the places file the package installs
//! (`tools/geo/build_places.py`). Loaded once, on the first lookup, into a grid of one-degree
//! cells (about 6 MB while the daemon runs; it leaves when idle). No file, no names: photos keep
//! their coordinates and the rest works.
//!
//! An asset's place (`place_city`, `place_admin`, `place_cc`, `place_country`) follows its
//! coordinates: set when its metadata are read or its place is edited, and for every asset when
//! the places file changes ([`refresh`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rusqlite::{Connection, params};

/// Where the package installs the places file.
pub const DEFAULT_FILE: &str = "/usr/share/rynas-photos/places.bin";
/// Farther than this from every place: no place (the open sea).
pub const MAX_KM: f64 = 40.0;

/// A place found for a point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub city: String,
    pub admin: Option<String>,
    /// ISO 3166-1 alpha-2.
    pub cc: String,
    /// The country's English name (the interface shows its own language's).
    pub country: String,
    /// The town and region in the interface's other languages, where GeoNames has them.
    pub local: Vec<rynas_api_types::photos::LocalPlace>,
}

/// The languages of translated names, by their code in the places file.
const LANGS: [&str; 4] = ["en", "it", "ru", "zh"];

struct Rec {
    lat: i32,
    lon: i32,
    name: u32,
    admin: u16,
    country: u16,
}

pub struct Places {
    recs: Vec<Rec>,
    admins: Vec<(u16, u32)>,
    countries: Vec<([u8; 2], u32)>,
    text: Vec<u8>,
    grid: HashMap<(i16, i16), Vec<u32>>,
    /// Translated names: place (or region) → (language, name).
    place_names: HashMap<u32, Vec<(u8, u32)>>,
    admin_names: HashMap<u16, Vec<(u8, u32)>>,
    /// The file's identity (size and time), to tell when it changed.
    pub stamp: String,
}

fn cell(lat: f64, lon: f64) -> (i16, i16) {
    (lat.floor() as i16, lon.floor() as i16)
}

impl Places {
    /// Reads a places file.
    pub fn parse(bytes: &[u8], stamp: String) -> Result<Places, String> {
        let bad = || "not a places file".to_string();
        if !bytes.starts_with(b"RYGEO2\0\0") || bytes.len() < 32 {
            return Err(bad());
        }
        let u32_at = |i: usize| -> Result<u32, String> { Ok(u32::from_le_bytes(bytes.get(i..i + 4).ok_or_else(bad)?.try_into().map_err(|_| bad())?)) };
        let (np, na, nc, nt) = (u32_at(8)? as usize, u32_at(12)? as usize, u32_at(16)? as usize, u32_at(20)? as usize);
        let (npn, nan) = (u32_at(24)? as usize, u32_at(28)? as usize);
        let mut i = 32;
        let mut countries = Vec::with_capacity(nc);
        for _ in 0..nc {
            let code = bytes.get(i..i + 2).ok_or_else(bad)?;
            countries.push(([code[0], code[1]], u32_at(i + 2)?));
            i += 6;
        }
        let mut admins = Vec::with_capacity(na);
        for _ in 0..na {
            let c = u16::from_le_bytes(bytes.get(i..i + 2).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
            admins.push((c, u32_at(i + 2)?));
            i += 6;
        }
        let mut recs = Vec::with_capacity(np);
        for _ in 0..np {
            let b = bytes.get(i..i + 16).ok_or_else(bad)?;
            recs.push(Rec {
                lat: i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                lon: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                name: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                admin: u16::from_le_bytes([b[12], b[13]]),
                country: u16::from_le_bytes([b[14], b[15]]),
            });
            i += 16;
        }
        let mut place_names: HashMap<u32, Vec<(u8, u32)>> = HashMap::new();
        for _ in 0..npn {
            let b = bytes.get(i..i + 9).ok_or_else(bad)?;
            place_names.entry(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).or_default().push((b[4], u32::from_le_bytes([b[5], b[6], b[7], b[8]])));
            i += 9;
        }
        let mut admin_names: HashMap<u16, Vec<(u8, u32)>> = HashMap::new();
        for _ in 0..nan {
            let b = bytes.get(i..i + 7).ok_or_else(bad)?;
            admin_names.entry(u16::from_le_bytes([b[0], b[1]])).or_default().push((b[2], u32::from_le_bytes([b[3], b[4], b[5], b[6]])));
            i += 7;
        }
        let text = bytes.get(i..i + nt).ok_or_else(bad)?.to_vec();
        let mut grid: HashMap<(i16, i16), Vec<u32>> = HashMap::new();
        for (n, r) in recs.iter().enumerate() {
            grid.entry(cell(f64::from(r.lat) / 1e5, f64::from(r.lon) / 1e5)).or_default().push(n as u32);
        }
        Ok(Places { recs, admins, countries, text, grid, place_names, admin_names, stamp })
    }

    fn name(&self, off: u32) -> String {
        let s = self.text.get(off as usize..).unwrap_or_default();
        String::from_utf8_lossy(&s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())]).into_owned()
    }

    /// The nearest place within [`MAX_KM`].
    pub fn lookup(&self, lat: f64, lon: f64) -> Option<Place> {
        if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) || (lat == 0.0 && lon == 0.0) {
            return None;
        }
        let (cy, cx) = cell(lat, lon);
        let k = lat.to_radians().cos().max(0.01);
        let mut best: Option<(f64, u32)> = None;
        for dy in -1i16..=1 {
            for dx in -1i16..=1 {
                // across the antimeridian
                let x = (cx + dx + 180).rem_euclid(360) - 180;
                for &n in self.grid.get(&(cy + dy, x)).map(Vec::as_slice).unwrap_or_default() {
                    let r = &self.recs[n as usize];
                    let mut dl = (f64::from(r.lon) / 1e5 - lon).abs();
                    if dl > 180.0 {
                        dl = 360.0 - dl;
                    }
                    let d = ((f64::from(r.lat) / 1e5 - lat).powi(2) + (dl * k).powi(2)).sqrt() * 111.2;
                    if best.is_none_or(|(b, _)| d < b) {
                        best = Some((d, n));
                    }
                }
            }
        }
        let (d, n) = best?;
        if d > MAX_KM {
            return None;
        }
        let r = &self.recs[n as usize];
        let (code, cname) = self.countries.get(usize::from(r.country))?;
        let admin = (r.admin != 0xFFFF).then(|| self.admins.get(usize::from(r.admin)).map(|(_, a)| self.name(*a))).flatten().filter(|a| !a.is_empty());
        let city = self.name(r.name);
        // each language with a name of its own for the town or the region
        let tr = |list: Option<&Vec<(u8, u32)>>, lang: u8| list.and_then(|l| l.iter().find(|(x, _)| *x == lang)).map(|(_, o)| self.name(*o));
        let local = (1..LANGS.len() as u8)
            .filter_map(|lang| {
                let c = tr(self.place_names.get(&n), lang);
                let a = (r.admin != 0xFFFF).then(|| tr(self.admin_names.get(&r.admin), lang)).flatten();
                (c.is_some() || a.is_some()).then(|| rynas_api_types::photos::LocalPlace {
                    lang: LANGS[usize::from(lang)].to_string(),
                    city: c.unwrap_or_else(|| city.clone()),
                    admin: a.or_else(|| admin.clone()),
                })
            })
            .collect();
        Some(Place { city, admin, cc: String::from_utf8_lossy(code).into_owned(), country: self.name(*cname), local })
    }
}

static FILE: OnceLock<PathBuf> = OnceLock::new();
static LOADED: OnceLock<Option<Places>> = OnceLock::new();

/// Sets the places file (once, at start; [`DEFAULT_FILE`] otherwise).
pub fn set_file(p: PathBuf) {
    let _ = FILE.set(p);
}

fn stamp_of(p: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some(format!("{}-{}", m.len(), m.mtime()))
}

fn file() -> PathBuf {
    FILE.get().cloned().unwrap_or_else(|| PathBuf::from(DEFAULT_FILE))
}

/// The places, read on first use; `None` without a usable file (logged once).
pub fn places() -> Option<&'static Places> {
    LOADED
        .get_or_init(|| {
            let p = file();
            let stamp = stamp_of(&p)?;
            match std::fs::read(&p).map_err(|e| e.to_string()).and_then(|b| Places::parse(&b, stamp)) {
                Ok(pl) => Some(pl),
                Err(e) => {
                    tracing::warn!("places: {}: {e}: photos get no place names", p.display());
                    None
                }
            }
        })
        .as_ref()
}

/// Sets the place of asset `id` from its coordinates now.
pub fn set_place(c: &Connection, id: i64) -> Result<(), String> {
    let ll: Option<(Option<f64>, Option<f64>)> = c.query_row("SELECT lat, lon FROM asset WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
    let found = match (ll, places()) {
        (Some((Some(la), Some(lo))), Some(pl)) => pl.lookup(la, lo),
        _ => None,
    };
    let (city, admin, cc, country, local) = match &found {
        Some(p) => (Some(p.city.as_str()), p.admin.as_deref(), Some(p.cc.as_str()), Some(p.country.as_str()), encode_local(&p.local)),
        None => (None, None, None, None, None),
    };
    c.execute(
        "UPDATE asset SET place_city = ?2, place_admin = ?3, place_cc = ?4, place_country = ?5, place_local = ?6
         WHERE id = ?1 AND (place_city IS NOT ?2 OR place_admin IS NOT ?3 OR place_cc IS NOT ?4 OR place_country IS NOT ?5 OR place_local IS NOT ?6)",
        params![id, city, admin, cc, country, local],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// The translated names as stored: one line per language, `lang\tcity\tregion`.
fn encode_local(l: &[rynas_api_types::photos::LocalPlace]) -> Option<String> {
    let clean = |s: &str| s.replace(['\t', '\n'], " ");
    (!l.is_empty()).then(|| l.iter().map(|p| format!("{}\t{}\t{}", p.lang, clean(&p.city), clean(p.admin.as_deref().unwrap_or("")))).collect::<Vec<_>>().join("\n"))
}

fn decode_local(s: Option<String>) -> Vec<rynas_api_types::photos::LocalPlace> {
    s.unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let (lang, city, admin) = (f.next()?, f.next()?, f.next().unwrap_or(""));
            Some(rynas_api_types::photos::LocalPlace { lang: lang.into(), city: city.into(), admin: (!admin.is_empty()).then(|| admin.into()) })
        })
        .collect()
}

/// When the places file is not the one the places were found with: every asset with
/// coordinates is looked up again (a few seconds for a large library), in one transaction.
pub fn refresh(c: &Connection) -> Result<(), String> {
    let done: Option<String> = c.query_row("SELECT value FROM meta WHERE key = 'places'", [], |r| r.get(0)).ok();
    // told from its size and date: at most starts the file (megabytes) is not read at all
    if done.is_some() && done == stamp_of(&file()) {
        return Ok(());
    }
    let Some(pl) = places() else { return Ok(()) };
    if done.as_deref() == Some(pl.stamp.as_str()) {
        return Ok(());
    }
    let tx = c.unchecked_transaction().map_err(|e| e.to_string())?;
    let ids: Vec<i64> = tx
        .prepare("SELECT id FROM asset WHERE (lat IS NOT NULL AND lon IS NOT NULL) OR place_city IS NOT NULL")
        .and_then(|mut st| st.query_map([], |r| r.get(0)).and_then(|it| it.collect()))
        .map_err(|e| e.to_string())?;
    for id in &ids {
        set_place(&tx, *id)?;
    }
    tx.execute("INSERT INTO meta (key, value) VALUES ('places', ?1) ON CONFLICT (key) DO UPDATE SET value = ?1", params![pl.stamp])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    tracing::info!("places: {} photos looked up", ids.len());
    Ok(())
}

/// The place of asset `id`, as found.
pub fn name_of(c: &Connection, id: i64) -> Result<Option<rynas_api_types::photos::PlaceName>, String> {
    use rusqlite::OptionalExtension;
    c.query_row(
        "SELECT place_city, place_admin, place_cc, place_country, place_local FROM asset WHERE id = ?1 AND place_city IS NOT NULL",
        params![id],
        |r| {
            Ok(rynas_api_types::photos::PlaceName {
                city: r.get(0)?,
                admin: r.get(1)?,
                cc: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                country: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                local: decode_local(r.get(4)?),
            })
        },
    )
    .optional()
    .map_err(|e| e.to_string())
}

/// `GET places`: the places of the photos the user reads (stack tops, not archived), most
/// photos first, each with its newest photo as the cover.
pub fn list(c: &Connection, user: &str) -> Result<rynas_api_types::photos::PlaceList, String> {
    use rynas_api_types::photos::{MAX_PLACES, PlaceEntry, PlaceList, PlaceName};
    // SQLite gives the other columns of the row MAX() picked
    let mut st = c
        .prepare_cached(&format!(
            "SELECT a.place_city, a.place_admin, a.place_cc, a.place_country, COUNT(*), MAX(a.taken_at_utc), a.id, a.hash_b3, a.thumb_rev, a.place_local, a.turn
             FROM asset a
             JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
             LEFT JOIN mark k ON k.user = ?1 AND k.asset_id = COALESCE(a.stack_id, a.id)
             WHERE a.place_city IS NOT NULL AND a.taken_at_utc IS NOT NULL AND (a.stack_id IS NULL OR a.stack_id = a.id) AND COALESCE(k.archived, 0) = 0
             GROUP BY a.place_cc, a.place_admin, a.place_city
             ORDER BY COUNT(*) DESC, a.place_city
             LIMIT {MAX_PLACES}"
        ))
        .map_err(|e| e.to_string())?;
    let places = st
        .query_map(params![user], |r| {
            let hash: Option<Vec<u8>> = r.get(7)?;
            Ok(PlaceEntry {
                place: PlaceName {
                    city: r.get(0)?,
                    admin: r.get(1)?,
                    cc: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    country: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    local: decode_local(r.get(9)?),
                },
                items: r.get::<_, i64>(4)?.clamp(0, i64::from(u32::MAX)) as u32,
                cover: Some(r.get(6)?),
                cover_v: crate::timeline::version(hash.as_deref(), r.get(8)?, r.get(10)?),
            })
        })
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| e.to_string())?;
    Ok(PlaceList { places })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A places file with Rome, Milan, a hamlet near Milan and a place near the antimeridian;
    /// Rome and Lombardy have Italian and Russian names.
    pub fn sample() -> Vec<u8> {
        let mut text = Vec::new();
        let mut at = |s: &str| {
            let o = text.len() as u32;
            text.extend(s.as_bytes());
            text.push(0);
            o
        };
        let (it, fj) = (at("Italy"), at("Fiji"));
        let (lazio, lombardy) = (at("Lazio"), at("Lombardy"));
        let (roma, milano, frazione, taveuni) = (at("Rome"), at("Milan"), at("Cascina"), at("Waiyevo"));
        let (roma_it, roma_ru, lombardia_it) = (at("Roma"), at("Рим"), at("Lombardia"));
        let mut b = b"RYGEO2\0\0".to_vec();
        for v in [4u32, 2, 2, text.len() as u32, 2, 1] {
            b.extend(v.to_le_bytes());
        }
        for (c, n) in [(b"IT", it), (b"FJ", fj)] {
            b.extend(c);
            b.extend(n.to_le_bytes());
        }
        for (c, n) in [(0u16, lazio), (0, lombardy)] {
            b.extend(c.to_le_bytes());
            b.extend(n.to_le_bytes());
        }
        for (la, lo, n, a, c) in [(41.89193, 12.51133, roma, 0u16, 0u16), (45.46427, 9.18951, milano, 1, 0), (45.52, 9.25, frazione, 1, 0), (-16.79, 179.98, taveuni, 0xFFFF, 1)] {
            b.extend(((la * 1e5) as i32).to_le_bytes());
            b.extend(((lo * 1e5) as i32).to_le_bytes());
            b.extend(n.to_le_bytes());
            b.extend(a.to_le_bytes());
            b.extend(c.to_le_bytes());
        }
        for (p, lang, n) in [(0u32, 1u8, roma_it), (0, 2, roma_ru)] {
            b.extend(p.to_le_bytes());
            b.push(lang);
            b.extend(n.to_le_bytes());
        }
        b.extend(1u16.to_le_bytes());
        b.push(1u8);
        b.extend(lombardia_it.to_le_bytes());
        b.extend(text);
        b
    }

    #[test]
    fn nearest_place() {
        let p = Places::parse(&sample(), "x".into()).unwrap();
        let roma = p.lookup(41.9028, 12.4964).unwrap();
        assert_eq!((roma.city.as_str(), roma.admin.as_deref(), roma.cc.as_str(), roma.country.as_str()), ("Rome", Some("Lazio"), "IT", "Italy"));
        let local = |l: &str, p: &Place| p.local.iter().find(|x| x.lang == l).map(|x| (x.city.clone(), x.admin.clone()));
        assert_eq!(local("it", &roma), Some(("Roma".into(), Some("Lazio".into()))));
        assert_eq!(local("ru", &roma), Some(("Рим".into(), Some("Lazio".into()))));
        assert_eq!(local("zh", &roma), None);
        let milan = p.lookup(45.47, 9.19).unwrap();
        assert_eq!(milan.city, "Milan");
        // only the region has an Italian name: the town keeps its own
        assert_eq!(local("it", &milan), Some(("Milan".into(), Some("Lombardia".into()))));
        assert_eq!(decode_local(encode_local(&roma.local)), roma.local);
        assert_eq!(p.lookup(45.515, 9.245).unwrap().city, "Cascina");
        // across the antimeridian, no region
        let fj = p.lookup(-16.8, -179.99).unwrap();
        assert_eq!((fj.city.as_str(), fj.admin), ("Waiyevo", None));
        // the open sea, nonsense, the 0,0 of a broken GPS
        assert_eq!(p.lookup(40.0, 5.0), None);
        assert_eq!(p.lookup(f64::NAN, 1.0), None);
        assert_eq!(p.lookup(0.0, 0.0), None);
        assert!(Places::parse(b"nope", String::new()).is_err());
        assert!(Places::parse(&sample()[..40], String::new()).is_err());
    }
}
