//! Cameras, streams, settings and permissions on the index (`surv.db`).
//!
//! **Owner: work package F.**
//!
//! - Host and ports are stored as typed (D-SV-CAMHOST); stream URLs as path and query only.
//! - NULL in `camera_setting` = the global default (D-SV-FLEX). In `setting_default`,
//!   `keep_days`/`quota_bytes` 0 in the API = NULL in the index ("no limit"); in
//!   `camera_setting` a 0 is kept as 0 (NULL already means "the default").
//! - The camera's event source: `camera.event_choice`, NULL = the global default. It is read
//!   back as [`Camera::events`] (`auto` when NULL) and as `overrides.event_source` (so the
//!   interface can show "default"); written from `overrides.event_source` when given, else
//!   from `events` when it is not `auto`. `driver_events` is the driver that really runs,
//!   `event_offers` what the last probe found.
//! - Never a credential column.

use std::collections::HashMap;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use rynas_api_types::PrincipalKind;
use rynas_api_types::surveillance::{
    Camera, CameraAddress, CameraInput, CameraRights, EventDriver, EventSourceChoice, EventSourceOffer, PermissionEntry, Permissions, ProbeResult, Settings,
    SettingsOverride, StreamInfo, StreamRole, VideoCodec,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

fn err(e: rusqlite::Error) -> String {
    e.to_string()
}

/// An enum's serde name (`"onvif_pull"`), the form the index keeps.
fn enc<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

fn dec<T: DeserializeOwned>(s: &str) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(s.to_string())).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(e)))
}

fn dec_opt<T: DeserializeOwned>(s: Option<String>) -> rusqlite::Result<Option<T>> {
    s.map(|s| dec(&s)).transpose()
}

fn u16o(v: Option<i64>) -> Option<u16> {
    v.map(|p| p as u16)
}

fn u32o(v: Option<i64>) -> Option<u32> {
    v.map(|p| p as u32)
}

const CAMERA_COLS: &str =
    "id, name, enabled, vendor, model, firmware, host, http_port, https_port, onvif_port, onvif_path, rtsp_port, driver_events, driver_ctl, tls_pin, clock_offset_ms, event_choice, rtsp_port_auto, auto_restart, restart";

fn camera_row(r: &Row) -> rusqlite::Result<Camera> {
    let choice: Option<EventSourceChoice> = dec_opt(r.get(16)?)?;
    Ok(Camera {
        id: r.get::<_, i64>(0)? as u64,
        name: r.get(1)?,
        enabled: r.get::<_, i64>(2)? != 0,
        vendor: r.get(3)?,
        model: r.get(4)?,
        firmware: r.get(5)?,
        address: CameraAddress {
            host: r.get(6)?,
            http_port: r.get::<_, i64>(7)? as u16,
            https_port: u16o(r.get(8)?),
            onvif_port: u16o(r.get(9)?),
            onvif_path: r.get(10)?,
            rtsp_port: u16o(r.get(11)?),
        },
        event_driver: dec(&r.get::<_, String>(12)?)?,
        control: dec(&r.get::<_, String>(13)?)?,
        tls_pin: r.get(14)?,
        clock_offset_ms: r.get(15)?,
        events: choice.unwrap_or_default(),
        overrides: SettingsOverride { event_source: choice, ..Default::default() },
        rtsp_port_detected: r.get::<_, i64>(17)? != 0 && r.get::<_, Option<i64>>(11)?.is_some(),
        auto_restart: r.get::<_, i64>(18)? != 0,
        restart: crate::restart::Stored::parse(r.get::<_, Option<String>>(19)?.as_deref()).last,
        ..Default::default()
    })
}

fn streams(c: &Connection) -> Result<HashMap<u64, Vec<StreamInfo>>, String> {
    let mut st = c
        .prepare("SELECT camera_id, role, url_path, codec, width, height, fps, gop_ms, bitrate, audio_codec FROM stream ORDER BY camera_id, role")
        .map_err(err)?;
    let rows = st
        .query_map([], |r| {
            let codec: Option<VideoCodec> = dec_opt(r.get(3)?)?;
            Ok((
                r.get::<_, i64>(0)? as u64,
                StreamInfo {
                    role: dec(&r.get::<_, String>(1)?)?,
                    url_path: r.get(2)?,
                    codec: codec.unwrap_or_default(),
                    width: u32o(r.get(4)?),
                    height: u32o(r.get(5)?),
                    fps: r.get::<_, Option<f64>>(6)?.map(|f| f as f32),
                    gop_ms: u32o(r.get(7)?),
                    bitrate: u32o(r.get(8)?),
                    audio_codec: r.get(9)?,
                },
            ))
        })
        .map_err(err)?;
    let mut m: HashMap<u64, Vec<StreamInfo>> = HashMap::new();
    for row in rows {
        let (id, s) = row.map_err(err)?;
        m.entry(id).or_default().push(s);
    }
    Ok(m)
}

