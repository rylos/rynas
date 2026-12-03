//! Search (M3, D-PH-SEARCH): words and `filter:value` terms turned into one SQL condition on
//! the timeline's rows (`a` the asset, `k` the asking user's marks, `?1` the user), so a search
//! is shown, scrolled and opened as a timeline. Every term must hold.
//!
//! - words: the start of a word of the path (folders and file name), the camera or the lens
//!   (FTS5, accents ignored);
//! - `date:` `2024`, `2024-05`, `2024-05-17` or a range `2023-06..2024-02` (the photos' own
//!   local time);
//! - `type:` `photo`, `video`, `live`, `raw`;
//! - `favorite:yes|no`;
//! - `camera:`, `lens:`, `folder:` (also `path:`, `file:`): words of that field only;
//! - `album:` the start of the name of one of the user's albums;
//! - `rating:3` three stars or more (`rating:0`: none), `description:` words of the
//!   description only (free words find descriptions too);
//! - `place:` words of the place found for the coordinates (town, region, English country);
//! - `duplicate:yes` files with the same bytes as another one the user reads;
//! - `person:` a person by the user's name for them (part of it) or by number (crate::people).
//!
//! Italian names of the filters and values are accepted too (`data:`, `tipo:foto`,
//! `preferito:sì`…). Values go into the SQL as literals, quoted and escaped here: nothing the
//! user types is ever SQL.

/// The condition of a search, `"1"` for an empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cond(pub String);

/// Why a search cannot be run (shown to the user).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad(pub String);

/// Longest search accepted, in bytes.
pub const MAX_QUERY: usize = 512;
/// Most terms in a search.
const MAX_TERMS: usize = 16;

/// `text` as an SQL string literal.
pub fn sql_str(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `word` as an FTS5 prefix term (a string, so no FTS5 syntax inside it counts).
fn fts_term(word: &str) -> String {
    format!("\"{}\"*", word.replace('"', "\"\""))
}

/// The words of a value as FTS5 sees them: anything but letters and digits splits.
fn words(value: &str) -> Vec<String> {
    value.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// The terms of a search: spaces split, `"…"` keeps a phrase together (also as a value:
/// `folder:"summer 2024"`).
fn terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in q.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The filter a key names, by its English or Italian name.
fn key(k: &str) -> Option<&'static str> {
    Some(match k.to_lowercase().as_str() {
        "date" | "data" => "date",
        "type" | "tipo" => "type",
        "favorite" | "fav" | "preferito" | "preferiti" => "favorite",
        "camera" | "fotocamera" => "camera",
        "lens" | "obiettivo" => "lens",
        "folder" | "path" | "file" | "cartella" | "percorso" => "path",
        "album" => "album",
        "rating" | "stars" | "valutazione" | "stelle" => "rating",
        "description" | "caption" | "descrizione" | "didascalia" => "text",
        "place" | "city" | "country" | "luogo" | "città" | "citta" | "paese" => "place",
        "duplicate" | "duplicates" | "duplicato" | "duplicati" => "duplicate",
        "person" | "people" | "persona" | "persone" | "chi" | "who" => "person",
        _ => return None,
    })
}

/// A date of the search: (first second, first second after), local time.
fn day_range(v: &str) -> Option<(i64, i64)> {
    let parts: Vec<&str> = v.split('-').collect();
    let num = |s: &str, len: usize| (s.len() == len && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u32>().ok()).flatten();
    let y = num(parts.first()?, 4)? as i32;
    let d = crate::timeline::days;
    match parts.len() {
        1 => Some((d(y, 1, 1) * 86_400, d(y + 1, 1, 1) * 86_400)),
        2 => {
            let m = num(parts[1], 2).filter(|m| (1..=12).contains(m))?;
            crate::timeline::month_range(&format!("{y:04}-{m:02}"))
        }
        3 => {
            let m = num(parts[1], 2).filter(|m| (1..=12).contains(m))?;
            let day = num(parts[2], 2).filter(|v| (1..=31).contains(v))?;
            let start = d(y, m, day);
            // 31 February and the like
            (crate::timeline::civil(start) == (y, m, day)).then_some((start * 86_400, (start + 1) * 86_400))
        }
        _ => None,
    }
}

fn date_cond(v: &str) -> Option<String> {
    let (from, to) = match v.split_once("..") {
        Some((a, b)) => (day_range(a)?.0, day_range(b)?.1),
        None => day_range(v)?,
    };
    (from < to).then(|| format!("(a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60 >= {from} AND a.taken_at_utc + COALESCE(a.taken_tz, 0) * 60 < {to})"))
}

fn type_cond(v: &str) -> Option<&'static str> {
    Some(match v.to_lowercase().as_str() {
        "photo" | "photos" | "foto" | "image" | "immagine" => "a.kind <> 'video'",
        "video" | "videos" => "a.kind = 'video'",
        "live" | "motion" => "(a.kind = 'live' OR a.motion_length > 0)",
        "raw" => "(a.stack_kind = 'raw' OR a.mime LIKE 'image/x-%')",
        _ => return None,
    })
}

