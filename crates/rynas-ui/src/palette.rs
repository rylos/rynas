//! Command palette (Ctrl+K): fuzzy search over pages and actions, keyboard first.

use leptos::html::Input;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;

use crate::i18n::{self, Lang, t, tr};
use crate::icons::{self, Icon};
use crate::prefs::{Density, ThemePref, use_ui};
use crate::shell::NAV;

/// Inner tabs and sections of pages the palette reaches directly: the trail of i18n keys
/// shown as "Page › Section", the address (`?tab=<n>` opens a tab, `#<id>` scrolls to a
/// card) and the icon.
pub const DEEP: &[(&[&str], &str, &str)] = &[
    (&["nav.storage", "sp.tab"], "/storage/space", icons::LAYERS),
    (&["nav.storage", "sto.disks"], "/storage/disks", icons::HARD_DRIVE),
    (&["nav.storage", "sto.create"], "/storage/create", icons::PLUS),
    (&["nav.snapshots", "snap.tab.jobs"], "/snapshots?tab=1", icons::CAMERA),
    (&["nav.snapshots", "snap.tab.replication"], "/snapshots?tab=2", icons::CAMERA),
    (&["nav.snapshots", "snap.tab.system"], "/snapshots?tab=3", icons::CAMERA),
    (&["nav.backup", "bk.tab.pcs"], "/backup?tab=1", icons::ARCHIVE_RESTORE),
    (&["nav.backup", "bk.tab.agent"], "/backup?tab=2", icons::ARCHIVE_RESTORE),
    (&["nav.security", "sec.totp"], "/security#totp", icons::KEY),
    (&["nav.security", "nav.devices"], "/security/devices", icons::SMARTPHONE),
    (&["nav.services", "ssh.title"], "/services/ssh", icons::COMMAND),
    (&["nav.docker", "dk.tab.containers"], "/docker?tab=1", icons::CONTAINER),
    (&["nav.docker", "dk.tab.stacks"], "/docker?tab=2", icons::CONTAINER),
    (&["nav.docker", "dk.tab.images"], "/docker?tab=3", icons::CONTAINER),
    (&["nav.network", "wa.title"], "/network/web-access", icons::SHIELD_CHECK),
    (&["nav.network", "ts.title"], "/network/remote-access", icons::LINK),
    (&["nav.network", "fw.title"], "/network/firewall", icons::SHIELD_ALERT),
    (&["nav.system", "upd.title"], "/system/updates", icons::DOWNLOAD),
    (&["nav.system", "upd.title", "upd.kernel"], "/system/updates#kernel", icons::CPU),
    (&["nav.system", "repo.title"], "/system/repositories", icons::DATABASE),
    (&["nav.system", "repo.title", "repo.debian"], "/system/repositories#debian", icons::BOX),
    (&["nav.system", "mem.title"], "/system/memory", icons::MEMORY_STICK),
    (&["nav.system", "proc.title"], "/system/processes", icons::ACTIVITY),
    (&["nav.system", "cfg.title"], "/system/configuration", icons::HISTORY),
    (&["nav.system", "sch.title"], "/system/scheduler", icons::CALENDAR_CLOCK),
    (&["nav.system", "sv.title"], "/system/schedule", icons::CALENDAR_CLOCK),
    (&["nav.system", "nt.settings_title"], "/system/notifications", icons::BELL_RING),
];

/// Entries of [`DEEP`] only administrators see.
pub const ADMIN_ONLY: &[&str] = &["/storage/space"];

