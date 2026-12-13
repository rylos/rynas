//! The Surveillance plugin, rynasd's side (`docs/surveillance/01-architecture.md` §11).
//!
//! rynasd → plugin only (as for Photos): rynasd calls the plugin's socket as root, the plugin
//! (`rynas-surveillanced`, own user `rynas-surveillance`) never calls rynasd. V0 needs only to
//! know whether the plugin is installed: its manifest ([`MANIFEST`]) exists and its system user
//! resolves. Not installed, nothing happens at all, and the later routes answer 409
//! `plugin_not_installed` ([`require_installed`]). Recording storage, sealed camera secrets,
//! the access list, the notify relay and the boot start come with V1/V2.

use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::PLUGIN_USER;

use crate::ops::{Error, Res};

/// The plugin's manifest: installed when it exists (and the plugin's user resolves).
pub const MANIFEST: &str = "/usr/share/rynas/plugins/surveillance/manifest.toml";
/// The plugin's socket (systemd's: the daemon starts on a connection).
pub const SOCKET: &str = "/run/rynas/plugins/surveillance.sock";

/// Where everything is, below the configuration root (`/`, or a dry or test root).
#[derive(Debug, Clone)]
pub struct Paths {
    pub manifest: PathBuf,
    pub socket: PathBuf,
}

impl Paths {
    pub fn new(root: &Path) -> Self {
        let u = |p: &str| rynas_docker::under(root, p);
        Self { manifest: u(MANIFEST), socket: u(SOCKET) }
    }
}

/// The plugin's uid when it is installed: its manifest is a file and `user` resolves its
/// system user ([`system_user`] on a real system).
pub fn installed_uid(manifest: &Path, user: &dyn Fn(&str) -> Option<u32>) -> Option<u32> {
    if !manifest.is_file() {
        return None;
    }
    user(PLUGIN_USER)
}

/// The uid of a system user (NSS).
pub fn system_user(name: &str) -> Option<u32> {
    nix::unistd::User::from_name(name).ok().flatten().map(|u| u.uid.as_raw())
}

/// Whether the plugin is installed below `root` (blocking: reads the file system and NSS).
pub fn installed(root: &Path) -> bool {
    installed_uid(&Paths::new(root).manifest, &system_user).is_some()
}

/// 409 `plugin_not_installed` unless the plugin is installed below `root`.
pub async fn require_installed(root: PathBuf) -> Res<()> {
    let ok = tokio::task::spawn_blocking(move || installed(&root)).await.map_err(Error::internal)?;
    if ok { Ok(()) } else { Err(Error::new(StatusCode::CONFLICT, error_codes::PLUGIN_NOT_INSTALLED, "the Surveillance plugin is not installed".into())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_needs_the_manifest_and_the_user() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::new(d.path());
        assert!(p.manifest.starts_with(d.path()));
        assert!(p.socket.ends_with("run/rynas/plugins/surveillance.sock"));
        let user = |n: &str| (n == PLUGIN_USER).then_some(990);
        let none = |_: &str| None;
        assert_eq!(installed_uid(&p.manifest, &user), None, "no manifest");
        std::fs::create_dir_all(p.manifest.parent().unwrap()).unwrap();
        std::fs::write(&p.manifest, "id = \"surveillance\"\n").unwrap();
        assert_eq!(installed_uid(&p.manifest, &user), Some(990));
        assert_eq!(installed_uid(&p.manifest, &none), None, "no system user");
    }

    #[tokio::test]
    async fn not_installed_is_a_conflict() {
        let d = tempfile::tempdir().unwrap();
        let e = require_installed(d.path().to_path_buf()).await.unwrap_err();
        let r = axum::response::IntoResponse::into_response(e);
        assert_eq!(r.status(), StatusCode::CONFLICT);
    }
}
