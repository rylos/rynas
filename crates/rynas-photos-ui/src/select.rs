//! Selecting photos and acting on them (M2, `docs/photos/03-ui.md` §Timeline):
//!
//! - the check in a tile's corner (shown on hover, always while something is selected) or a
//!   day's check selects; once something is selected a click on a tile selects too, and
//!   Shift+click takes the range from the last one clicked;
//! - the bar over the top bar: how many, favorite, download, archive (or back from the
//!   archive), delete; `Esc` empties the selection, `Shift+A` archives, `Delete` deletes;
//! - the grid changes in place: favorites change their mark, what leaves the view leaves the
//!   loaded months (no reload, the scroll position stays);
//! - deleting goes through the file manager as the user (`POST assets/files` names the files,
//!   stacks whole; `jobs/new` deletes them): the kernel's permissions decide and the files go
//!   to the shares' recycle bins, said before asking when a share has none.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use rynas_api_types::photos::{AssetFiles, IdList, MAX_IDS, MarkRequest, MarkResult, Month, View, flag};

use crate::api;
use crate::i18n::{t, tn};

/// The selected photos, each with whether it is a favorite (the bar shows "Favorite" until
/// all of them are).
#[derive(Clone, Copy)]
pub struct Selection {
    pub ids: RwSignal<BTreeMap<i64, bool>>,
    /// The last photo clicked: Shift+click selects from it.
    pub anchor: StoredValue<Option<i64>>,
}

impl Selection {
    pub fn new() -> Self {
        Selection { ids: RwSignal::new(BTreeMap::new()), anchor: StoredValue::new(None) }
    }

    pub fn active(&self) -> bool {
        self.ids.with(|s| !s.is_empty())
    }

    pub fn has(&self, id: i64) -> bool {
        self.ids.with(|s| s.contains_key(&id))
    }

    pub fn toggle(&self, id: i64, favorite: bool) {
        self.ids.update(|s| {
            if s.remove(&id).is_none() {
                s.insert(id, favorite);
            }
        });
        self.anchor.set_value(Some(id));
    }

    /// Selects (or, `on` false, leaves out) all of `items`.
    pub fn set_all(&self, items: &[(i64, bool)], on: bool) {
        self.ids.update(|s| {
            for (id, f) in items {
                if on {
                    s.insert(*id, *f);
                } else {
                    s.remove(id);
                }
            }
        });
    }

    /// Empties it. Reads untracked: an effect that clears it (another section) must not
    /// wake on every selection and undo it.
    pub fn clear(&self) {
        if self.ids.with_untracked(|s| !s.is_empty()) {
            self.ids.set(BTreeMap::new());
        }
        self.anchor.set_value(None);
    }
}

impl Default for Selection {
    fn default() -> Self {
        Self::new()
    }
}

/// The ids of `order` from `a` to `b` (either way round), both included; empty when one of
/// them is not there.
pub fn range(order: &[i64], a: i64, b: i64) -> Vec<i64> {
    let (Some(i), Some(j)) = (order.iter().position(|x| *x == a), order.iter().position(|x| *x == b)) else { return Vec::new() };
    let (lo, hi) = if i <= j { (i, j) } else { (j, i) };
    order[lo..=hi].to_vec()
}

/// `mo` without the photos of `gone`; `None` when none of them is in it.
pub fn without(mo: &Month, gone: &HashSet<i64>) -> Option<Month> {
    if !mo.id.iter().any(|id| gone.contains(id)) {
        return None;
    }
    let keep: Vec<usize> = (0..mo.id.len()).filter(|&k| !gone.contains(&mo.id[k])).collect();
    Some(Month {
        id: keep.iter().map(|k| mo.id[*k]).collect(),
        t: keep.iter().map(|k| mo.t[*k]).collect(),
        r: keep.iter().map(|k| mo.r[*k]).collect(),
        f: keep.iter().map(|k| mo.f[*k]).collect(),
        dur: keep.iter().map(|k| mo.dur[*k]).collect(),
        th: keep.iter().map(|k| mo.th[*k].clone()).collect(),
        sk: keep.iter().map(|k| mo.sk[*k]).collect(),
        tv: keep.iter().map(|k| mo.tv[*k].clone()).collect(),
    })
}

/// `mo` with the favorite mark of `ids` set to `on`; `None` when nothing changes.
pub fn with_favorite(mo: &Month, ids: &HashSet<i64>, on: bool) -> Option<Month> {
    let mut out = mo.clone();
    let mut changed = false;
    for k in 0..out.id.len() {
        if ids.contains(&out.id[k]) {
            let f = if on { out.f[k] | flag::FAVORITE } else { out.f[k] & !flag::FAVORITE };
            changed |= f != out.f[k];
            out.f[k] = f;
        }
    }
    changed.then_some(out)
}

