//! The folder view (M2, `GET folders`): the libraries, then their folders as on the disk.
//! A path of links on top, the folders as cards (cover, name, items below), the folder's own
//! photos in the timeline's grid (months, scrubber, selection, viewer). The address names the
//! place (`/photos/folders/<library>/<path>`), so Back, a bookmark or a link open it again.

use leptos::prelude::*;
use rynas_api_types::photos::{Album, AlbumCreate, AlbumKind, FolderEntry, FolderList, LibraryKind, Space, View};
use wasm_bindgen::JsValue;

use crate::api::{self, Fail};
use crate::i18n::t;
use crate::select::{Months, Selection};
use crate::timeline::{Grid, asset_of_path, split_months};

/// A place in the folders: the library (`None`: the list of libraries) and the path inside.
pub type Place = (Option<u64>, String);

/// The place of an address (`/photos/folders`, `/photos/folders/3`, `/photos/folders/3/a/b`).
pub fn place_of(path: &str) -> Place {
    let rest = path.strip_prefix("/photos/folders").unwrap_or("").trim_start_matches('/');
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let Some(lib) = parts.next().and_then(|l| l.parse().ok()) else { return (None, String::new()) };
    let inner: Vec<String> = parts.map(|p| js_sys::decode_uri_component(p).ok().and_then(|s| s.as_string()).unwrap_or_else(|| p.to_string())).collect();
    (Some(lib), inner.join("/"))
}

/// The address of a place.
pub fn href(lib: Option<u64>, path: &str) -> String {
    match lib {
        None => "/photos/folders".into(),
        Some(l) => {
            let mut s = format!("/photos/folders/{l}");
            for p in path.split('/').filter(|p| !p.is_empty()) {
                s.push('/');
                s.push_str(&String::from(js_sys::encode_uri_component(p)));
            }
            s
        }
    }
}

fn pathname() -> String {
    web_sys::window().and_then(|w| w.location().pathname().ok()).unwrap_or_default()
}

/// What a library is called here: the user's own one is "My photos".
fn library_label(kind: Option<LibraryKind>, name: &str) -> String {
    if kind == Some(LibraryKind::Personal) { t("folders.mine").to_string() } else { name.to_string() }
}

#[component]
pub fn FolderView(square: RwSignal<bool>, sel: Selection, months: StoredValue<Option<Months>>, nav: Callback<String>) -> impl IntoView {
    let place = RwSignal::new(place_of(&pathname()));
    // Back and Forward between folders (a photo's address keeps the folder under it)
    let listener = window_event_listener(leptos::ev::popstate, move |_| {
        let p = pathname();
        if asset_of_path(&p).is_none() && p.starts_with("/photos/folders") {
            let now = place_of(&p);
            if place.get_untracked() != now {
                sel.clear();
                place.set(now);
            }
        }
    });
    // a window listener stays after its view unless removed
    on_cleanup(move || listener.remove());
    let open = Callback::new(move |(lib, path): Place| {
        if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = h.push_state_with_url(&JsValue::NULL, "", Some(&href(lib, &path)));
        }
        sel.clear();
        place.set((lib, path));
    });
    let data = LocalResource::new(move || {
        let (lib, path) = place.get();
        async move {
            let q = match lib {
                None => "/folders".to_string(),
                Some(l) => format!("/folders?library={l}&path={}", String::from(js_sys::encode_uri_component(&path))),
            };
            api::get::<FolderList>(&q).await
        }
    });
    view! {
        <div class="ph-folders">
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) if place.get_untracked().0.is_some() => view! {
                    <p class="ph-note">{t("folders.gone")}" "<a class="ph-chip" href="/photos/folders" on:click=move |ev: leptos::ev::MouseEvent| { ev.prevent_default(); open.run((None, String::new())); }>{t("nav.folders")}</a></p>
                }.into_any(),
                Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }.into_any(),
                Some(Ok(fl)) => page(fl, open, square, sel, months, nav).into_any(),
            }}
        </div>
    }
}

/// A link inside the folders that moves without loading the page (a modified click opens a
/// tab as usual).
fn place_link(label: String, to: Place, open: Callback<Place>, class: &'static str) -> impl IntoView {
    let h = href(to.0, &to.1);
    view! {
        <a class=class href=h on:click=move |ev: leptos::ev::MouseEvent| {
            if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                ev.prevent_default();
                open.run(to.clone());
            }
        }>{label}</a>
    }
}

