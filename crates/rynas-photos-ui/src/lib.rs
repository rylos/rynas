//! The interface of the rynas Photos plugin (M2, `docs/photos/03-ui.md`): a Leptos app the
//! `<rynas-photos>` element (`rynas-photos.js`) mounts into itself. The rynas shell shows it at
//! `/photos` as a page of its own and handles the session; this bundle lives in the plugin's
//! package, so the shell's wasm carries none of it.

pub mod albums;
pub mod api;
pub mod data;
pub mod faces;
pub mod folders;
pub mod i18n;
pub mod layout;
pub mod map;
pub mod people;
pub mod memories;
pub mod placeholder;
pub mod places;
pub mod search;
pub mod select;
pub mod share;
pub mod trash;
mod timeline;
pub mod viewer;

use leptos::prelude::*;
use wasm_bindgen::prelude::*;

use crate::i18n::t;

/// A mounted interface; dropping it (or `free()` from JavaScript) takes it out of the page.
#[wasm_bindgen]
pub struct App {
    _handle: Box<dyn std::any::Any>,
}

/// Mounts the interface into `host` (the `<rynas-photos>` element).
#[wasm_bindgen]
pub fn mount(host: web_sys::HtmlElement) -> App {
    console_error_panic_hook::set_once();
    // a public link's page (`<rynas-photos share="<key>">`, `/s/<key>`): its own API and page
    if let Some(key) = host.get_attribute("share").filter(|k| share::valid_key(k)) {
        api::set_base(format!("/api/v1/public/photos/{key}"));
        api::set_asset_prefix(format!("/s/{key}/asset/"));
        let handle = leptos::mount::mount_to(host, share::ShareRoot);
        return App { _handle: Box::new(handle) };
    }
    let handle = leptos::mount::mount_to(host, Root);
    App { _handle: Box::new(handle) }
}

/// The sections of the left rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Timeline,
    Search,
    Folders,
    Albums,
    People,
    Places,
    Favorites,
    Archive,
    Trash,
}

impl Section {
    pub const ALL: [Section; 9] = [Section::Timeline, Section::Search, Section::Folders, Section::Albums, Section::People, Section::Places, Section::Favorites, Section::Archive, Section::Trash];

    pub fn slug(self) -> &'static str {
        match self {
            Section::Timeline => "",
            Section::Search => "search",
            Section::Folders => "folders",
            Section::Albums => "albums",
            Section::People => "people",
            Section::Places => "places",
            Section::Favorites => "favorites",
            Section::Archive => "archive",
            Section::Trash => "trash",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Section::Timeline => "nav.timeline",
            Section::Search => "nav.search",
            Section::Folders => "nav.folders",
            Section::Albums => "nav.albums",
            Section::People => "nav.people",
            Section::Places => "nav.places",
            Section::Favorites => "nav.favorites",
            Section::Archive => "nav.archive",
            Section::Trash => "nav.trash",
        }
    }

    /// The section of a page address (`/photos/<slug>/…`).
    pub fn of_path(path: &str) -> Section {
        // an address may carry a query (`/photos/search?q=…`)
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let rest = path.strip_prefix("/photos").unwrap_or("").trim_start_matches('/');
        let first = rest.split('/').next().unwrap_or("");
        Section::ALL.into_iter().find(|s| !s.slug().is_empty() && s.slug() == first).unwrap_or(Section::Timeline)
    }

    /// The photos a section shows as a timeline, `None` for the others.
    pub fn view(self) -> Option<rynas_api_types::photos::View> {
        use rynas_api_types::photos::View;
        match self {
            Section::Timeline => Some(View::Timeline),
            Section::Favorites => Some(View::Favorites),
            Section::Archive => Some(View::Archive),
            _ => None,
        }
    }

    fn href(self) -> String {
        if self.slug().is_empty() { "/photos".into() } else { format!("/photos/{}", self.slug()) }
    }
}

pub(crate) fn pathname() -> String {
    web_sys::window().and_then(|w| w.location().pathname().ok()).unwrap_or_default()
}

/// Whether a key press goes into a field (text, a date, a list): the page's shortcuts leave it
/// alone.
pub(crate) fn typing(ev: &web_sys::KeyboardEvent) -> bool {
    let Some(e) = ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else { return false };
    match e.tag_name().as_str() {
        "TEXTAREA" | "SELECT" => true,
        "INPUT" => e.get_attribute("type").as_deref() != Some("checkbox"),
        _ => false,
    }
}

/// Goes to `href` inside Photos without loading the page again.
pub fn go(href: &str, section: RwSignal<Section>) {
    if let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
        let _ = h.push_state_with_url(&JsValue::NULL, "", Some(href));
    }
    let to = Section::of_path(href);
    if section.get_untracked() == to {
        // the same section at another address (Folders from inside a folder): its view
        // follows the address as on Back
        if let (Some(w), Ok(e)) = (web_sys::window(), web_sys::PopStateEvent::new("popstate")) {
            let _ = w.dispatch_event(&e);
        }
    }
    set_section(section, to);
}

/// The section of the page's address now; a photo open over a grid (`/photos/asset/<id>`)
/// keeps the section it was opened from.
fn section_now(section: RwSignal<Section>) {
    if timeline::asset_of_path(&pathname()).is_none() {
        set_section(section, Section::of_path(&pathname()));
    }
}

/// Changes the section only when it is another one: a signal set to the same value still
/// wakes what reads it, and the timeline would be rebuilt from its top (closing a photo goes
/// back in the history: same section, other address).
fn set_section(section: RwSignal<Section>, s: Section) {
    if section.get_untracked() != s {
        section.set(s);
    }
}

const LAYOUT_KEY: &str = "rynas-photos.layout";