/// The loaded months of a grid, changed in place by the actions.
pub type Months = Arc<Vec<RwSignal<Option<Arc<Month>>>>>;

/// Applies `f` to every loaded month (a month it changes is set again).
pub fn change_months(months: &Months, f: impl Fn(&Month) -> Option<Month>) {
    for slot in months.iter() {
        let changed = slot.with_untracked(|m| m.as_ref().and_then(|m| f(m)));
        if let Some(m) = changed {
            slot.set(Some(Arc::new(m)));
        }
    }
}

/// A photo's favorite mark changed (here or in the viewer): the grid shows it, and in the
/// favorites view a photo no longer a favorite leaves it.
pub fn favorite_changed(months: &Months, view: View, ids: &HashSet<i64>, on: bool) {
    if view == View::Favorites && !on {
        change_months(months, |m| without(m, ids));
    } else {
        change_months(months, |m| with_favorite(m, ids, on));
    }
}

/// What the bar is doing.
#[derive(Debug, Clone, PartialEq)]
enum State {
    Idle,
    Busy,
    /// The deletion to confirm: the files and whether every one goes to a recycle bin.
    Confirm { ids: Vec<i64>, paths: Vec<String>, recycle: bool },
    /// A line for the user (done, or why not).
    Note(String),
}

/// The shares of the file manager, for their recycle bins.
#[derive(serde::Deserialize, Default)]
struct SharesInfo {
    #[serde(default)]
    shares: Vec<ShareInfo>,
}

#[derive(serde::Deserialize)]
struct ShareInfo {
    name: String,
    #[serde(default)]
    recycle: bool,
}

/// Whether every path's share (its first part) has a recycle bin.
pub fn all_recycled(paths: &[String], with_bin: &HashSet<String>) -> bool {
    paths.iter().all(|p| p.trim_start_matches('/').split('/').next().is_some_and(|s| with_bin.contains(s)))
}

