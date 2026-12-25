//! The camera registry: every configured camera with its live state, in RAM, loaded from the
//! index at start and kept in step with every change the API makes (the API writes the index
//! first, then the registry). Nothing here is written to disk while idle: health, walk tests and
//! measured stream values stay in RAM (§4.2, D-SV-IDLE).
//!
//! **Owner: work package F** (with [`supervisor`], [`rights`], [`store`], `crate::health`,
//! `crate::probe` and `crate::api::cameras`/`crate::api::settings`).
//!
//! [`init`] (the daemon's start): the registry from the index, the supervisor attached, the
//! enabled count into `Activity` (the daemon stays resident while a camera is enabled) and a
//! source started for each enabled camera (those without credentials show
//! `no_credentials` until rynasd delivers them; `api::internal` then calls
//! [`supervisor::Supervisor::start`] for each camera whose credentials changed).

use std::collections::BTreeMap;
use std::sync::RwLock;

use rusqlite::Connection;
use rynas_api_types::surveillance::{Camera, CameraHealth, EventDriver, EventSourceOffer, PermissionEntry, Settings, WalkTest};
use tokio::sync::Notify;

use crate::drivers::{NormalizedEvent, now_ms};
use crate::health::Tracker;
use crate::server::Ctx;

pub mod rights;
pub mod store;
pub mod supervisor;

/// Most events a walk test keeps (newest first).
pub const WALK_MAX: usize = 50;

/// One camera and what is known about it now.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub camera: Camera,
    /// The health indicator and what it learns (RAM only).
    pub tracker: Tracker,
    /// The last walk test (RAM only).
    pub walk: Option<WalkTest>,
    /// What the camera's last probe offered as event sources (empty: probe before picking).
    pub offers: Vec<EventSourceOffer>,
}

impl Entry {
    /// A walk test runs at `now_ms`.
    pub fn walking(&self, now_ms: u64) -> bool {
        self.walk.as_ref().is_some_and(|w| w.running && now_ms < w.until_ms)
    }

    /// The event source should run: the camera is enabled, or a walk test listens.
    pub fn wanted(&self, now_ms: u64) -> bool {
        self.camera.enabled || self.walking(now_ms)
    }
}

/// Every camera, by id.
#[derive(Debug, Default)]
pub struct Registry {
    cameras: RwLock<BTreeMap<u64, Entry>>,
    defaults: RwLock<Settings>,
    /// The `perm` table (D-SV-PERM), read on every request.
    grants: RwLock<Vec<PermissionEntry>>,
    /// Woken when a walk test changes (its long-poll readers wait on it).
    walk_changed: Notify,
    /// Streams and recorders (V2): their state goes into [`Registry::health`].
    pipeline: std::sync::OnceLock<std::sync::Arc<crate::pipeline::Pipeline>>,
    /// Removed cameras whose recordings were kept: id → (last name, removed at). Not
    /// cameras any more (no source, no recorder, not in [`Registry::list`]); their recordings
    /// stay browsable ([`Registry::removed`]).
    removed: RwLock<BTreeMap<u64, (String, u64)>>,
}

/// Reads the removed cameras again (after a removal that kept recordings, or a cleanup that
/// deleted the last recording of one).
pub async fn refresh_removed(ctx: &Ctx) {
    match crate::server::with_db(ctx, store::removed).await {
        Ok(v) => ctx.registry.set_removed(v.into_iter().map(|(id, name, at, _)| (id, (name, at))).collect()),
        Err(e) => tracing::warn!("removed cameras: {}", e.2),
    }
}

/// Loads the registry and starts the sources (the daemon's start; tests attach fake drivers
/// with [`supervisor::Supervisor::attach_with`] first).
pub fn init(ctx: &Ctx) -> Result<(), String> {
    {
        let c = ctx.db.lock().unwrap_or_else(|e| e.into_inner());
        ctx.registry.fill(&c)?;
    }
    ctx.supervisor.attach(ctx);
    ctx.activity.set_enabled(ctx.registry.enabled());
    ctx.supervisor.start_all();
    Ok(())
}

impl Registry {
    /// The registry from the index.
    pub fn load(conn: &Connection) -> Result<Self, String> {
        let r = Self::default();
        r.fill(conn)?;
        Ok(r)
    }

    /// Reads cameras, settings, offers and grants from the index again; the live state of the
    /// cameras still there stays.
    pub fn fill(&self, conn: &Connection) -> Result<(), String> {
        let cameras = store::cameras(conn)?;
        let mut offers = store::offers(conn)?;
        let defaults = store::defaults(conn)?;
        let grants = store::permissions(conn)?.entries;
        let mut map = self.cameras.write().unwrap_or_else(|e| e.into_inner());
        let mut old = std::mem::take(&mut *map);
        for camera in cameras {
            let mut e = old.remove(&camera.id).unwrap_or_default();
            e.offers = offers.remove(&camera.id).unwrap_or_default();
            e.camera = camera;
            map.insert(e.camera.id, e);
        }
        *self.defaults.write().unwrap_or_else(|e| e.into_inner()) = defaults;
        *self.grants.write().unwrap_or_else(|e| e.into_inner()) = grants;
        drop(map);
        self.set_removed(store::removed(conn)?.into_iter().map(|(id, name, at, _)| (id, (name, at))).collect());
        Ok(())
    }