/// "Storage › Space" for an entry of [`DEEP`].
pub fn trail_text(keys: &[&'static str]) -> String {
    keys.iter().map(|k| t(k)).collect::<Vec<_>>().join(" › ")
}

#[cfg(test)]
mod deep_tests {
    use super::*;

    #[test]
    fn deep_links_have_texts_and_known_pages() {
        for (keys, path, _) in DEEP {
            for k in *keys {
                assert!(crate::i18n::try_t(k).is_some(), "{k}");
            }
            let page = path.split(['?', '#']).next().unwrap();
            assert!(page.starts_with('/') && !page.ends_with('/'), "{path}");
            // the first key names the page's own navigation entry
            assert!(NAV.iter().any(|n| n.key == keys[0] && page.starts_with(n.path)), "{path}");
        }
        assert_eq!(trail_text(&["nav.storage", "sp.tab"]), "Storage › Space");
    }

    #[test]
    fn hits_keep_pages_before_actions() {
        // (page, score, index): mixed scores never interleave the two groups
        let r = vec![(true, 20, 0), (false, 18, 1), (true, 15, 2), (false, 30, 3), (true, 2, 4)];
        // the scattered hit (2 < 30 / 2) goes, pages first, best first in each group
        assert_eq!(rank(r), vec![0, 2, 3, 1]);
        assert!(rank(Vec::new()).is_empty());
    }
}

/// Scrolls the element `id` into view once the page has drawn it (a few tries).
fn scroll_to(id: String) {
    leptos::task::spawn_local(async move {
        for _ in 0..20 {
            crate::api::sleep(100).await;
            if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id(&id)) {
                el.scroll_into_view();
                return;
            }
        }
    });
}

#[derive(Clone, PartialEq)]
enum Action {
    Go(&'static str),
    /// An entry of [`DEEP`] (its index).
    Deep(usize),
    /// A pinned page of the sidebar (its address).
    Open(String),
    EditSidebar,
    PinPage,
    Theme(ThemePref),
    Density(Density),
    Lang(Lang),
    ToggleSidebar,
    ToggleTasks,
    EditLayout,
    Notifications,
    SignOut,
}

#[derive(Clone, PartialEq)]
struct Entry {
    key: &'static str,
    /// The text instead of `key` (a pinned page's name).
    text: Option<String>,
    icon: &'static str,
    action: Action,
    /// Shortcut hint shown on the right.
    hint: &'static str,
}

impl Entry {
    fn label(&self) -> String {
        if let Action::Deep(i) = self.action {
            return trail_text(DEEP[i].0);
        }
        self.text.clone().unwrap_or_else(|| t(self.key).to_string())
    }

    /// A page to open (the "Pages" group) rather than an action.
    fn is_page(&self) -> bool {
        matches!(self.action, Action::Go(_) | Action::Open(_) | Action::Deep(_))
    }
}

/// The order of the hits of a query, as (is a page, score, index): scattered subsequence
/// hits dropped when there are good matches, then the pages before the actions as with no
/// query (so that each group header shows once), the best first within each.
fn rank(mut r: Vec<(bool, i32, usize)>) -> Vec<usize> {
    if let Some(best) = r.iter().map(|e| e.1).max() {
        r.retain(|e| e.1 * 2 >= best);
    }
    r.sort_by_key(|e| (std::cmp::Reverse(e.0), std::cmp::Reverse(e.1)));
    r.into_iter().map(|e| e.2).collect()
}

/// The icon of the page at `route` in the palette, if it lists it.
pub fn page_icon(route: &str) -> Option<&'static str> {
    entries()
        .into_iter()
        .find(|e| match e.action {
            Action::Go(p) => p == route,
            Action::Deep(i) => DEEP[i].1 == route,
            _ => false,
        })
        .map(|e| e.icon)
}

