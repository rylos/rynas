//! Layout A: app bar, sidebar (drawer < 1024 px, bottom bar < 768 px), routed content,
//! pending-changes bar and the Proxmox-style task panel.

use leptos::prelude::*;
use leptos_router::components::{Route, Router, Routes};
use leptos_router::hooks::{use_location, use_query_map};
use leptos_router::path;

use crate::auth::{Auth, BootScreen, LoginScreen, Phase, SessionNotice, auth, role_key};
use crate::i18n::{t, tr};

use crate::icons::{self, Icon};
use crate::config::{Config, PendingBar};
use crate::live::{Conn, Live, use_live};
use crate::tasks::{TaskPanel, Tasks};
use crate::notify::{Bell, Notes};
use crate::pages;
use crate::palette::Palette;
use crate::prefs::{ThemePref, Ui, use_ui};
use crate::sidebar::{NavLayout, nav_layout};

/// A built-in entry of the sidebar. Its place (order and group) comes from the user's layout
/// (`crate::sidebar`), whose default is `rynas_api_types::ui_prefs::SIDEBAR_DEFAULT`: a new
/// entry is added there too, with the same `id`.
pub struct NavItem {
    /// Stable id of the entry in the saved layouts.
    pub id: &'static str,
    pub path: &'static str,
    pub key: &'static str,
    pub icon: &'static str,
}

/// Whether a navigation entry exists now: Docker only while it is installed or being
/// installed (nothing of it on systems without Docker); Syncthing (a catalogue app) also
/// only for administrators. Known from the first frame ([`crate::sections`]: the session
/// answer, else the browser's memory); only when neither knows, from Docker's status read.
pub fn nav_shown(path: &str) -> bool {
    use rynas_api_types::sections::{DOCKER, SYNCTHING};
    let section = |name| crate::sections::has(name).unwrap_or_else(|| crate::docker::docker().present());
    match path {
        "/docker" => section(DOCKER),
        "/syncthing" => section(SYNCTHING) && is_admin(),
        // the Photos plugin with its interface: never guessed from Docker
        "/photos" => crate::sections::has(rynas_api_types::sections::PHOTOS).unwrap_or(false),
        "/surveillance" => crate::sections::has(rynas_api_types::sections::SURVEILLANCE).unwrap_or(false),
        _ => true,
    }
}

/// The signed-in user is an administrator.
pub fn is_admin() -> bool {
    crate::auth::auth().session.with(|s| s.as_ref().is_some_and(|s| s.user.role == rynas_api_types::Role::Admin))
}

pub const NAV: [NavItem; 18] = [
    NavItem { id: "dashboard", path: "/", key: "nav.dashboard", icon: icons::LAYOUT_DASHBOARD },
    NavItem { id: "storage", path: "/storage", key: "nav.storage", icon: icons::HARD_DRIVE },
    NavItem { id: "files", path: "/files", key: "nav.files", icon: icons::FOLDER },
    NavItem { id: "photos", path: "/photos", key: "nav.photos", icon: icons::IMAGES },
    NavItem { id: "surveillance", path: "/surveillance", key: "nav.surveillance", icon: icons::CCTV },
    NavItem { id: "shares", path: "/shares", key: "nav.shares", icon: icons::SHARE_2 },
    NavItem { id: "snapshots", path: "/snapshots", key: "nav.snapshots", icon: icons::CAMERA },
    NavItem { id: "backup", path: "/backup", key: "nav.backup", icon: icons::ARCHIVE_RESTORE },
    NavItem { id: "users", path: "/users", key: "nav.users", icon: icons::USERS },
    NavItem { id: "security", path: "/security", key: "nav.security", icon: icons::SHIELD_CHECK },
    NavItem { id: "services", path: "/services", key: "nav.services", icon: icons::SERVER },
    NavItem { id: "syncthing", path: "/syncthing", key: "nav.syncthing", icon: icons::FOLDER_SYNC },
    NavItem { id: "docker", path: "/docker", key: "nav.docker", icon: icons::CONTAINER },
    NavItem { id: "apps", path: "/apps", key: "nav.apps", icon: icons::PUZZLE },
    NavItem { id: "network", path: "/network", key: "nav.network", icon: icons::NETWORK },
    NavItem { id: "wake", path: "/wake", key: "nav.wake", icon: icons::POWER },
    NavItem { id: "hardware", path: "/hardware", key: "nav.hardware", icon: icons::CPU },
    NavItem { id: "system", path: "/system", key: "nav.system", icon: icons::SETTINGS },
];