fn overrides(c: &Connection) -> Result<HashMap<u64, SettingsOverride>, String> {
    let mut st = c
        .prepare(
            "SELECT camera_id, record_mode, record_stream, pre_s, post_s, quiet_timeout_s, merge_gap_s, max_clip_s, keep_days, quota_bytes, audio,
                    quiet_warn_h, folder_id, limit_action FROM camera_setting",
        )
        .map_err(err)?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                SettingsOverride {
                    record_mode: dec_opt(r.get(1)?)?,
                    record_stream: dec_opt(r.get(2)?)?,
                    pre_s: u32o(r.get(3)?),
                    post_s: u32o(r.get(4)?),
                    quiet_timeout_s: u32o(r.get(5)?),
                    merge_gap_s: u32o(r.get(6)?),
                    max_clip_s: u32o(r.get(7)?),
                    keep_days: u32o(r.get(8)?),
                    quota_bytes: r.get::<_, Option<i64>>(9)?.map(|q| q as u64),
                    audio: r.get::<_, Option<i64>>(10)?.map(|a| a != 0),
                    event_source: None,
                    quiet_warn_h: u32o(r.get(11)?),
                    folder_id: r.get::<_, Option<i64>>(12)?.map(|v| v as u64),
                    limit_action: dec_opt(r.get(13)?)?,
                },
            ))
        })
        .map_err(err)?;
    rows.map(|r| r.map_err(err)).collect()
}

/// Every camera, by id, with its streams, overrides and effective settings
/// (`credentials_set` is the caller's: the store never knows).
pub fn cameras(c: &Connection) -> Result<Vec<Camera>, String> {
    let d = defaults(c)?;
    let mut streams = streams(c)?;
    let mut overrides = overrides(c)?;
    let mut st = c.prepare(&format!("SELECT {CAMERA_COLS} FROM camera WHERE removed_ms IS NULL ORDER BY id")).map_err(err)?;
    let rows = st.query_map([], camera_row).map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        let mut cam = row.map_err(err)?;
        cam.streams = streams.remove(&cam.id).unwrap_or_default();
        let choice = cam.overrides.event_source;
        cam.overrides = overrides.remove(&cam.id).unwrap_or_default();
        cam.overrides.event_source = choice;
        cam.effective = d.with(&cam.overrides);
        out.push(cam);
    }
    Ok(out)
}

/// One camera.
pub fn one(c: &Connection, id: u64) -> Result<Option<Camera>, String> {
    Ok(cameras(c)?.into_iter().find(|cam| cam.id == id))
}

fn parse_offers(s: &str) -> Vec<EventSourceOffer> {
    serde_json::from_str(s).unwrap_or_default()
}

/// What each camera's last probe offered as event sources.
pub fn offers(c: &Connection) -> Result<HashMap<u64, Vec<EventSourceOffer>>, String> {
    let mut st = c.prepare("SELECT id, event_offers FROM camera WHERE removed_ms IS NULL").map_err(err)?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, parse_offers(&r.get::<_, String>(1)?)))).map_err(err)?;
    rows.map(|r| r.map_err(err)).collect()
}

/// One camera's offers (empty when never probed or unknown).
pub fn offers_of(c: &Connection, id: u64) -> Result<Vec<EventSourceOffer>, String> {
    let s: Option<String> = c.query_row("SELECT event_offers FROM camera WHERE id = ?1", params![id as i64], |r| r.get(0)).optional().map_err(err)?;
    Ok(s.map(|s| parse_offers(&s)).unwrap_or_default())
}

/// The event source a camera input asks for; `None`: the global default.
fn choice_of(input: &CameraInput) -> Option<EventSourceChoice> {
    input.overrides.event_source.or((input.events != EventSourceChoice::Auto).then_some(input.events))
}

fn write_streams(c: &Connection, id: u64, streams: &[StreamInfo]) -> Result<(), String> {
    for role in [StreamRole::Main, StreamRole::Sub] {
        if !streams.iter().any(|s| s.role == role) {
            c.execute("DELETE FROM stream WHERE camera_id = ?1 AND role = ?2", params![id as i64, enc(&role)]).map_err(err)?;
        }
    }
    for s in streams {
        let codec = (s.codec != VideoCodec::Unknown).then(|| enc(&s.codec));
        // a new path makes the measured values stale; the same path keeps them where the
        // input has none
        c.execute(
            "INSERT INTO stream (camera_id, role, url_path, codec, width, height, fps, gop_ms, bitrate, audio_codec)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (camera_id, role) DO UPDATE SET
               codec = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.codec, codec) ELSE excluded.codec END,
               width = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.width, width) ELSE excluded.width END,
               height = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.height, height) ELSE excluded.height END,
               fps = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.fps, fps) ELSE excluded.fps END,
               gop_ms = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.gop_ms, gop_ms) ELSE excluded.gop_ms END,
               bitrate = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.bitrate, bitrate) ELSE excluded.bitrate END,
               audio_codec = CASE WHEN url_path = excluded.url_path THEN COALESCE(excluded.audio_codec, audio_codec) ELSE excluded.audio_codec END,
               url_path = excluded.url_path",
            params![
                id as i64,
                enc(&s.role),
                s.url_path,
                codec,
                s.width.map(i64::from),
                s.height.map(i64::from),
                s.fps.map(f64::from),
                s.gop_ms.map(i64::from),
                s.bitrate.map(i64::from),
                s.audio_codec
            ],
        )
        .map_err(err)?;
    }
    Ok(())
}