/// The grid chosen in this browser ("square" or "shape"); nothing when storage is refused.
fn layout_pref() -> Option<String> {
    web_sys::window()?.local_storage().ok().flatten()?.get_item(LAYOUT_KEY).ok().flatten()
}

#[component]
fn Root() -> impl IntoView {
    let section = RwSignal::new(Section::of_path(&pathname()));
    // back and forward buttons
    let listener = window_event_listener(leptos::ev::popstate, move |_| section_now(section));
    on_cleanup(move || listener.remove());
    let space = RwSignal::new(rynas_api_types::photos::Space::All);
    // the selection belongs to one grid: another section or space starts without one
    let sel = select::Selection::new();
    let months: StoredValue<Option<select::Months>> = StoredValue::new(None);
    let nav = Callback::new(move |href: String| go(&href, section));
    let open_album = albums::OpenAlbum(RwSignal::new(None));
    provide_context(open_album);
    Effect::new(move || {
        section.track();
        space.track();
        sel.clear();
    });
    // square cells (the default) or each photo's own shape; remembered by this browser
    let square = RwSignal::new(layout_pref().as_deref() != Some("shape"));
    let set_square = move |v: bool| {
        square.set(v);
        if let Some(s) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            let _ = s.set_item(LAYOUT_KEY, if v { "square" } else { "shape" });
        }
    };
    view! {
        <div class="ph-app">
            <nav class="ph-rail" aria-label="Photos">
                // back to the NAS's management pages: said in words, not only the name
                <a class="ph-back" href="/"><span aria-hidden="true">"← "</span>{t("back")}</a>
                {Section::ALL
                    .into_iter()
                    .map(|s| {
                        let href = s.href();
                        let href2 = href.clone();
                        view! {
                            <a
                                class="ph-rail-item"
                                class:active=move || section.get() == s
                                href=href
                                on:click=move |ev: leptos::ev::MouseEvent| {
                                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                                        ev.prevent_default();
                                        go(&href2, section);
                                    }
                                }
                            >
                                {t(s.key())}
                            </a>
                        }
                    })
                    .collect_view()}
                // where to get RyNAS Photos for the phone: the shell shows its dialog
                <button type="button" class="ph-rail-item ph-rail-app" on:click=move |_| api::android_app()>
                    {t("android_app")}
                </button>
            </nav>
            <div class="ph-main">
                <header class="ph-top" class:selecting=move || sel.active()>
                    {move || match section.get() {
                        // a folder, an album and a search show every photo whatever its marks
                        Section::Folders | Section::Albums | Section::Search => Some(view! { <select::ActionBar sel=sel months=months view=rynas_api_types::photos::View::Timeline folder=true nav=nav /> }),
                        s => s.view().map(|v| view! { <select::ActionBar sel=sel months=months view=v nav=nav /> }),
                    }}
                    // the folders show every library as a folder of its own: no spaces there
                    <div class="ph-spaces" role="group" class:ph-hidden=move || section.get() == Section::Folders>
                        {[(rynas_api_types::photos::Space::All, "space.all"), (rynas_api_types::photos::Space::Mine, "space.mine"), (rynas_api_types::photos::Space::Shared, "space.shared")]
                            .into_iter()
                            .map(|(s, k)| view! {
                                <button type="button" class="ph-chip" class:active=move || space.get() == s aria-pressed=move || (space.get() == s).to_string() on:click=move |_| space.set(s)>{t(k)}</button>
                            })
                            .collect_view()}
                    </div>
                    <div class="ph-spaces" role="group">
                        <button type="button" class="ph-chip" class:active=move || square.get() aria-pressed=move || square.get().to_string() on:click=move |_| set_square(true)>{t("layout.square")}</button>
                        <button type="button" class="ph-chip" class:active=move || !square.get() aria-pressed=move || (!square.get()).to_string() on:click=move |_| set_square(false)>{t("layout.shape")}</button>
                    </div>
                </header>
                {move || match section.get() {
                    s if s.view().is_some() => {
                        let v = s.view().unwrap_or_default();
                        // "on this day" above the timeline itself
                        let memories = (s == Section::Timeline).then(|| view! { <memories::MemoriesStrip nav=nav /> });
                        view! { {memories}<timeline::Timeline space=space square=square view=v sel=sel months=months /> }.into_any()
                    }
                    Section::Folders => view! { <folders::FolderView square=square sel=sel months=months nav=nav /> }.into_any(),
                    Section::Albums => view! { <albums::AlbumsView space=space square=square sel=sel months=months nav=nav /> }.into_any(),
                    Section::Places => view! { <places::PlacesView nav=nav /> }.into_any(),
                    Section::People => view! { <people::PeopleView nav=nav /> }.into_any(),
                    Section::Trash => view! { <trash::TrashView /> }.into_any(),
                    Section::Search => view! { <search::SearchView space=space square=square sel=sel months=months nav=nav /> }.into_any(),
                    _ => view! { <p class="ph-note">{t("soon")}</p> }.into_any(),
                }}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_of_paths() {
        assert_eq!(Section::of_path("/photos"), Section::Timeline);
        assert_eq!(Section::of_path("/photos/2024-07"), Section::Timeline);
        // a photo open over the timeline is still the timeline (closing it must not rebuild it)
        assert_eq!(Section::of_path("/photos/asset/139"), Section::Timeline);
        assert_eq!(Section::of_path("/photos/folders/Foto/a"), Section::Folders);
        assert_eq!(Section::of_path("/photos/trash"), Section::Trash);
        assert_eq!(Section::of_path("/photos/search?q=place%3A%22Rome%22"), Section::Search);
        assert_eq!(Section::of_path("/photos/albums/3"), Section::Albums);
        assert_eq!(Section::Folders.href(), "/photos/folders");
        assert_eq!(Section::Timeline.href(), "/photos");
    }
}
