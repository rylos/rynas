//! The LL-HLS muxers running and their clients: one muxer per (camera, role) while somebody
//! fetches, holding one [`Lease`] per user who fetched in the last [`IDLE`] (so the camera's
//! viewer count counts HLS users). A muxer's task feeds its [`Segmenter`] from the hub and
//! wakes the requests waiting on it; it ends, dropping its leases and leaving the map,
//! [`IDLE`] after the last request or when the camera's streams stop for good
//! ([`Lease::is_ended`]). No muxer → no task, no timer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rynas_api_types::surveillance::{Camera, StreamRole};
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use super::muxer::Segmenter;
use crate::ingest::{HubItem, Lease, StreamHub};
use crate::live::{self, Live};
use crate::server::Ctx;

/// A user's lease (and a muxer) lives this long after their last request.
pub const IDLE: Duration = Duration::from_secs(30);

type Key = (u64, StreamRole);

/// The muxers by stream.
#[derive(Default)]
pub struct Muxers {
    map: Mutex<HashMap<Key, Arc<Muxer>>>,
}

/// What a muxer holds (behind its lock).
pub struct State {
    pub seg: Segmenter,
    users: HashMap<String, (Lease, Instant)>,
    pub ended: bool,
}

/// One stream's muxer.
pub struct Muxer {
    pub key: Key,
    hub: Arc<StreamHub>,
    state: Mutex<State>,
    /// Bumped at every change (a frame, the end): the waiting requests look again.
    changed: watch::Sender<u64>,
}

impl Muxer {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Ends the muxer: its leases go, waiting requests get no answer.
    fn end(&self) {
        let users = {
            let mut st = self.state();
            st.ended = true;
            std::mem::take(&mut st.users)
        };
        drop(users);
        self.bump();
    }

    /// Users holding a lease now.
    pub fn users(&self) -> usize {
        self.state().users.len()
    }