/// The browser tab's title: `rynas - <host name>`, only `rynas` while no host name is known.
pub fn tab_title(host: Option<&str>) -> String {
    match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => format!("rynas - {h}"),
        None => "rynas".to_string(),
    }
}

#[component]
pub fn App() -> impl IntoView {
    let ui = Ui::new();
    provide_context(ui);
    let auth = Auth::new();
    let live = Live::new();
    provide_context(live);
    let tasks = Tasks::new(ui.tasks_open, Signal::derive(move || live.conn.get() == Conn::Live));
    let config = Config::new();
    live.start();
    provide_context(Notes::new(live));
    let nav = NavLayout::new();
    provide_context(nav);

    // data and stream follow the session
    Effect::new(move |prev: Option<bool>| {
        let ready = auth.phase.get() == Phase::Ready;
        if ready && prev != Some(true) {
            live.resume();
            nav.load();
        } else if !ready && prev == Some(true) {
            live.suspend();
            config.clear();
            tasks.clear();
            nav.clear();
            ui.user_menu_open.set(false);
            ui.palette_open.set(false);
            ui.notif_open.set(false);
            ui.usb_open.set(false);
        }
        ready
    });

    // the browser tab names the NAS once signed in (the login screen knows no host name)
    Effect::new(move || {
        let host = match auth.phase.get() {
            Phase::Ready | Phase::Demo => live.system.with(|s| s.as_ref().map(|s| s.hostname.clone())),
            _ => None,
        };
        let title = tab_title(host.as_deref());
        if let Some(doc) = web_sys::window().and_then(|w| w.document())
            && doc.title() != title
        {
            doc.set_title(&title);
        }
    });

    // global shortcuts
    let _ = window_event_listener(leptos::ev::keydown, move |e| {
        if !matches!(auth.phase.get_untracked(), Phase::Ready | Phase::Demo) {
            return;
        }
        let k = e.key();
        if (e.ctrl_key() || e.meta_key()) && k.eq_ignore_ascii_case("k") {
            e.prevent_default();
            ui.palette_open.update(|o| *o = !*o);
        } else if k == "Escape" {
            // Esc closes the phone drawer; while customizing it there, it also ends the editing
            // (not during a drag, which Esc cancels, nor with a dialog of the sidebar open)
            if ui.drawer_open.get_untracked()
                && nav.editing.get_untracked()
                && nav.dragging.get_untracked().is_none()
                && nav.pin_dialog.with_untracked(Option::is_none)
                && !nav.reset_ask.get_untracked()
            {
                nav.done();
            }
            ui.drawer_open.set(false);
            ui.user_menu_open.set(false);
            ui.notif_open.set(false);
            ui.usb_open.set(false);
        }
    });

    // a press outside the bell and the user menu closes them (a fixed scrim cannot do it: the
    // app bar's backdrop-filter makes it the containing block, so the scrim covered only the bar)
    let _ = window_event_listener(leptos::ev::pointerdown, move |e| {
        if !(ui.user_menu_open.get_untracked() || ui.notif_open.get_untracked() || ui.usb_open.get_untracked()) {
            return;
        }
        let inside = e
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .and_then(|el| el.closest(".pop-anchor").ok().flatten())
            .is_some();
        if !inside {
            ui.user_menu_open.set(false);
            ui.notif_open.set(false);
            ui.usb_open.set(false);
        }
    });

    let locked = move || auth.phase.get() == Phase::Locked;
    // the shell appears with the first session (or demo) and then stays mounted, covered by the
    // login screen while signed out, so the current route and page survive an expired session
    let shell = move || auth.shell_mounted.get() || auth.phase.get() == Phase::Demo;

    view! {
        <Show when=shell>
            <div class="shell-root" inert=locked aria-hidden=move || locked().then_some("true")>
                <Router>
                    <Shell />
                </Router>
            </div>
        </Show>
        <Show when=locked>
            <LoginScreen />
        </Show>
        <Show when=move || auth.phase.get() == Phase::Checking>
            <BootScreen />
        </Show>
    }
}

