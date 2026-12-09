//! The Photos plugin's API (`rynas-photosd`, reached at `/api/v1/plugins/photos/…`;
//! `docs/photos/01-architecture.md` §8). Not to be confused with the photo wiring of the
//! catalogue apps ([`crate::apps`], `docs/phase2/photos.md`).

use serde::{Deserialize, Serialize};

/// The plugin id ([`crate::plugins::valid_id`]).
pub const PLUGIN_ID: &str = "photos";

/// `GET status`: what the daemon is and holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PhotosStatus {
    /// Version of the plugin package.
    pub version: String,
    /// Version of the index schema (its migrations).
    pub schema: u32,
    /// Libraries the asking user can see.
    pub libraries: u32,
    /// Photos and videos in those libraries.
    pub assets: u64,
    /// Indexing work left in those libraries (jobs queued or running).
    #[serde(default)]
    pub queued: u64,
}

/// Kind of a library (D-PH-SPACE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LibraryKind {
    /// A user's own `~/Photos`.
    #[default]
    Personal,
    /// A shared folder an administrator marked as a photo library.
    Shared,
}

/// State of a library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LibraryState {
    /// Indexed as far as known.
    #[default]
    Ready,
    /// Being indexed.
    Indexing,
    /// Its folder is missing or not readable by the plugin (a replaced link included).
    Missing,
}

/// One library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Library {
    pub id: u64,
    pub kind: LibraryKind,
    /// The owner (personal) or the shared folder (shared).
    pub name: String,
    pub state: LibraryState,
    pub assets: u64,
    /// Where the file manager shows it to the asking user: `/home/Photos` for their own
    /// library, `/<share>` for a shared one (an upload folder below it belongs to it).
    #[serde(default)]
    pub path: String,
    /// The user may change it (upload, delete).
    #[serde(default)]
    pub writable: bool,
}

/// `GET libraries`: the libraries the asking user can see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LibraryList {
    pub libraries: Vec<Library>,
}

/// Which libraries a timeline shows (D-PH-TIMELINE): the user's own `~/Photos`, the shared
/// libraries they read, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Space {
    #[default]
    All,
    Mine,
    Shared,
}

/// `GET timeline?space=`: the months that have photos, newest first. Small (a few hundred
/// bytes per year), so the client lays out the whole library at once: each day's count and
/// sum of aspect ratios give its height before its contents arrive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Timeline {
    pub buckets: Vec<Bucket>,
}

/// One month of a [`Timeline`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Bucket {
    /// `YYYY-MM`, in the photos' own local time.
    pub m: String,
    /// Items shown (a stack counts once).
    pub n: u32,
    /// Version of the month's contents: goes into the month's URL, which is then immutable.
    pub v: String,
    /// Days with photos, newest first: `[day, items, sum of aspect ratios × 1000]`.
    pub days: Vec<[u32; 3]>,
}

/// Bits of [`Month::f`].
pub mod flag {
    /// A video (the thumbnail is its poster).
    pub const VIDEO: u8 = 1;
    /// A photo with a motion part (live / motion photo).
    pub const LIVE: u8 = 2;
    /// Stacked with its RAW.
    pub const RAW: u8 = 4;
    /// The cover of a burst.
    pub const BURST: u8 = 8;
    /// An edit stacked with its original.
    pub const EDIT: u8 = 16;
    /// A favorite of the asking user.
    pub const FAVORITE: u8 = 32;
}

/// Which of the user's photos a timeline shows (`view=`): the timeline leaves out what the
/// user archived; favorites (archived ones too) and the archive show only those.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum View {
    #[default]
    Timeline,
    Favorites,
    Archive,
}

/// `GET folders?library=&path=`: one folder of a library as it is on the disk: its folders
/// (each with how many items are below it and the newest as its cover) and its own photos.
/// Without `library`: the libraries the user reads, as the top folders. Every photo is there,
/// archived ones too (marks only change the timelines).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FolderList {
    /// The library, `None` at the top.
    pub library: Option<u64>,
    pub kind: Option<LibraryKind>,
    /// The library's name ("" at the top).
    pub name: String,
    /// Path inside the library, `/`-separated, "" for its root.
    pub path: String,
    pub folders: Vec<FolderEntry>,
    /// The photos directly in it, newest first, as a month's columns (one array per field;
    /// `t` is the date taken, or the file's time while not read).
    pub assets: Month,
}