fn write_overrides(c: &Connection, id: u64, o: &SettingsOverride) -> Result<(), String> {
    c.execute(
        "INSERT OR REPLACE INTO camera_setting (camera_id, record_mode, record_stream, pre_s, post_s, quiet_timeout_s, merge_gap_s, max_clip_s,
             keep_days, quota_bytes, audio, quiet_warn_h, folder_id, limit_action) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            id as i64,
            o.record_mode.map(|v| enc(&v)),
            o.record_stream.map(|v| enc(&v)),
            o.pre_s.map(i64::from),
            o.post_s.map(i64::from),
            o.quiet_timeout_s.map(i64::from),
            o.merge_gap_s.map(i64::from),
            o.max_clip_s.map(i64::from),
            o.keep_days.map(i64::from),
            o.quota_bytes.map(|q| q as i64),
            o.audio.map(i64::from),
            o.quiet_warn_h.map(i64::from),
            o.folder_id.map(|v| v as i64),
            o.limit_action.map(|v| enc(&v))
        ],
    )
    .map_err(err)?;
    Ok(())
}

/// Inserts a camera; returns its id. Vendor, model and firmware come from `input.probed`.
pub fn insert(c: &Connection, input: &CameraInput) -> Result<u64, String> {
    let tx = c.unchecked_transaction().map_err(err)?;
    let p = input.probed.clone().unwrap_or_default();
    let a = &input.address;
    tx.execute(
        // the id above every id ever given (index migration 3): a deleted camera's id, under
        // which rynasd may still hold sealed credentials, never comes back
        "INSERT INTO camera (id, name, enabled, vendor, model, firmware, host, http_port, https_port, onvif_port, onvif_path, rtsp_port, driver_ctl,
             event_choice, auto_restart) VALUES (max(ifnull((SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'camera_id_max'), 0), ifnull((SELECT max(id) FROM camera), 0)) + 1,
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            input.name,
            input.enabled,
            p.vendor,
            p.model,
            p.firmware,
            a.host,
            a.http_port,
            a.https_port,
            a.onvif_port,
            a.onvif_path,
            a.rtsp_port,
            enc(&input.control),
            choice_of(input).map(|v| enc(&v)),
            input.auto_restart.unwrap_or(true)
        ],
    )
    .map_err(err)?;
    let id = tx.last_insert_rowid() as u64;
    write_streams(&tx, id, &input.streams)?;
    write_overrides(&tx, id, &input.overrides)?;
    tx.commit().map_err(err)?;
    Ok(id)
}

/// Updates a camera; `false` when it does not exist. A new host or HTTPS port drops the
/// pinned certificate; a new address or control protocol drops the probe's offers (the
/// supervisor probes again).
pub fn update(c: &Connection, id: u64, input: &CameraInput) -> Result<bool, String> {
    let tx = c.unchecked_transaction().map_err(err)?;
    let old: Option<(CameraAddress, String)> = tx
        .query_row("SELECT host, http_port, https_port, onvif_port, onvif_path, rtsp_port, driver_ctl FROM camera WHERE id = ?1", params![id as i64], |r| {
            Ok((
                CameraAddress {
                    host: r.get(0)?,
                    http_port: r.get::<_, i64>(1)? as u16,
                    https_port: u16o(r.get(2)?),
                    onvif_port: u16o(r.get(3)?),
                    onvif_path: r.get(4)?,
                    rtsp_port: u16o(r.get(5)?),
                },
                r.get(6)?,
            ))
        })
        .optional()
        .map_err(err)?;
    let Some((old, ctl)) = old else { return Ok(false) };
    let a = &input.address;
    let drop_pin = old.host != a.host || old.https_port != a.https_port;
    let drop_offers = drop_pin || old.http_port != a.http_port || old.onvif_port != a.onvif_port || old.onvif_path != a.onvif_path || ctl != enc(&input.control);
    tx.execute(
        // the port read from the camera stays marked as such while the edit keeps it
        "UPDATE camera SET name = ?2, enabled = ?3, host = ?4, http_port = ?5, https_port = ?6, onvif_port = ?7, onvif_path = ?8,
             rtsp_port_auto = CASE WHEN rtsp_port IS ?9 THEN rtsp_port_auto ELSE 0 END, rtsp_port = ?9, driver_ctl = ?10, event_choice = ?11, tls_pin = CASE WHEN ?12 THEN NULL ELSE tls_pin END,
             event_offers = CASE WHEN ?13 THEN '[]' ELSE event_offers END, auto_restart = ifnull(?14, auto_restart) WHERE id = ?1",
        params![
            id as i64,
            input.name,
            input.enabled,
            a.host,
            a.http_port,
            a.https_port,
            a.onvif_port,
            a.onvif_path,
            a.rtsp_port,
            enc(&input.control),
            choice_of(input).map(|v| enc(&v)),
            drop_pin,
            drop_offers,
            input.auto_restart
        ],
    )
    .map_err(err)?;
    write_streams(&tx, id, &input.streams)?;
    write_overrides(&tx, id, &input.overrides)?;
    tx.commit().map_err(err)?;
    Ok(true)
}