#[component]
fn Shell() -> impl IntoView {
    let ui = use_ui();
    let location = use_location();
    let query = use_query_map();
    crate::news::provide();
    pages::files::bridge();
    pages::files::warm();
    let main = NodeRef::<leptos::html::Main>::new();
    // close the drawer after navigating; .main scrolls, not the window, so a new page starts
    // at the top only this way
    Effect::new(move || {
        location.pathname.track();
        ui.drawer_open.set(false);
        if let Some(m) = main.get_untracked() {
            m.set_scroll_top(0);
            // keyboard scrolling (space, Page Down) goes to the page, not to the link clicked
            // in the sidebar; under 1024 px the document scrolls, so it goes back up too
            let o = web_sys::FocusOptions::new();
            o.set_prevent_scroll(true);
            let _ = m.focus_with_options(&o);
        }
        if let Some(w) = web_sys::window() {
            w.scroll_to_with_x_and_y(0.0, 0.0);
        }
    });
    // the file manager in a window of its own (`/files…?window`) and Photos (always a page of
    // its own: the address given to family members; Surveillance likewise): no bars around them
    let bare = move || {
        location.pathname.with(|p| p == "/photos" || p.starts_with("/photos/") || p == "/surveillance" || p.starts_with("/surveillance/"))
            || (location.pathname.with(|p| p == "/files" || p.starts_with("/files/")) && query.with(|q| q.get("window").is_some()))
    };
    let nav = nav_layout();
    let app_class = move || {
        let mut c = String::from("app");
        if bare() {
            c.push_str(" bare");
        }
        // the editing mode needs the names: the sidebar opens while it lasts
        if nav.editing.get() {
            c.push_str(" nav-editing");
        } else if ui.sidebar_collapsed.get() {
            c.push_str(" collapsed");
        }
        if ui.drawer_open.get() {
            c.push_str(" drawer-open");
        }
        if ui.tasks_open.get() {
            c.push_str(" tasks-open");
        }
        c
    };
    let dock = NodeRef::<leptos::html::Div>::new();
    track_dock_height(dock);

    view! {
        <a class="skip" href="#main">{tr("skip")}</a>
        <div class=app_class>
            <AppBar />
            <Sidebar />
            <div class="scrim" on:click=move |_| ui.drawer_open.set(false)></div>
            <main id="main" class="main" tabindex="-1" node_ref=main>
                <Routes fallback=|| view! { <pages::NotFound /> }>
                    <Route path=path!("/") view=pages::dashboard::Dashboard />
                    <Route path=path!("/storage") view=pages::storage::Storage />
                    <Route path=path!("/storage/disks") view=pages::storage::disks::Disks />
                    <Route path=path!("/storage/space") view=pages::storage::space::SpacePage />
                    <Route path=path!("/storage/create") view=pages::storage::wizard::CreateVolume />
                    <Route path=path!("/storage/volumes/:name") view=pages::storage::volume::VolumePage />
                    <Route path=path!("/network") view=pages::network::Network />
                    <Route path=path!("/network/web-access") view=pages::web_access::WebAccess />
                    <Route path=path!("/network/remote-access") view=pages::network::remote::RemoteAccess />
                    <Route path=path!("/network/firewall") view=pages::network::firewall::Firewall />
                    <Route path=path!("/wake") view=pages::wake::WakePage />
                    <Route path=path!("/hardware") view=pages::hardware::Hardware />
                    <Route path=path!("/system") view=pages::system::System />
                    <Route path=path!("/system/configuration") view=pages::config::Configuration />
                    <Route path=path!("/system/memory") view=pages::memory::Memory />
                    <Route path=path!("/system/processes") view=pages::processes::Processes />
                    <Route path=path!("/system/notifications") view=pages::notifications::NotificationSettings />
                    <Route path=path!("/system/scheduler") view=pages::scheduler::Scheduler />
                    <Route path=path!("/system/schedule") view=pages::schedule::Schedule />
                    <Route path=path!("/system/time") view=pages::time::TimeSettings />
                    <Route path=path!("/system/updates") view=pages::updates::Updates />
                    <Route path=path!("/system/repositories") view=pages::repositories::Repositories />
                    <Route path=path!("/notifications") view=pages::notifications::NotificationsPage />
                    <Route path=path!("/snapshots") view=pages::snapshots::Snapshots />
                    <Route path=path!("/backup") view=pages::backup::BackupPage />
                    <Route path=path!("/security") view=pages::security::Security />
                    <Route path=path!("/security/devices") view=pages::devices::Devices />
                    <Route path=path!("/files") view=pages::files::Files />
                    <Route path=path!("/files/*path") view=pages::files::Files />
                    // one route for /photos and /photos/asset/<id>: opening or closing a photo
                    // must not rebuild the page (the grid would lose its place)
                    <Route path=path!("/photos/*path") view=pages::photos::Photos />
                    // one route for every section of Surveillance (its own rail switches them)
                    <Route path=path!("/surveillance/*path") view=pages::surveillance::Surveillance />
                    <Route path=path!("/shares") view=pages::shares::Shares />
                    <Route path=path!("/users") view=pages::users::Users />
                    <Route path=path!("/services") view=pages::services::FileServices />
                    <Route path=path!("/services/ssh") view=pages::ssh::SshPage />
                    <Route path=path!("/syncthing") view=pages::syncthing::SyncthingPage />
                    <Route path=path!("/apps") view=pages::apps::AppsPage />
                    <Route path=path!("/plugins") view=pages::apps::AppsPage />
                    <Route path=path!("/docker") view=pages::docker::DockerPage />
                    // dev-only component showcase (demo build; "not found" otherwise)
                    <Route path=path!("/dev/week-grid") view=crate::week_grid::Showcase />
                </Routes>
            </main>
            <div class="dock" node_ref=dock>
                <crate::new_version::NewVersionBar />
                <crate::power::PendingPower />
                <PendingBar />
                <TaskPanel />
            </div>
            <BottomBar />
        </div>
        <SessionNotice />
        <crate::toast::Toasts />
        <Palette />
        <crate::news::NewsHost />
        <crate::sidebar::PinDialog />
        <crate::sidebar::ResetAsk />
        <crate::power::PowerHost />
    }
}