/// A folder inside a [`FolderList`] (a library at the top).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FolderEntry {
    pub name: String,
    /// Set at the top: the library this entry opens.
    pub library: Option<u64>,
    pub kind: Option<LibraryKind>,
    /// Items below it, all depths (a stack counts once).
    pub items: u32,
    /// The newest item below it and its rendition version ("" until made).
    pub cover: Option<i64>,
    pub cover_v: String,
}

/// `POST assets/mark`: favorite or archive photos for the asking user (marks are per user, so
/// reading a library is enough). A stack is marked as a whole. Fields left out stay as they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MarkRequest {
    pub ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

/// Answer of `POST assets/mark`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MarkResult {
    /// Items the user reads among those asked (a stack counts once).
    pub marked: u32,
}

/// Most ids one request takes (mark, files, download).
pub const MAX_IDS: usize = 10_000;

/// `POST assets/files` (body: [`IdList`]): the files of photos as the file manager names them
/// (`/<share>/<path>`, `/home/Photos/<path>` for the user's own library), stack members
/// included, so the client deletes them through the file manager as the user: the kernel's
/// permissions decide and deletions go to the share's recycle bin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AssetFiles {
    pub paths: Vec<String>,
    /// Every one of them is in a library the user may change.
    pub writable: bool,
}

/// One file of a photo in the Trash: where the shared folder's recycle bin keeps it and where
/// it came from, as the file manager names them (`/<share>/…`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashFile {
    /// The bin's folder (`/<share>/#recycle/<folders>`).
    pub bin_dir: String,
    pub name: String,
    pub size: u64,
    /// Seconds; a move to the bin keeps it, so the right copy is found among `Copy #n of`.
    pub mtime: i64,
    /// The folder it is put back in.
    pub dest_dir: String,
}

/// A photo (with the files of its stack) deleted from Photos: `GET trash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEntry {
    pub id: i64,
    pub kind: String,
    pub taken: Option<i64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// When it was deleted (seconds), and by whom.
    pub deleted: i64,
    pub by: String,
    pub files: Vec<TrashFile>,
    /// The user may put it back (its library is writable for them).
    pub writable: bool,
}

/// `GET trash`: newest deletion first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrashList {
    pub entries: Vec<TrashEntry>,
}

/// `GET asset/{id}/xmp`: the sidecar to write next to a photo after an edit (its rating,
/// description, date and place, for photo editors and other photo apps), written by the page
/// through the file manager (as the user) into folder `dir` (`/<share>/…`) as `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XmpSidecar {
    pub dir: String,
    pub name: String,
    pub text: String,
    /// It is there already.
    pub exists: bool,
    /// The one there was written by Photos (a Reset of the edits takes it away; an editor's stays).
    pub ours: bool,
}

/// A list of asset ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IdList {
    pub ids: Vec<i64>,
}

/// What an album holds (D-PH-ALBUM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlbumKind {
    /// The photos put in it.
    #[default]
    Manual,
    /// What a saved search finds, now.
    Smart,
    /// A folder of a library and everything below it, as it is now.
    Folder,
}

/// Longest album name, in characters.
pub const ALBUM_NAME_MAX: usize = 100;
/// Most albums of one user.
pub const MAX_ALBUMS: usize = 1000;

/// One of the user's albums (`GET albums`). Counts and the cover cover only what the user
/// reads now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Album {
    pub id: i64,
    pub name: String,
    pub kind: AlbumKind,
    /// The search of a smart album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The folder of a folder album: its library and the path inside ("" for its root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Items (a stack counts once).
    pub items: u32,
    /// The cover chosen, else the newest item, and its rendition version ("" until made).
    pub cover: Option<i64>,
    pub cover_v: String,
    /// Oldest and newest date taken, local time.
    pub first: Option<i64>,
    pub last: Option<i64>,
    /// Who made it, when it is someone else's album shared with the asking user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// What the asking user may do with it.
    #[serde(default)]
    pub role: AlbumRole,
    /// Who it is shared with (only its owner sees the list).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<AlbumMember>,
}

