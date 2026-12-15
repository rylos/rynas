# UI audit tools

Headless-Chromium checks of the built-in UI against a local, fake-hardware instance. Used by the
quality reviews (docs/quality/). Nothing here touches the host system or a running NAS.

    tools/ui-audit/start.sh            # rynasd --dry-system + rynas-web on 127.0.0.1:18600
    GENERIC=1 tools/ui-audit/start.sh 18611   # a plain PC: no Synology screens may appear (G8d)
    QNAP=1 tools/ui-audit/start.sh 18612      # a fake QNAP HS-251: Hardware > Front panel appears only here
    python3 -I tools/ui-audit/scroll_audit.py        # G7: anything that scrolls sideways (ROUTES, LANGS, WIDTHS, ROUTE_TIMEOUT; a line per route)
    python3 -I tools/ui-audit/audit.py it light 9401 # every view: overflow, clipping, raw keys, English in it
    python3 -I tools/ui-audit/probe.py nav:/storage w:1024 shot:storage "document.title"   # lang:it switches and reloads
    python3 -I tools/ui-audit/idle_dom.py 30         # pages left alone must not rebuild (exit 1 if one does)
    tools/ui-audit/stop.sh

- UPS page: `FAKE_UPS=ol|ob|lb|none` adds `fake_upsd.py` (status, `LIST CMD`, `INSTCMD`) and NUT
  files in the dry root; `FAKE_UPS_CMDS=all|quick|none` picks the offered battery tests,
  `FAKE_UPS_BACKEND=synodeb` the synodeb backend (see `start.sh`; its simulated
  `synodeb-ups netserver` keeps state in the dry root, `FAKE_SYNODEB_VERSION=4.5` shows the
  update note); `FAKE_NUT_VERSION=2.8.1` makes the simulated NUT old, so UPS setup's "Test"
  step shows "needs a newer NUT" and "Update NUT". The UPS page is the 4th tab of
  `/hardware` (`#hwt-t3`): the route audits only see the first tab.
- Docker page and widget: `FAKE_DOCKER=1` adds `fakedocker.py` (a fake Engine API on
  `rt-<port>/docker.sock`: a rynas stack `media` with its folder in the dry root, a Portainer
  stack, an untracked unhealthy one, Portainer itself, images with an update available) and
  points rynasd's `--docker-socket` at it; without it rynasd never contacts a Docker socket.
  The running fake containers borrow this machine's `docker-*.scope` cgroup ids (read only) so
  the stats sampler shows real CPU/memory (`FAKE_DOCKER_CGROUPS=0` turns it off). rynasd checks
  administrators from the system groups: the instance adds a login named after the current Unix
  user (same password) whose primary group is the admin group; probes use it with
  `AUDIT_USER=$(id -un)`. Routes like `/docker:2` (scroll_audit) open the page's third tab.
- Apps & Plugins (`/apps`, tabs `/apps:1` … `/apps:4`): rynasd reads the repository's `apps/`
  catalogue (`--apps-dir`). With `FAKE_DOCKER=1` and `AUDIT_USER=$(id -un)` the wizard installs
  for real under `--dry-system`: the stack files land in the dry root, compose only logs.
- Web access (`/network/web-access`, tabs `:1` routes, `:2` domains, `:3` certificate): `FAKE_CADDY=1` adds
  `fakecaddy.py`, a fake admin socket of rynas-caddy (`GET /config/`, `POST /load`; no Caddy, no
  port) passed to rynasd as `--caddy-admin`, so the engine shows installed and running and the
  defaults are applied; `FAKE_CADDY=refuse` fails every load (the error state). With
  `FAKE_DOCKER=1` installs through web access add routes. Without it rynasd sees no proxy.
- Remote access (`/network/remote-access`): `FAKE_TAILSCALE=running|login|expiring` adds
  `faketailscale.py` (a fake tailscaled LocalAPI: `GET /localapi/v0/status` and `/prefs`) passed as
  `--tailscale-socket`, and the CLI path in the dry root, so the page shows Tailscale connected
  (a LAN subnet waiting for approval, an update), logged out with a login address and QR code, or
  with the key expiring. Changes are only logged (`--dry-system`). The routes need an
  administrator for rynasd: start with `ADMIN=1` (or `FAKE_DOCKER=1`) and use `AUDIT_USER=$(id -un)`.
  Without it the page offers Install.
