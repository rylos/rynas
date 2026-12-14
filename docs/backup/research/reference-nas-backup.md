# The reference NAS backup suite: what it does, and what rynas needs to match and exceed it

A product-neutral summary of the backup suite shipped with the reference commercial NAS operating system: the backup application, its receiving service on a second NAS, its desktop browsing tool, its own cloud destination and the older rsync-based copy tasks. Features are named by what they do. Written 2026-12-14 from the vendor's public documentation, release notes, user forums and a read-only inspection of a NAS running the suite.

## 1. Pieces

| Piece | Role |
|---|---|
| Backup application | jobs, sources, destinations, retention, integrity checks, restore, version browser, statistics |
| Receiving service | runs on a second NAS; stores the jobs it receives, shows space, versions and logs, limits concurrent jobs |
| Desktop browser | opens a backup on a disk or in the vendor cloud, decrypts it and copies files out, without a NAS |
| Vendor cloud | a backup destination with plans, a web restore portal and a disk-shipping seeding service |
| rsync service | the NAS as an rsync daemon or SSH target, with rsync accounts and per-user speed limits |
| One-way folder mirror | mirrors shared folders to another NAS, on change or on schedule |
| Settings export | exports system settings to a file, one automatic copy in the vendor account |

## 2. Backup types

- **Folders and apps**: shared folders, subfolders or files; per-app settings and data with automatic dependencies (an app pulls its folders and the apps it needs); system configuration added to every version (shares, file services, users and groups, directory, network, security, login portal, notifications, scheduler).
- **Entire system**: block-level, to another NAS or the vendor cloud, only on some models; restored from the first-setup screen to the same or a newer model with larger disks.
- **Block devices (iSCSI LUNs)**: one device per job; older full+incremental mode and a newer multi-version mode.
- **Single-version copy**: plain files in the original tree on a local disk or an rsync server; no encryption, compression or versions; options for delta transfer, metadata, bandwidth limit and mirroring deletions.

## 3. Sources

- Tick folders, subfolders or files; three modes: folder and subfolders (new ones included), folder files only, chosen subfolders only. A whole volume adds new shares automatically.
- Include and exclude lists by name or extension with `*`; no size, age or path-regex filter.
- SMB (NT-style) ACLs, extended attributes and owners kept; special files (sockets, FIFOs) skipped with a warning.
- Copy-on-write sources are read from a temporary snapshot; encrypted folders must be unlocked for multi-version jobs.
- Full path up to 4,080 characters.

## 4. Destinations

Local shared folder or USB disk (with "eject the disk after a successful backup"); another NAS running the receiving service (login, port, transfer encryption, certificate pinning, sign-in approval on the target, network interface choice, automatic resume with a retry cap); rsync servers (daemon or SSH mode); the vendor cloud; S3-compatible object storage (regions, custom endpoint, path or virtual-host style, storage classes, multipart part size); a hyperscaler blob store; OpenStack Swift and derivatives; three consumer cloud drives over OAuth; WebDAV; a few regional clouds. Cloud jobs keep a local index cache of 1–4 % of the backup size.

## 5. Storage format

A per-job directory with SQLite catalogues (versions with a "locked" flag, per-version statistics, per-version file indexes), data containers of about 50 MiB, a chunk index stored twice, a per-version key store, an integrity area and a copy of the job definition with the source list encrypted, which makes re-attaching after a reinstall possible. Deduplication works across versions and across renamed or copied files. Up to 65,535 versions per job. The format is proprietary: only the vendor's tools read it.

## 6. Retention

- Rotation off (keep everything), **oldest first** above a maximum count, **thinning preset**, or **custom rules** (up to 7 pairs of age window and interval).
- The thinning preset keeps the earliest version of each hour for 24 hours, of each day up to 28 days, of each week after that. It only deletes when the number of versions exceeds the **maximum count** (default 256; the latest and locked versions are not counted); it deletes versions that match no rule first, then the oldest. There is no monthly or yearly tier.
- A preview shows which versions the schedule will keep and the oldest restore point.
- **Locked versions** are never rotated.
- Rotation runs after each backup and when the rules change, never together with a backup.

## 7. Schedule and runs

- Daily or chosen weekdays at a time, optionally repeated every N hours; integrity checks on their own weekly schedule.
- One job at a time per NAS, the rest queue.
- Suspend (resumable, already-sent data not resent) or cancel; a manual suspend disables the schedule; interruptions from network or power resume at the next run.

## 8. Integrity check

- **Index check** (always, no time limit) and optional **data check** with a time limit in minutes; the log reports cumulative coverage, so a time-boxed check continues later.
- All backup work of the job pauses during the check.
- On an error the job becomes **restore-only** and a damage report lists what is affected; restores skip damaged files.

## 9. Encryption and transfer