/// Deletes a camera and its rows (cascade); `false` when it did not exist.
pub fn delete(c: &Connection, id: u64) -> Result<bool, String> {
    Ok(c.execute("DELETE FROM camera WHERE id = ?1", params![id as i64]).map_err(err)? > 0)
}

/// Removes a camera but keeps its recordings (`DELETE cameras/{id}?recordings=keep`): the row
/// stays, marked removed at `now_ms` and disabled, with its streams, clips, recordings, locks,
/// permissions and audit; its own settings, snoozes, webhooks and manual-recording choices go.
/// Without any recording the camera is deleted outright.
/// `false` when it did not exist (or was removed already).
pub fn remove_keep(c: &Connection, id: u64, now_ms: u64) -> Result<bool, String> {
    let tx = c.unchecked_transaction().map_err(err)?;
    let has: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM recording WHERE camera_id = ?1)", params![id as i64], |r| r.get(0)).map_err(err)?;
    let n = if has {
        let n = tx
            .execute("UPDATE camera SET removed_ms = ?2, enabled = 0, state = 'disabled' WHERE id = ?1 AND removed_ms IS NULL", params![id as i64, now_ms as i64])
            .map_err(err)?;
        if n > 0 {
            for t in ["camera_setting", "manual_use", "snooze", "webhook"] {
                tx.execute(&format!("DELETE FROM {t} WHERE camera_id = ?1"), params![id as i64]).map_err(err)?;
            }
        }
        n
    } else {
        tx.execute("DELETE FROM camera WHERE id = ?1 AND removed_ms IS NULL", params![id as i64]).map_err(err)?
    };
    tx.commit().map_err(err)?;
    Ok(n > 0)
}

/// The removed cameras whose recordings were kept: (id, name, removed at, bytes left).
pub fn removed(c: &Connection) -> Result<Vec<(u64, String, u64, u64)>, String> {
    let mut st = c
        .prepare(
            "SELECT c.id, c.name, c.removed_ms, (SELECT ifnull(sum(bytes), 0) FROM recording r WHERE r.camera_id = c.id) \
             FROM camera c WHERE c.removed_ms IS NOT NULL ORDER BY c.name, c.id",
        )
        .map_err(err)?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64))).map_err(err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(err)
}

/// Deletes the removed cameras left without any recording (after retention); returns their
/// ids.
pub fn purge_removed(c: &Connection) -> Result<Vec<u64>, String> {
    let mut st = c
        .prepare("SELECT id FROM camera WHERE removed_ms IS NOT NULL AND NOT EXISTS (SELECT 1 FROM recording r WHERE r.camera_id = camera.id)")
        .map_err(err)?;
    let ids = st.query_map([], |r| r.get::<_, i64>(0)).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?;
    for id in &ids {
        c.execute("DELETE FROM camera WHERE id = ?1", params![id]).map_err(err)?;
    }
    Ok(ids.into_iter().map(|i| i as u64).collect())
}

/// Marks a camera's credentials revoked at `at_ms` (its address changed: the credentials sealed
/// in rynasd before then were given for the old one); `0` clears the mark (new credentials
/// delivered or removed).
pub fn set_creds_revoked(c: &Connection, id: u64, at_ms: u64) -> Result<(), String> {
    c.execute("UPDATE camera SET creds_revoked = ?2 WHERE id = ?1", params![id as i64, at_ms as i64]).map_err(err)?;
    Ok(())
}

/// The cameras whose stored credentials are revoked, with when (Unix ms).
pub fn creds_revoked(c: &Connection) -> Result<Vec<(u64, u64)>, String> {
    let mut st = c.prepare("SELECT id, creds_revoked FROM camera WHERE creds_revoked != 0").map_err(err)?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))).map_err(err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(err)
}

/// Keeps what a probe read: identity (where not empty), clock offset, the certificate (only
/// when none is pinned yet), the event-source offers, the control protocol (when none was
/// set), the RTSP port (when the camera has none: marked as read from the camera) and the
/// streams (when the camera has none). `false` when the camera does not exist.
pub fn set_probed(c: &Connection, id: u64, r: &ProbeResult) -> Result<bool, String> {
    let tx = c.unchecked_transaction().map_err(err)?;
    let offers = serde_json::to_string(&r.event_sources).map_err(|e| e.to_string())?;
    let n = tx
        .execute(
            "UPDATE camera SET vendor = CASE WHEN ?2 <> '' THEN ?2 ELSE vendor END, model = CASE WHEN ?3 <> '' THEN ?3 ELSE model END,
                 firmware = CASE WHEN ?4 <> '' THEN ?4 ELSE firmware END, clock_offset_ms = COALESCE(?5, clock_offset_ms),
                 tls_pin = COALESCE(tls_pin, ?6), event_offers = ?7,
                 driver_ctl = CASE WHEN driver_ctl = 'none' AND ?8 IS NOT NULL THEN ?8 ELSE driver_ctl END,
                 rtsp_port_auto = CASE WHEN rtsp_port IS NULL AND ?9 IS NOT NULL THEN 1 ELSE rtsp_port_auto END,
                 rtsp_port = COALESCE(rtsp_port, ?9) WHERE id = ?1",
            params![
                id as i64,
                r.identity.vendor,
                r.identity.model,
                r.identity.firmware,
                r.clock_offset_ms,
                r.tls_pin,
                offers,
                r.drivers.first().map(enc),
                r.rtsp_port
            ],
        )
        .map_err(err)?;
    if n == 0 {
        return Ok(false);
    }
    let have: i64 = tx.query_row("SELECT COUNT(*) FROM stream WHERE camera_id = ?1", params![id as i64], |r| r.get(0)).map_err(err)?;
    if have == 0 && !r.streams.is_empty() {
        write_streams(&tx, id, &r.streams)?;
    }
    tx.commit().map_err(err)?;
    Ok(true)
}