/// What a user may do with an album (D-PH-ROLES).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlbumRole {
    /// Made it: everything, sharing included.
    #[default]
    Owner,
    /// Adds and removes photos, renames it, picks its cover.
    Editor,
    /// Adds photos they read, removes the ones they added.
    Contributor,
    /// Sees it and downloads.
    Viewer,
}

impl AlbumRole {
    pub fn can_add(self) -> bool {
        self != AlbumRole::Viewer
    }
}

/// A user an album is shared with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumMember {
    pub user: String,
    pub role: AlbumRole,
}

/// `PUT albums/{id}/members`: everyone it is shared with now (a manual album; owner only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AlbumMembers {
    pub members: Vec<AlbumMember>,
}

/// Most members of one album.
pub const MAX_MEMBERS: usize = 100;

/// `GET users`: the users an album can be shared with (who reads a photo library on this NAS),
/// the asking user left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UserList {
    pub users: Vec<String>,
}

/// A public link to an album (D-PH-LINK): whoever has it sees the album, as its owner reads it
/// now, without signing in. The page is `/s/<key>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ShareLink {
    pub key: String,
    pub created: i64,
    /// Unix time it stops working, `None` for never.
    #[serde(default)]
    pub expires: Option<i64>,
    pub has_password: bool,
    pub allow_download: bool,
    /// Coordinates and place names shown, GPS kept in downloaded originals (off by default).
    pub show_location: bool,
}

/// `GET albums/{id}/links`: an album's public links (its owner only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ShareLinks {
    pub links: Vec<ShareLink>,
}

/// `POST albums/{id}/links`: a new public link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ShareLinkCreate {
    #[serde(default)]
    pub expires: Option<i64>,
    /// At least [`SHARE_PASSWORD_MIN`] characters; none for a link without one.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub allow_download: bool,
    #[serde(default)]
    pub show_location: bool,
}

/// Largest export `POST import/synology-photos` takes, in bytes.
pub const IMPORT_MAX_BYTES: usize = 64 << 20;

/// Answer of `POST import/synology-photos` (D-PH-MIGRATE): what came over for the asking user
/// (the Synology user of the same name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ImportResult {
    /// The export has a user of the asking user's name.
    pub user_found: bool,
    pub albums_created: u32,
    /// Albums of the same name already here, completed.
    pub albums_updated: u32,
    /// Photos put in albums (each once per album).
    pub photos_added: u32,
    /// Photos of the export's albums not found among the photos the user sees here.
    pub photos_missing: u32,
    pub favorites: u32,
    /// Named people in the export.
    pub people: u32,
    /// People here who got their name from the export (by their faces in the same photos);
    /// the others come over on a later import, once the NAS has found the faces.
    #[serde(default)]
    pub people_named: u32,
}

/// Where the playable copy of a video is (M7): made, being made, waiting its turn, or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlayState {
    Ready,
    Working,
    #[default]
    Waiting,
    Failed,
}

/// `GET asset/{id}/play/status`: asks for the copy when there is none yet; `asset/{id}/play` is
/// the copy once ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlayStatus {
    pub state: PlayState,
    /// 0 to 100 while being made.
    pub percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One year of `GET memories`: the photos taken on this day that year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryYear {
    pub year: i32,
    pub count: u32,
    pub cover: i64,
    pub cover_v: String,
}

/// `GET memories?day=MM-DD&year=YYYY` ("on this day", M8): the earlier years with photos taken on
/// that day (the browser's today), newest first; archived photos left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Memories {
    pub years: Vec<MemoryYear>,
}

/// `GET map/points` (M4): the photos with a location the user reads, newest first, as columns
/// (one array per field; archived photos and the hidden members of a stack left out).
/// Coordinates rounded to about a metre.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MapPoints {
    pub ids: Vec<i64>,
    /// The thumbnail's version (`asset/{id}/thumb?v=`); empty while it is not made.
    pub v: Vec<String>,
    pub lat: Vec<f64>,
    pub lon: Vec<f64>,
}

/// A person of `GET people` (M5): a group of faces found on the NAS, named by each user for
/// themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonEntry {
    pub id: i64,
    /// The user's name for them; empty until named.
    pub name: String,
    /// Hidden by the user (left out of the list unless asked).
    pub hidden: bool,
    /// The user's photos with them.
    pub items: u32,
    /// The face shown for them (`face/{id}/thumb`).
    pub cover: i64,
}