    /// Waits until `f` answers (`Some`), at most `timeout`; `None` on time out or when the
    /// muxer ended.
    pub async fn wait<T>(&self, timeout: Duration, mut f: impl FnMut(&State) -> Option<T>) -> Option<T> {
        // subscribed before looking: a change after the look wakes the wait
        let mut rx = self.changed.subscribe();
        let deadline = Instant::now() + timeout;
        loop {
            {
                let st = self.state();
                if let Some(v) = f(&st) {
                    return Some(v);
                }
                if st.ended {
                    return None;
                }
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }

    /// Drops the leases of users gone quiet; the next expiry, or `None` when the muxer must
    /// end (nobody left, or the camera's streams stopped for good).
    fn sweep(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut st = self.state();
        if st.ended || st.users.values().any(|(l, _)| l.is_ended()) {
            return None;
        }
        st.users.retain(|u, (_, t)| {
            let keep = *t + IDLE > now;
            if !keep {
                tracing::debug!("live HLS: camera {} {:?} stream: {u} left", self.key.0, self.key.1);
            }
            keep
        });
        st.users.values().map(|(_, t)| *t + IDLE).min()
    }
}

impl Muxers {
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Arc<Muxer>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Muxers running.
    pub fn count(&self) -> usize {
        self.lock().len()
    }

    /// The muxer of a stream, if one runs.
    pub fn get(&self, camera_id: u64, role: StreamRole) -> Option<Arc<Muxer>> {
        self.lock().get(&(camera_id, role)).cloned()
    }

    /// The muxer of `camera`'s `role` stream for a request of `user` (who may watch it, the
    /// camera enabled): started with its task when none runs; the user's lease taken or
    /// refreshed.
    pub fn touch(&self, ctx: &Ctx, camera: &Camera, role: StreamRole, user: &str) -> Arc<Muxer> {
        let key = (camera.id, role);
        let now = Instant::now();
        let mut map = self.lock();
        if let Some(m) = map.get(&key).cloned() {
            let mut st = m.state();
            if !st.ended {
                if let Some(u) = st.users.get_mut(user)
                    && !u.0.is_ended()
                {
                    u.1 = now;
                    drop(st);
                    return m;
                }
                let lease = live::watch(ctx, camera, role);
                if Arc::ptr_eq(&lease.hub, &m.hub) && !lease.is_ended() {
                    tracing::debug!("live HLS: camera {} {role:?} stream: {user} joined", camera.id);
                    st.users.insert(user.to_string(), (lease, now));
                    drop(st);
                    return m;
                }
                // the stream got a new hub (its camera was stopped and started again): a new
                // muxer on it
                drop(st);
                m.end();
                map.remove(&key);
                return self.start(ctx, &mut map, key, lease, user, now);
            }
            drop(st);
            map.remove(&key);
        }
        let lease = live::watch(ctx, camera, role);
        self.start(ctx, &mut map, key, lease, user, now)
    }

    fn start(&self, ctx: &Ctx, map: &mut HashMap<Key, Arc<Muxer>>, key: Key, lease: Lease, user: &str, now: Instant) -> Arc<Muxer> {
        let hub = lease.hub.clone();
        let gop = hub.health().gop_ms.map(|g| u64::from(g) * crate::media::TICKS_PER_MS);
        let mut seg = Segmenter::new(gop);
        // the first segment starts at the prebuffer's newest key frame (as the WebSocket)
        let (pre, rx) = hub.subscribe();
        if let Some(k) = pre.iter().rposition(|f| f.key) {
            for f in &pre[k..] {
                seg.push(f);
            }
        }
        let state = State { seg, users: HashMap::from([(user.to_string(), (lease, now))]), ended: false };
        let m = Arc::new(Muxer { key, hub, state: Mutex::new(state), changed: watch::channel(0).0 });
        tracing::debug!("live HLS: camera {} {:?} stream: muxer started for {user}", key.0, key.1);
        tokio::spawn(run(m.clone(), rx, ctx.live.clone()));
        map.insert(key, m.clone());
        m
    }

    /// A muxer that ended leaves the map (unless another one replaced it).
    fn forget(&self, m: &Arc<Muxer>) {
        let mut map = self.lock();
        if map.get(&m.key).is_some_and(|x| Arc::ptr_eq(x, m)) {
            map.remove(&m.key);
        }
    }
}

/// A muxer's task: frames from the hub into the segmenter; the users' expiry.
async fn run(m: Arc<Muxer>, mut rx: broadcast::Receiver<HubItem>, live: Arc<Live>) {
    while let Some(deadline) = m.sweep() {
        tokio::select! {
            r = rx.recv() => {
                {
                    let mut st = m.state();
                    match r {
                        Ok(HubItem::Frame(f)) => st.seg.push(&f),
                        Ok(HubItem::Lost { .. }) => st.seg.lost(),
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::debug!("live HLS: camera {} {:?} stream: {n} frames skipped", m.key.0, m.key.1);
                            st.seg.lost();
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                m.bump();
            }
            _ = tokio::time::sleep_until(deadline) => {}
        }
    }
    m.end();
    live.hls.muxers.forget(&m);
    tracing::debug!("live HLS: camera {} {:?} stream: muxer ended", m.key.0, m.key.1);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ingest::tests::frame;
    use crate::live::hls::muxer::tests::{BASE, h264_params};
    use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};
    use rynas_api_types::surveillance::{CameraAddress, CameraRights, PermissionEntry, StreamInfo};

    /// A context with camera 1 (a `sub` stream that never connects: no host) and the users
    /// `alice` (administrator), `carol` (playback only) and `bob` (nothing).
    pub(crate) fn ctx(dir: &std::path::Path) -> Ctx {
        let c = crate::db::open(&dir.join(crate::db::FILE)).unwrap();
        let ctx = Ctx::new(c, "9.9.9").unwrap();
        let user = |n: &str, admin| AccessUser { name: n.into(), groups: vec![], admin };
        ctx.access.replace(AccessFile { revision: 1, users: vec![user("alice", true), user("bob", false), user("carol", false)] });
        let rights = CameraRights { playback: true, ..Default::default() };
        ctx.registry.set_grants(vec![PermissionEntry { camera_id: None, kind: rynas_api_types::PrincipalKind::User, name: "carol".into(), rights }]);
        let camera = Camera {
            id: 1,
            name: "Camera 1".into(),
            enabled: true,
            address: CameraAddress { host: String::new(), ..Default::default() },
            streams: vec![StreamInfo { role: StreamRole::Sub, url_path: "/sub".into(), ..Default::default() }],
            ..Default::default()
        };
        ctx.registry.put(crate::camera::Entry { camera, ..Default::default() });
        ctx
    }

    pub(crate) fn camera(ctx: &Ctx) -> Camera {
        ctx.registry.get(1).unwrap().camera
    }

    /// Frames `from..to` (25 fps, GOP 2 s) into camera 1's sub hub.
    pub(crate) fn push(ctx: &Ctx, from: u64, to: u64) {
        let p = h264_params();
        let hub = live::ingest(ctx).hub(1, StreamRole::Sub).expect("a watched stream has a hub");
        for n in from..to {
            hub.push(HubItem::Frame(frame(&p, BASE, n, 50)));
        }
    }

    #[tokio::test]
    async fn starts_from_the_prebuffer_and_answers_a_blocking_wait() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx(d.path());
        let cam = camera(&ctx);
        let muxers = &ctx.live.hls.muxers;
        let m = muxers.touch(&ctx, &cam, StreamRole::Sub, "alice");
        assert_eq!((muxers.count(), m.users(), live::ingest(&ctx).viewers(1)), (1, 1, 1));
        // the same user again: same muxer, same lease
        assert!(Arc::ptr_eq(&m, &muxers.touch(&ctx, &cam, StreamRole::Sub, "alice")));
        assert_eq!(live::ingest(&ctx).viewers(1), 1);
        assert!(m.state().seg.playlist().is_none());
        push(&ctx, 0, 30);
        let two = m.wait(Duration::from_secs(5), |st| (st.seg.last_part() == Some((0, 1))).then_some(())).await;
        assert!(two.is_some(), "two parts of 12 frames");
        // a request for the hinted part waits until it exists
        let hint = m.state().seg.hint();
        assert_eq!(hint, (0, 2));
        let w = {
            let m = m.clone();
            tokio::spawn(async move { m.wait(Duration::from_secs(5), |st| st.seg.part(hint.0, hint.1)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!w.is_finished());
        push(&ctx, 30, 45);
        assert!(w.await.unwrap().is_some());

        // a second muxer user sees what was already there (the prebuffer's newest key frame on)
        let m2 = muxers.touch(&ctx, &cam, StreamRole::Sub, "carol");
        assert!(Arc::ptr_eq(&m, &m2));
        assert_eq!((m.users(), live::ingest(&ctx).viewers(1)), (2, 2));
    }

    #[tokio::test]
    async fn a_new_muxer_starts_at_the_newest_key_frame() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx(d.path());
        let cam = camera(&ctx);
        // a lease of another viewer keeps the stream and its prebuffer
        let _lease = live::watch(&ctx, &cam, StreamRole::Sub);
        push(&ctx, 0, 130);
        let m = ctx.live.hls.muxers.touch(&ctx, &cam, StreamRole::Sub, "alice");
        let pl = m.state().seg.playlist().unwrap();
        // key frame 100 = 4 s
        assert!(pl.contains("#EXT-X-PROGRAM-DATE-TIME:2025-12-15T00:00:04.000Z\n") && !pl.contains(":02.000Z"), "{pl}");
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_users_and_the_muxer_expire() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx(d.path());
        let cam = camera(&ctx);
        let muxers = &ctx.live.hls.muxers;
        let m = muxers.touch(&ctx, &cam, StreamRole::Sub, "alice");
        tokio::time::sleep(Duration::from_secs(20)).await;
        muxers.touch(&ctx, &cam, StreamRole::Sub, "carol");
        assert_eq!(live::ingest(&ctx).viewers(1), 2);
        tokio::time::sleep(Duration::from_secs(11)).await;
        // alice quiet for 31 s: her lease went; carol's stays
        assert_eq!((muxers.count(), m.users(), live::ingest(&ctx).viewers(1)), (1, 1, 1));
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!((muxers.count(), live::ingest(&ctx).viewers(1)), (0, 0));
        assert!(m.state().ended);
        // the next request starts a new muxer
        let m2 = muxers.touch(&ctx, &cam, StreamRole::Sub, "alice");
        assert!(!Arc::ptr_eq(&m, &m2));
    }

    #[tokio::test]
    async fn a_stopped_camera_ends_its_muxer() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ctx(d.path());
        let cam = camera(&ctx);
        let m = ctx.live.hls.muxers.touch(&ctx, &cam, StreamRole::Sub, "alice");
        push(&ctx, 0, 30);
        // camera disabled or deleted
        live::ingest(&ctx).stop(1);
        assert!(m.wait(Duration::from_secs(5), |st| st.ended.then_some(())).await.is_some());
        for _ in 0..100 {
            if ctx.live.hls.muxers.count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ctx.live.hls.muxers.count(), 0);
        assert!(m.state().ended && m.users() == 0);
    }
}