fn yes_no(v: &str) -> Option<bool> {
    match v.to_lowercase().as_str() {
        "yes" | "true" | "1" | "si" | "sì" => Some(true),
        "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// The condition of the search `q`.
pub fn parse(q: &str) -> Result<Cond, Bad> {
    if q.len() > MAX_QUERY {
        return Err(Bad(format!("at most {MAX_QUERY} characters")));
    }
    let ts = terms(q);
    if ts.len() > MAX_TERMS {
        return Err(Bad(format!("at most {MAX_TERMS} terms")));
    }
    let mut sql: Vec<String> = Vec::new();
    let mut fts: Vec<String> = Vec::new();
    for t in ts {
        let filter = t.split_once(':').and_then(|(k, v)| key(k).map(|k| (k, v)));
        match filter {
            Some((_, "")) => {}
            Some(("date", v)) => sql.push(date_cond(v).ok_or_else(|| Bad(format!("date: {v}: YYYY, YYYY-MM, YYYY-MM-DD or a range a..b")))?),
            Some(("type", v)) => sql.push(type_cond(v).ok_or_else(|| Bad(format!("type: {v}: photo, video, live or raw")))?.to_string()),
            Some(("favorite", v)) => {
                let yes = yes_no(v).ok_or_else(|| Bad(format!("favorite: {v}: yes or no")))?;
                sql.push(if yes { "k.favorite = 1".into() } else { "COALESCE(k.favorite, 0) = 0".into() });
            }
            Some(("duplicate", v)) => {
                let yes = yes_no(v).ok_or_else(|| Bad(format!("duplicate: {v}: yes or no")))?;
                // the same bytes as another file (BLAKE3) among the ones the user reads
                let dup = "a.hash_b3 IN (SELECT x.hash_b3 FROM asset x JOIN library_reader r3 ON r3.library_id = x.library_id AND r3.user = ?1
                           WHERE x.hash_b3 IS NOT NULL GROUP BY x.hash_b3 HAVING COUNT(*) > 1)";
                sql.push(if yes { dup.to_string() } else { format!("NOT ({dup})") });
            }
            Some(("rating", v)) => {
                let n: u8 = v.trim_start_matches(">=").parse().ok().filter(|n| *n <= 5).ok_or_else(|| Bad(format!("rating: {v}: 0 to 5")))?;
                // an edit, else the file's XMP
                let r = "COALESCE((SELECT e.rating FROM asset_edit e WHERE e.asset_id = COALESCE(a.stack_id, a.id)),
                         (SELECT t.rating FROM asset t WHERE t.id = COALESCE(a.stack_id, a.id)), 0)";
                sql.push(if n == 0 { format!("{r} = 0") } else { format!("{r} >= {n}") });
            }
            Some(("person", v)) => sql.push(crate::people::search_cond(v, "?1")),
            Some(("album", v)) => sql.push(format!(
                "COALESCE(a.stack_id, a.id) IN (SELECT x.asset_id FROM album_asset x JOIN album b ON b.id = x.album_id
                 WHERE b.owner = ?1 AND b.kind = 'manual' AND lower(b.name) LIKE {} ESCAPE '\\')",
                sql_str(&format!("{}%", like_escape(&v.to_lowercase())))
            )),
            Some((col, v)) => {
                let ws = words(v);
                if ws.is_empty() {
                    continue;
                }
                fts.push(format!("{col} : ({})", ws.iter().map(|w| fts_term(w)).collect::<Vec<_>>().join(" AND ")));
            }
            None => fts.extend(words(&t).iter().map(|w| fts_term(w))),
        }
    }
    if !fts.is_empty() {
        sql.push(format!("a.id IN (SELECT rowid FROM asset_fts WHERE asset_fts MATCH {})", sql_str(&fts.join(" AND "))));
    }
    Ok(Cond(if sql.is_empty() { "1".into() } else { sql.join(" AND ") }))
}