/// `GET people`: the people of the photos the user reads, most photos first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct People {
    pub people: Vec<PersonEntry>,
    /// The face models are installed (faces are being or were looked for).
    pub enabled: bool,
    /// Pictures looked at, of all those to look at (every library's).
    pub scanned: u32,
    pub total: u32,
}

/// `PATCH person/{id}`: the user's own name for a person, and whether they hide them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PersonPatch {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub hidden: Option<bool>,
}

/// `POST people/merge`: the people of `from` are the same as `into` (their faces join it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeopleMerge {
    pub into: i64,
    pub from: Vec<i64>,
}

/// One face of a photo (`GET asset/{id}/faces`): its box as fractions (0..1) of the picture as
/// shown (turned upright, the frame of the preview) and whose it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceEntry {
    pub id: i64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// The person, `None` for nobody (not grouped yet, or "not this person").
    pub person: Option<i64>,
    /// The user's name for the person; empty when none.
    pub name: String,
}

/// `GET asset/{id}/faces`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AssetFaces {
    pub faces: Vec<FaceEntry>,
}

/// `PATCH face/{id}`: the face belongs to `person`, or to nobody ("not this person") when it is
/// `None`; with `new_person` it starts a person of its own. A face placed by hand stays where
/// it was put (the grouping leaves it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FaceMove {
    #[serde(default)]
    pub person: Option<i64>,
    #[serde(default)]
    pub new_person: bool,
}

/// The answer of `PATCH face/{id}`: where the face is now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FaceMoved {
    pub person: Option<i64>,
}

/// Longest name of a person.
pub const PERSON_NAME_MAX: usize = 100;

/// `POST upload/check` (the phone app's backup, D-PH-UPLOAD): the BLAKE3 (hex) of files it may
/// upload, at most [`UPLOAD_CHECK_MAX`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UploadCheck {
    pub hashes: Vec<String>,
}

/// The answer: those the user already has in a library they read (indexed: a file uploaded a
/// moment ago counts once the index has read it, seconds later).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UploadKnown {
    pub known: Vec<String>,
}

/// Most hashes per `upload/check`.
pub const UPLOAD_CHECK_MAX: usize = 1000;

/// Data the Photos plugin downloads on an administrator's request (the map, the face models):
/// its version and total size in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataFile {
    pub version: String,
    pub size: u64,
}

/// `GET /api/v1/photos/map` and `GET /api/v1/photos/faces` (rynasd): data published with
/// rynas's releases, downloaded once by an administrator (nothing is downloaded until then).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DataState {
    /// What is on this NAS.
    pub installed: Option<DataFile>,
    /// What is published (read for administrators only; `None` when it could not be read).
    pub available: Option<DataFile>,
    /// The caller may download, update or remove it (an administrator).
    pub manage: bool,
    /// The download running.
    pub task: Option<String>,
}

/// One downloadable set of files: where it lives and where it comes from. The published
/// description (`<release>/<name>.json`) is `{version, files: [{name, size, sha256, url}]}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataSet {
    /// The set's name: the release tag, the API path (`/v1/photos/<name>`), the description's name.
    pub name: &'static str,
    /// The folder (rynasd's cache, root 0755: the Photos daemon reads it).
    pub dir: &'static str,
    /// The files it holds; any other name in a description is refused.
    pub files: &'static [&'static str],
    /// Bounds of the whole set's size.
    pub min_size: u64,
    pub max_size: u64,
}

impl DataSet {
    /// The published description.
    pub fn metadata_url(&self) -> String {
        format!("{}{}.json", self.release_prefix(), self.name)
    }
    /// The only place its files may come from.
    pub fn release_prefix(&self) -> String {
        format!("https://github.com/rylos/rynas/releases/download/{}/", self.name)
    }
}

/// The name of the file that says what is installed ([`DataFile`] as JSON), in the set's folder.
pub const DATA_INFO: &str = "installed.json";