/// [`set_probed`] for what a probe of the camera at address `at` read, and the camera after it.
/// `None` when the camera went or moved while the probe ran: another host's certificate and
/// offers must not be kept for it.
pub fn keep_probed(c: &Connection, id: u64, at: &CameraAddress, r: &ProbeResult) -> Result<Option<Camera>, String> {
    // the RTSP port may have been read from the camera meanwhile
    let probed_at = |a: &CameraAddress| CameraAddress { rtsp_port: None, ..a.clone() };
    if one(c, id)?.is_none_or(|now| probed_at(&now.address) != probed_at(at)) || !set_probed(c, id, r)? {
        return Ok(None);
    }
    one(c, id)
}

/// Sets the RTSP port read from the camera (`crate::rtsp_port`), marked as such; not a user's
/// address change (the credentials stay). Writes nothing when the camera already has that port
/// from the camera; `false` then, or when the camera does not exist.
pub fn set_rtsp_port(c: &Connection, id: u64, port: u16) -> Result<bool, String> {
    let n = c
        .execute(
            "UPDATE camera SET rtsp_port = ?2, rtsp_port_auto = 1 WHERE id = ?1 AND (rtsp_port IS NOT ?2 OR rtsp_port_auto = 0)",
            params![id as i64, port],
        )
        .map_err(err)?;
    Ok(n > 0)
}

/// [`set_rtsp_port`] for a port read from the camera at address `at`, and the camera after it.
/// `None` when nothing was written: the camera had that port already, went, moved, or its port
/// was changed while the camera was asked (a port the user typed stays).
pub fn keep_rtsp_port(c: &Connection, id: u64, at: &CameraAddress, port: u16) -> Result<Option<Camera>, String> {
    if one(c, id)?.is_none_or(|now| now.address != *at) || !set_rtsp_port(c, id, port)? {
        return Ok(None);
    }
    one(c, id)
}

/// The driver that runs now (resolved by the supervisor).
pub fn set_driver(c: &Connection, id: u64, d: EventDriver) -> Result<(), String> {
    c.execute("UPDATE camera SET driver_events = ?2 WHERE id = ?1", params![id as i64, enc(&d)]).map_err(err)?;
    Ok(())
}

/// Every camera's restart state (`crate::restart`), by id; cameras never restarted are left out.
pub fn restarts(c: &Connection) -> Result<HashMap<u64, crate::restart::Stored>, String> {
    let mut st = c.prepare("SELECT id, restart FROM camera WHERE restart IS NOT NULL AND removed_ms IS NULL").map_err(err)?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))).map_err(err)?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, s) = row.map_err(err)?;
        out.insert(id, crate::restart::Stored::parse(Some(&s)));
    }
    Ok(out)
}

/// Keeps camera `id`'s restart state; `false` when the camera does not exist.
pub fn set_restart(c: &Connection, id: u64, s: &crate::restart::Stored) -> Result<bool, String> {
    let json = serde_json::to_string(s).map_err(|e| e.to_string())?;
    Ok(c.execute("UPDATE camera SET restart = ?2 WHERE id = ?1", params![id as i64, json]).map_err(err)? > 0)
}

/// The global settings (`setting_default`).
pub fn defaults(c: &Connection) -> Result<Settings, String> {
    c.query_row(
        "SELECT record_mode, record_stream, pre_s, post_s, quiet_timeout_s, merge_gap_s, max_clip_s, keep_days, quota_bytes, audio, event_source,
                quiet_warn_h, folder_id, limit_action FROM setting_default WHERE id = 1",
        [],
        |r| {
            Ok(Settings {
                record_mode: dec(&r.get::<_, String>(0)?)?,
                record_stream: dec(&r.get::<_, String>(1)?)?,
                pre_s: r.get::<_, i64>(2)? as u32,
                post_s: r.get::<_, i64>(3)? as u32,
                quiet_timeout_s: r.get::<_, i64>(4)? as u32,
                merge_gap_s: r.get::<_, i64>(5)? as u32,
                max_clip_s: r.get::<_, i64>(6)? as u32,
                keep_days: r.get::<_, Option<i64>>(7)?.unwrap_or(0) as u32,
                quota_bytes: r.get::<_, Option<i64>>(8)?.unwrap_or(0) as u64,
                audio: r.get::<_, i64>(9)? != 0,
                event_source: dec(&r.get::<_, String>(10)?)?,
                quiet_warn_h: r.get::<_, i64>(11)? as u32,
                folder_id: r.get::<_, i64>(12)? as u64,
                limit_action: dec(&r.get::<_, String>(13)?)?,
            })
        },
    )
    .map_err(err)
}