/// The bar shown over the top bar while photos are selected.
#[component]
pub fn ActionBar(
    sel: Selection,
    months: StoredValue<Option<Months>>,
    view: View,
    /// A folder: every photo stays shown whatever its marks.
    #[prop(optional)]
    folder: bool,
) -> impl IntoView {
    let state = RwSignal::new(State::Idle);
    let count = move || sel.ids.with(|s| s.len());
    let all_fav = move || sel.ids.with(|s| !s.is_empty() && s.values().all(|f| *f));
    let ids_now = move || sel.ids.with_untracked(|s| s.keys().copied().collect::<Vec<i64>>());
    let note = move |key: &'static str| state.set(State::Note(t(key).to_string()));
    /// Most photos one download takes: their ids travel in the address.
    const MAX_DOWNLOAD: usize = 1000;
    // the server takes at most MAX_IDS at once: said here rather than as a failure
    let too_many = move |ids: &[i64]| {
        let over = ids.len() > MAX_IDS;
        if over {
            note("act.too_many");
        }
        over
    };

    let favorite = move || {
        let ids = ids_now();
        if too_many(&ids) {
            return;
        }
        let on = !sel.ids.with_untracked(|s| s.values().all(|f| *f));
        let Some(months) = months.get_value() else { return };
        state.set(State::Busy);
        leptos::task::spawn_local(async move {
            match api::post::<_, MarkResult>("/assets/mark", &MarkRequest { ids: ids.clone(), favorite: Some(on), archived: None }).await {
                Ok(_) => {
                    let set: HashSet<i64> = ids.iter().copied().collect();
                    favorite_changed(&months, view, &set, on);
                    sel.ids.update(|s| s.values_mut().for_each(|f| *f = on));
                    if view == View::Favorites && !on {
                        sel.clear();
                    }
                    state.set(State::Idle);
                }
                Err(_) => note("act.failed"),
            }
        });
    };
    let archive = move || {
        let ids = ids_now();
        if too_many(&ids) {
            return;
        }
        let on = folder || view != View::Archive;
        let Some(months) = months.get_value() else { return };
        state.set(State::Busy);
        leptos::task::spawn_local(async move {
            match api::post::<_, MarkResult>("/assets/mark", &MarkRequest { ids: ids.clone(), favorite: None, archived: Some(on) }).await {
                Ok(_) => {
                    // archived photos leave the timeline, unarchived ones the archive; the
                    // favorites show both
                    if view != View::Favorites && !folder {
                        let set: HashSet<i64> = ids.iter().copied().collect();
                        change_months(&months, |m| without(m, &set));
                    }
                    sel.clear();
                    note(if on { "act.archived" } else { "act.unarchived" });
                }
                Err(_) => note("act.failed"),
            }
        });
    };
    let download = move || {
        let ids = ids_now();
        if ids.len() > MAX_DOWNLOAD {
            note("act.too_many_download");
            return;
        }
        match ids.as_slice() {
            [] => {}
            [one] => api::save(&api::original(*one, true)),
            many => api::save(&api::download(many)),
        }
    };
    let ask_delete = move || {
        let ids = ids_now();
        if too_many(&ids) {
            return;
        }
        state.set(State::Busy);
        leptos::task::spawn_local(async move {
            let files = api::post::<_, AssetFiles>("/assets/files", &IdList { ids: ids.clone() }).await;
            let shares = api::get_api::<SharesInfo>("/api/v1/files/shares").await.unwrap_or_default();
            match files {
                Ok(f) if f.paths.is_empty() => note("act.failed"),
                Ok(f) if !f.writable => note("act.read_only"),
                Ok(f) => {
                    let with_bin: HashSet<String> = shares.shares.into_iter().filter(|s| s.recycle).map(|s| s.name).collect();
                    let recycle = all_recycled(&f.paths, &with_bin);
                    state.set(State::Confirm { ids, paths: f.paths, recycle });
                }
                Err(_) => note("act.failed"),
            }
        });
    };
    let delete = move || {
        let State::Confirm { ids, paths, .. } = state.get_untracked() else { return };
        let Some(months) = months.get_value() else { return };
        state.set(State::Busy);
        leptos::task::spawn_local(async move {
            let job = serde_json::json!({ "op": "delete", "sources": paths });
            match api::post_api::<_, serde_json::Value>("/api/v1/files/jobs/new", &job).await {
                Ok(_) => {
                    let set: HashSet<i64> = ids.iter().copied().collect();
                    change_months(&months, |m| without(m, &set));
                    sel.clear();
                    note("act.deleted");
                }
                Err(_) => note("act.failed"),
            }
        });
    };

    // keys while something is selected and no photo is open over the grid
    let (a2, d2) = (archive, ask_delete);
    let listener = window_event_listener(leptos::ev::keydown, move |ev| {
        if !sel.active() || ev.ctrl_key() || ev.meta_key() || ev.alt_key() || crate::timeline::asset_of_path(&crate::pathname()).is_some() {
            return;
        }
        // one action at a time, as the disabled buttons say
        if state.get_untracked() == State::Busy {
            return;
        }
        match (ev.key().as_str(), ev.shift_key()) {
            ("Escape", _) => {
                if matches!(state.get_untracked(), State::Confirm { .. }) {
                    state.set(State::Idle);
                } else {
                    sel.clear();
                }
            }
            ("A", true) => a2(),
            ("Delete", _) => d2(),
            _ => return,
        }
        ev.prevent_default();
    });
    // a window listener stays after its view unless removed
    on_cleanup(move || listener.remove());
    // a new selection forgets the last line
    Effect::new(move || {
        if sel.active() && matches!(state.get_untracked(), State::Note(_)) {
            state.set(State::Idle);
        }
    });

    // a line goes by itself after a while
    Effect::new(move || {
        if let State::Note(text) = state.get() {
            set_timeout(
                // the bar may be gone by then (another section)
                move || {
                    if state.try_get_untracked() == Some(State::Note(text)) {
                        state.try_set(State::Idle);
                    }
                },
                std::time::Duration::from_secs(5),
            );
        }
    });
    let busy = move || state.with(|s| *s == State::Busy);
    view! {
        <Show when=move || sel.active()>
            <div class="ph-selbar" role="toolbar" aria-label=move || t("act.selection")>
                <button type="button" class="ph-icon-btn" title=move || t("act.clear") aria-label=move || t("act.clear") on:click=move |_| sel.clear()>"✕"</button>
                <span class="ph-sel-count">{move || tn("act.selected", count())}</span>
                <span class="ph-sel-gap"></span>
                <button type="button" class="ph-act" disabled=busy on:click=move |_| favorite()>
                    <span aria-hidden="true">{move || if all_fav() { "★" } else { "☆" }}</span>
                    <span class="ph-act-label">{move || t(if all_fav() { "act.unfavorite" } else { "act.favorite" })}</span>
                </button>
                <button type="button" class="ph-act" on:click=move |_| download()>
                    <span aria-hidden="true">"⤓"</span><span class="ph-act-label">{t("act.download")}</span>
                </button>
                <button type="button" class="ph-act" disabled=busy title="Shift+A" on:click=move |_| archive()>
                    <span aria-hidden="true">"▣"</span>
                    <span class="ph-act-label">{t(if view == View::Archive && !folder { "act.unarchive" } else { "act.archive" })}</span>
                </button>
                <button type="button" class="ph-act ph-danger" disabled=busy on:click=move |_| ask_delete()>
                    <span aria-hidden="true">"🗑"</span><span class="ph-act-label">{t("act.delete")}</span>
                </button>
            </div>
        </Show>
        {move || match state.get() {
            State::Confirm { paths, recycle, .. } => {
                let n = paths.len();
                let d = delete;
                view! {
                    // closed by a click on the shade only (events are delegated: a click
                    // inside the dialog reaches this handler too)
                    <div class="ph-dialog-back" on:click=move |ev: leptos::ev::MouseEvent| {
                        let on_shade = ev
                            .target()
                            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
                            .is_some_and(|e| e.class_list().contains("ph-dialog-back"));
                        if on_shade {
                            state.set(State::Idle);
                        }
                    }>
                        <div class="ph-dialog" role="alertdialog" aria-modal="true">
                            <p class="ph-dialog-title">{if n == 1 { t("act.delete_file").to_string() } else { tn("act.delete_files", n) }}</p>
                            <p class:ph-warn=!recycle>{t(if recycle { "act.to_recycle" } else { "act.no_recycle" })}</p>
                            <div class="ph-dialog-buttons">
                                <button type="button" class="ph-chip" on:click=move |_| state.set(State::Idle)>{t("act.cancel")}</button>
                                <button type="button" class="ph-chip ph-danger" on:click=move |_| d()>{t(if recycle { "act.delete" } else { "act.delete_forever" })}</button>
                            </div>
                        </div>
                    </div>
                }.into_any()
            }
            State::Note(text) => view! { <div class="ph-toast" role="status" on:click=move |_| state.set(State::Idle)>{text}</div> }.into_any(),
            _ => ().into_any(),
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn month() -> Month {
        Month {
            id: vec![1, 2, 3],
            t: vec![30, 20, 10],
            r: vec![1000, 1500, 750],
            f: vec![0, flag::VIDEO, flag::FAVORITE],
            dur: vec![0, 5000, 0],
            th: vec!["a".into(), "b".into(), "c".into()],
            sk: vec![1, 1, 2],
            tv: vec!["x".into(), "y".into(), "z".into()],
        }
    }

    #[test]
    fn ranges_either_way() {
        let o = [5, 4, 3, 2, 1];
        assert_eq!(range(&o, 4, 2), vec![4, 3, 2]);
        assert_eq!(range(&o, 2, 4), vec![4, 3, 2]);
        assert_eq!(range(&o, 3, 3), vec![3]);
        assert!(range(&o, 3, 9).is_empty());
    }

    #[test]
    fn months_lose_photos_column_by_column() {
        let m = month();
        assert!(without(&m, &HashSet::from([9])).is_none());
        let w = without(&m, &HashSet::from([2])).unwrap();
        assert_eq!((w.id, w.t, w.f, w.dur, w.th, w.sk, w.tv), (vec![1, 3], vec![30, 10], vec![0, flag::FAVORITE], vec![0, 0], vec!["a".to_string(), "c".into()], vec![1, 2], vec!["x".to_string(), "z".into()]));
    }

    #[test]
    fn favorites_change_only_their_bit() {
        let m = month();
        let w = with_favorite(&m, &HashSet::from([2, 3]), true).unwrap();
        assert_eq!(w.f, vec![0, flag::VIDEO | flag::FAVORITE, flag::FAVORITE]);
        assert!(with_favorite(&m, &HashSet::from([3]), true).is_none(), "already one");
        assert_eq!(with_favorite(&m, &HashSet::from([3]), false).unwrap().f[2], 0);
    }

    #[test]
    fn recycle_bins_by_share() {
        let bins = HashSet::from(["home".to_string(), "Fam".to_string()]);
        assert!(all_recycled(&["/home/Photos/a.jpg".into(), "/Fam/x/b.jpg".into()], &bins));
        assert!(!all_recycled(&["/home/Photos/a.jpg".into(), "/Other/c.jpg".into()], &bins));
    }
}