/// Keeps `--dock-h` on the root element equal to the dock's height (pending changes bar,
/// tasks bar, pending power action), so the toasts always sit just above it whatever it holds.
fn track_dock_height(dock: NodeRef<leptos::html::Div>) {
    use wasm_bindgen::{closure::Closure, JsCast};
    Effect::new(move |done: Option<bool>| {
        if done == Some(true) {
            return true;
        }
        let Some(el) = dock.get() else { return false };
        let set = |h: f64| {
            if let Some(root) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.document_element())
                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let _ = root.style().set_property("--dock-h", &format!("{}px", h.ceil()));
            }
        };
        set(el.get_bounding_client_rect().height());
        let cb = Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(e) = entries.get(0).dyn_ref::<web_sys::ResizeObserverEntry>() {
                set(e.target().get_bounding_client_rect().height());
            }
        });
        if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            ro.observe(&el);
            // one observer for the app's whole life
            std::mem::forget(ro);
        }
        cb.forget();
        true
    });
}

#[component]
fn AppBar() -> impl IntoView {
    let ui = use_ui();
    let live = use_live();
    let host = move || live.system.with(|s| s.as_ref().map(|s| s.hostname.clone()).unwrap_or_else(|| "…".into()));

    let conn = move || {
        let (cls, key) = match live.conn.get() {
            Conn::Live => ("conn live", "bar.live"),
            Conn::Connecting => ("conn connecting", "bar.connecting"),
            Conn::Offline => ("conn offline", "bar.offline"),
            Conn::Demo => ("conn demo", "bar.demo"),
        };
        let demo = live.conn.get() == Conn::Demo;
        view! {
            <span class=cls role="status" title=move || if demo { t("bar.demo_hint") } else { t(key) }>
                <span class="conn-dot" aria-hidden="true"></span>
                <span class="conn-text">{move || t(key)}</span>
            </span>
        }
    };

    let theme_icon = move || match ui.theme.get() {
        ThemePref::Auto => icons::MONITOR,
        ThemePref::Light => icons::SUN,
        ThemePref::Dark => icons::MOON,
    };
    let theme_label = move || {
        let cur = match ui.theme.get() {
            ThemePref::Auto => t("theme.auto"),
            ThemePref::Light => t("theme.light"),
            ThemePref::Dark => t("theme.dark"),
        };
        format!("{}: {cur}", t("bar.theme"))
    };

    view! {
        <header class="appbar">
            <button class="icon-btn only-drawer" aria-label=tr("bar.open_menu") on:click=move |_| ui.drawer_open.update(|o| *o = !*o)>
                <Icon icon=icons::MENU />
            </button>
            <a class="brand" href="/" aria-label="rynas">
                {crate::auth::logo()}
                <span class="brand-name">"rynas"</span>
            </a>
            <span class="host">
                <Icon icon=icons::SERVER size=14 />
                <span>{host}</span>
            </span>
            {conn}
            <button class="search" on:click=move |_| ui.palette_open.set(true) aria-haspopup="dialog">
                <Icon icon=icons::SEARCH size=16 />
                <span class="search-text">{tr("bar.search")}</span>
                <kbd>"Ctrl K"</kbd>
            </button>
            <div class="bar-actions">
                <crate::removable::UsbButton />
                <Bell />
                <button class="icon-btn" aria-label=theme_label title=theme_label on:click=move |_| ui.theme.update(|th| *th = th.next())>
                    {move || view! { <Icon icon=theme_icon() /> }}
                </button>
                <UserMenu />
            </div>
        </header>
    }
}