/// Replaces the global settings.
pub fn set_defaults(c: &Connection, s: &Settings) -> Result<(), String> {
    c.execute(
        "UPDATE setting_default SET record_mode = ?1, record_stream = ?2, pre_s = ?3, post_s = ?4, quiet_timeout_s = ?5, merge_gap_s = ?6,
             max_clip_s = ?7, keep_days = NULLIF(?8, 0), quota_bytes = NULLIF(?9, 0), audio = ?10, event_source = ?11, quiet_warn_h = ?12,
             folder_id = ?13, limit_action = ?14 WHERE id = 1",
        params![
            enc(&s.record_mode),
            enc(&s.record_stream),
            s.pre_s,
            s.post_s,
            s.quiet_timeout_s,
            s.merge_gap_s,
            s.max_clip_s,
            s.keep_days,
            s.quota_bytes as i64,
            s.audio,
            enc(&s.event_source),
            s.quiet_warn_h,
            s.folder_id as i64,
            enc(&s.limit_action)
        ],
    )
    .map_err(err)?;
    Ok(())
}

/// The permission table: grants on every camera first, then by camera; users before groups
/// (the order of [`PrincipalKind`]), then by name.
pub fn permissions(c: &Connection) -> Result<Permissions, String> {
    let mut st = c
        .prepare(
            "SELECT camera_id, principal_kind, principal, live, playback, export, ptz, alerts, manage FROM perm
             ORDER BY ifnull(camera_id, 0), principal_kind = 'group', principal",
        )
        .map_err(err)?;
    let rows = st
        .query_map([], |r| {
            let b = |i: usize| -> rusqlite::Result<bool> { Ok(r.get::<_, i64>(i)? != 0) };
            Ok(PermissionEntry {
                camera_id: r.get::<_, Option<i64>>(0)?.map(|c| c as u64),
                kind: dec::<PrincipalKind>(&r.get::<_, String>(1)?)?,
                name: r.get(2)?,
                rights: CameraRights { live: b(3)?, playback: b(4)?, export: b(5)?, ptz: b(6)?, alerts: b(7)?, manage: b(8)? },
            })
        })
        .map_err(err)?;
    Ok(Permissions { entries: rows.collect::<Result<_, _>>().map_err(err)? })
}

