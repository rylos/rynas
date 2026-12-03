//! rynas-photos: the optional Photos plugin of rynas (`docs/photos/`).
//!
//! `rynas-photosd` is socket-activated on `/run/rynas/plugins/photos.sock`, runs as the system
//! user `rynas-photos`, keeps its index in `/var/lib/rynas-photos/index.db` and leaves after
//! two idle minutes: installed and unused, it takes no memory (D-PH-PKG). rynas-web forwards
//! `/api/v1/plugins/photos/…` to it with the session user (`rynas_web::plugins`).

pub mod activation;
pub mod albums;
pub mod child;
pub mod db;
pub mod dirty;
pub mod edits;
pub mod faces;
pub mod folders;
pub mod fsafe;
pub mod geo;
pub mod heif;
pub mod import;
pub mod marks;
pub mod meta;
pub mod motion;
pub mod mp4;
pub mod people;
pub mod raw;
pub mod scan;
pub mod search;
pub mod server;
pub mod share;
pub mod stacks;
pub mod sync;
pub mod thumb;
pub mod timeline;
pub mod trash;
pub mod video;
pub mod work;
pub mod xmp;