fn entries() -> Vec<Entry> {
    let mut v: Vec<Entry> = NAV
        .iter()
        .map(|n| Entry { text: None, key: n.key, icon: n.icon, action: Action::Go(n.path), hint: "" })
        .collect();
    // inner tabs and sections ("Storage › Space"), after the pages
    v.extend(DEEP.iter().enumerate().map(|(i, d)| Entry { text: None, key: "", icon: d.2, action: Action::Deep(i), hint: "" }));
    v.extend([
        Entry { text: None, key: "nt.center", icon: icons::BELL, action: Action::Go("/notifications"), hint: "" },
        Entry { text: None, key: "bar.logout", icon: icons::LOG_OUT, action: Action::SignOut, hint: "" },
        Entry { text: None, key: "pal.edit_layout", icon: icons::SETTINGS, action: Action::EditLayout, hint: "" },
        Entry { text: None, key: "nav.customize", icon: icons::PENCIL, action: Action::EditSidebar, hint: "" },
        Entry { text: None, key: "pal.pin_page", icon: icons::PIN, action: Action::PinPage, hint: "" },
        Entry { text: None, key: "pal.notifications", icon: icons::BELL, action: Action::Notifications, hint: "" },
        Entry { text: None, key: "pal.theme_light", icon: icons::SUN, action: Action::Theme(ThemePref::Light), hint: "" },
        Entry { text: None, key: "pal.theme_dark", icon: icons::MOON, action: Action::Theme(ThemePref::Dark), hint: "" },
        Entry { text: None, key: "pal.theme_auto", icon: icons::MONITOR, action: Action::Theme(ThemePref::Auto), hint: "" },
        Entry { text: None, key: "pal.density_comfortable", icon: icons::ROWS_3, action: Action::Density(Density::Comfortable), hint: "" },
        Entry { text: None, key: "pal.density_compact", icon: icons::ROWS_3, action: Action::Density(Density::Compact), hint: "" },
        Entry { text: None, key: "pal.toggle_sidebar", icon: icons::PANEL_LEFT, action: Action::ToggleSidebar, hint: "" },
        Entry { text: None, key: "pal.toggle_tasks", icon: icons::LIST_CHECKS, action: Action::ToggleTasks, hint: "" },
    ]);
    // one entry per language of the table, named as the language names itself
    v.extend(Lang::all().map(|l| Entry { text: Some(i18n::tf("pal.lang", &[("name", l.name())])), key: "pal.lang", icon: icons::LANGUAGES, action: Action::Lang(l), hint: "" }));
    v
}

/// Subsequence fuzzy score (higher is better), None when `q` does not match.
/// Bonus for matches at word starts and for consecutive characters.
pub fn fuzzy(q: &str, text: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let mut score = 0;
    let mut ti = 0;
    let mut prev: Option<usize> = None;
    for qc in q.to_lowercase().chars().filter(|c| !c.is_whitespace()) {
        let mut found = None;
        while ti < t.len() {
            if t[ti] == qc {
                found = Some(ti);
                break;
            }
            ti += 1;
        }
        let i = found?;
        score += 1;
        if i == 0 || !t[i - 1].is_alphanumeric() {
            score += 8;
        }
        if prev.is_some_and(|p| p + 1 == i) {
            score += 5;
        }
        score -= (i as i32 - prev.map_or(0, |p| p as i32 + 1)).min(4);
        prev = Some(i);
        ti = i + 1;
    }
    Some(score)
}

