# Disks from other systems (issue #148)

Status: implemented 2026-12-30. Code: `crates/rynas-api-types/src/imports.rs`,
`crates/rynas-storage/src/imports.rs`, `crates/rynasd/src/storage_ops/imports.rs`, UI
`crates/rynas-ui/src/pages/storage/imports.rs`. Real test: `packaging/test-imports.sh`.

- **What**: a disk that already holds data (ext2/3/4, XFS, btrfs; also on md or LVM) is mounted
  at `/mnt/<name>` without formatting it, at every boot, and its folders can be shared.
- **Read-only by default, and really so**: `noload` (ext), `norecovery` (XFS) and
  `rescue=nologreplay` (btrfs) also stop the journal replay. The test compares the disk images
  byte by byte. A disk that was not unmounted cleanly shows its last complete state.
- **Writable** only on request, never on an md array or LVM made elsewhere. Owners and
  permissions of the existing files are not touched by the import.
- **Arrays** nobody assembled are opened with `mdadm --assemble --readonly`; imported, they go
  into `mdadm.conf`. At the next boot the system assembles them like any other array.
- **Not offered**: what is mounted, in `/etc/fstab`, a rynas volume, a USB drive (it has its own
  menu), or a copy of another connected disk (same UUID).
- **Not volumes**: no snapshots, scrubs, quotas; not offered as a place for backups or apps.
- **Shares** on a read-only disk: no ACL is written, the share page says so, and File applies
  the share's permission matrix besides the permissions already on the files.
- **Not done**: pooling several disks into one folder (mergerfs).
