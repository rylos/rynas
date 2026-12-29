# Long work and events

How rynas runs work that takes time, how every view finds it again, and how the daemons learn
that something changed without looking every few seconds. Rules A20, A20b, A20c and S1b of
[guidelines.md](../quality/guidelines.md) point here. API types in `rynas-api-types`
(`TaskInfo`, `TaskEvent`), the engine in `crates/rynas-tasks`.

## Long work

**One action, one server task.** Everything a button starts that may take more than a moment
runs in rynasd as one `rynas-tasks` task: all its steps (a loop over the selected items, a check
then a change, the result kept for the client) are inside the job. The page only starts it
(`POST` → 202 `TaskStarted`) and shows it. Closing the dialog, the page or the browser changes
nothing: the task goes on and its outcome is reported (below).

Never chain steps in the browser: no `for item in list { run_task(..).await }` in a
`spawn_local`, no "follow the task, then post its result". When the tab closes halfway the rest
never runs and nobody learns how it ended. Example: Apps › Updates › "Update selected" is one
task `apps.update-many` (`POST /api/v1/apps/update-many`), not one task per app started from the
page.

**Subject.** A task about one thing (a stack, a PC, a volume) is started with
`TaskManager::spawn_on(kind, Some(subject), user, job)`. `TaskInfo::subject` lets any view find
it, and `TaskManager::spawn_once(kind, subject, user, job)` checks for a running task and
starts one in a single step under the task list's lock (`Spawned::New` or
`Spawned::Running`): two requests at once never start two tasks.

**Partial outcome.** A job that stops at its time budget, or skips items, calls
`TaskCtx::partial(why)` and returns `Ok`. The task ends with `status: ok` and
`partial: "<why>"`: the task panel shows "Partial" (a warning), the log ends with
`TASK PARTIAL: <why>`, the notification engine raises `task.partial` (a warning on the key
`task:<type>`, closed by the next full success). A flag and not a new status, so clients built
before it (the Android app) keep parsing `status` and see `ok`. Examples: a space preview that
ran out of its time limit, "Update selected" with apps that need answers.