- Login `tester` / `correct-horse` (`users.toml`, a test-only account of the local instance).
- `BASE` changes the instance URL; `AUDIT_OUT` the output folder (default `target/ui-audit`:
  results, screenshots, browser profiles). Keep it on disk, not on a RAM tmpfs.
- Run one browser at a time (each Chromium takes 0.5-1 GB).
- `idle_dom.py [seconds] [--views /hardware:1,/storage] [--limit N] [-v]`: each view (`:n` clicks
  the n-th tab) is watched while idle with a MutationObserver; polls and pushed updates may change
  text and classes, but more than N (default 20) elements removed and re-created fails the view
  (lost hover, focus, scroll, identify blink). `-v` lists the requests and events of the window,
  to find what rebuilt. The fake tree's fans drift a few rpm per write, so `hardware.status` is
  pushed every 10 s as on a real unit.
- `discard_refresh.py`: stage a change (a snapshot job, the removal of a user), press the pending
  bar's Discard: the page must drop the pending state without F5 (exit 1 otherwise).
- `drive.py <script.py>`: scripted review of a few views. The script defines `async def run(d)`
  (signed in already) and uses `d.width/lang/nav/btn/type/esc/js/audit/shot/dialog_text`;
  `d.fake_btrfs()` (a btrfs `/volume1`, shares on btrfs), `d.fake_trial("boot"|"booted")` (the
  network migration planned for, or done at, this boot) and `d.answer(url_re, json)` rewrite
  answers in the page for states the dry instance cannot reach (see its docstring).
- `perf.py <label>`: how fast the UI starts and changes page, repeatable: login and dashboard
  cold/warm, every main page, the Files page, the endpoints; three scenarios (desktop, CPU 4x +
  Wi-Fi, CPU 6x + weak link), as a plain-HTTP LAN site (the browser only sees gzip there). Serve
  what a NAS serves: `perf_stage.sh <dist> <dir>` then `UI_DIR=<dir> tools/ui-audit/start.sh`
  (`UI_DIR` picks the dist of the instance), and let it run ~10 min first (the dashboard loads
  10 minutes of metrics). `perf.py --compare a b` prints two runs side by side; details in its
  docstring. Results in `target/ui-audit/perf/`.
- `cdp.py` is a minimal DevTools-protocol driver; `run_all.py` has login and client-side navigation;
  `states.py` checks the loading/error states (second instance with rynasd stopped).
- `files_reenter.py`: leave the file manager and come back (sidebar, router, `?window`): the Files
  page shows again with the same app and no panic. Needs `files_mock.py 18601 18600` in front.
- `dash_shift.py [seconds]`: the dashboard's first seconds after sign-in, after a reload and after
  coming back from another page, sampled every 250 ms: layout-shift score (Layout Instability
  API), card heights placeholder vs content, device rows, chart paths inside the plot, scale label
  changes. Exit 1 on any shift. `SLOW=1` emulates a slow link and CPU (VPN, modest laptop), where
  the placeholders show long enough to matter; frames in `target/ui-audit/dash_shift.json`.
- `files_mock.py ... xfer`: a running tar.zst compression with bursty speed samples and a pause,
  for the transfer dialog's speed chart (`/files?xfer=last` opens it).
- `files_menus.py`: right click at a known point, the menu's top-left corner at the pointer (also
  sidebar collapsed, scrolled, `?window`), icon picker, transfers drawer. Same mock in front.

## Fake cameras (surveillance test bench)

`fakecam.py` emulates IP cameras for the surveillance plugin (stdlib python, 127.0.0.1 only,
test login `bench` / `bench-pass`, never a real one); `fakecam-rtsp.sh` serves their video.

    python3 -I tools/ui-audit/fakecam.py --port 18780 --cameras foscam,abus,onvif [--wsd [3702]]
    tools/ui-audit/fakecam-rtsp.sh 18554          # needs ffmpeg; FAKECAM_H265=1 adds an H.265 stream
    python3 -I tools/ui-audit/fakecam.py --selftest   # every endpoint, the faults and the relay (~8 s)
    FAKE_CAMS=1 tools/ui-audit/start.sh           # both, next to the instance: HTTP PORT+200.., RTSP PORT+254

