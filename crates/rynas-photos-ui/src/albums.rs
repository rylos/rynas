//! Albums (M3, `GET albums`): the user's albums as cards, one album as a timeline
//! (`/photos/albums/<id>`), a new album (manual, or smart from a search), and the selection's
//! "Add to album" picker. A manual album's page lets the selection be taken out of it; the
//! photos themselves never move.

use leptos::prelude::*;
use rynas_api_types::photos::{
    Album, AlbumChange, AlbumCreate, AlbumKind, AlbumList, AlbumMember, AlbumMembers, AlbumPatch, AlbumRole, IdList, ImportResult, ShareLink, ShareLinkCreate, ShareLinks, Space,
    UserList, View,
};
use wasm_bindgen::JsValue;

use crate::api::{self, Fail};
use crate::i18n::{self, t, tn};
use crate::select::{Months, Selection};
use crate::timeline::{Timeline, asset_of_path};

/// The album open now (its page), for the selection bar's "Remove from album".
#[derive(Clone, Copy)]
pub struct OpenAlbum(pub RwSignal<Option<(i64, AlbumKind, AlbumRole)>>);

/// The album of an address (`/photos/albums/<id>`).
pub fn album_of_path(path: &str) -> Option<i64> {
    path.strip_prefix("/photos/albums/")?.split('/').next()?.parse().ok()
}

pub fn href(id: i64) -> String {
    format!("/photos/albums/{id}")
}

fn kind_key(k: AlbumKind) -> &'static str {
    match k {
        AlbumKind::Manual => "album.manual",
        AlbumKind::Smart => "album.smart",
        AlbumKind::Folder => "album.folder",
    }
}

/// A link inside Photos that moves without loading the page (a modified click opens a tab).
fn inner_link(label: String, to: String, nav: Callback<String>, class: &'static str) -> impl IntoView {
    let h = to.clone();
    view! {
        <a class=class href=h on:click=move |ev: leptos::ev::MouseEvent| {
            if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                ev.prevent_default();
                nav.run(to.clone());
            }
        }>{label}</a>
    }
}

#[component]
pub fn AlbumsView(space: RwSignal<Space>, square: RwSignal<bool>, sel: Selection, months: StoredValue<Option<Months>>, nav: Callback<String>) -> impl IntoView {
    let current = RwSignal::new(album_of_path(&crate::pathname()));
    let listener = window_event_listener(leptos::ev::popstate, move |_| {
        let p = crate::pathname();
        if asset_of_path(&p).is_none() && p.starts_with("/photos/albums") {
            let now = album_of_path(&p);
            if current.get_untracked() != now {
                sel.clear();
                current.set(now);
            }
        }
    });
    on_cleanup(move || listener.remove());
    move || match current.get() {
        Some(id) => view! { <AlbumPage id space square sel months nav /> }.into_any(),
        None => view! { <AlbumGrid nav /> }.into_any(),
    }
}

#[component]
fn AlbumGrid(nav: Callback<String>) -> impl IntoView {
    let data = LocalResource::new(|| api::get::<AlbumList>("/albums"));
    let creating = RwSignal::new(false);
    let importing = RwSignal::new(false);
    view! {
        <div class="ph-folders">
            <div class="ph-page-head">
                <h2 class="ph-page-title">{t("nav.albums")}</h2>
                <button type="button" class="ph-chip active" on:click=move |_| creating.set(true)>{t("album.new")}</button>
                <span class="ph-sel-gap"></span>
                <button type="button" class="ph-chip" on:click=move |_| importing.set(true)>{t("import.button")}</button>
            </div>
            <Show when=move || importing.get()>
                <ImportDialog on_close=Callback::new(move |_| importing.set(false)) on_done=Callback::new(move |_| data.refetch()) />
            </Show>
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) => view! { <p class="ph-note">{t("missing")}</p> }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }.into_any(),
                Some(Ok(l)) if l.albums.is_empty() => view! { <p class="ph-note">{t("album.none")}</p> }.into_any(),
                Some(Ok(l)) => view! { <div class="ph-cards">{l.albums.into_iter().map(|a| card(a, nav)).collect_view()}</div> }.into_any(),
            }}
            <Show when=move || creating.get()>
                <NewAlbum ids=Vec::new() query=String::new() on_close=Callback::new(move |_| creating.set(false)) on_done=Callback::new(move |a: Album| nav.run(href(a.id))) />
            </Show>
        </div>
    }
}