    /// Replaces the removed cameras kept for their recordings; the grants of cameras gone for
    /// good go with them (the index cascades).
    pub fn set_removed(&self, v: BTreeMap<u64, (String, u64)>) {
        let mut there: std::collections::BTreeSet<u64> = v.keys().copied().collect();
        *self.removed.write().unwrap_or_else(|e| e.into_inner()) = v;
        there.extend(self.cameras.read().unwrap_or_else(|e| e.into_inner()).keys());
        self.grants.write().unwrap_or_else(|e| e.into_inner()).retain(|g| g.camera_id.is_none_or(|c| there.contains(&c)));
    }

    /// A removed camera kept for its recordings: its last name.
    pub fn removed(&self, id: u64) -> Option<String> {
        self.removed.read().unwrap_or_else(|e| e.into_inner()).get(&id).map(|r| r.0.clone())
    }

    /// Every removed camera kept for its recordings: (id, last name, removed at).
    pub fn removed_list(&self) -> Vec<(u64, String, u64)> {
        self.removed.read().unwrap_or_else(|e| e.into_inner()).iter().map(|(id, (n, at))| (*id, n.clone(), *at)).collect()
    }

    /// A configured camera, or a removed one kept for its recordings.
    pub fn playable(&self, id: u64) -> bool {
        self.contains(id) || self.removed.read().unwrap_or_else(|e| e.into_inner()).contains_key(&id)
    }

    /// One camera.
    pub fn get(&self, id: u64) -> Option<Entry> {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
    }

    /// Every camera, by id.
    pub fn list(&self) -> Vec<Entry> {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// Whether a camera with this id exists (rynasd's secrets delivery drops the others).
    pub fn contains(&self, id: u64) -> bool {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).contains_key(&id)
    }

    /// Adds or replaces a camera's entry.
    pub fn put(&self, entry: Entry) {
        self.cameras.write().unwrap_or_else(|e| e.into_inner()).insert(entry.camera.id, entry);
    }

    /// Adds or replaces a camera as the index has it, keeping its live state; `offers`
    /// replaces the probe's offers when given.
    pub fn upsert(&self, camera: Camera, offers: Option<Vec<EventSourceOffer>>) {
        let mut map = self.cameras.write().unwrap_or_else(|e| e.into_inner());
        let e = map.entry(camera.id).or_default();
        e.camera = camera;
        if let Some(o) = offers {
            e.offers = o;
        }
    }

    /// Changes camera `id` in place; `None` when it does not exist.
    pub fn update<R>(&self, id: u64, f: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        self.cameras.write().unwrap_or_else(|e| e.into_inner()).get_mut(&id).map(f)
    }

    /// Removes a camera; returns it. Its grants stay until [`refresh_removed`] says whether its
    /// recordings were kept: whoever could play them still can.
    pub fn remove(&self, id: u64) -> Option<Entry> {
        self.cameras.write().unwrap_or_else(|e| e.into_inner()).remove(&id)
    }

    /// Cameras enabled (the daemon stays resident while there is one).
    pub fn enabled(&self) -> u32 {
        self.cameras.read().unwrap_or_else(|e| e.into_inner()).values().filter(|e| e.camera.enabled).count() as u32
    }