#[component]
fn UserMenu() -> impl IntoView {
    let ui = use_ui();
    let a = auth();
    let open = ui.user_menu_open;
    let app_open = RwSignal::new(false);
    let demo = move || a.phase.get() == Phase::Demo;
    let name = move || {
        if demo() {
            "demo".to_string()
        } else {
            a.session.with(|s| s.as_ref().map(|s| s.user.username.clone()).unwrap_or_default())
        }
    };
    let initial = move || name().chars().next().map(|c| c.to_ascii_uppercase().to_string()).unwrap_or_default();
    let role = move || a.session.with(|s| s.as_ref().map(|s| t(role_key(s.user.role))).unwrap_or_else(|| t("role.admin")));
    let totp = move || a.session.with(|s| s.as_ref().is_some_and(|s| s.totp_enabled));
    view! {
        <div class="pop-anchor">
            <button
                class="user-btn"
                aria-label=move || format!("{}: {}", t("bar.user"), name())
                aria-haspopup="menu"
                aria-expanded=move || open.get().to_string()
                on:click=move |_| {
                    ui.notif_open.set(false);
                    ui.usb_open.set(false);
                    open.update(|o| *o = !*o);
                }
            >
                <span class="avatar" aria-hidden="true">{initial}</span>
                <span class="user-name">{name}</span>
                <Icon icon=icons::CHEVRON_DOWN size=14 />
            </button>
            <Show when=move || open.get()>
                <div class="popover menu" role="menu">
                    <div class="menu-user">
                        <span class="avatar lg" aria-hidden="true">{initial}</span>
                        <div class="menu-user-text">
                            <strong class="ellipsis">{name}</strong>
                            <span class="muted small">
                                {role}
                                {move || totp().then(|| view! { " · " <span class="tone-text ok">{t("sec.2fa_on")}</span> })}
                            </span>
                        </div>
                    </div>
                    <div class="menu-sep"></div>
                    <a class="menu-item" role="menuitem" href="/security" on:click=move |_| open.set(false)>
                        <Icon icon=icons::SHIELD_CHECK size=16 />{tr("nav.security")}
                    </a>
                    <a class="menu-item" role="menuitem" href="/security/devices" on:click=move |_| open.set(false)>
                        <Icon icon=icons::SMARTPHONE size=16 />{tr("nav.devices")}
                    </a>
                    <button class="menu-item" role="menuitem" on:click=move |_| { open.set(false); app_open.set(true); }>
                        <Icon icon=icons::DOWNLOAD size=16 />{tr("dev.app")}
                    </button>
                    <a class="menu-item" role="menuitem" href="/system" on:click=move |_| open.set(false)>
                        <Icon icon=icons::SETTINGS size=16 />{tr("bar.prefs")}
                    </a>
                    <button class="menu-item" role="menuitem" on:click=move |_| { open.set(false); ui.palette_open.set(true); }>
                        <Icon icon=icons::COMMAND size=16 />{tr("bar.search")}<kbd>"Ctrl K"</kbd>
                    </button>
                    <button class="menu-item" role="menuitem" on:click=move |_| { open.set(false); crate::news::open_history(); }>
                        <Icon icon=icons::SPARKLES size=16 />{tr("news.title")}
                    </button>
                    <div class="menu-sep"></div>
                    <button class="menu-item" role="menuitem" disabled=demo on:click=move |_| { open.set(false); crate::power::ask(rynas_api_types::power::SystemPowerAction::Restart); }>
                        <Icon icon=icons::ROTATE_CCW size=16 />{tr("sysp.restart")}
                    </button>
                    <button class="menu-item" role="menuitem" disabled=demo on:click=move |_| { open.set(false); crate::power::ask(rynas_api_types::power::SystemPowerAction::Shutdown); }>
                        <Icon icon=icons::POWER size=16 />{tr("sysp.shutdown")}
                    </button>
                    <div class="menu-sep"></div>
                    <button class="menu-item" role="menuitem" disabled=demo on:click=move |_| { open.set(false); a.sign_out(); }>
                        <Icon icon=icons::LOG_OUT size=16 />{tr("bar.logout")}
                    </button>
                </div>
            </Show>
            <Show when=move || app_open.get()>
                <crate::android_app::AndroidAppDialog on_close=Callback::new(move |_| app_open.set(false)) />
            </Show>
        </div>
    }
}