fn card(a: Album, nav: Callback<String>) -> impl IntoView {
    let cover = a.cover.filter(|_| !a.cover_v.is_empty()).map(|id| api::thumb(id, &a.cover_v));
    let to = href(a.id);
    let h = to.clone();
    let name = a.name.clone();
    let items = a.items;
    let kind = a.kind;
    let owner = a.owner.clone();
    let shared = !a.members.is_empty();
    view! {
        <a class="ph-folder" href=h title=a.name on:click=move |ev: leptos::ev::MouseEvent| {
            if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                ev.prevent_default();
                nav.run(to.clone());
            }
        }>
            <span class="ph-folder-cover">
                {match cover {
                    Some(src) => view! { <img src=src alt="" loading="lazy" decoding="async" draggable="false" /> }.into_any(),
                    None => view! { <span class="ph-folder-icon" aria-hidden="true"></span> }.into_any(),
                }}
                {(kind != AlbumKind::Manual).then(|| view! { <span class="ph-badge">{t(kind_key(kind))}</span> })}
            </span>
            <span class="ph-folder-name">{name}</span>
            <span class="ph-folder-count">
                {i18n::items(items as usize)}
                {owner.map(|o| format!(" · {}", t("album.shared_by").replace("{user}", &o)))}
                {shared.then(|| format!(" · {}", t("album.shared")))}
            </span>
        </a>
    }
}

/// What the album page asks.
#[derive(Clone, PartialEq)]
enum Ask {
    None,
    Rename,
    Query,
    Delete,
    Share,
    Links,
}