    /// The global settings.
    pub fn defaults(&self) -> Settings {
        self.defaults.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces the global settings (after the index has them); every camera's effective
    /// settings follow.
    pub fn set_defaults(&self, s: Settings) {
        let mut map = self.cameras.write().unwrap_or_else(|e| e.into_inner());
        for e in map.values_mut() {
            e.camera.effective = s.with(&e.camera.overrides);
        }
        *self.defaults.write().unwrap_or_else(|e| e.into_inner()) = s;
    }

    /// The permission table.
    pub fn grants(&self) -> Vec<PermissionEntry> {
        self.grants.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Replaces the permission table (after the index has it).
    pub fn set_grants(&self, g: Vec<PermissionEntry>) {
        *self.grants.write().unwrap_or_else(|e| e.into_inner()) = g;
    }

    /// The health of camera `id` at `now_ms` ("quiet too long" and the colour re-evaluated).
    pub fn health(&self, id: u64, now_ms: u64) -> Option<CameraHealth> {
        self.update(id, |e| {
            if !e.wanted(now_ms) {
                e.tracker.disabled();
            }
            e.tracker.refresh(now_ms, e.camera.effective.quiet_warn_h);
            let mut h = e.tracker.health.clone();
            h.camera_id = id;
            h.clock_offset_ms = e.camera.clock_offset_ms;
            if h.event_driver == EventDriver::Auto {
                h.event_driver = e.camera.event_driver;
            }
            h
        })
        .map(|mut h| {
            if let Some(p) = self.pipeline.get() {
                p.decorate(&mut h);
            }
            h
        })
    }

    /// Connects the streams and recorders (once), for [`Registry::health`].
    pub fn set_pipeline(&self, p: std::sync::Arc<crate::pipeline::Pipeline>) {
        let _ = self.pipeline.set(p);
    }

    /// An event of camera `id` from its `driver`: into the health tracker and, while a walk
    /// test runs, the walk test (its readers are woken).
    pub fn on_event(&self, id: u64, driver: EventDriver, ev: &NormalizedEvent) {
        let now = now_ms();
        let walked = self.update(id, |e| {
            e.tracker.event(ev);
            if !e.walking(now) {
                return false;
            }
            if let Some(w) = e.walk.as_mut() {
                w.events.insert(0, ev.to_raw(driver));
                w.events.truncate(WALK_MAX);
                if !w.kinds_seen.contains(&ev.kind) {
                    w.kinds_seen.push(ev.kind);
                }
            }
            true
        });
        if walked == Some(true) {
            self.walk_changed.notify_waiters();
        }
    }

    /// Camera `id`'s walk test as readers see it (`running` false once its time is up); an
    /// empty one when none ran.
    pub fn walk(&self, id: u64, now_ms: u64) -> Option<WalkTest> {
        self.update(id, |e| match e.walk.as_mut() {
            Some(w) => {
                if w.running && now_ms >= w.until_ms {
                    w.running = false;
                }
                w.clone()
            }
            None => WalkTest { camera_id: id, ..Default::default() },
        })
    }

    /// Woken when a walk test changes.
    pub fn walk_changed(&self) -> &Notify {
        &self.walk_changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::{CameraAddress, CameraInput, CameraState, EventKind, SettingsOverride};

    #[test]
    fn keeps_cameras_by_id() {
        let r = Registry::default();
        let mut e = Entry::default();
        e.camera.id = 2;
        e.camera.enabled = true;
        r.put(e.clone());
        e.camera.id = 1;
        e.camera.enabled = false;
        r.put(e);
        assert_eq!(r.list().iter().map(|e| e.camera.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(r.enabled(), 1);
        assert!(r.contains(2) && r.remove(2).is_some() && !r.contains(2));
        assert_eq!(r.defaults(), Settings::default());
    }

    #[test]
    fn loads_from_the_index_and_follows_the_defaults() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let input = CameraInput {
            name: "Door".into(),
            enabled: true,
            address: CameraAddress { host: "192.0.2.10".into(), http_port: 80, ..Default::default() },
            overrides: SettingsOverride { pre_s: Some(10), ..Default::default() },
            ..Default::default()
        };
        let id = store::insert(&c, &input).unwrap();
        let r = Registry::load(&c).unwrap();
        assert_eq!((r.enabled(), r.get(id).unwrap().camera.effective.pre_s), (1, 10));
        r.set_defaults(Settings { pre_s: 3, post_s: 9, ..Default::default() });
        let e = r.get(id).unwrap().camera.effective;
        assert_eq!((e.pre_s, e.post_s), (10, 9), "the camera's own pre-roll stays, the post-roll follows");
        // the live state survives a reload
        r.update(id, |e| e.tracker.health.last_event_ms = Some(5));
        r.fill(&c).unwrap();
        assert_eq!(r.get(id).unwrap().tracker.health.last_event_ms, Some(5));
    }

    #[test]
    fn a_walk_test_collects_events_while_it_runs() {
        let r = Registry::default();
        let mut e = Entry::default();
        e.camera.id = 1;
        r.put(e);
        let now = now_ms();
        let ev = |kind| NormalizedEvent { camera: 1, kind, active: true, topic: "t".into(), raw: "<x/>".into(), received_at_ms: now, camera_time: None, pulse: false };
        r.on_event(1, EventDriver::Isapi, &ev(EventKind::Motion));
        assert_eq!(r.walk(1, now).unwrap().events.len(), 0, "no test running");
        r.update(1, |e| e.walk = Some(WalkTest { camera_id: 1, running: true, started_ms: now, until_ms: now + 60_000, ..Default::default() }));
        assert!(r.get(1).unwrap().wanted(now), "a walk test wants the source even on a disabled camera");
        for _ in 0..WALK_MAX + 5 {
            r.on_event(1, EventDriver::Isapi, &ev(EventKind::Pir));
        }
        r.on_event(1, EventDriver::Isapi, &ev(EventKind::Motion));
        let w = r.walk(1, now).unwrap();
        assert_eq!((w.events.len(), w.events[0].kind, w.kinds_seen.clone()), (WALK_MAX, EventKind::Motion, vec![EventKind::Pir, EventKind::Motion]));
        assert!(!r.walk(1, now + 60_000).unwrap().running, "time is up");
        let h = r.health(1, now).unwrap();
        assert_eq!((h.camera_id, h.state, h.last_event_ms), (1, CameraState::Disabled, Some(now)));
    }
}