#[component]
fn Sidebar() -> impl IntoView {
    let ui = use_ui();
    let nav = nav_layout();
    let about_open = RwSignal::new(false);
    let collapse_label = move || if ui.sidebar_collapsed.get() { t("nav.expand") } else { t("nav.collapse") };
    // the sidebar is wider while editing (and open when collapsed): the charts follow
    Effect::new(move |prev: Option<bool>| {
        let e = nav.editing.get();
        if prev.is_some_and(|p| p != e) {
            ui.relayout_soon();
        }
        e
    });
    view! {
        <nav class="sidebar" aria-label=tr("nav.main")>
            <crate::sidebar::NavList />
            <Show
                when=move || nav.editing.get()
                fallback=move || view! {
                    <div class="sidebar-about">
                        <button type="button" class="about-text" title=tr("about.title") on:click=move |_| about_open.set(true)>
                            {concat!("rynas ", env!("CARGO_PKG_VERSION"))}
                        </button>
                        <span class="about-actions">
                            <button
                                type="button"
                                class="icon-btn sm about-link customize-btn"
                                aria-label=tr("nav.customize")
                                title=tr("nav.customize")
                                disabled=move || !nav.loaded.get()
                                on:click=move |_| nav.start_editing()
                            >
                                <Icon icon=icons::PENCIL size=16 />
                            </button>
                            <a
                                class="icon-btn sm about-link"
                                href=env!("CARGO_PKG_REPOSITORY")
                                target="_blank"
                                rel="noopener noreferrer"
                                aria-label=tr("nav.project")
                                title=tr("nav.project")
                            >
                                <Icon icon=icons::GITHUB size=16 />
                            </a>
                        </span>
                    </div>
                    <button
                        class="nav-item collapse-btn"
                        aria-label=collapse_label
                        title=collapse_label
                        on:click=move |_| {
                            ui.sidebar_collapsed.update(|c| *c = !*c);
                            ui.relayout_soon();
                        }
                    >
                        <Icon icon=icons::PANEL_LEFT />
                        <span class="nav-label">{tr("nav.collapse")}</span>
                    </button>
                }
            >
                <crate::sidebar::EditBar />
            </Show>
        </nav>
        <Show when=move || about_open.get()>
            <crate::about::AboutDialog on_close=Callback::new(move |_| about_open.set(false)) />
        </Show>
    }
}