#[component]
fn AlbumPage(id: i64, space: RwSignal<Space>, square: RwSignal<bool>, sel: Selection, months: StoredValue<Option<Months>>, nav: Callback<String>) -> impl IntoView {
    let data = LocalResource::new(move || {
        let path = format!("/albums/{id}");
        async move { api::get::<Album>(&path).await }
    });
    let open = use_context::<OpenAlbum>();
    // the timeline is drawn again (from its top) when the album's contents change
    let round = RwSignal::new(0u32);
    Effect::new(move || {
        if let (Some(o), Some(Ok(a))) = (open, data.get()) {
            o.0.set(Some((a.id, a.kind, a.role)));
        }
    });
    on_cleanup(move || {
        if let Some(o) = open {
            o.0.try_set(None);
        }
    });
    let ask = RwSignal::new(Ask::None);
    let text = RwSignal::new(String::new());
    let failed = RwSignal::new(false);
    // the owner deletes it, a member leaves it
    let mine = Memo::new(move |_| data.get().and_then(Result::ok).is_none_or(|a| a.role == AlbumRole::Owner));
    let save = move |p: AlbumPatch| {
        leptos::task::spawn_local(async move {
            match api::patch::<_, Album>(&format!("/albums/{id}"), &p).await {
                Ok(_) => {
                    ask.set(Ask::None);
                    data.refetch();
                    round.update(|r| *r += 1);
                }
                Err(_) => failed.set(true),
            }
        });
    };
    let remove = move || {
        leptos::task::spawn_local(async move {
            match api::delete(&format!("/albums/{id}")).await {
                Ok(()) => nav.run("/photos/albums".into()),
                Err(_) => failed.set(true),
            }
        });
    };
    view! {
        <div class="ph-folders">
            {move || match data.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(Fail::Missing)) => view! {
                    <p class="ph-note">{t("album.gone")}" "{inner_link(t("nav.albums").to_string(), "/photos/albums".into(), nav, "ph-chip")}</p>
                }.into_any(),
                Some(Err(_)) => view! {
                    <p class="ph-note">{t("error")}" "<button type="button" class="ph-chip" on:click=move |_| data.refetch()>{t("retry")}</button></p>
                }.into_any(),
                Some(Ok(a)) => {
                    let (name, query, kind, role) = (a.name.clone(), a.query.clone().unwrap_or_default(), a.kind, a.role);
                    let (n1, q1) = (name.clone(), query.clone());
                    let owner = role == AlbumRole::Owner;
                    let renames = matches!(role, AlbumRole::Owner | AlbumRole::Editor);
                    let by = a.owner.clone().map(|o| format!(" · {} · {}", t("album.shared_by").replace("{user}", &o), t(role_key(role))));
                    let members = a.members.clone();
                    let shared_with = (!members.is_empty()).then(|| format!(" · {}", t("album.shared_with").replace("{n}", &members.len().to_string())));
                    view! {
                        <nav class="ph-crumbs" aria-label=move || t("nav.albums")>
                            {inner_link(t("nav.albums").to_string(), "/photos/albums".into(), nav, "ph-crumb")}
                            <span class="ph-crumb-sep" aria-hidden="true">"›"</span>
                            <span class="ph-crumb-here" aria-current="page">{name.clone()}</span>
                        </nav>
                        <div class="ph-page-head">
                            <span class="ph-page-meta">
                                {i18n::items(a.items as usize)}
                                {(kind != AlbumKind::Manual).then(|| view! { " · " {t(kind_key(kind))} })}
                                {(kind == AlbumKind::Smart).then(|| view! { " · " <code class="ph-query">{query.clone()}</code> })}
                                {by}
                                {shared_with}
                            </span>
                            <span class="ph-sel-gap"></span>
                            {(owner && kind == AlbumKind::Manual).then(|| view! {
                                <button type="button" class="ph-chip" on:click=move |_| { failed.set(false); ask.set(Ask::Share); }>{t("album.share")}</button>
                            })}
                            {owner.then(|| view! {
                                <button type="button" class="ph-chip" on:click=move |_| { failed.set(false); ask.set(Ask::Links); }>{t("link.button")}</button>
                            })}
                            {renames.then(|| view! {
                                <button type="button" class="ph-chip" on:click=move |_| { text.set(n1.clone()); failed.set(false); ask.set(Ask::Rename); }>{t("album.rename")}</button>
                            })}
                            {(owner && kind == AlbumKind::Smart).then(|| view! {
                                <button type="button" class="ph-chip" on:click=move |_| { text.set(q1.clone()); failed.set(false); ask.set(Ask::Query); }>{t("album.edit_query")}</button>
                            })}
                            <button type="button" class="ph-chip ph-danger" on:click=move |_| { failed.set(false); ask.set(Ask::Delete); }>{t(if owner { "album.delete" } else { "album.leave" })}</button>
                        </div>
                        {move || (ask.get() == Ask::Share).then(|| view! {
                            <ShareDialog id members=members.clone() on_close=Callback::new(move |_| ask.set(Ask::None)) on_done=Callback::new(move |_| { ask.set(Ask::None); data.refetch(); }) />
                        })}
                    }.into_any()
                }
            }}
            {move || {
                round.track();
                view! {
                    <Timeline space square view=View::Timeline sel months filter=format!("&album={id}") home=href(id) empty="album.empty" />
                }
            }}
            {move || match ask.get() {
                Ask::None => ().into_any(),
                Ask::Share => ().into_any(),
                Ask::Links => view! { <LinksDialog id on_close=Callback::new(move |_| ask.set(Ask::None)) /> }.into_any(),
                Ask::Delete => view! {
                    <Dialog title=t(if mine.get_untracked() { "album.delete_q" } else { "album.leave_q" }).to_string() on_close=Callback::new(move |_| ask.set(Ask::None))>
                        <p>{t(if mine.get_untracked() { "album.delete_text" } else { "album.leave_text" })}</p>
                        {move || failed.get().then(|| view! { <p class="ph-error">{t("act.failed")}</p> })}
                        <div class="ph-dialog-buttons">
                            <button type="button" class="ph-chip" on:click=move |_| ask.set(Ask::None)>{t("act.cancel")}</button>
                            <button type="button" class="ph-chip ph-danger" on:click=move |_| remove()>{t(if mine.get_untracked() { "album.delete" } else { "album.leave" })}</button>
                        </div>
                    </Dialog>
                }.into_any(),
                which => {
                    let rename = which == Ask::Rename;
                    view! {
                        <Dialog title=t(if rename { "album.rename" } else { "album.edit_query" }).to_string() on_close=Callback::new(move |_| ask.set(Ask::None))>
                            <form on:submit=move |ev: leptos::ev::SubmitEvent| {
                                ev.prevent_default();
                                let v = text.get_untracked();
                                save(if rename { AlbumPatch { name: Some(v), ..Default::default() } } else { AlbumPatch { query: Some(v), ..Default::default() } });
                            }>
                                <input class="ph-input" type="text" maxlength=if rename { "100" } else { "512" } prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev)) autofocus=true />
                                {(!rename).then(|| view! { <p class="ph-hint">{t("search.help")}</p> })}
                                {move || failed.get().then(|| view! { <p class="ph-error">{t(if rename { "act.failed" } else { "search.bad" })}</p> })}
                                <div class="ph-dialog-buttons">
                                    <button type="button" class="ph-chip" on:click=move |_| ask.set(Ask::None)>{t("act.cancel")}</button>
                                    <button type="submit" class="ph-chip active">{t("album.save")}</button>
                                </div>
                            </form>
                        </Dialog>
                    }.into_any()
                }
            }}
        </div>
    }
}

