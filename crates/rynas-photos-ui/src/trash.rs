//! The Trash (`GET trash`, crate rynas-photos `trash`): the photos deleted from Photos, waiting
//! in their shared folder's recycle bin. The page asks the file manager which of their files are
//! still there (the bin's cleanup empties it after the folder's days; a name taken twice became
//! `Copy #n of <name>`, told apart by size and date) and forgets the others. "Restore" moves
//! the files back with a job of the file manager (as the user: their rights decide; a name taken
//! meanwhile keeps both) and tells Photos, which gives the photo back its albums, marks and
//! edits once indexed; "Delete for good" and "Empty the trash" delete the files from the bin.

use std::collections::{BTreeSet, HashMap};

use leptos::prelude::*;
use rynas_api_types::photos::{IdList, TrashEntry, TrashList};
use serde::Deserialize;

use crate::api::{self, Fail};
use crate::i18n::{t, tn};

/// `Copy #1 of` … tried for a name taken in the bin.
const COPIES: usize = 20;

/// An entry with its files as they are in the bin now: (path in the bin, folder to go back to).
#[derive(Clone)]
struct Found {
    e: TrashEntry,
    files: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct Taken {
    taken: Vec<TakenItem>,
}

#[derive(Deserialize)]
struct TakenItem {
    name: String,
    size: u64,
    mtime: i64,
}

fn files_url(route: &str, path: &str) -> String {
    format!("/api/v1/files/{route}?path={}", String::from(js_sys::encode_uri_component(path)))
}

/// Names asked at once (a request's body is at most 4 MiB).
const NAMES: usize = 5000;
/// An entry whose files are not in the bin is forgotten only this long after the deletion: the
/// file manager's job may still be on its way there.
const SETTLE_S: i64 = 3600;

/// Which of `names` are in `dir`; `None`: unknown (no answer, a volume that is away), which is
/// never "gone": the entry holds the photo's albums, marks and edits.
async fn in_folder(dir: &str, names: &[String]) -> Option<Vec<TakenItem>> {
    let mut out = Vec::new();
    for part in names.chunks(NAMES) {
        match api::post_api::<_, Taken>(&files_url("exists", dir), &part).await {
            Ok(tk) => out.extend(tk.taken),
            // no such folder: the bin dropped it, as long as the shared folder itself is there
            Err(Fail::Missing) => {
                let share = dir.trim_start_matches('/').split('/').next()?;
                let bin = [String::from("#recycle")];
                return api::post_api::<_, Taken>(&files_url("exists", &format!("/{share}")), &bin).await.ok().map(|_| Vec::new());
            }
            Err(_) => return None,
        }
    }
    Some(out)
}

/// The entries and where their files are in the bin; those with no file left are forgotten.
async fn load() -> Result<Vec<Found>, Fail> {
    let list = api::get::<TrashList>("/trash").await?;
    // each bin folder asked once, for every name its entries may have there
    let mut asked: HashMap<String, BTreeSet<String>> = HashMap::new();
    for e in &list.entries {
        for f in &e.files {
            let names = asked.entry(f.bin_dir.clone()).or_default();
            names.insert(f.name.clone());
            for n in 1..=COPIES {
                names.insert(format!("Copy #{n} of {}", f.name));
            }
        }
    }
    let mut there: HashMap<String, Vec<TakenItem>> = HashMap::new();
    for (dir, names) in asked {
        let names: Vec<String> = names.into_iter().collect();
        if let Some(items) = in_folder(&dir, &names).await {
            there.insert(dir, items);
        }
    }
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let mut found = Vec::new();
    let mut gone = Vec::new();
    let mut unknown = false;
    for e in list.entries {
        if e.files.iter().any(|f| !there.contains_key(&f.bin_dir)) {
            // (someone who only reads the library may not see its bin at all)
            unknown |= e.writable;
            continue;
        }
        let mut used: BTreeSet<String> = BTreeSet::new();
        let files: Vec<(String, String)> = e
            .files
            .iter()
            .filter_map(|f| {
                let items = there.get(&f.bin_dir)?;
                let copy = |n: &str| n == f.name || n.strip_prefix("Copy #").and_then(|r| r.split_once(" of ")).is_some_and(|(_, rest)| rest == f.name);
                let it = items.iter().find(|i| copy(&i.name) && i.size == f.size && i.mtime == f.mtime && !used.contains(&format!("{}/{}", f.bin_dir, i.name)))?;
                let path = format!("{}/{}", f.bin_dir, it.name);
                used.insert(path.clone());
                Some((path, f.dest_dir.clone()))
            })
            .collect();
        if files.is_empty() {
            if e.writable && now - e.deleted > SETTLE_S {
                gone.push(e.id);
            }
        } else {
            found.push(Found { e, files });
        }
    }
    if !gone.is_empty() {
        let _ = api::post::<_, serde_json::Value>("/trash/forget", &IdList { ids: gone }).await;
    }
    // nothing to show, but not because it is empty
    if found.is_empty() && unknown {
        return Err(Fail::Network);
    }
    Ok(found)
}

/// Makes the folder `dest` again when it is gone (removed after its photos went to the bin).
async fn make_folder(dest: &str) {
    if let Some((share, rel)) = dest.trim_start_matches('/').split_once('/') {
        let name = String::from(js_sys::encode_uri_component(rel));
        let _ = api::post_api::<_, serde_json::Value>(&format!("{}&name={name}&parents=1", files_url("mkdir", &format!("/{share}"))), &serde_json::json!({})).await;
    }
}

/// A day and time in the page's language.
fn when(secs: i64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64((secs * 1000) as f64));
    let opts = js_sys::Object::new();
    for (k, v) in [("day", "numeric"), ("month", "short"), ("year", "numeric"), ("hour", "2-digit"), ("minute", "2-digit")] {
        let _ = js_sys::Reflect::set(&opts, &k.into(), &v.into());
    }
    d.to_locale_string(&crate::i18n::lang(), &opts).as_string().unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    None,
    /// Delete the chosen ones (`false`) or every one (`true`) for good.
    Forever(bool),
}