- Optional client-side encryption chosen at creation and permanent: a random key per version (AES-256), wrapped with a Curve25519 public key; the private key is downloaded as a key file and also stored in the destination wrapped with the password. Restore takes the password or the key file; the key file can be downloaded again with the password. The password can never be changed.
- Compression chosen at creation, permanent.
- TLS or SSH in transit; certificate verification with trust prompts.

## 10. Monitoring

- Per-job graphs by month or year: destination usage, source size, files added/modified/deleted.
- Alerts on excessive storage use, excessive growth between versions (default 500 MB) and excessive added/modified/deleted files (percent of the previous version).
- Per-version summary: source size split by folders/apps/metadata, size added, dedup and compression ratio, counts of new/modified/deleted files, timeline of start/suspend/resume/end.
- Optional per-version change list (CSV) of changed files.
- Logs with level, date and keyword filters, export to HTML or CSV; a full catalogue of notification events (backup, integrity, restore, copy, statistics alert, broken job); a desktop widget; job status in the vendor's cloud fleet monitor.

## 11. Restore

- Wizard: from a local job or from any existing destination; choose the system settings to restore, the version, folders and apps; apps are installed or upgraded as needed.
- Version browser with a timeline and a calendar; restore in place (overwrite or skip existing files), copy elsewhere (permissions not kept), download one file; filters by name with `*`, type, size and date (not for encrypted jobs).
- Mount a backup read-only as a shared folder.
- Desktop browser on three desktop systems; the vendor cloud also has a web portal (20 downloads per folder per day).

## 12. Re-attach, seeding, receiving NAS

- Re-attach a job to an existing backup after a reinstall; one backup per job; the destination folder must keep its name.
- Seeding: write the first version to a USB disk, ship it, then re-attach.
- No job export to a file: settings live in the destination and in the app's own settings backup.
- Receiving service: overview of space per job and running jobs, per-job graphs, versions, browser and logs, a setting for concurrent jobs. No quota of its own (the share's quota applies); access follows file permissions on the job folder (read = restore, write = delete versions).

## 13. What it does not do (pain points)

1. Slow cloud backups and restores on high-latency links; no parallelism or thread setting.
2. Proprietary format; the desktop browser has not been updated since 2023.
3. An integrity error freezes the job in restore-only; recovery often means deleting old versions or starting again.
4. No per-job bandwidth limit (only global per-port traffic shaping); no pre/post scripts.
5. Encryption password and compression can never be changed.
6. One job at a time; failures when the destination is busy deleting versions.
7. No immutability or append-only mode for any destination; only manual version locks.
8. Entire-system backup tied to models and to the vendor's paid cloud plan.
9. The thinning preset has no monthly or yearly tier and its "month" is 28 days.

## 14. What the maintainer uses today (must-have for rynas)

Four multi-version jobs, all encrypted, compressed and deduplicated, all on the thinning preset with a cap of 26–33 versions:

| Job | Source | Destination | Schedule | Integrity check | Extras |
|---|---|---|---|---|---|
| Documents | one shared folder | a consumer cloud drive (OAuth) | daily | weekly, full data, no limit | per-version change list |
| App settings | six app configurations + system configuration | a consumer cloud drive | daily | off | — |
| Photos | the photo share + five users' home photo subfolders | another volume of the same NAS | weekly | weekly, 30-minute limit | extended attributes |
| Containers | the containers folder | another NAS over a VPN | daily | off | automatic resume, 5 retries |

Growth alert on (500 MB). From this: encrypted multi-version jobs to a local volume, another NAS and a consumer cloud drive; app and system configuration as a job; capped thinning retention; scheduled data verification with and without a time limit; per-version change list; growth alert; automatic resume; subfolder selection across shares; daily and weekly schedules; re-attaching existing backups.

## 15. Gaps in rynas today and where rynas goes further

Compared with the first wave in [`docs/research/backup.md`](../../research/backup.md) §7:

| Area | rynas status |
|---|---|
| Max-version cap and the thinning preset, with timeline preview | to add on top of the age-based keep rules |
| Time-limited data verification with cumulative coverage | to add (today: a random read percentage) |
| Per-version change list | to add (tree diff, CSV download) |
| Growth and add/modify/delete alerts, statistics graphs | to add |
| Automatic resume with a retry cap | to add (uploads are already resumable) |
| Per-app backup and restore with dependencies, selective restore of system settings | to add (today: container stacks stopped around a snapshot, settings export as a source) |
| In-app OAuth for consumer cloud drives | to add (today: an rclone configuration made on a PC) |
| Version lock, restore-only quarantine, eject USB after success, folder download as archive, skip/overwrite choice | to add |
| Receiving NAS view (space, running jobs, logs, concurrency, quota) | to add with the append-only REST server |
| Open format readable by restic/rustic anywhere | **exceeds** |
| Per-job bandwidth limit, container stop/start hooks, parallel workers with a per-repository lock | **exceeds** |
| Password change and several keys per repository | **exceeds** (restic keys) |
| Append-only destinations, object lock | **exceeds** once shipped |