fn role_key(r: AlbumRole) -> &'static str {
    match r {
        AlbumRole::Owner => "album.role.owner",
        AlbumRole::Editor => "album.role.editor",
        AlbumRole::Contributor => "album.role.contributor",
        AlbumRole::Viewer => "album.role.viewer",
    }
}

/// Who a manual album is shared with: every user who reads a photo library here, each not
/// shared, viewer, contributor or editor.
#[component]
fn ShareDialog(id: i64, members: Vec<AlbumMember>, on_close: Callback<()>, on_done: Callback<()>) -> impl IntoView {
    let users = LocalResource::new(|| api::get::<UserList>("/users"));
    // the role chosen for each user ("" = not shared)
    let chosen: RwSignal<Vec<(String, String)>> = RwSignal::new(members.iter().map(|m| (m.user.clone(), role_value(m.role).to_string())).collect());
    let failed = RwSignal::new(false);
    let set = move |u: String, v: String| {
        chosen.update(|c| {
            c.retain(|(x, _)| *x != u);
            if !v.is_empty() {
                c.push((u, v));
            }
        });
    };
    let save = move || {
        let members: Vec<AlbumMember> = chosen
            .get_untracked()
            .into_iter()
            .map(|(user, v)| AlbumMember { user, role: match v.as_str() { "editor" => AlbumRole::Editor, "contributor" => AlbumRole::Contributor, _ => AlbumRole::Viewer } })
            .collect();
        leptos::task::spawn_local(async move {
            match api::put::<_, Album>(&format!("/albums/{id}/members"), &AlbumMembers { members }).await {
                Ok(_) => on_done.run(()),
                Err(_) => failed.set(true),
            }
        });
    };
    view! {
        <Dialog title=t("album.share").to_string() on_close=on_close>
            <p class="ph-hint">{t("album.share_hint")}</p>
            {move || match users.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(_)) => view! { <p class="ph-error">{t("error")}</p> }.into_any(),
                Some(Ok(l)) if l.users.is_empty() => view! { <p class="ph-hint">{t("album.no_users")}</p> }.into_any(),
                Some(Ok(l)) => view! {
                    <ul class="ph-pick ph-share">
                        {l.users.into_iter().map(|u| {
                            let (u2, u3) = (u.clone(), u.clone());
                            let current = move || chosen.with(|c| c.iter().find(|(x, _)| *x == u2).map(|(_, v)| v.clone()).unwrap_or_default());
                            view! {
                                <li class="ph-share-row">
                                    <span class="ph-share-user">{u.clone()}</span>
                                    <select class="ph-input" aria-label=u.clone() prop:value=current on:change=move |ev| set(u3.clone(), event_target_value(&ev))>
                                        <option value="">{t("album.not_shared")}</option>
                                        <option value="viewer">{t("album.role.viewer")}</option>
                                        <option value="contributor">{t("album.role.contributor")}</option>
                                        <option value="editor">{t("album.role.editor")}</option>
                                    </select>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                }.into_any(),
            }}
            <p class="ph-hint">{t("album.roles_hint")}</p>
            {move || failed.get().then(|| view! { <p class="ph-error">{t("act.failed")}</p> })}
            <div class="ph-dialog-buttons">
                <button type="button" class="ph-chip" on:click=move |_| on_close.run(())>{t("act.cancel")}</button>
                <button type="button" class="ph-chip active" on:click=move |_| save()>{t("album.save")}</button>
            </div>
        </Dialog>
    }
}

fn role_value(r: AlbumRole) -> &'static str {
    match r {
        AlbumRole::Editor => "editor",
        AlbumRole::Contributor => "contributor",
        _ => "viewer",
    }
}

/// A public link's address on this NAS.
fn link_url(key: &str) -> String {
    let origin = web_sys::window().and_then(|w| w.location().origin().ok()).unwrap_or_default();
    format!("{origin}/s/{key}")
}

/// An album's public links: the list (address, what it allows, copy, remove) and a new one.
#[component]
fn LinksDialog(id: i64, on_close: Callback<()>) -> impl IntoView {
    let links = LocalResource::new(move || {
        let p = format!("/albums/{id}/links");
        async move { api::get::<ShareLinks>(&p).await }
    });
    let password = RwSignal::new(String::new());
    let until = RwSignal::new(String::new());
    let download = RwSignal::new(true);
    let location = RwSignal::new(false);
    let failed = RwSignal::new(None::<&'static str>);
    let copied = RwSignal::new(None::<String>);
    let create = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let pw = password.get_untracked();
        let expires = {
            let u = until.get_untracked();
            if u.is_empty() {
                None
            } else {
                // the end of that day, in the browser's time
                let ms = js_sys::Date::new(&wasm_bindgen::JsValue::from_str(&format!("{u}T23:59:59"))).get_time();
                if ms.is_nan() {
                    failed.set(Some("act.failed"));
                    return;
                }
                Some((ms / 1000.0) as i64)
            }
        };
        let req = ShareLinkCreate {
            expires,
            password: (!pw.is_empty()).then_some(pw),
            allow_download: download.get_untracked(),
            show_location: location.get_untracked(),
        };
        if req.password.as_ref().is_some_and(|p| p.chars().count() < rynas_api_types::photos::SHARE_PASSWORD_MIN) {
            failed.set(Some("link.short"));
            return;
        }
        failed.set(None);
        leptos::task::spawn_local(async move {
            match api::post::<_, ShareLink>(&format!("/albums/{id}/links"), &req).await {
                Ok(_) => {
                    password.set(String::new());
                    links.refetch();
                }
                Err(_) => failed.set(Some("act.failed")),
            }
        });
    };
    let remove = move |key: String| {
        leptos::task::spawn_local(async move {
            match api::delete(&format!("/links/{key}")).await {
                Ok(()) => links.refetch(),
                Err(_) => failed.set(Some("act.failed")),
            }
        });
    };
    let copy = move |url: String| {
        // not copied: the address stays there to be selected by hand
        if copy_text(&url) {
            copied.set(Some(url));
        }
    };
    view! {
        <Dialog title=t("link.title").to_string() on_close=on_close>
            <p class="ph-hint">{t("link.hint")}</p>
            {move || match links.get() {
                None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                Some(Err(_)) => view! { <p class="ph-error">{t("error")}</p> }.into_any(),
                Some(Ok(l)) if l.links.is_empty() => ().into_any(),
                Some(Ok(l)) => view! {
                    <ul class="ph-pick ph-links">
                        {l.links.into_iter().map(|k| {
                            let url = link_url(&k.key);
                            let (u1, u2) = (url.clone(), url.clone());
                            let key = k.key.clone();
                            let mut what = vec![t(if k.allow_download { "link.download_on" } else { "link.download_off" }).to_string()];
                            if k.has_password {
                                what.push(t("link.with_password").to_string());
                            }
                            if k.show_location {
                                what.push(t("link.location_on").to_string());
                            }
                            if let Some(e) = k.expires {
                                let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(e as f64 * 1000.0));
                                what.push(t("link.until").replace("{date}", &d.to_locale_date_string(&crate::i18n::lang(), &js_sys::Object::new()).as_string().unwrap_or_default()));
                            }
                            view! {
                                <li class="ph-link-row">
                                    <span class="ph-link-text">
                                        <code class="ph-query">{url}</code>
                                        <span class="ph-hint">{what.join(" · ")}</span>
                                    </span>
                                    <button type="button" class="ph-chip" on:click=move |_| copy(u1.clone())>
                                        {move || t(if copied.get().as_deref() == Some(u2.as_str()) { "link.copied" } else { "link.copy" })}
                                    </button>
                                    <button type="button" class="ph-chip ph-danger" on:click=move |_| remove(key.clone())>{t("link.remove")}</button>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                }.into_any(),
            }}
            <form class="ph-link-new" on:submit=create>
                <p class="ph-dialog-title">{t("link.new")}</p>
                <label class="ph-label">{t("link.password")}
                    <input class="ph-input" type="password" autocomplete="new-password" placeholder=move || t("link.optional") prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev)) />
                </label>
                <label class="ph-label">{t("link.expires")}
                    <input class="ph-input" type="date" prop:value=move || until.get() on:input=move |ev| until.set(event_target_value(&ev)) />
                </label>
                <label class="ph-check-row"><input type="checkbox" prop:checked=move || download.get() on:change=move |ev| download.set(event_target_checked(&ev)) />{t("link.allow_download")}</label>
                <label class="ph-check-row"><input type="checkbox" prop:checked=move || location.get() on:change=move |ev| location.set(event_target_checked(&ev)) />{t("link.show_location")}</label>
                {move || failed.get().map(|k| view! { <p class="ph-error">{t(k)}</p> })}
                <div class="ph-dialog-buttons">
                    <button type="button" class="ph-chip" on:click=move |_| on_close.run(())>{t("close")}</button>
                    <button type="submit" class="ph-chip active">{t("link.create")}</button>
                </div>
            </form>
        </Dialog>
    }
}

/// The command that writes the export on the Synology NAS.
const EXPORT_COMMAND: &str = "curl -fsSL https://raw.githubusercontent.com/rylos/rynas/main/tools/import/synology-photos-export.sh | sudo sh > synology-photos.json";

/// Import from Synology Photos: the command to run there, the file, what came over.
#[component]
fn ImportDialog(on_close: Callback<()>, on_done: Callback<()>) -> impl IntoView {
    let state = RwSignal::new(None::<Result<ImportResult, &'static str>>);
    let busy = RwSignal::new(false);
    let picked = move |ev: leptos::ev::Event| {
        let Some(input) = ev.target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlInputElement>(t).ok()) else { return };
        let Some(file) = input.files().and_then(|f| f.get(0)) else { return };
        if file.size() > rynas_api_types::photos::IMPORT_MAX_BYTES as f64 {
            state.set(Some(Err("import.too_big")));
            return;
        }
        busy.set(true);
        state.set(None);
        leptos::task::spawn_local(async move {
            let text = wasm_bindgen_futures::JsFuture::from(file.text()).await.ok().and_then(|v| v.as_string());
            let r = match text {
                Some(t) => api::post_json_text::<ImportResult>("/import/synology-photos", t).await.map_err(|_| "import.bad"),
                None => Err("import.bad"),
            };
            if r.is_ok() {
                on_done.run(());
            }
            state.set(Some(r));
            busy.set(false);
        });
    };
    view! {
        <Dialog title=t("import.title").to_string() on_close=on_close>
            <p class="ph-hint">{t("import.step1")}</p>
            <code class="ph-query ph-command">{EXPORT_COMMAND}</code>
            <p class="ph-hint">{t("import.step2")}</p>
            <input class="ph-input" type="file" accept=".json,application/json" aria-label=move || t("import.title") disabled=move || busy.get() on:change=picked />
            {move || busy.get().then(|| view! { <p class="ph-hint">{t("import.working")}</p> })}
            {move || match state.get() {
                None => ().into_any(),
                Some(Err(k)) => view! { <p class="ph-error">{t(k)}</p> }.into_any(),
                Some(Ok(r)) if !r.user_found => view! { <p class="ph-error">{t("import.no_user")}</p> }.into_any(),
                Some(Ok(r)) => view! {
                    <p class="ph-import-done">
                        {t("import.done")
                            .replace("{created}", &r.albums_created.to_string())
                            .replace("{updated}", &r.albums_updated.to_string())
                            .replace("{photos}", &r.photos_added.to_string())
                            .replace("{favorites}", &r.favorites.to_string())}
                    </p>
                    {(r.photos_missing > 0).then(|| view! { <p class="ph-hint">{t("import.missing").replace("{n}", &r.photos_missing.to_string())}</p> })}
                    {(r.people_named > 0).then(|| view! {
                        <p class="ph-hint">{t("import.people").replace("{named}", &r.people_named.to_string()).replace("{n}", &r.people.to_string())}</p>
                    })}
                    {(r.people > r.people_named).then(|| view! {
                        <p class="ph-hint">{t("import.people_later").replace("{n}", &(r.people - r.people_named).to_string())}</p>
                    })}
                }.into_any(),
            }}
            <div class="ph-dialog-buttons">
                <button type="button" class="ph-chip" on:click=move |_| on_close.run(())>{t("close")}</button>
            </div>
        </Dialog>
    }
}

/// Copies to the clipboard: the browser's interface where it exists (a secure page), else the old
/// way with a field selected (the NAS opened at `http://` its address).
fn copy_text(text: &str) -> bool {
    use wasm_bindgen::JsCast;
    let Some(w) = web_sys::window() else { return false };
    let nav = w.navigator();
    if js_sys::Reflect::get(&nav, &"clipboard".into()).is_ok_and(|v| !v.is_undefined()) {
        let _ = nav.clipboard().write_text(text);
        return true;
    }
    let Some(doc) = w.document() else { return false };
    let Some(field) = doc.create_element("textarea").ok().and_then(|e| e.dyn_into::<web_sys::HtmlTextAreaElement>().ok()) else { return false };
    field.set_value(text);
    let _ = field.set_attribute("style", "position:fixed;opacity:0;top:0;left:0");
    let Some(body) = doc.body() else { return false };
    let _ = body.append_child(&field);
    field.select();
    let ok = doc.dyn_ref::<web_sys::HtmlDocument>().is_some_and(|d| d.exec_command("copy").unwrap_or(false));
    field.remove();
    ok
}

/// A dialog over the page, closed by Esc or a click on the shade.
#[component]
pub fn Dialog(title: String, on_close: Callback<()>, children: Children) -> impl IntoView {
    let listener = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" {
            ev.stop_propagation();
            on_close.run(());
        }
    });
    on_cleanup(move || listener.remove());
    let label = title.clone();
    view! {
        <div class="ph-dialog-back" on:click=move |ev: leptos::ev::MouseEvent| {
            let on_shade = ev
                .target()
                .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
                .is_some_and(|e| e.class_list().contains("ph-dialog-back"));
            if on_shade {
                on_close.run(());
            }
        }>
            <div class="ph-dialog" role="dialog" aria-modal="true" aria-label=label>
                <p class="ph-dialog-title">{title}</p>
                {children()}
            </div>
        </div>
    }
}