#[component]
pub fn Palette() -> impl IntoView {
    let ui = use_ui();
    let navigate = use_navigate();
    let query = RwSignal::new(String::new());
    let active = RwSignal::new(0usize);
    let input = NodeRef::<Input>::new();
    let nav = crate::sidebar::nav_layout();
    // the pages and actions, with the pinned pages of the sidebar after the sidebar's pages
    // (hidden entries stay here: the palette always reaches every page); a memo, built again
    // only when the language, the role or the pins change, not for every row drawn
    let all = Memo::new(move |_| {
        let mut v = entries();
        // pages only administrators may open (their API answers 403 to the others)
        let admin = crate::shell::is_admin();
        v.retain(|e| !matches!(e.action, Action::Deep(i) if ADMIN_ONLY.contains(&DEEP[i].1) && !admin));
        let pins: Vec<Entry> = nav.board.with(|b| {
            b.layout
                .pins
                .iter()
                .map(|p| Entry { key: "", text: Some(p.label.clone()), icon: crate::sidebar::pin_icon(&p.icon), action: Action::Open(p.path.clone()), hint: "" })
                .collect()
        });
        let at = NAV.len().min(v.len());
        v.splice(at..at, pins);
        v
    });

    let results = Memo::new(move |_| {
        i18n::lang();
        let q = query.get();
        let r: Vec<(bool, i32, usize)> = all.with(|es| {
            es.iter()
                .enumerate()
                .filter(|(_, e)| match e.action {
                    Action::Go(p) => crate::shell::nav_shown(p),
                    // a section of a page that does not exist now (Docker not installed)
                    Action::Deep(i) => crate::shell::nav_shown(&format!("/{}", DEEP[i].1.trim_start_matches('/').split(['/', '?', '#']).next().unwrap_or(""))),
                    _ => true,
                })
                .filter_map(|(i, e)| {
                    let label = e.label();
                    let extra = match e.action {
                        Action::Go(_) | Action::Open(_) | Action::Deep(_) => t("pal.go").to_string(),
                        // a language is also found by its English name and code ("italian", "it")
                        Action::Lang(l) => format!("language {} {}", l.english(), l.code()),
                        _ => String::new(),
                    };
                    fuzzy(&q, &label).or_else(|| fuzzy(&q, &format!("{extra} {label}"))).map(|s| (e.is_page(), s, i))
                })
                .collect()
        });
        if q.is_empty() {
            // the list's own order: the pages, then the actions
            return r.into_iter().map(|e| e.2).collect::<Vec<_>>();
        }
        rank(r)
    });

    // reset and focus on open
    Effect::new(move || {
        if ui.palette_open.get() {
            query.set(String::new());
            active.set(0);
            request_animation_frame(move || {
                if let Some(i) = input.get_untracked() {
                    let _ = i.focus();
                }
            });
        }
    });

    let run = move |idx: usize| {
        let Some(e) = all.with_untracked(|es| es.get(idx).cloned()) else { return };
        ui.palette_open.set(false);
        match e.action {
            Action::Go(p) => navigate(p, Default::default()),
            Action::Deep(i) => match DEEP[i].1.split_once('#') {
                Some((page, id)) => {
                    navigate(page, Default::default());
                    scroll_to(id.to_string());
                }
                None => navigate(DEEP[i].1, Default::default()),
            },
            Action::Open(p) => navigate(&p, Default::default()),
            Action::EditSidebar => {
                nav.open_editor(ui);
            }
            Action::PinPage => {
                if nav.loaded.get_untracked() {
                    nav.pin_dialog.set(Some(crate::sidebar::PinOpen::New));
                }
            }
            Action::Theme(th) => ui.theme.set(th),
            Action::Density(d) => ui.density.set(d),
            Action::Lang(l) => i18n::set_lang(Some(l)),
            Action::ToggleSidebar => {
                ui.sidebar_collapsed.update(|c| *c = !*c);
                ui.relayout_soon();
            }
            Action::ToggleTasks => ui.tasks_open.update(|o| *o = !*o),
            Action::EditLayout => {
                navigate("/", Default::default());
                ui.dash_edit.set(true);
            }
            Action::Notifications => ui.notif_open.set(true),
            Action::SignOut => {
                let a = crate::auth::auth();
                if a.is_ready() {
                    a.sign_out();
                }
            }
        }
    };
    let run = StoredValue::new(run);

    let on_key = move |ev: leptos::ev::KeyboardEvent| {
        let n = results.with(Vec::len);
        match ev.key().as_str() {
            "ArrowDown" => {
                ev.prevent_default();
                if n > 0 {
                    active.update(|a| *a = (*a + 1) % n);
                }
            }
            "ArrowUp" => {
                ev.prevent_default();
                if n > 0 {
                    active.update(|a| *a = (*a + n - 1) % n);
                }
            }
            "Home" => active.set(0),
            "End" => active.set(n.saturating_sub(1)),
            "Enter" => {
                ev.prevent_default();
                if let Some(&idx) = results.with(|r| r.get(active.get_untracked()).copied()).as_ref() {
                    run.with_value(|f| f(idx));
                }
            }
            "Escape" | "Tab" => {
                ev.prevent_default();
                ui.palette_open.set(false);
            }
            _ => {}
        }
    };

    // keep the active row visible: "nearest" scrolls only when it is not, so the row the mouse
    // hovers (always visible) never pulls the list back
    Effect::new(move || {
        let a = active.get();
        if ui.palette_open.get_untracked()
            && let Some(el) = document().get_element_by_id(&format!("pal-{a}"))
        {
            let o = web_sys::ScrollIntoViewOptions::new();
            o.set_block(web_sys::ScrollLogicalPosition::Nearest);
            el.scroll_into_view_with_scroll_into_view_options(&o);
        }
    });

    // a native modal <dialog> like every other overlay (top layer, inert page behind)
    // (an effect, not `NodeRef::on_load`: that runs its closure once and panics when the `Show`
    // mounts the dialog a second time)
    let dlg = NodeRef::<leptos::html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dlg.get()
            && !d.open()
        {
            let _ = d.show_modal();
        }
    });
    view! {
        <Show when=move || ui.palette_open.get()>
            <dialog
                class="palette"
                node_ref=dlg
                aria-label=tr("bar.search")
                on:cancel=move |e: web_sys::Event| {
                    e.prevent_default();
                    ui.palette_open.set(false);
                }
                on:click=move |e: web_sys::MouseEvent| {
                    if e.target() == e.current_target() {
                        ui.palette_open.set(false);
                    }
                }
            >
                <div class="pal-input">
                    <Icon icon=icons::SEARCH size=18 />
                    <input
                        node_ref=input
                        type="text"
                        role="combobox"
                        aria-expanded="true"
                        aria-controls="pal-list"
                        aria-autocomplete="list"
                        aria-activedescendant=move || format!("pal-{}", active.get())
                        placeholder=tr("pal.placeholder")
                        spellcheck="false"
                        autocomplete="off"
                        prop:value=move || query.get()
                        on:input=move |ev| {
                            query.set(event_target_value(&ev));
                            active.set(0);
                        }
                        on:keydown=on_key
                    />
                    <kbd>"Esc"</kbd>
                </div>
                <ul id="pal-list" class="pal-list" role="listbox">
                    {move || {
                        let rs = results.get();
                        if rs.is_empty() {
                            return view! { <li class="pal-empty">{t("pal.empty")}</li> }.into_any();
                        }
                        let mut last_group = None;
                        let es = all.get_untracked();
                        rs.into_iter()
                            .enumerate()
                            .map(|(pos, idx)| {
                                let e = es[idx].clone();
                                let is_page = e.is_page();
                                let header = (last_group != Some(is_page)).then(|| {
                                    last_group = Some(is_page);
                                    view! { <li class="pal-group" role="presentation">{t(if is_page { "pal.pages" } else { "col.actions" })}</li> }
                                });
                                view! {
                                    {header}
                                    <li
                                        id=format!("pal-{pos}")
                                        class="pal-item"
                                        role="option"
                                        aria-selected=move || (active.get() == pos).to_string()
                                        on:mousemove=move |_| if active.get_untracked() != pos { active.set(pos) }
                                        on:click=move |_| run.with_value(|f| f(idx))
                                    >
                                        <Icon icon=e.icon size=16 />
                                        <span class="pal-label">{e.label()}</span>
                                        {is_page.then(|| view! { <span class="pal-kind"><Icon icon=icons::CHEVRON_RIGHT size=14 /></span> })}
                                        {(!e.hint.is_empty()).then(|| view! { <kbd>{e.hint}</kbd> })}
                                    </li>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </ul>
                <div class="pal-foot">
                    <span><kbd>"↑"</kbd><kbd>"↓"</kbd>" "{tr("pal.hint_nav")}</span>
                    <span><kbd>"↵"</kbd>" "{tr("pal.hint_open")}</span>
                    <span><kbd>"Esc"</kbd>" "{tr("pal.hint_close")}</span>
                </div>
            </dialog>
        </Show>
    }
}