- One HTTP port per camera. `foscam`: `CGIProxy.fcgi` (getDevState, getDevInfo,
  getProductModelName, getPortInfo, getMotionDetectConfig, snapPicture2; credentials in the
  query string, result codes -1/-2/-3) and ONVIF without events. `abus`: ISAPI with Digest
  (deviceInfo, Streaming/channels, picture, Event/triggers, alertStream: multipart/mixed, VMD and
  PIR pulses every second, `inactive`, `videoloss inactive` heartbeat every 5 s) and ONVIF with
  events. `onvif`: device, media, events (PullPoint long poll on
  `RuleEngine/CellMotionDetector/Motion`, Renew, Unsubscribe, 10 pull points at most).
  ONVIF needs a WS-UsernameToken whose Created matches the camera clock (or HTTP Digest);
  GetSystemDateAndTime is open, so a client can measure the offset first.
- Control API (no login, any camera port): `POST /_ctl` (state), `/_ctl/<cam>/motion?on=1`
  (`kind=pir`, `secs=5`), `/drop` (reset open streams and pending pulls), `/reboot` (also forgets
  pull points), `/flood?n=20`, `/fault?mode=wrongpass|slow|reset|none&delay=5`,
  `/clock?offset=1740` (the Foscams' 29 minutes), `/quirk?set=noinactive,stall,xmixed,ns10,`
  `nocenter,motionoff,motionalarm,wronghost`, `/heartbeat?secs=5`. Same at start-up with
  `--fault`, `--clock-offset`, `--quirk`. The full list is in the script's docstring.
- Video: ffmpeg `testsrc2` with a burned-in label (stream, wall clock of the frame, stream time to
  the millisecond, frame number), H.264 main 1280x720 2 Mb/s and sub 640x360 512 kb/s, 25 fps,
  GOP 2 s, no B-frames. ffmpeg cannot serve RTSP PLAY by itself (its `listen` mode only receives)
  and mediamtx is neither packaged in Debian nor installed, so ffmpeg sends RTP to local UDP ports
  and `fakecam.py --rtsp-relay` serves it: Digest, RTP over TCP interleaved only (UDP gets 461),
  fan-out to any number of clients, each starting at the last key frame. Every camera path is an
  alias (`/videoMain`, `/Streaming/Channels/101`, `/main`; `/videoSub`, `.../102`, `/sub`;
  `/h265/main`). CPU on pc-work: about 0.4 core for main, 0.15 for sub, 1 core for H.265.
- Recording (V2): with `FAKE_SURVEILLANCE=1` the plugin gets `--storage-file
  $R/surveillance/storage.json`, pointing at `$R/surveillance/rec` (ready at once, nothing
  chosen by hand). rynasd's own storage routes (`GET`/`PUT /api/v1/surveillance/storage`) run in
  `--dry-system`: they offer the dry root's `volume1` and `volume2` folders, make a plain
  `@surveillance` folder there, log the btrfs, ACL, drop-in and systemctl steps without running
  them and write their state and storage file below the dry root (not the plugin's: the bench
  plugin keeps recording to `$R/surveillance/rec`).
- Streams of a camera added by hand: nothing is configured, so add one through the API (as
  this user, an administrator on the bench), e.g. a camera at `127.0.0.1` with HTTP port
  PORT+200, `rtsp_port` PORT+254, streams `{"role": "main", "url_path": "/main"}` and
  `{"role": "sub", "url_path": "/sub"}` (`POST /api/v1/plugins/surveillance/cameras`), then its
  login `bench` / `bench-pass` (`PUT /api/v1/surveillance/cameras/{id}/secret`). The plugin opens
  the main stream at once (recording mode "events"): `GET .../cameras/{id}/status` shows it
  connected, 25 fps, GOP 2000 ms and the prebuffer (pre-roll + up to one GOP, about 5–7 s).
- The relay serves any number of sessions at once (each its own TCP connection, fan-out of
  the same RTP) and a client that stops reading is dropped after 5 s without holding up the
  others. To check reconnects, kill `fakecam-rtsp.sh` (its PID is in `$R/pids`; it stops the
  relay and both ffmpeg feeds) and start it again with
  `FAKECAM_RTSP_DIR=$R/fakecam-rtsp tools/ui-audit/fakecam-rtsp.sh PORT+254`: the plugin's
  status shows `stream_failed` meanwhile and connected again within the back-off (1 s doubling
  to 30 s).