/// A new album: manual (with `ids` in it) or, with a `query`, smart.
#[component]
pub fn NewAlbum(ids: Vec<i64>, query: String, on_close: Callback<()>, on_done: Callback<Album>) -> impl IntoView {
    let smart = !query.is_empty();
    let name = RwSignal::new(if smart { query.clone() } else { String::new() });
    let failed = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        let req = AlbumCreate {
            name: name.get_untracked(),
            kind: if smart { AlbumKind::Smart } else { AlbumKind::Manual },
            query: smart.then(|| query.clone()),
            ids: ids.clone(),
            ..Default::default()
        };
        busy.set(true);
        leptos::task::spawn_local(async move {
            match api::post::<_, Album>("/albums", &req).await {
                Ok(a) => {
                    on_close.run(());
                    on_done.run(a);
                }
                Err(_) => {
                    busy.set(false);
                    failed.set(true);
                }
            }
        });
    };
    view! {
        <Dialog title=t(if smart { "album.new_smart" } else { "album.new" }).to_string() on_close=on_close>
            <form on:submit=submit>
                <label class="ph-label">{t("album.name")}
                    <input class="ph-input" type="text" maxlength="100" required=true prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev)) autofocus=true />
                </label>
                {smart.then(|| view! { <p class="ph-hint">{t("album.smart_hint")}</p> })}
                {move || failed.get().then(|| view! { <p class="ph-error">{t("act.failed")}</p> })}
                <div class="ph-dialog-buttons">
                    <button type="button" class="ph-chip" on:click=move |_| on_close.run(())>{t("act.cancel")}</button>
                    <button type="submit" class="ph-chip active" disabled=move || busy.get() || name.with(|n| n.trim().is_empty())>{t("album.create")}</button>
                </div>
            </form>
        </Dialog>
    }
}