/// Where the map lives: one PMTiles archive (vector tiles, zoom 0–6, OpenStreetMap data).
pub mod map {
    pub const DIR: &str = "/var/cache/rynas/maps";
    pub const FILE: &str = "world.pmtiles";
    pub const SET: super::DataSet = super::DataSet { name: "map", dir: DIR, files: &[FILE], min_size: 1 << 20, max_size: 1 << 30 };
}

/// The face models (M5): YuNet finds faces, SFace describes them (OpenCV Zoo, MIT and Apache-2.0).
pub mod faces {
    pub const DIR: &str = "/var/cache/rynas/faces";
    pub const DETECTOR: &str = "yunet.onnx";
    pub const RECOGNIZER: &str = "sface.onnx";
    pub const SET: super::DataSet = super::DataSet { name: "faces", dir: DIR, files: &[DETECTOR, RECOGNIZER], min_size: 1 << 20, max_size: 512 << 20 };
}

/// Shortest password of a public link.
pub const SHARE_PASSWORD_MIN: usize = 6;
/// Most public links of one album.
pub const MAX_LINKS: usize = 20;

/// `GET public/<key>/info`: what the link's page shows before (and around) the photos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PublicInfo {
    pub name: String,
    pub items: u32,
    pub allow_download: bool,
    pub show_location: bool,
    #[serde(default)]
    pub expires: Option<i64>,
    /// A password is asked first ([`Unlock`]); the photos answer 401 until then.
    pub locked: bool,
}

/// `POST public/<key>/unlock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Unlock {
    pub password: String,
}

/// The header rynas-web puts the link's `rynas_share` cookie in for the plugin.
pub const SHARE_TOKEN_HEADER: &str = "x-rynas-share-token";
/// The cookie the unlocked page keeps (scoped to the link's API path).
pub const SHARE_COOKIE: &str = "rynas_share";

/// `GET albums`: the user's albums, newest change first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlbumList {
    pub albums: Vec<Album>,
}

/// `POST albums`: a new album; `ids` go into a manual one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AlbumCreate {
    pub name: String,
    #[serde(default)]
    pub kind: AlbumKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<i64>,
}

/// `PATCH albums/{id}`: fields left out stay as they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AlbumPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// An item the user reads; `0` goes back to the newest item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<i64>,
    /// The search of a smart album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

/// Answer of `POST albums/{id}/add` and `/remove`: the items it holds now and how many
/// changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlbumChange {
    pub changed: u32,
    pub items: u32,
}

/// Longest description, in characters.
pub const DESCRIPTION_MAX: usize = 2000;

/// A new date taken: the local time read as UTC (as [`Month::t`]) and its offset from UTC in
/// minutes, `None` for the camera's wall clock without a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenEdit {
    pub local: i64,
    #[serde(default)]
    pub tz: Option<i32>,
}

/// A new place; both `None` take the location away.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct PlaceEdit {
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub lon: Option<f64>,
}

/// `POST assets/edit`: changes to photos of libraries the user may write, shared by everyone
/// who reads them (D-PH-META). A stack is edited as a whole. Fields left out stay as they are;
/// `reset` drops every edit and reads the files' own metadata again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AssetEdit {
    pub ids: Vec<i64>,
    /// 0 takes the rating away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<u8>,
    /// "" takes the description away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<TakenEdit>,
    /// Moves every date by this many minutes (a camera's clock that was wrong).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<PlaceEdit>,
    /// Turns the photos by this many quarter turns, clockwise (-1 counterclockwise): shown so
    /// everywhere (thumbnails, preview, faces), the files never touched. Videos stay as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<i8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

/// Answer of `POST assets/edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EditResult {
    /// Items changed (a stack counts once).
    pub edited: u32,
    /// Items the user reads but may not change.
    pub read_only: u32,
}

/// `GET timeline/{YYYY-MM}?space=&view=&v=`: one month, newest first, column by column (one array
/// per field, the same index across them: a few dozen bytes per item, no per-item objects).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Month {
    pub id: Vec<i64>,
    /// When it was taken, in its own local time (seconds since 1970 read as UTC).
    pub t: Vec<i64>,
    /// Width / height × 1000, upright (1000 when the size is not known yet).
    pub r: Vec<u32>,
    /// [`flag`] bits.
    pub f: Vec<u8>,
    /// Duration of a video in milliseconds (0 for photos).
    pub dur: Vec<u32>,
    /// Thumbhash (base64), "" until the thumbnail is made.
    pub th: Vec<String>,
    /// Items in its stack (1 when alone).
    pub sk: Vec<u32>,
    /// Version of the thumbnail and preview, for their URLs (`?v=`); "" until they are made.
    /// Hex digits and the recipe, then `t` and the quarter turns of a photo turned in Photos.
    pub tv: Vec<String>,
}