/// `text` for a `LIKE … ESCAPE '\'`.
pub fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_and_phrases() {
        assert_eq!(terms(r#"mare  folder:"summer 2024" type:video"#), ["mare", "folder:summer 2024", "type:video"]);
        assert_eq!(words("IMG_2024-05 Città"), ["img", "2024", "05", "città"]);
    }

    #[test]
    fn conditions() {
        assert_eq!(parse("").unwrap().0, "1");
        assert_eq!(parse("   ").unwrap().0, "1");
        let c = parse("Mare camera:canon").unwrap().0;
        assert!(c.contains(r#"MATCH '"mare"* AND camera : ("canon"*)'"#), "{c}");
        let c = parse("type:video favorite:yes").unwrap().0;
        assert_eq!(c, "a.kind = 'video' AND k.favorite = 1");
        // Italian names
        assert_eq!(parse("tipo:foto preferito:no").unwrap().0, "a.kind <> 'video' AND COALESCE(k.favorite, 0) = 0");
        // an unknown key is a word
        assert!(parse("foo:bar").unwrap().0.contains(r#""foo"* AND "bar"*"#));
        assert!(parse("date:2024-13").is_err() && parse("type:sound").is_err() && parse("favorite:maybe").is_err());
        assert!(parse("date:2024-02-30").is_err());
        assert!(parse(&"a ".repeat(17)).is_err());
        assert!(parse(&"x".repeat(MAX_QUERY + 1)).is_err());
    }

    #[test]
    fn dates() {
        let y = crate::timeline::days(2024, 1, 1) * 86_400;
        let c = parse("date:2024").unwrap().0;
        assert!(c.contains(&format!(">= {y}")) && c.contains(&format!("< {}", crate::timeline::days(2025, 1, 1) * 86_400)), "{c}");
        let c = parse("data:2023-06..2024-02").unwrap().0;
        assert!(c.contains(&format!(">= {}", crate::timeline::days(2023, 6, 1) * 86_400)));
        assert!(c.contains(&format!("< {}", crate::timeline::days(2024, 3, 1) * 86_400)));
        let c = parse("date:2024-02-29").unwrap().0;
        assert!(c.contains(&format!("< {}", crate::timeline::days(2024, 3, 1) * 86_400)));
        // a range the wrong way round finds nothing rather than everything
        assert!(parse("date:2024..2023").is_err());
    }

    #[test]
    fn nothing_typed_is_sql_or_fts_syntax() {
        let c = parse(r#"it's "a"b NEAR(x) camera:o'neil album:50%_off"#).unwrap().0;
        // quotes doubled inside one SQL literal per value
        assert!(c.contains("o''neil") || c.contains("\"o\"* AND \"neil\""), "{c}");
        assert!(c.contains(r"50\%\_off%"), "{c}");
        // FTS operators typed by the user are words inside quotes
        assert!(c.contains(r#""near"*"#), "{c}");
        let open = c.matches('\'').count();
        assert_eq!(open % 2, 0, "balanced SQL quotes: {c}");
    }
}