/// "Add to album": the user's manual albums, or a new one. `on_done` gets the line to show.
#[component]
pub fn AddToAlbum(ids: Vec<i64>, on_close: Callback<()>, on_done: Callback<String>) -> impl IntoView {
    let data = LocalResource::new(|| api::get::<AlbumList>("/albums"));
    let creating = RwSignal::new(false);
    let failed = RwSignal::new(false);
    let ids = StoredValue::new(ids);
    let add = move |a: Album| {
        let ids = ids.get_value();
        leptos::task::spawn_local(async move {
            match api::post::<_, AlbumChange>(&format!("/albums/{}/add", a.id), &IdList { ids }).await {
                Ok(ch) => {
                    on_close.run(());
                    on_done.run(tn("album.added", ch.changed as usize).replace("{album}", &a.name));
                }
                Err(_) => failed.set(true),
            }
        });
    };
    view! {
        <Show
            when=move || creating.get()
            fallback=move || view! {
                <Dialog title=t("album.add").to_string() on_close=on_close>
                    {move || match data.get() {
                        None => view! { <div class="ph-loading" aria-busy="true"></div> }.into_any(),
                        Some(Err(_)) => view! { <p class="ph-error">{t("error")}</p> }.into_any(),
                        Some(Ok(l)) => {
                            let manual: Vec<Album> = l.albums.into_iter().filter(|a| a.kind == AlbumKind::Manual && a.role.can_add()).collect();
                            if manual.is_empty() {
                                view! { <p class="ph-hint">{t("album.none")}</p> }.into_any()
                            } else {
                                view! {
                                    <ul class="ph-pick">
                                        {manual.into_iter().map(|a| {
                                            let label = format!("{} · {}", a.name, i18n::items(a.items as usize));
                                            view! { <li><button type="button" class="ph-pick-item" on:click=move |_| add(a.clone())>{label}</button></li> }
                                        }).collect_view()}
                                    </ul>
                                }.into_any()
                            }
                        }
                    }}
                    {move || failed.get().then(|| view! { <p class="ph-error">{t("act.failed")}</p> })}
                    <div class="ph-dialog-buttons">
                        <button type="button" class="ph-chip" on:click=move |_| on_close.run(())>{t("act.cancel")}</button>
                        <button type="button" class="ph-chip active" on:click=move |_| creating.set(true)>{t("album.new")}</button>
                    </div>
                </Dialog>
            }
        >
            <NewAlbum ids=ids.get_value() query=String::new() on_close=on_close on_done=Callback::new(move |a: Album| on_done.run(tn("album.added", a.items as usize).replace("{album}", &a.name))) />
        </Show>
    }
}

/// Goes to `href` inside Photos as a push of the history (for code outside a section).
pub fn push(href: &str) {
    if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
        let _ = h.push_state_with_url(&JsValue::NULL, "", Some(href));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_addresses() {
        assert_eq!(album_of_path("/photos/albums/12"), Some(12));
        assert_eq!(album_of_path("/photos/albums/12/x"), Some(12));
        assert_eq!(album_of_path("/photos/albums"), None);
        assert_eq!(album_of_path("/photos/albums/x"), None);
        assert_eq!(href(5), "/photos/albums/5");
    }
}
