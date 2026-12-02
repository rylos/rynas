//! Optional plugins: separate packages with their own daemon, reached through rynas-web at
//! `/api/v1/plugins/<id>/…` (`docs/photos/01-architecture.md` §1).
//!
//! A plugin package installs `/usr/share/rynas/plugins/<id>/manifest.toml` ([`Manifest`]) and
//! a socket unit listening on `/run/rynas/plugins/<id>.sock`. rynas-web lists the manifests
//! (`GET /api/v1/plugins`, [`PluginList`]) and forwards a plugin's routes to its socket with
//! the session user; without the socket the answer is 404
//! [`crate::error_codes::PLUGIN_NOT_INSTALLED`].

use serde::{Deserialize, Serialize};

/// Where plugin daemons listen: `<RUN_DIR>/<id>.sock` (root 0755, so only root places sockets).
pub const RUN_DIR: &str = "/run/rynas/plugins";
/// Where plugin packages put their manifest: `<SHARE_DIR>/<id>/manifest.toml`.
pub const SHARE_DIR: &str = "/usr/share/rynas/plugins";
/// Version of the plugin contract this rynas speaks ([`Manifest::api`]).
pub const API_VERSION: u32 = 1;

/// A plugin id: 1 to 32 characters `[a-z0-9-]`, starting with a letter. It names the socket,
/// the manifest folder and the route prefix, so nothing else is accepted.
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `manifest.toml` of a plugin package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Equal to the folder name; see [`valid_id`].
    pub id: String,
    /// Name in the interface (English; the interface translates `plugin.<id>.name`).
    pub name: String,
    /// The plugin contract it was built for ([`API_VERSION`]); a newer one is listed as not
    /// usable.
    pub api: u32,
    /// Version of the plugin package.
    #[serde(default)]
    pub version: String,
    /// Its interface: the entry module (a file name, see [`valid_ui_file`]) inside
    /// `<SHARE_DIR>/<id>/ui/`, which rynas-web serves at `/plugin-ui/<id>/` ([`ui_url`]).
    #[serde(default)]
    pub ui: Option<String>,
}

/// Where rynas-web serves the files of a plugin's `ui/` folder.
pub fn ui_url(id: &str, file: &str) -> String {
    format!("/plugin-ui/{id}/{file}")
}

/// A path inside a plugin's `ui/` folder: at most 4 parts of `[A-Za-z0-9._-]`, none starting
/// with a dot (no `..`, no hidden files).
pub fn valid_ui_file(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    (1..=4).contains(&parts.len())
        && path.len() <= 200
        && parts.iter().all(|p| !p.is_empty() && !p.starts_with('.') && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
}

/// One entry of `GET /api/v1/plugins`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Its socket exists: requests reach the daemon (systemd starts it on the first one).
    pub available: bool,
    /// It speaks a contract this rynas knows ([`API_VERSION`] or older).
    pub compatible: bool,
    /// URL of its interface's entry module, when it has one, it is available and compatible.
    #[serde(default)]
    pub ui: Option<String>,
}

/// Answer of `GET /api/v1/plugins`, sorted by id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PluginList {
    pub plugins: Vec<PluginInfo>,
}

/// One optional plugin rynas can install itself (`GET /api/v1/plugin-store`): the package of
/// the same release as rynas, downloaded from rynas's releases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginOffer {
    /// The plugin id ([`valid_id`]).
    pub id: String,
    /// Its Debian package.
    pub package: String,
    /// Its manifest is installed.
    pub installed: bool,
    /// The version an install brings (rynas's own).
    pub version: String,
    /// Why it cannot be installed here (`arch`: no package for this architecture; `apt`:
    /// no apt); `None` when it can.
    #[serde(default)]
    pub blocked: Option<String>,
    /// The install or removal running now, if any.
    #[serde(default)]
    pub task_id: Option<String>,
}

/// Answer of `GET /api/v1/plugin-store`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PluginStore {
    pub plugins: Vec<PluginOffer>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        for ok in ["photos", "a", "nvr-2", "x0"] {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in ["", "Photos", "0abc", "-x", "a/b", "a.b", "..", "a_b", &"a".repeat(33)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn ui_files() {
        for ok in ["photos-ui-0123456789abcdef.js", "a/b.wasm", "x_y-1.css"] {
            assert!(valid_ui_file(ok), "{ok}");
        }
        for bad in ["", "../x", "a/../b", ".hidden", "a//b", "/abs", "a b", "a/b/c/d/e", "a\\b"] {
            assert!(!valid_ui_file(bad), "{bad}");
        }
    }
}