/// Replaces the permission table (one transaction).
pub fn set_permissions(c: &Connection, p: &Permissions) -> Result<(), String> {
    let tx = c.unchecked_transaction().map_err(err)?;
    tx.execute("DELETE FROM perm", []).map_err(err)?;
    for e in &p.entries {
        let r = e.rights;
        tx.execute(
            "INSERT INTO perm (camera_id, principal_kind, principal, live, playback, export, ptz, alerts, manage) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![e.camera_id.map(|c| c as i64), enc(&e.kind), e.name, r.live, r.playback, r.export, r.ptz, r.alerts, r.manage],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::{CameraDriver, EventKind, ProbedIdentity, RecordMode};

    fn db() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        (d, c)
    }

    /// A deleted camera's id never comes back (rynasd's sealed credentials are by id); the
    /// revoked mark round-trips.
    #[test]
    fn camera_ids_are_never_reused() {
        let (_d, c) = db();
        let a = insert(&c, &input()).unwrap();
        let b = insert(&c, &input()).unwrap();
        assert!(delete(&c, b).unwrap() && delete(&c, a).unwrap());
        let next = insert(&c, &input()).unwrap();
        assert!(next > b, "{next} reuses a deleted id (last {b})");
        set_creds_revoked(&c, next, 1_700_000_000_000).unwrap();
        assert_eq!(creds_revoked(&c).unwrap(), vec![(next, 1_700_000_000_000)]);
        set_creds_revoked(&c, next, 0).unwrap();
        assert!(creds_revoked(&c).unwrap().is_empty());
    }

    fn input() -> CameraInput {
        CameraInput {
            name: "Door".into(),
            enabled: true,
            address: CameraAddress { host: "192.0.2.10".into(), http_port: 88, onvif_port: Some(888), ..Default::default() },
            control: CameraDriver::Foscam,
            events: EventSourceChoice::Polling,
            streams: vec![StreamInfo { role: StreamRole::Main, url_path: "/videoMain".into(), ..Default::default() }],
            overrides: SettingsOverride { pre_s: Some(10), keep_days: Some(0), ..Default::default() },
            probed: Some(ProbedIdentity { vendor: "Foscam".into(), model: "FI9900P".into(), firmware: "2.x".into(), name: "Front door".into() }),
            auto_restart: None,
        }
    }

    /// The automatic restart: on for a new camera unless asked otherwise, kept by an edit that
    /// does not name it, and on for every camera of an index made before it (migration 11).
    #[test]
    fn auto_restart_defaults_on_and_migrates_on() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let id = insert(&c, &input()).unwrap();
        assert!(one(&c, id).unwrap().unwrap().auto_restart);
        let off = insert(&c, &CameraInput { auto_restart: Some(false), ..input() }).unwrap();
        assert!(!one(&c, off).unwrap().unwrap().auto_restart);
        assert!(update(&c, off, &input()).unwrap());
        assert!(!one(&c, off).unwrap().unwrap().auto_restart, "an edit without it keeps it");
        assert!(update(&c, off, &CameraInput { auto_restart: Some(true), ..input() }).unwrap());
        assert!(one(&c, off).unwrap().unwrap().auto_restart);
        // the restart state reads back with the camera
        let s = crate::restart::Stored::sent(42, Some("ann"));
        assert!(set_restart(&c, id, &s).unwrap());
        assert_eq!(one(&c, id).unwrap().unwrap().restart, s.last);
        assert_eq!(restarts(&c).unwrap().get(&id), Some(&s));
        assert!(!set_restart(&c, 999, &s).unwrap());
        // an index of schema 10 with a camera: migrated with the restart on
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(crate::db::FILE);
        {
            let c = crate::db::open(&p).unwrap();
            insert(&c, &CameraInput { auto_restart: Some(false), ..input() }).unwrap();
            c.execute_batch("ALTER TABLE camera DROP COLUMN restart; ALTER TABLE camera DROP COLUMN auto_restart; PRAGMA user_version = 10;").unwrap();
        }
        let c = crate::db::open(&p).unwrap();
        assert_eq!(crate::db::schema(&c).unwrap(), crate::db::SCHEMA);
        let cams = cameras(&c).unwrap();
        assert!(cams.len() == 1 && cams[0].auto_restart && cams[0].restart.is_none());
    }

    #[test]
    fn cameras_round_trip_with_overrides_resolved() {
        let (_d, c) = db();
        let id = insert(&c, &input()).unwrap();
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.name.as_str(), cam.vendor.as_str(), cam.address.onvif_port, cam.control), ("Door", "Foscam", Some(888), CameraDriver::Foscam));
        assert_eq!((cam.events, cam.overrides.event_source), (EventSourceChoice::Polling, Some(EventSourceChoice::Polling)));
        // a camera's 0 days is its own value (no limit), not the default
        assert_eq!((cam.effective.pre_s, cam.effective.post_s, cam.effective.keep_days), (10, 5, 0));
        assert_eq!(cam.streams.len(), 1);
        assert_eq!(cam.event_driver, EventDriver::Auto);
        assert!(offers_of(&c, id).unwrap().is_empty());

        // measured values stay while the path does; a new address drops pin and offers
        c.execute("UPDATE stream SET gop_ms = 2000", []).unwrap();
        c.execute("UPDATE camera SET tls_pin = 'ab', event_offers = '[{\"driver\":\"foscam_poll\"}]'", []).unwrap();
        let mut i = input();
        i.events = EventSourceChoice::Auto;
        i.streams.push(StreamInfo { role: StreamRole::Sub, url_path: "/videoSub".into(), ..Default::default() });
        assert!(update(&c, id, &i).unwrap());
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.events, cam.overrides.event_source), (EventSourceChoice::Auto, None));
        assert_eq!((cam.streams[0].gop_ms, cam.streams.len(), cam.tls_pin.as_deref()), (Some(2000), 2, Some("ab")));
        assert_eq!(offers_of(&c, id).unwrap().len(), 1);
        i.address.host = "192.0.2.11".into();
        i.streams = vec![StreamInfo { role: StreamRole::Main, url_path: "/other".into(), ..Default::default() }];
        assert!(update(&c, id, &i).unwrap());
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.streams.len(), cam.streams[0].gop_ms, cam.tls_pin), (1, None, None));
        assert!(offers_of(&c, id).unwrap().is_empty());

        assert!(!update(&c, 99, &i).unwrap());
        assert!(delete(&c, id).unwrap() && !delete(&c, id).unwrap());
        assert!(cameras(&c).unwrap().is_empty());
    }

    #[test]
    fn a_probe_fills_what_is_missing() {
        let (_d, c) = db();
        let mut i = input();
        i.probed = None;
        i.control = CameraDriver::None;
        i.streams.clear();
        let id = insert(&c, &i).unwrap();
        let r = ProbeResult {
            identity: ProbedIdentity { vendor: "ABUS".into(), ..Default::default() },
            drivers: vec![CameraDriver::Isapi, CameraDriver::Onvif],
            event_sources: vec![EventSourceOffer { driver: EventDriver::Isapi, kinds: vec![EventKind::Pir] }],
            streams: vec![StreamInfo { role: StreamRole::Main, url_path: "/Streaming/Channels/101".into(), ..Default::default() }],
            clock_offset_ms: Some(1500),
            tls_pin: Some("cd".into()),
            ..Default::default()
        };
        assert!(set_probed(&c, id, &r).unwrap());
        set_driver(&c, id, EventDriver::Isapi).unwrap();
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.vendor.as_str(), cam.control, cam.clock_offset_ms, cam.tls_pin.as_deref()), ("ABUS", CameraDriver::Isapi, 1500, Some("cd")));
        assert_eq!((cam.streams.len(), cam.event_driver), (1, EventDriver::Isapi));
        assert_eq!(offers(&c).unwrap()[&id], r.event_sources);
        assert!(!set_probed(&c, 99, &r).unwrap());
        // a probe that ends after the camera moved keeps nothing
        let later = ProbeResult { identity: ProbedIdentity { vendor: "Other".into(), ..Default::default() }, ..Default::default() };
        let elsewhere = CameraAddress { host: "192.0.2.99".into(), ..cam.address.clone() };
        assert!(keep_probed(&c, id, &elsewhere, &later).unwrap().is_none());
        assert_eq!(one(&c, id).unwrap().unwrap().vendor, "ABUS");
        let read = CameraAddress { rtsp_port: Some(8554), ..cam.address.clone() };
        assert_eq!(keep_probed(&c, id, &read, &later).unwrap().unwrap().vendor, "Other");
    }

    /// A port read from the camera fills a missing one (marked), never a typed one; an edit
    /// that keeps it keeps the mark, one that changes it clears it.
    #[test]
    fn the_rtsp_port_read_from_the_camera_is_marked() {
        let (_d, c) = db();
        let id = insert(&c, &input()).unwrap();
        let probed = ProbeResult { drivers: vec![CameraDriver::Foscam], rtsp_port: Some(88), ..Default::default() };
        assert!(set_probed(&c, id, &probed).unwrap());
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.address.rtsp_port, cam.rtsp_port_detected), (Some(88), true));
        // a later probe naming another port does not overwrite it
        assert!(set_probed(&c, id, &ProbeResult { rtsp_port: Some(554), ..probed.clone() }).unwrap());
        assert_eq!(one(&c, id).unwrap().unwrap().address.rtsp_port, Some(88));
        // the same port again: nothing written
        assert!(!set_rtsp_port(&c, id, 88).unwrap());
        assert!(set_rtsp_port(&c, id, 8554).unwrap());
        assert!(!set_rtsp_port(&c, 99, 8554).unwrap());
        // an answer of the camera kept only while its address is the one asked
        let asked = one(&c, id).unwrap().unwrap().address;
        let typed = CameraAddress { rtsp_port: Some(10554), ..asked.clone() };
        assert!(keep_rtsp_port(&c, id, &typed, 554).unwrap().is_none());
        assert!(keep_rtsp_port(&c, 99, &asked, 554).unwrap().is_none());
        assert_eq!(keep_rtsp_port(&c, id, &asked, 554).unwrap().unwrap().address.rtsp_port, Some(554));
        assert!(set_rtsp_port(&c, id, 8554).unwrap());
        // an edit that keeps the port keeps the mark
        let mut i = input();
        i.address.rtsp_port = Some(8554);
        assert!(update(&c, id, &i).unwrap());
        assert!(one(&c, id).unwrap().unwrap().rtsp_port_detected);
        // typed by hand
        i.address.rtsp_port = Some(10554);
        assert!(update(&c, id, &i).unwrap());
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.address.rtsp_port, cam.rtsp_port_detected), (Some(10554), false));
        assert!(set_probed(&c, id, &probed).unwrap());
        assert_eq!(one(&c, id).unwrap().unwrap().address.rtsp_port, Some(10554));
        // cleared: no port, no mark
        i.address.rtsp_port = None;
        assert!(update(&c, id, &i).unwrap());
        let cam = one(&c, id).unwrap().unwrap();
        assert_eq!((cam.address.rtsp_port, cam.rtsp_port_detected), (None, false));
    }

    #[test]
    fn settings_and_permissions_round_trip() {
        let (_d, c) = db();
        assert_eq!(defaults(&c).unwrap(), Settings::default());
        let s = Settings { record_mode: RecordMode::Continuous, keep_days: 0, quota_bytes: 1 << 40, event_source: EventSourceChoice::OnvifPullpoint, quiet_warn_h: 48, ..Default::default() };
        set_defaults(&c, &s).unwrap();
        assert_eq!(defaults(&c).unwrap(), s);
        let kd: Option<i64> = c.query_row("SELECT keep_days FROM setting_default", [], |r| r.get(0)).unwrap();
        assert_eq!(kd, None, "0 days = NULL in the index");

        let id = insert(&c, &input()).unwrap();
        let live = CameraRights { live: true, ..Default::default() };
        let p = Permissions {
            entries: vec![
                PermissionEntry { camera_id: None, kind: PrincipalKind::User, name: "ann".into(), rights: live },
                PermissionEntry { camera_id: None, kind: PrincipalKind::Group, name: "family".into(), rights: CameraRights::ALL },
                PermissionEntry { camera_id: Some(id), kind: PrincipalKind::User, name: "bob".into(), rights: live },
            ],
        };
        set_permissions(&c, &p).unwrap();
        assert_eq!(permissions(&c).unwrap(), p);
        // a duplicate rolls the whole table back
        let mut dup = p.clone();
        dup.entries.push(dup.entries[0].clone());
        assert!(set_permissions(&c, &dup).is_err());
        assert_eq!(permissions(&c).unwrap(), p);
    }
}
