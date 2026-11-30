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
}

/// `GET libraries`: the libraries the asking user can see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LibraryList {
    pub libraries: Vec<Library>,
}