#[component]
pub fn TrashView() -> impl IntoView {
    let data = LocalResource::new(load);
    let chosen = RwSignal::new(BTreeSet::<i64>::new());
    let ask = RwSignal::new(Ask::None);
    let busy = RwSignal::new(false);
    let note: RwSignal<Option<String>> = RwSignal::new(None);
    let entries = move || data.get().and_then(Result::ok).unwrap_or_default();
    let picked = move |all: bool| -> Vec<Found> {
        let c = chosen.get_untracked();
        entries().into_iter().filter(|f| f.e.writable && (all || c.contains(&f.e.id))).collect()
    };
    let restore = move |_| {
        let list = picked(false);
        if list.is_empty() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            // one move per folder the files go back to
            let mut by_dest: HashMap<String, Vec<String>> = HashMap::new();
            for f in &list {
                for (src, dest) in &f.files {
                    by_dest.entry(dest.clone()).or_default().push(src.clone());
                }
            }
            let mut failed: BTreeSet<String> = BTreeSet::new();
            for (dest, sources) in by_dest {
                make_folder(&dest).await;
                let job = serde_json::json!({ "op": "move", "sources": sources, "dest": dest, "conflict": "rename" });
                if api::post_api::<_, serde_json::Value>("/api/v1/files/jobs/new", &job).await.is_err() {
                    failed.insert(dest);
                }
            }
            // those whose files do not move stay in the Trash
            let ids: Vec<i64> = list.iter().filter(|f| f.files.iter().any(|(_, dest)| !failed.contains(dest))).map(|f| f.e.id).collect();
            let n = ids.len();
            if n > 0 {
                let _ = api::post::<_, serde_json::Value>("/trash/restore", &IdList { ids }).await;
            }
            note.set(Some(if failed.is_empty() { tn("trash.restoring", n) } else { t("act.failed").to_string() }));
            chosen.set(BTreeSet::new());
            busy.set(false);
            data.refetch();
        });
    };
    let forever = move |all: bool| {
        let list = picked(all);
        ask.set(Ask::None);
        if list.is_empty() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            let sources: Vec<String> = list.iter().flat_map(|f| f.files.iter().map(|(s, _)| s.clone())).collect();
            let job = serde_json::json!({ "op": "delete", "sources": sources, "permanent": true });
            let ok = api::post_api::<_, serde_json::Value>("/api/v1/files/jobs/new", &job).await.is_ok();
            if ok {
                let ids: Vec<i64> = list.iter().map(|f| f.e.id).collect();
                let _ = api::post::<_, serde_json::Value>("/trash/forget", &IdList { ids }).await;
            }
            note.set(Some(if ok { tn("trash.deleted", list.len()) } else { t("act.failed").to_string() }));
            chosen.set(BTreeSet::new());
            busy.set(false);
            data.refetch();
        });
    };

    view! {
        <div class="ph-folders">
            <div class="ph-page-head"><h2 class="ph-page-title">{t("nav.trash")}</h2></div>
            <p class="ph-hint">{t("trash.hint")}</p>
            {move || note.get().map(|n| view! { <p class="ph-hint ph-trash-note" role="status">{n}</p> })}
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }
                .into_any(),
                Some(Ok(list)) if list.is_empty() => view! { <p class="ph-note">{t("trash.empty")}</p> }.into_any(),
                Some(Ok(list)) => {
                    let any_writable = list.iter().any(|f| f.e.writable);
                    let all_ids: Vec<i64> = list.iter().filter(|f| f.e.writable).map(|f| f.e.id).collect();
                    view! {
                        <div class="ph-spaces ph-trash-tools" role="group">
                            <button type="button" class="ph-chip" disabled=move || !any_writable
                                on:click=move |_| { let ids = all_ids.clone(); chosen.update(|c| if c.len() == ids.len() { c.clear() } else { *c = ids.into_iter().collect(); }); }>
                                {move || if chosen.with(|c| !c.is_empty()) { t("act.clear") } else { t("trash.all") }}
                            </button>
                            <button type="button" class="ph-chip primary" disabled=move || busy.get() || chosen.with(BTreeSet::is_empty) on:click=restore>{t("trash.restore")}</button>
                            <button type="button" class="ph-chip ph-danger" disabled=move || busy.get() || chosen.with(BTreeSet::is_empty) on:click=move |_| ask.set(Ask::Forever(false))>{t("act.delete_forever")}</button>
                            <button type="button" class="ph-chip" disabled=move || busy.get() || !any_writable on:click=move |_| ask.set(Ask::Forever(true))>{t("trash.empty_all")}</button>
                        </div>
                        {move || match ask.get() {
                            Ask::Forever(all) => {
                                let n = if all { entries().iter().filter(|f| f.e.writable).count() } else { chosen.with(BTreeSet::len) };
                                Some(view! {
                                    <div class="ph-trash-ask" role="alertdialog">
                                        <p class="ph-warn">{tn("trash.confirm", n)}</p>
                                        <button type="button" class="ph-chip" on:click=move |_| ask.set(Ask::None)>{t("act.cancel")}</button>
                                        <button type="button" class="ph-chip ph-danger" on:click=move |_| forever(all)>{t("act.delete_forever")}</button>
                                    </div>
                                })
                            }
                            Ask::None => None,
                        }}
                        <div class="ph-trash">
                            {list.into_iter().map(|f| tile(f.e, chosen)).collect_view()}
                        </div>
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

fn tile(e: TrashEntry, chosen: RwSignal<BTreeSet<i64>>) -> impl IntoView {
    let id = e.id;
    let src = format!("{}/trash/{id}/thumb", api::base());
    let label = format!("{} · {}", when(e.deleted), e.by);
    let writable = e.writable;
    view! {
        <button type="button" class="ph-trash-item" class:chosen=move || chosen.with(|c| c.contains(&id)) disabled=!writable
            aria-pressed=move || chosen.with(|c| c.contains(&id)).to_string()
            on:click=move |_| chosen.update(|c| if !c.remove(&id) { c.insert(id); })>
            // no thumbnail kept (a video never drawn): the plain square, no broken picture
            <span class="ph-trash-pic">
                <img src=src alt="" loading="lazy" decoding="async" draggable="false"
                    on:error=move |ev| { let el: web_sys::HtmlElement = event_target(&ev); let _ = el.style().set_property("visibility", "hidden"); } />
            </span>
            {(e.kind == "video").then(|| view! { <span class="ph-trash-kind">"▶"</span> })}
            <span class="ph-trash-when">{label}</span>
        </button>
    }
}