#[component]
fn BottomBar() -> impl IntoView {
    let ui = use_ui();
    let nav = nav_layout();
    let location = use_location();
    // the first entries of the user's sidebar, then Menu (the sidebar as a drawer)
    let ids = Memo::new(move |_| nav.board.with(|b| crate::sidebar::bottom_ids(&b.layout, &crate::sidebar::shown, crate::sidebar::BOTTOM_ENTRIES)));
    let current = Memo::new(move |_| {
        let p = location.pathname.get();
        nav.board.with(|b| crate::sidebar::current(&b.layout, &p, &crate::sidebar::shown))
    });
    view! {
        <nav class="bottombar" aria-label=tr("nav.main")>
            <For each=move || ids.get() key=|id| id.clone() let:id>
                {
                    let id = StoredValue::new(id);
                    let view_of = move || nav.board.with(|b| crate::sidebar::entry(&b.layout, &id.get_value()));
                    let label = move || view_of().map(|v| v.label()).unwrap_or_default();
                    let aria_current = move || (current.get().as_deref() == Some(id.get_value().as_str())).then_some("page");
                    view! {
                        <a class="bb-item" href=move || view_of().map(|v| v.path).unwrap_or_default() aria-current=aria_current>
                            {move || view! { <Icon icon=view_of().map_or(icons::PIN, |v| v.icon) size=20 /> }}
                            <span class="bb-label">{label}</span>
                        </a>
                    }
                }
            </For>
            <button class="bb-item" on:click=move |_| ui.drawer_open.update(|o| *o = !*o) aria-expanded=move || ui.drawer_open.get().to_string()>
                <Icon icon=icons::MENU size=20 />
                <span class="bb-label">{tr("nav.menu")}</span>
            </button>
        </nav>
    }
}

#[cfg(test)]
mod tests {
    use super::tab_title;

    #[test]
    fn tab_title_names_the_nas_when_known() {
        assert_eq!(tab_title(Some("synodeb")), "rynas - synodeb");
        assert_eq!(tab_title(None), "rynas");
        assert_eq!(tab_title(Some("  ")), "rynas");
    }
}
