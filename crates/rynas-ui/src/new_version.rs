//! A page left open while rynas is updated keeps running the old interface: the server's
//! version, read again at every reconnect of the event stream, tells (rynas-web serves both
//! the interface and that version). The page then reloads by itself as soon as nothing would
//! be lost by it, once per version; until then a bar above the tasks offers the reload.

use std::cell::RefCell;
use std::time::Duration;

use leptos::prelude::*;

use crate::i18n::{tf, tr};
use crate::icons::{self, Icon};
use crate::live::{Conn, use_live};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The version this tab already reloaded itself for (`sessionStorage`): a cache on the way that
/// still gives the old interface must not make it reload for ever.
const RELOADED_KEY: &str = "rynas.reloaded";
const CHECK_EVERY: Duration = Duration::from_secs(3);

thread_local! {
    /// The page something was last typed or chosen in.
    static EDITED: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn newer(server: &str) -> Option<String> {
    (!server.is_empty() && server != VERSION).then(|| server.to_string())
}

/// Pages that hold more than their address says (the file manager's tabs and selection, the
/// steps of a new volume) or that play something: only the user reloads them.
fn keeps_state(path: &str) -> bool {
    ["/files", "/photos", "/surveillance", "/storage/create"]
        .iter()
        .any(|p| path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

fn path() -> String {
    window().location().pathname().unwrap_or_default()
}

/// The file manager's uploads go on while another page is shown, and end with the page.
fn uploading() -> bool {
    document().document_element().is_some_and(|e| e.has_attribute("data-uploading"))
}

fn nothing_to_lose() -> bool {
    let p = path();
    !keeps_state(&p)
        && EDITED.with(|e| e.borrow().as_deref() != Some(p.as_str()))
        && !uploading()
        && document().query_selector("dialog[open]").ok().flatten().is_none()
        // the result of the update itself is still to come, and rynasd restarts after it
        && crate::tasks::tasks().list.with_untracked(|l| l.iter().all(|t| t.status.is_finished()))
}

fn reload(version: &str) {
    if let Ok(Some(s)) = window().session_storage() {
        let _ = s.set_item(RELOADED_KEY, version);
    }
    let _ = window().location().reload();
}

fn reloaded_for(version: &str) -> bool {
    window().session_storage().ok().flatten().and_then(|s| s.get_item(RELOADED_KEY).ok().flatten()).as_deref() == Some(version)
}

/// Once, in the shell's dock.
#[component]
pub fn NewVersionBar() -> impl IntoView {
    let live = use_live();
    let found = Memo::new(move |_| {
        if live.conn.get() == Conn::Demo {
            return None;
        }
        live.system.with(|s| s.as_ref().and_then(|s| newer(&s.rynas_version)))
    });
    let typed = window_event_listener_untyped("input", |_| EDITED.with(|e| *e.borrow_mut() = Some(path())));
    on_cleanup(move || typed.remove());
    // one timer at most, only while a reload is waited for
    Effect::new(move |old: Option<Option<IntervalHandle>>| {
        if let Some(h) = old.flatten() {
            h.clear();
        }
        let v = found.get().filter(|v| !reloaded_for(v))?;
        set_interval_with_handle(
            move || {
                if live.conn.get_untracked() == Conn::Live && nothing_to_lose() {
                    reload(&v);
                }
            },
            CHECK_EVERY,
        )
        .ok()
    });
    view! {
        {move || found.get().map(|v| {
            let to = v.clone();
            view! {
                <div class="pending sysp-pending" role="status">
                    <Icon icon=icons::REFRESH_CW size=16 />
                    <span class="pending-text">{tf("newver.text", &[("version", &v)])}</span>
                    <div class="pending-actions">
                        <button type="button" class="btn primary sm" on:click=move |_| reload(&to)>{tr("newver.reload")}</button>
                    </div>
                </div>
            }
        })}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_version_counts() {
        assert_eq!(newer(VERSION), None);
        assert_eq!(newer(""), None);
        assert_eq!(newer("99.0.0").as_deref(), Some("99.0.0"));
    }

    #[test]
    fn pages_only_the_user_reloads() {
        for p in ["/files", "/files/volume1/docs", "/photos/asset/1", "/surveillance/live", "/storage/create"] {
            assert!(keeps_state(p), "{p}");
        }
        for p in ["/", "/system/updates", "/storage", "/storage/volumes/files", "/filesystem"] {
            assert!(!keeps_state(p), "{p}");
        }
    }
}