/// `GET asset/{id}`: what the viewer's info panel shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AssetInfo {
    pub id: i64,
    /// The library's name (the owner for a personal one, the share for a shared one).
    pub library: String,
    pub library_kind: LibraryKind,
    /// Path inside the library.
    pub path: String,
    pub size: u64,
    pub mime: Option<String>,
    pub video: bool,
    /// Upright size of the original.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Local time it was taken (seconds since 1970 read as UTC) and its offset in minutes
    /// east of UTC when known.
    pub taken: Option<i64>,
    pub tz: Option<i32>,
    /// Where the date comes from: `exif`, `gps`, `name`, `track`, `mtime`.
    pub taken_src: Option<String>,
    pub duration_ms: Option<u32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens: Option<String>,
    pub iso: Option<u32>,
    pub fnum: Option<f64>,
    /// Exposure time in seconds.
    pub exposure: Option<f64>,
    /// Focal length in millimetres.
    pub focal: Option<f64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// The other members of its stack, in order (RAW, motion part, burst photos, original).
    pub stack: Vec<StackMember>,
    /// Size of the preview, "" version until it is made.
    pub preview_w: Option<u32>,
    pub preview_h: Option<u32>,
    pub v: String,
    /// The asking user's marks.
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub archived: bool,
    /// A live or motion photo: `asset/{id}/motion` plays its clip (inside the file, or the
    /// video of its stack).
    #[serde(default)]
    pub motion: bool,
    /// 1 to 5 stars, 0 without.
    #[serde(default)]
    pub rating: u8,
    #[serde(default)]
    pub description: Option<String>,
    /// The user may edit it ([`AssetEdit`]).
    #[serde(default)]
    pub editable: bool,
    /// Something of it was edited (Reset shows).
    #[serde(default)]
    pub edited: bool,
    /// The place its coordinates are at (offline, GeoNames).
    #[serde(default)]
    pub place: Option<PlaceName>,
    /// Quarter turns clockwise it is shown with ([`AssetEdit::turn`]): the thumbnail, the
    /// preview, the size and the faces come turned; the original and its clip do not.
    #[serde(default)]
    pub turn: u8,
}

/// A place found for coordinates: the town, its region, the country (ISO 3166-1 alpha-2; the
/// interface writes the country's name in its own language, `country` is the English one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaceName {
    pub city: String,
    #[serde(default)]
    pub admin: Option<String>,
    pub cc: String,
    pub country: String,
    /// The town and region in other languages (`it`, `ru`, `zh`), where they have a name of
    /// their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local: Vec<LocalPlace>,
}

/// A place's names in one language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LocalPlace {
    pub lang: String,
    pub city: String,
    #[serde(default)]
    pub admin: Option<String>,
}

/// One place of `GET places`: its name, how many of the user's photos are there and the
/// newest as the cover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaceEntry {
    pub place: PlaceName,
    pub items: u32,
    pub cover: Option<i64>,
    pub cover_v: String,
}

/// `GET places`: the places of the user's photos (not archived), most photos first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlaceList {
    pub places: Vec<PlaceEntry>,
}

/// Most places `GET places` lists.
pub const MAX_PLACES: usize = 500;

/// A member of a stack in [`AssetInfo::stack`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StackMember {
    pub id: i64,
    pub path: String,
    pub video: bool,
    pub mime: Option<String>,
}

/// What rynasd tells the plugin, and the administrators' routes of rynasd about it
/// (`docs/photos/01-architecture.md` §2, M1).
///
/// rynasd decides which libraries exist and who may read them: every NAS user's `~/Photos`
/// (personal) and every shared folder an administrator marked (shared). It makes each one
/// readable by the plugin's account and writes [`internal::LIBRARIES_FILE`]; then it pokes the
/// plugin (`POST /v1/plugins/photos/internal/sync`, as root). The plugin never decides rights
/// by itself: it filters by [`internal::LibrarySpec::readers`] on every request.
pub mod internal {
    use serde::{Deserialize, Serialize};