**Heavy commands.** `rynasd::heavy::heavy_cmd(program)` builds a command at the lowest
priorities (`nice 19`, idle I/O class, set in the child before `exec`), with a clean
environment and a last-resort timeout of 24 h. Run it with `TaskCtx::run` (async) or
`TaskCtx::run_blocking` (on the job's blocking thread): both kill the command's process group
when the task is cancelled. `Cmd::run_blocking` alone does not know the task; use
`Cmd::run_blocking_in(Some(token))` where only a token is at hand. A command whose progress shows
(it prints as it goes, or the caller reads its progress elsewhere and bumps an `Activity`) gets
`heavy::stalled_after(cmd, activity)`: it is stopped after 10 minutes without any sign of life,
never at a guessed fixed time while it still moves. A quiet command (`du -s`) keeps a timeout
of its own. What must run in a unit of its own (outside the sandbox, memory limits) uses
`rynas_tasks::Outside` with `Nice=19` and `IOSchedulingClass=idle`.

## Showing a task (UI)

The task store (`crates/rynas-ui/src/tasks.rs`) holds the newest 50 tasks, read at sign-in and
kept current by the `task.*` events of `/api/v1/events`. Nothing is polled.

- `tasks::use_task(kind, subject)` (or `use_task_by(kind, filter)`) returns the newest matching
  task, running or ended within the last 10 minutes, and `running`. The view shows "running",
  progress, the log (`tasks().show(id)`) and Stop from it, also after a reload and for a task
  someone else started. `UseTask::on_end(f)` runs `f` once when a task ends while the view is
  mounted (read the result, reload the list, say how it went).
- `run_and_report` / `TaskRun` / `follow` stay for a task the page starts and watches to its
  end while the user waits in a dialog.
- A partial end is never shown as a success: `task_tone`, `task_status_key` and `task_error`
  take the whole `TaskInfo`.

**Global toast.** When a task the signed-in user started ends and no view reports it, a toast
says so: a short "<task>: done", or the error (or the partial reason) with a "Log" button. A
view reports a task when it follows it (`follow`, `run_and_report`, `TaskRun`), mounts a
`use_task` for its type, or calls `tasks::reports(kind)` (a page that follows its tasks another
way, e.g. the PC list that names the running measure). A view registers the type and, for
`use_task` with a subject, that subject only. The decision waits 1.5 s (plus up to 0.4 s, a
different delay per tab), so a page that starts a task and follows it has registered by then;
the first tab of the browser to toast notes the task in local storage and the other tabs stay
quiet (a tab whose page reports the task does not tell the others). `config.*` tasks are left
to the pending bar; cancellations say nothing.

**Without a live stream** (a reconnect that takes long, or a proxy that holds the stream back:
"live" but no metrics sample for 20 s) the task store and the pending changes are read every
15 s while the tab is visible, so `use_task` views and the pending bar still move.

## Events, not loops

No loop wakes the NAS to look for a change that the kernel or another component can announce.

**`rynasd::sysevents`** is the one watcher of storage events: one thread in `poll(2)` on

- the udev netlink socket (`block` add/remove/change; udevd's group when udevd runs, so the
  event comes after its rules, the kernel's otherwise; a dropped burst is an unknown change),
- `/proc/self/mountinfo` (`POLLPRI` on every change of the mount table),
- `/proc/mdstat` (`POLLPRI` on md events).

Subscribers call `sysevents::subscribe()` and wait with `next_burst(rx, quiet, filter)`: a burst
(a disk with its partitions, a container start) is one wake-up. A lagged subscriber treats the
lag as "everything may have changed". The thread is restarted whenever it stops (pause doubling
up to 60 s; also when udevd starts after rynasd, to switch to its group): each stop is
`SysEvent::Lost`, each restart `SysEvent::Restarted` (a burst for everyone), and
`sysevents::alive()` says whether events flow, so a subscriber can run its old pace while they
do not (the removable drives go back to 2 s). Mount changes are filtered with `MountFilter`
(block-device mounts only); the filter sees only the event that starts a burst, so after
every burst its subscriber takes the mount table again as the reference (a mount made during a
burst and unmounted later is a change). Netlink messages are taken only from the kernel (port id 0) in the
kernel's group, or from root (`SCM_CREDENTIALS`) in udevd's group. `sysevents::storage_changes()` is the debounced "the
storage overview may have changed" (block and md events; mount changes only when the set of
block-device mounts changed), sent on the task stream as `storage_changed` (`?storage=1`) and by
rynas-web on `/api/v1/events` as `storage.changed`.

Other sources: inotify for files (the watched certificate folders: a thread only while an
import has a watched folder), the configuration's pending-change events
(`Ops::subscribe_pending`: a stage, discard, apply, restore or import) for anything derived from
the applied configuration.

A timer stays only as a slow safety net next to an event source (≥ 60 s), or while someone
watches.

| Loop (before) | Now | Wake-ups when idle |
|---|---|---|
| Removable drives scanned every 2 s (rynasd) | on block or mount events (settled 0.7 s), safety net every 60 s | 30/min → 1/min |
| Watched certificate folders, 2 `stat` every 2 s (thread always on) | inotify; thread only while an import has a watched folder, wakes at the end of a settle window | 30/min → 0 |
| Scheduler tasks of rynas's jobs checked every 60 s | when a new configuration revision is written; hourly safety net | 1/min → 1/h |
| Photos mount watcher (its own thread) | a subscriber of `sysevents` (one thread for all) | 0 → 0, one thread less |
| UI: storage overview every 30 s | on `storage.changed`; fill levels every 5 min while visible | 2/min → 0.2/min per tab |
| UI: `/config/pending` every 30 s | on `config.pending` events and when the tab becomes visible | 2/min → 0 per tab |
| rynas-web: paired devices swept every 10 s, rynasd asked each time | every 60 s while a pairing or a device session exists, no timer otherwise; rynasd asked only while a device has a session | 6/min → 0 |
| rynasd: device expiry and account check every 10 min | when the next expiry is due, at least daily while devices are paired (the accounts checked at each wake); no timer without devices | 6/h → 0 (≤ 1/day with devices) |
| rynasd: idle app catalogue dropped, checked every 5 min | a one-shot sleep armed when the catalogue is parsed, until 10 min after its last use (armed again while requests use it); nothing while no catalogue is held | 12/h → 0 |
| rynas-web: metrics sampled every second | every second while a client listens, every 10 s otherwise (history by time; a first client wakes the collector at once) | 60/min → 6/min |
| QNAP worker 8 Hz (buttons, blink) | 4 Hz when nothing blinks and no button moves, 8 Hz otherwise; a level change is confirmed by a second read 30 ms later (gpio-f7188x has no interrupts; the controller's lock is given back for that wait), so a 150 ms tap is caught 60 % of the time instead of 20 % | 480/min → 240/min |

## A NAS at rest

Owner's rule (2026-11-26): **a NAS at rest consumes little and lets the disks spin down.** For
every job: *what does it do when nothing happens? → nothing* (rule S1c of
[guidelines.md](../quality/guidelines.md)). The audit of that day found the daily `space.scan`
working the data disk of a DS920+ for 45 minutes every day (stopped at its budget, "not measured",
ended "ok").

**Disks awake.** `rynasd::disk_standby` answers without waking anything:

- `disks_awake(mount)`: every disk under the volume mounted there spins (the storage service's
  `mount_asleep`: lsblk/sysfs, mountinfo, ATA CHECK POWER MODE on a read-only non-blocking
  descriptor; NVMe counts as awake; unknown counts as awake; hot spares and failed md members, sysfs state `spare`/`faulty`, are left out: they may sleep for good). `path_awake(path)` resolves the
  longest mount point first.
- `when_awake(mount, deadline)`: returns `Awake` at once or after a turn of the standby watcher
  (every 30 s, reading `/proc/diskstats`) saw block I/O on a rotational disk, i.e. after someone
  else woke the disks; `Deadline` when the deadline passed with the disks asleep. No loop of its
  own: deferred work rides on the first I/O.

**Space measures.** No timer measures space. `space.scan` runs:

- on request (Storage › Space › Measure): `GET /api/v1/space/plan` first says what it does
  (pairs of neighbouring snapshots to compare, full tree searches, sources walked file by file)
  and about how long (the PC backups' measured speeds, else the reference NAS: 1.5 MB/s of tree,
  10 s per pair); the page asks for confirmation when a search or a walk is needed or it takes
  10 minutes or more, and shows the task's progress (by expected time of each part);
- incrementally (`ScanMode::Changes`, subject = the volume) after `space::snapshots_changed`:
  a snapshot job or a replication ended (scheduler `task-finished`), a PC retention pass deleted
  snapshots, an agent receive ended, Space deleted snapshots, a snapshot was deleted or a share
  rolled back on the Snapshots page, a transfer to a local replica target ended. Changes settle 30 s, the volume is
  marked pending (`SpaceOverview.pending`, shown on the page) and updated once its disks are
  awake (no deadline: the numbers are not urgent); an update whose volume went to sleep while
  it waited for a task slot reads nothing on it and waits for the disks again. It only compares the pairs not compared
  before, going on from the checkpoint of a pass that stopped (below); Docker, the leftovers and
  the recycle bins keep their last sizes.

Each line of snapshots is measured by neighbours (`rynas_btrfs::pcspace`, the same method as the
PC backups' measure, numbers per volume and snapshot UUID in `<state>/space/known.json`, pruned to the snapshots present at each update of a volume, the PC backups'
numbers reused): with a live folder, what removing the line frees ≈ the `died` of every snapshot
but the newest + what the newest holds alone (no full search ever); without one, the line's
union (one full search of the newest the first time, on request only). Lines that cannot be
compared pair by pair (writable snapshots, a lone snapshot of a live folder) are walked as before,
on request only. A source not measured keeps its last numbers and the volume keeps the age of its
oldest number. A source one of whose snapshots went away while it was measured (a retention
pass, a delete: `WalkError::Gone`, the snapshot no longer on disk) is left for the next update like
one stopped part way: the volume stays pending, an automatic update ends Ok, a person's Measure
ends partial.

**Checkpoints** (2026-11-28; a retention pass on a real NAS left one pair of 228 802 candidate
extents that the 10-minute budget of the update stopped every time, losing everything, so the
next update started the same pair again). The comparisons keep their progress per volume in
`<state>/space/measure-progress.json` (`rynas_btrfs::pcspace::Checkpoint`, written whole and
renamed into place; kept in memory at every change, written at most every 30 s while a line is
measured and always when its measure returns): each finished pair, keyed by both snapshots'
UUIDs and generations, and inside a pair a cursor (candidates counted in ascending start, the
partial sums, a fingerprint of the candidate list; dropped 7 days after its count began) every 30 s and when it
stops. Born and died depend on the two snapshots only and always carry over; what each of the two
holds alone is recorded with the neighbours it was counted with, and a side whose neighbour
changed during or after the count is not used (the line's snapshots are listed again when a pair
ends and when a cursor is saved: a receive or a deletion meanwhile marks both sides stale and
the pass stops, to go on with the line as it is at the next update, which that change starts). A snapshot's own data comes from either of its
pairs, so a new backup compares only the new pair (it also reads what the previous newest holds
alone) and a new snapshot never restarts the newest pair, even one that spans many passes; if a
snapshot's own data is still out of date after its pairs (counts mixed across a change of
neighbours), one of its pairs is counted afresh. The next pass takes finished pairs as they are
and goes on in a stopped one from its cursor when the candidate list is the same (else it counts
that pair again); the numbers are those of a pass never stopped (tests stop the fake source at
many points, also losing the last write, and add snapshots between passes). A line measured to
its end has its numbers written to `known.json` and its entries dropped; at the end of each scan
of a volume the entries of snapshots gone or with another generation go; at most 2048 finished
and 16 stopped pairs per volume. Outcomes: on request a time budget (45 minutes or 3 × the
estimate per volume) ends **partial** naming the sources left, the next Measure going on from
there; an automatic update has no failing limit: it works a 30-minute slice (`CHANGES_SLICE`,
soft: it hands over only after a pair compared to its end or at least a third of the slice spent
counting candidates, so building a long pair's candidate list again never eats a whole pass;
pairs taken from the checkpoint do not count), then ends **Ok** logging what is left (the
exception of guidelines A20b); a cancelled update keeps what it did and the volume shows as
pending (its numbers are not up to date), but it is not taken up by itself and an earlier
unfinished continuation is kept; otherwise the volume stays pending
(`MeasureProgress.unfinished`) and goes on at the next change of snapshots, at the next daily
housekeeping once its disks are awake (also the first after a start), or with Measure; no new
timer. The estimate counts a finished pair as nothing and a stopped one by its candidates left at
this NAS's time per candidate (learnt from each pass of at least 1000 candidates; reference
3 ms), other pairs by the learnt candidates per pair (else the PC backups' time per pair); the
progress inside a pair moves by candidates counted, and the expected total is corrected once a
pair's candidates are known.

Expected costs on the DS920+ (one HDD, a PC folder of 21 snapshots in 3 lines and a deleted
job): before, 2700 s of disk every day for nothing; now, nothing on a quiet day; after a nightly
PC backup 1 pair per line (≈ 30 s, disks already awake); the first Measure ≈ the PC measure's
first run (≈ 45 min) unless the PC measure already ran (then ≈ 0).

**Periodic jobs and the data disks** (2026-11-26; "data disks" = volumes on HDDs, not the system
disk, `/var/lib/rynas`, `/run`, `/proc`, `/sys`):

| Job | Period | Before | Now |
|---|---|---|---|
| `space.scan` | daily | full measure of every volume (discover, FIEMAP walks, `docker system df`, recycle walks), skipped sleeping volumes only after discovering them; 45 min/volume budget, ended "ok" | never on a timer: on request, and incrementally after snapshot changes once the volume's disks are awake; comparisons checkpointed per pair (`measure-progress.json`); a person's Measure ends partial at its budget and the next one goes on from there; an automatic update works a 30-min slice (it hands over only after real counting), ends Ok logging what is left, and a volume left unfinished is taken up at the next change, at the daily housekeeping once its disks are awake (no new timer), or by Measure; a cancelled update is not taken up by itself |
| Space low-space watch (`guard`) | 5 min | `statvfs` per volume | unchanged: btrfs answers `statfs` from memory |
| Space auto-free (`thin`) | in the watch, only below the low limit with auto-free on | deletes snapshots | unchanged (urgent by definition) |
| Space recycle-bin cleanup | daily | walked every bin on every volume | per volume once its disks are awake (deadline: the next day's turn, then skipped for that day: a bin's retention is in days) |
| Space pin pruning | daily | `stat` of every pinned path | per volume once its disks are awake (same deadline) |
| Space thumbnail eviction | daily | system disk | unchanged |
| `pcbackup.retention` (was the scheduler task `pcbackup-retention`, hourly) | at its next deadline | each PC folder: lock, readdir, subvolume info, deletes; then the freshness check scanned every folder again; a task row and journal lines every hour | no scheduler task any more (an older one is removed at start): rynasd's own one-shot timer (`pc_backup::spawn_retention_timer`) sleeps until something changes by time alone, worked out from the records and the last views only (`PcBackup::next_pass_ms`): an alert time reached (the PC late or quiet, a subvolume that stopped, from the newest snapshots of the last view; with the alert time of the settings now), an interrupted receive old enough to count as failed or a running one as stuck, the next snapshot the retention lets go (from the last pass's plan: a kept snapshot's period ending, the floor's age, an interrupted receive's hour, a name dated ahead; a plan made with other settings means a pass now), the end of a day of waiting for sleeping disks, an hour after the last look at a btrbk folder whose notification is open (a receive over SSH tells nothing), every 5 minutes while an agent run with a backup to measure goes on; at once for a folder never looked at, moved or made anew, or a notification the last view says should open or close (also the agent's word on a missed backup: every contact of a PC re-arms the timer, in memory); the first pass 2 minutes after the start; passes at least a minute apart, a pass wanted again at once doubling that up to an hour; while a pass waits for a folder's sleeping disks the timer also rides on the standby watcher's turns that saw I/O (`disk_standby::disk_activity`). The end of every agent receive (received or failed, e.g. out of space) runs the device's retention pass, refreshes its freshness view and opens or closes its notifications at once, and so does the agent's report at the end of a run that received something, which then starts the space measure (`pcbackup.usage`) of a PC measured before, once per backup with the disks awake (a run that received nothing touches nothing; a backup whose run never reported its end is measured by a pass once no run goes on and the disks are awake); a pass waits while the folder's disks sleep, at most 24 h (a btrbk receive over SSH does not tell rynasd), then runs anyway; the freshness check uses the last view while the disks sleep, with the alert time of the settings now and, for an agent folder, the agent's word on a missed backup (late raised or closed without a read; every agent receive renews the view, so an agent folder is never read for this while it sleeps, open alert or not); a btrbk folder is read whenever that view would raise an alert or one is open; a folder removed, moved or made anew is read. Free space that other writers take is looked at by these passes and receives only (Space's own watch tells about a volume filling up) |
| `docker.update-check` (scheduler, daily) | 24 h | registry checks, then read every stack's compose and `.env` for the app updates | the app-update part is skipped while the stacks' disks sleep (last candidates stay) |
| Syncthing detection | 60 s and Docker hints | read every stack's compose and `.env` (even without Syncthing) | while the stacks' disks sleep the stacks found last stay; Docker still says what runs; the 60 s pass (and the 30 s alerts) only while the app is installed, a source is guarded or the stacks folder was never listed, else only Docker change hints (`docker_changed`, never the stats) wake it |
| Gate: long SMART test follow-up | 5 min while a scheduled long test is held | `smartctl -c -l selftest` (wakes a drive that spun down after its test) | `smartctl -n standby …`; a sleeping drive counts as "test over" |
| Storage health watch | 5 min | lsblk, ATA power check, SMART (`-n standby`, SG_IO: not block I/O) on awake disks every 10 min; `mdadm --detail` and `--detail --export` every pass with the disks awake: they read each member's superblock with O_DIRECT (measured on the DS920+: 4 reads, 18 sectors on the data disk every 5 minutes), so a spin-down delay above 5 minutes was never reached; `pvs`/`vgs`/`lvs` (flexible RAID) the same | md details read again only when the kernel's view of the array changes (mdstat, sysfs: state, members, sync, degraded, errors) or after 24 h; a read with a part missing (a timeout while a member spins up) is not kept that long: tried again after the usual few minutes, the array shown stale meanwhile with the last complete details; LVM reports when lsblk shows a change under them or after 24 h; `invalidate` after rynas's own changes as before |
| Disk standby watcher | 30 s | `/proc/diskstats`, ATA power check, `smartctl -n standby -c` before a spin-down | unchanged; also tells deferred work about disk I/O |
| `pc-maintenance`, `docker-auto-update`, dedup, snapshot jobs, replication, scrub, SMART tests, recycle cleanup tasks | user/preset schedule | work on the data on purpose | unchanged (dedup already skips sleeping volumes with "only if awake") |
| `updates.check`, `apps.catalog-refresh`, `kernel-update` | daily | system disk, network | unchanged |
| rynas-web metrics, notifications, TLS, devices; rynasd network, clock, UPS, removable drives, Docker event sweep (`statvfs` of Docker's root), web access, DDNS | seconds to minutes | `/proc`, `/sys`, state files, memory, network | unchanged: no data-disk I/O |

Evidence (DS920+ with 0.9.13, one HDD, 2026-11-26 17:09–18:06, `/proc/diskstats` every 30 s,
read-only): the task log shows `pcbackup.retention` hourly (0.01–0.15 s), `updates.check` and
`docker.update-check` daily, `space.scan` at 03:43 for 2703 s ("not measured: stopped", ended
ok). On the data disk: 4 reads / 18 sectors every 5 minutes from rynasd (the same as one
`mdadm --detail` plus one `--detail --export`, measured by hand: 2 reads / 9 sectors each), the
18:03 retention pass with no disk read (its metadata was cached), writes every few minutes from
the Syncthing containers. The disk never went to standby in that hour.

Outside rynas: containers and their own scans (Syncthing rescans, media servers) and the
hardware daemon's temperature reads keep disks awake by their own choice.

## Converted on 2026-11-26 (second pass)

- **Encrypted share creation**: the recovery key waits in rynasd (memory and a root-only 0600
  file, at most 7 days) until its creator confirms it is saved; the Shares page lists the
  waiting keys (`GET /api/v1/crypt/recovery-pending`), so a browser closed during the creation
  loses nothing ([encrypted-folders.md](../phase2/encrypted-folders.md) §2.2).
- **PC backup folder for a paired agent PC**: the move of the PC to the new folder is part of
  `pcbackup.create` (`PcTargetCreate.link_device`), partial when it fails.
- **Replication "Run now"**: `replication.run` with subject `<job>/<target>` (`spawn_once`),
  the row follows it with `use_task`; `btrbk clean` at idle priority with the 10-minute stall
  watchdog. btrbk's own progress needs mbuffer (`--progress`): not used, the row shows running.
- **Restore browsers** (restic jobs, PC agent repositories): `rynasd::read_cache` keeps the
  snapshot lists and folder listings per repository (15 minutes at most), dropped by every task
  operation on the repository and by an agent's report of a finished run. Answers are kept as
  JSON text: one above 2 MiB (a folder of a few hundred thousand files) is not kept, and all of
  them together stay within 32 MiB, the oldest going first.
- **Scheduled scrub**: `btrfs scrub start|resume -B -d -c 3` (idle I/O class), progress from
  `btrfs scrub status -R` every 10 s while it runs (in the unit or in rynasd).
  Every volume created by rynas gets one (`system_tasks::add_scrub`, task `scrub-<label>`): once a
  month, on a Sunday at 02:00, volumes spread over the second, third, fourth and first Sunday
  (`rynas_api_types::scheduler::scrub`; mdadm's own check takes the first). It is a user's task:
  changed, turned off or deleted in Scheduled tasks, never made again. The page of a mounted btrfs
  volume without one (made before, or elsewhere, the system included) says so and offers it. A
  volume of rynas that is not mounted is refused (`jobs::check_mounted`), else btrfs would scrub
  the filesystem below its empty folder.
- **Updates page**: `GET /v1/updates` never runs apt's simulations when apt's state changed:
  it answers the last status marked `refreshing` and task `updates.status` computes the new one
  (the page reads it again when that task ends). Each computed status is saved with the times
  of apt's and dpkg's files (`<state>/updates-status.json`), so after a start of rynasd (every
  upgrade of rynas) the first answer is the saved one, as it is when those files are unchanged,
  else marked `refreshing`; only a first answer with nothing saved (a new install) waits. While an update task runs (dpkg changes the
  state at every package) no refresh starts: the task's end computes the status and the
  notification once apt is done. Outside of them (unattended-upgrades, apt on the console) a
  refresh starts at least 30 s after the previous one ended, so an open page never runs the
  simulations back to back. The busy check looks at every task, however many came after a
  long upgrade.
- **Storage inventory**: views answer the last inventory at once and read a new one in the
  background when it is older than 5 s; the kernel's storage events (`sysevents`) forget it and
  read it again at once; plans and checks still use the strict one. SMART was already read for
  every disk at once; the disk settings refresh now too. smartctl runs with `-n standby` on every
  disk that can sleep (NVMe has no standby).
- **Docker engine move and stack move**: a `du` that fails is logged and stops the task before
  anything changes; "Copy without the space check" (`unmeasured_ok`) goes on after such a stop.
- **Rollback and PC backup actions**: a failure is a toast like `run_and_report` (also when the
  dialog was closed), not only a line in the dialog.
- **Space auto-free**: each pass is task `space.auto-free` (subject: the volume), started by the
  5-minute watch only when a pass may run; it ends **partial** when its 15 minutes stop it.

| Loop | Now | Wake-ups when idle |
|---|---|---|
| rynas-web TLS reload check (10 s) | inotify on the certificate folder, safety net 60 s (10 s without inotify) | 6/min → 1/min |
| rynas-web listen check (5 s) | inotify on the proxy state's folder, safety net 60 s (5 s without inotify) | 12/min → 1/min |
| Web access sync (30 s, `GET /config/` of the engine each time) | 60 s for the host facts; the engine's configuration is read only when the render or the engine process changed (admin socket inode), or hourly | 2/min + 2 engine requests/min → 1/min + 1/h |
| Storage notification watch (5 min) | also woken by the storage events (a disk gone is told at once); the timer stays for SMART verdicts and fill levels, which have no event | unchanged |
| Degraded-start check (60 s) | unchanged: only inside the boot window (a glance at `/proc/mdstat`), then it ends | 0 after boot |
| rynas-web hardware notification check (30 s) | 60 s: temperatures and fans have no event source; it reads the metrics store and the provider's state | 2/min → 1/min |
| Automatic Docker update tick (60 s) | unchanged, now cancellable: it only waits inside an open update window while rynas maintenance runs | 0 outside windows |
| Disk standby watcher (30 s) | unchanged and cheap: one read of `/proc/diskstats`, sysfs `rotational`, one configuration read; the ATA power check and `smartctl -n standby -c` only for a disk past its spin-down delay | 2/min, no device I/O |
| Scheduler gate watch (5 s: spool, `config.db`, `scheduler.db`, interval due times) | every 5 s only while something moves (a lease, a start waiting or kept on disk, a scrub that gave way, a drive's long test, a start rynasd asked for); else asleep until the next interval or retry due time or the end of a pause that holds a task back, at most 5 min; a gate answer, a run's end, an armed retry, a request or a pause change wakes it | 12/min → at most 1 per 5 min |
| Date and time watch (5 min: `systemctl` and `busctl`; timedated for another daemon) | timesyncd: inotify on `/run/systemd/timesync` (each accepted answer) and the deadlines of the state (the kernel's 32000 s, the unsynchronized hour), an apply wakes it; 5 min while an alarm is open or with chrony; 30 min with another daemon (each look starts timedated) | 1 per 5 min → one per answer of the time server |

## Not converted yet

The base above is in place; these follow it feature by feature (new code follows the rules
from now on):

- **File manager tools** (checksum, duplicates, compare, space analysis, folder usage) still
  run inside the request (`rynas-files` `api.rs`, `checksum.rs`; the space analysis is cut at
  40 s): to become jobs of the files job manager with idle I/O and a cache by path + mtime.
- **Restore browsers**: the worker still starts once per folder not seen before; keeping it
  alive while someone browses (idle shutdown) needs a session mode in the backup worker.
- **Pages that follow a task only while open** (`follow`/`run_task` in a dialog, result lost on
  reload): PC agent actions, restic, dedup, UPS, Docker stacks and images, user homes, share
  folders; the share editor still chains folder, share and apply in the page. Each gets a
  subject on the server and `use_task` on the page.
- **Heavy commands not yet on `heavy_cmd`**: stack data copies (`docker::copy_cmd`, `cp -a`),
  home copies (`rsync`, `cp -a /etc/skel`), the space measures (FIEMAP walk, `btrfs subvolume
  sync`), the PC backup measure; `cmd_ok` in `pc_backup` still ignores cancellation (its
  callers have no task).
- **Time budgets that should end partial**: other budgets found per feature.
- **UI loops while a page is open**: the `live::poll` timers of the task panel's queue,
  storage, scheduler, schedule, Wake-on-LAN, Syncthing and the hardware module pages, and the
  `poll_while` progress loops (scrub, dedup, PC receive). They run only while a tab is visible
  (someone watches, S1b) and read what `TaskInfo.progress` does not carry (bytes scrubbed,
  errors, bytes received): replacing them needs richer task progress events.