fn page(fl: FolderList, open: Callback<Place>, square: RwSignal<bool>, sel: Selection, months: StoredValue<Option<Months>>, nav: Callback<String>) -> impl IntoView {
    // the path: Folders › library › each folder
    let mut crumbs = vec![(t("nav.folders").to_string(), (None, String::new()))];
    if let Some(l) = fl.library {
        crumbs.push((library_label(fl.kind, &fl.name), (Some(l), String::new())));
        let mut acc = String::new();
        for p in fl.path.split('/').filter(|p| !p.is_empty()) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(p);
            crumbs.push((p.to_string(), (Some(l), acc.clone())));
        }
    }
    let last = crumbs.len() - 1;
    let crumbs_view = crumbs
        .into_iter()
        .enumerate()
        .map(|(i, (label, to))| {
            if i == last {
                view! { <span class="ph-crumb-here" aria-current="page">{label}</span> }.into_any()
            } else {
                view! { {place_link(label, to, open, "ph-crumb")}<span class="ph-crumb-sep" aria-hidden="true">"›"</span> }.into_any()
            }
        })
        .collect_view();
    let has_photos = !fl.assets.id.is_empty();
    let empty = fl.folders.is_empty() && !has_photos;
    let (lib, path) = (fl.library, fl.path.clone());
    let has_folders = !fl.folders.is_empty();
    let cards = fl
        .folders
        .into_iter()
        .map(|f| card(f, lib, path.clone(), open))
        .collect_view();
    let grid = has_photos.then(|| {
        let (buckets, preloaded) = split_months(&fl.assets);
        let home = href(lib, &path);
        view! { <Grid buckets=buckets space=Space::All square=square view=View::Timeline sel=sel registry=months preloaded=preloaded home=home /> }
    });
    // a folder (or a whole library) as an album that follows it
    let make_album = lib.map(|l| {
        let album_name = if path.is_empty() { library_label(fl.kind, &fl.name) } else { path.rsplit('/').next().unwrap_or(&path).to_string() };
        let req = AlbumCreate { name: album_name, kind: AlbumKind::Folder, library: Some(l), path: Some(path.clone()), ..Default::default() };
        let failed = RwSignal::new(false);
        view! {
            <button type="button" class="ph-chip ph-crumb-act" title=move || t("album.from_folder_hint") on:click=move |_| {
                let req = req.clone();
                leptos::task::spawn_local(async move {
                    match api::post::<_, Album>("/albums", &req).await {
                        Ok(a) => nav.run(crate::albums::href(a.id)),
                        Err(_) => failed.set(true),
                    }
                });
            }>{move || t(if failed.get() { "act.failed" } else { "album.from_folder" })}</button>
        }
    });
    view! {
        <nav class="ph-crumbs" aria-label=move || t("nav.folders")>{crumbs_view}{make_album}</nav>
        {has_folders.then(|| view! { <div class="ph-cards" class:ph-cards-short=has_photos>{cards}</div> })}
        {empty.then(|| view! { <p class="ph-note">{t("folders.empty")}</p> })}
        {grid}
    }
}

/// A folder (or a library at the top) as a card.
fn card(f: FolderEntry, lib: Option<u64>, path: String, open: Callback<Place>) -> impl IntoView {
    let to: Place = match f.library {
        Some(l) => (Some(l), String::new()),
        None => (lib, if path.is_empty() { f.name.clone() } else { format!("{path}/{}", f.name) }),
    };
    let label = if f.library.is_some() { library_label(f.kind, &f.name) } else { f.name.clone() };
    let cover = f.cover.filter(|_| !f.cover_v.is_empty()).map(|id| api::thumb(id, &f.cover_v));
    let h = href(to.0, &to.1);
    let items = f.items;
    let title = label.clone();
    view! {
        <a class="ph-folder" href=h title=title on:click=move |ev: leptos::ev::MouseEvent| {
            if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                ev.prevent_default();
                open.run(to.clone());
            }
        }>
            <span class="ph-folder-cover">
                {match cover {
                    Some(src) => view! { <img src=src alt="" loading="lazy" decoding="async" draggable="false" /> }.into_any(),
                    None => view! { <span class="ph-folder-icon" aria-hidden="true"></span> }.into_any(),
                }}
            </span>
            <span class="ph-folder-name">{label}</span>
            <span class="ph-folder-count">{crate::i18n::items(items as usize)}</span>
        </a>
    }
}