    /// Written by rynasd (root, 0644, atomically replaced), read by the plugin.
    pub const LIBRARIES_FILE: &str = "/run/rynas/photos/libraries.json";
    /// Where rynasd mounts the personal libraries read-only: `<ROOTS_DIR>/<user>` (root
    /// 0755). The homes are 0700, so the plugin reaches a user's `Photos` only through its
    /// mount, made from a descriptor (a `Photos` replaced by a link changes nothing).
    pub const ROOTS_DIR: &str = "/run/rynas/photos/roots";
    /// The plugin's system user and group: the subject of the read ACLs rynasd grants.
    pub const PLUGIN_USER: &str = "rynas-photos";
    /// The plugin's internal routes (`<prefix>/internal/...`): accepted only from root.
    pub const INTERNAL_SYNC: &str = "/v1/plugins/photos/internal/sync";
    /// rynasd tells the plugin which folders of which libraries changed ([`Changed`], root
    /// only): the plugin walks again only those folders.
    pub const INTERNAL_CHANGED: &str = "/v1/plugins/photos/internal/changed";

    /// Names the libraries never contain, for the plugin's walks and rynasd's change recorder
    /// alike: hidden names, every `@…` (a NAS's own folders: `@eaDir`, `@Recycle`...), the
    /// snapshot and recycle folders of shares, and the temporary names of copies in progress.
    pub fn skipped_name(name: &[u8]) -> bool {
        name.starts_with(b".")
            || name.starts_with(b"@")
            || name.starts_with(b"~$")
            || matches!(name, b"#snapshot" | b"#recycle" | b"lost+found")
            || [&b".part"[..], b".tmp", b".crdownload", b".partial"].iter().any(|s| name.len() > s.len() && name.ends_with(s))
    }

    /// Body of [`INTERNAL_CHANGED`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct Changed {
        pub changes: Vec<LibraryChanges>,
    }

    /// Changed folders of one library.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LibraryChanges {
        /// [`LibrarySpec::key`].
        pub library: String,
        /// Folders relative to the library's root, `/`-separated, without a leading `/`; each
        /// one is walked again with what is below it. `""` is the whole library. Empty: the
        /// whole library too.
        #[serde(default)]
        pub dirs: Vec<String>,
    }

    /// One library as rynasd sees it.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LibrarySpec {
        /// Stable key: `personal:<user>` or `shared:<share>`.
        pub key: String,
        pub kind: super::LibraryKind,
        /// The owner (personal) or the shared folder (shared).
        pub name: String,
        /// The folder the plugin reads: the mount below [`ROOTS_DIR`] (personal), the share's
        /// real path (shared). `None` while it cannot be read (see `error`).
        pub root: Option<String>,
        /// Users who may see it: the owner (personal); the users with read or write on the
        /// share, groups expanded, denials applied (shared).
        pub readers: Vec<String>,
        /// Users who may change it (upload, edit, delete), a subset of `readers`.
        pub writers: Vec<String>,
        /// Why `root` is missing (no `Photos` folder yet, a link instead of a folder, the share
        /// has no folder...), English, for the log and the administrators' page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }

    /// [`LIBRARIES_FILE`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct LibrariesFile {
        /// Grows at every write: the plugin skips a file it has already applied.
        pub revision: u64,
        pub libraries: Vec<LibrarySpec>,
    }

    /// `GET /api/v1/photos/libraries` (rynasd, administrators): the plugin's libraries.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    pub struct PhotosAdmin {
        /// The plugin package is installed (its manifest and its user exist).
        pub installed: bool,
        /// The shared folders marked as photo libraries.
        pub shared: Vec<String>,
        pub libraries: Vec<LibrarySpec>,
    }

    /// `PUT /api/v1/photos/libraries/shared` (rynasd, administrators): the shared folders that
    /// are photo libraries. Answers a task (granting read access walks the folders).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct SharedLibraries {
        pub shares: Vec<String>,
    }
}
