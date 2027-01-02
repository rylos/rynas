//! News of the releases and tips, from one table each in this file:
//!
//! - [`RELEASES`]: what each release brings, newest first. After an update every user gets
//!   the "What's new" window once, with the releases newer than the last one they saw (a user
//!   who never saw one gets only the running release); the user menu opens the whole history
//!   and the window can be turned off there. Each item is for administrators or for everyone
//!   and may point to a page. The release notes on GitHub start from the same entries
//!   (`tools/news-notes.py X.Y.Z`).
//! - [`TIPS`]: cards on the dashboard shown while their condition holds (a plugin missing)
//!   until the user closes them.
//!
//! What each user saw and closed lives on the NAS (`/api/v1/prefs/news`), so it follows the
//! account across browsers; nothing is fetched from the internet. Texts are i18n keys.

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::plugins::PluginStore;
use rynas_api_types::ui_prefs::{NewsPrefs, version_parts};

use crate::api;
use crate::i18n::{t, tr};
use crate::icons::{self, Icon};
use crate::ui::{Modal, Remote};

const URL: &str = "/api/v1/prefs/news";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where 0.9.49 remembered, in the browser, that the Photos tip was closed.
const OLD_PHOTOS_TIP_KEY: &str = "rynas.tip.photos";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    New,
    Fix,
}

pub struct Item {
    pub kind: Kind,
    /// Only administrators see it.
    pub admin: bool,
    /// i18n keys.
    pub title: &'static str,
    pub text: &'static str,
    /// The page it is about.
    pub href: Option<&'static str>,
    /// Only where this section is present (a plugin's, [`rynas_api_types::sections`]).
    pub section: Option<&'static str>,
}

pub struct Release {
    pub version: &'static str,
    pub items: &'static [Item],
}

/// Newest first. A release with nothing worth telling has no entry.
pub const RELEASES: &[Release] = &[
    Release {
        version: "0.9.117",
        items: &[
            Item { kind: Kind::New, admin: true, title: "news.09117.perms.title", text: "news.09117.perms.text", href: Some("/files"), section: None },
            Item { kind: Kind::New, admin: false, title: "news.09117.redo.title", text: "news.09117.redo.text", href: Some("/files"), section: None },
            Item { kind: Kind::New, admin: false, title: "news.09117.names.title", text: "news.09117.names.text", href: Some("/files"), section: None },
            Item { kind: Kind::Fix, admin: false, title: "news.09117.usb.title", text: "news.09117.usb.text", href: Some("/files"), section: None },
            Item { kind: Kind::Fix, admin: true, title: "news.09117.admin.title", text: "news.09117.admin.text", href: Some("/files"), section: None },
            Item { kind: Kind::Fix, admin: false, title: "news.09117.keys.title", text: "news.09117.keys.text", href: Some("/files"), section: None },
        ],
    },
    Release {
        version: "0.9.116",
        items: &[Item { kind: Kind::Fix, admin: true, title: "news.09116.name.title", text: "news.09116.name.text", href: None, section: None }],
    },
    Release {
        version: "0.9.115",
        items: &[Item { kind: Kind::New, admin: true, title: "news.09115.import.title", text: "news.09115.import.text", href: Some("/storage"), section: None }],
    },
    Release {
        version: "0.9.114",
        items: &[Item { kind: Kind::Fix, admin: false, title: "news.09114.reload.title", text: "news.09114.reload.text", href: None, section: None }],
    },
    Release {
        version: "0.9.113",
        items: &[Item { kind: Kind::New, admin: true, title: "news.09113.scrub.title", text: "news.09113.scrub.text", href: Some("/storage"), section: None }],
    },
    Release {
        version: "0.9.112",
        items: &[Item { kind: Kind::Fix, admin: true, title: "news.09112.srv.title", text: "news.09112.srv.text", href: Some("/storage"), section: None }],
    },
    Release {
        version: "0.9.111",
        items: &[Item { kind: Kind::Fix, admin: true, title: "news.09111.silence.title", text: "news.09111.silence.text", href: Some("/notifications"), section: None }],
    },
    Release {
        version: "0.9.110",
        items: &[
            Item { kind: Kind::New, admin: true, title: "news.09110.clean.title", text: "news.09110.clean.text", href: Some("/storage"), section: None },
            Item { kind: Kind::New, admin: true, title: "news.09110.key.title", text: "news.09110.key.text", href: Some("/storage"), section: None },
        ],
    },
    Release {
        version: "0.9.109",
        items: &[
            Item { kind: Kind::Fix, admin: true, title: "news.09109.backup.title", text: "news.09109.backup.text", href: Some("/backup"), section: None },
            Item { kind: Kind::Fix, admin: true, title: "news.09109.firewall.title", text: "news.09109.firewall.text", href: Some("/network/firewall"), section: None },
            Item { kind: Kind::Fix, admin: false, title: "news.09109.photos.title", text: "news.09109.photos.text", href: Some("/photos"), section: Some("photos") },
        ],
    },
    Release {
        version: "0.9.106",
        items: &[Item { kind: Kind::New, admin: false, title: "news.09106.transfers.title", text: "news.09106.transfers.text", href: Some("/files"), section: None }],
    },
    Release {
        version: "0.9.98",
        items: &[Item { kind: Kind::New, admin: false, title: "news.0998.list.title", text: "news.0998.list.text", href: Some("/files"), section: None }],
    },
    Release {
        version: "0.9.90",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0990.versions.title", text: "news.0990.versions.text", href: Some("/files"), section: None },
            Item { kind: Kind::New, admin: true, title: "news.0990.test.title", text: "news.0990.test.text", href: Some("/backup"), section: None },
        ],
    },
    Release {
        version: "0.9.89",
        items: &[Item { kind: Kind::New, admin: true, title: "news.0989.usb.title", text: "news.0989.usb.text", href: Some("/backup"), section: None }],
    },
    Release {
        version: "0.9.88",
        items: &[Item { kind: Kind::New, admin: true, title: "news.0988.cameras.title", text: "news.0988.cameras.text", href: Some("/plugins"), section: None }],
    },
    Release {
        version: "0.9.87",
        items: &[Item { kind: Kind::New, admin: true, title: "news.0987.restore.title", text: "news.0987.restore.text", href: Some("/backup"), section: None }],
    },
    Release {
        version: "0.9.85",
        items: &[Item { kind: Kind::New, admin: true, title: "news.0985.cloud.title", text: "news.0985.cloud.text", href: Some("/backup"), section: None }],
    },
    Release {
        version: "0.9.81",
        items: &[Item { kind: Kind::New, admin: false, title: "news.0981.remember.title", text: "news.0981.remember.text", href: None, section: None }],
    },
    Release {
        version: "0.9.79",
        items: &[Item { kind: Kind::New, admin: false, title: "news.0979.app.title", text: "news.0979.app.text", href: Some("/photos"), section: Some(rynas_api_types::sections::PHOTOS) }],
    },
    Release {
        version: "0.9.62",
        items: &[Item { kind: Kind::New, admin: true, title: "news.0962.firewall.title", text: "news.0962.firewall.text", href: Some("/network/firewall"), section: None }],
    },
    Release {
        version: "0.9.57",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0957.map.title", text: "news.0957.map.text", href: Some("/photos/places"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0957.faces.title", text: "news.0957.faces.text", href: Some("/photos/people"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: true, title: "news.0957.gpu.title", text: "news.0957.gpu.text", href: None, section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.56",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0956.memories.title", text: "news.0956.memories.text", href: Some("/photos"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0956.dups.title", text: "news.0956.dups.text", href: Some("/photos/search"), section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.55",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0955.import.title", text: "news.0955.import.text", href: Some("/photos/albums"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0955.video.title", text: "news.0955.video.text", href: None, section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.54",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0954.share.title", text: "news.0954.share.text", href: Some("/photos/albums"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0954.links.title", text: "news.0954.links.text", href: Some("/photos/albums"), section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.53",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0953.edit.title", text: "news.0953.edit.text", href: None, section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0953.places.title", text: "news.0953.places.text", href: Some("/photos/places"), section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.52",
        items: &[
            Item { kind: Kind::New, admin: false, title: "news.0952.albums.title", text: "news.0952.albums.text", href: Some("/photos/albums"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::New, admin: false, title: "news.0952.search.title", text: "news.0952.search.text", href: Some("/photos/search"), section: Some(rynas_api_types::sections::PHOTOS) },
            Item { kind: Kind::Fix, admin: false, title: "news.0952.viewer.title", text: "news.0952.viewer.text", href: None, section: Some(rynas_api_types::sections::PHOTOS) },
        ],
    },
    Release {
        version: "0.9.51",
        items: &[Item { kind: Kind::Fix, admin: false, title: "news.0951.photos.title", text: "news.0951.photos.text", href: Some("/photos"), section: Some(rynas_api_types::sections::PHOTOS) }],
    },
    Release {
        version: "0.9.50",
        items: &[Item { kind: Kind::New, admin: false, title: "news.title", text: "news.0950.whatsnew.text", href: None, section: None }],
    },
    Release {
        version: "0.9.49",
        items: &[
            Item { kind: Kind::New, admin: true, title: "news.0949.photos.title", text: "news.0949.photos.text", href: Some("/plugins"), section: None },
            Item { kind: Kind::New, admin: false, title: "news.0949.menu.title", text: "news.0949.menu.text", href: Some("/files"), section: None },
        ],
    },
];

/// When a tip shows.
pub enum When {
    /// The plugin of this id can be installed and is not (administrators: the plugin store
    /// answers only them).
    PluginMissing(&'static str),
}

pub struct Tip {
    /// Remembered when closed: never reuse one.
    pub id: &'static str,
    pub when: When,
    pub icon: &'static str,
    /// i18n keys: title, text, the button.
    pub title: &'static str,
    pub text: &'static str,
    pub go: &'static str,
    pub href: &'static str,
}

pub const TIPS: &[Tip] = &[Tip {
    id: "photos",
    when: When::PluginMissing("photos"),
    icon: icons::IMAGES,
    title: "plg.photos.title",
    text: "plg.tip.text",
    go: "plg.tip.go",
    href: "/plugins",
}];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Show {
    /// After an update: the releases newer than this one (`None`: only the running one).
    Since(Option<(u32, u32, u32)>),
    History,
}

#[derive(Clone, Copy)]
pub struct News {
    /// `None` until read (or when it cannot be read: then nothing shows).
    prefs: RwSignal<Option<NewsPrefs>>,
    open: RwSignal<Option<Show>>,
}

fn use_news() -> News {
    expect_context::<News>()
}

/// In the shell, before its pages.
pub fn provide() {
    provide_context(News { prefs: RwSignal::new(None), open: RwSignal::new(None) });
}

/// The user menu's entry.
pub fn open_history() {
    use_news().open.set(Some(Show::History));
}

fn visible(item: &Item, admin: bool, has: &dyn Fn(&str) -> bool) -> bool {
    (admin || !item.admin) && item.section.is_none_or(has)
}

/// The releases a window shows, each with the items for this user; none without items.
fn releases(show: Show, admin: bool, has: &dyn Fn(&str) -> bool) -> Vec<(&'static str, Vec<&'static Item>)> {
    let cur = version_parts(VERSION);
    RELEASES
        .iter()
        .filter(|r| {
            let v = version_parts(r.version);
            match show {
                Show::History => v <= cur,
                Show::Since(None) => v == cur,
                Show::Since(Some(s)) => v > Some(s) && v <= cur,
            }
        })
        .map(|r| (r.version, r.items.iter().filter(|i| visible(i, admin, has)).collect::<Vec<_>>()))
        .filter(|(_, items)| !items.is_empty())
        .collect()
}

fn save(news: News, p: NewsPrefs) {
    news.prefs.set(Some(p.clone()));
    spawn_local(async move {
        if let Err(e) = api::put::<NewsPrefs, NewsPrefs>(URL, &p).await {
            leptos::logging::warn!("news: not saved: {}", e.text());
        }
    });
}

fn mark_seen(news: News) {
    let Some(mut p) = news.prefs.get_untracked() else { return };
    if version_parts(VERSION) > p.seen.as_deref().and_then(version_parts) {
        p.seen = Some(VERSION.to_string());
        save(news, p);
    }
}

/// Reads what the user saw, opens "What's new" after an update and renders it. Once, in the
/// shell.
#[component]
pub fn NewsHost() -> impl IntoView {
    let news = use_news();
    spawn_local(async move {
        let Ok(mut p) = api::get::<NewsPrefs>(URL).await else { return };
        if crate::prefs::storage_get(OLD_PHOTOS_TIP_KEY).is_some() && !p.dismissed.iter().any(|d| d == "photos") {
            p.dismissed.push("photos".into());
            save(news, p);
        } else {
            news.prefs.set(Some(p));
        }
    });
    // decided once both what the user saw and the sections (the items of a plugin) are known
    let decided = StoredValue::new(false);
    Effect::new(move || {
        let Some(seen) = news.prefs.with(|p| p.as_ref().map(|p| (p.seen.as_deref().and_then(version_parts), p.quiet))) else { return };
        if crate::sections::has("").is_none() || decided.get_value() {
            return;
        }
        decided.set_value(true);
        let (seen, quiet) = seen;
        if seen >= version_parts(VERSION) {
            return;
        }
        let show = Show::Since(seen);
        if !quiet && !releases(show, crate::shell::is_admin(), &has_section).is_empty() {
            news.open.set(Some(show));
        } else {
            mark_seen(news);
        }
    });
    move || news.open.get().map(|show| view! { <NewsDialog show /> })
}

fn has_section(s: &str) -> bool {
    crate::sections::has(s).unwrap_or(false)
}

#[component]
fn NewsDialog(show: Show) -> impl IntoView {
    let news = use_news();
    let close = Callback::new(move |_| {
        news.open.set(None);
        mark_seen(news);
    });
    let rels = releases(show, crate::shell::is_admin(), &has_section);
    let title = Signal::derive(move || t("news.title").to_string());
    let shown = move || news.prefs.with(|p| p.as_ref().is_none_or(|p| !p.quiet));
    let toggle = move |on: bool| {
        if let Some(mut p) = news.prefs.get_untracked() {
            p.quiet = !on;
            save(news, p);
        }
    };
    let foot = move || {
        view! {
            <label class="check news-quiet">
                <input type="checkbox" prop:checked=shown disabled=move || news.prefs.with(Option::is_none) on:change=move |ev| toggle(event_target_checked(&ev)) />
                <span>{tr("news.show_after")}</span>
            </label>
            {crate::ui::close_foot(close)}
        }
    };
    let body = if rels.is_empty() {
        view! { <p class="muted">{tr("news.empty")}</p> }.into_any()
    } else {
        rels.into_iter()
            .map(|(version, items)| {
                view! {
                    <section class="news-rel">
                        <h3 class="news-ver">{format!("rynas {version}")}</h3>
                        <ul class="news-list">
                            {items
                                .into_iter()
                                .map(|i| {
                                    let (chip, label) = match i.kind {
                                        Kind::New => ("chip accent2", "news.kind.new"),
                                        Kind::Fix => ("chip", "news.kind.fix"),
                                    };
                                    view! {
                                        <li class="news-item">
                                            <span class=chip>{tr(label)}</span>
                                            <div class="news-item-text">
                                                <strong>{tr(i.title)}</strong>
                                                <p class="muted small">{tr(i.text)}</p>
                                            </div>
                                            {i.href.map(|h| view! {
                                                <a class="btn ghost sm" href=h on:click=move |_| close.run(())>{tr("news.open")}</a>
                                            })}
                                        </li>
                                    }
                                })
                                .collect_view()}
                        </ul>
                    </section>
                }
            })
            .collect_view()
            .into_any()
    };
    view! {
        <Modal title=title on_close=close foot=foot>
            <div class="news">{body}</div>
        </Modal>
    }
}

/// The tips of the dashboard whose condition holds and that the user did not close.
#[component]
pub fn Tips() -> impl IntoView {
    let news = use_news();
    // every condition today needs the plugin store, which answers only administrators
    let pending = Memo::new(move |_| {
        news.prefs.with(|p| {
            p.as_ref().map(|p| TIPS.iter().filter(|t| !p.dismissed.iter().any(|d| d == t.id)).map(|t| t.id).collect::<Vec<_>>()).unwrap_or_default()
        })
    });
    move || {
        let ids = pending.get();
        (!ids.is_empty() && crate::shell::is_admin()).then(|| view! { <TipCards ids /> })
    }
}

#[component]
fn TipCards(ids: Vec<&'static str>) -> impl IntoView {
    let news = use_news();
    let store = Remote::<PluginStore>::new("/api/v1/plugin-store");
    let holds = move |w: &When| match w {
        When::PluginMissing(id) => store.data.with(|s| s.as_ref().is_some_and(|s| s.plugins.iter().any(|o| o.id == *id && !o.installed && o.blocked.is_none()))),
    };
    let dismiss = move |id: &'static str| {
        if let Some(mut p) = news.prefs.get_untracked() {
            p.dismissed.retain(|d| d != id);
            p.dismissed.push(id.to_string());
            let extra = p.dismissed.len().saturating_sub(rynas_api_types::ui_prefs::MAX_DISMISSED);
            p.dismissed.drain(..extra);
            save(news, p);
        }
    };
    ids.into_iter()
        .filter_map(|id| TIPS.iter().find(|t| t.id == id))
        .map(|tip| {
            let head = format!("tip-{}-title", tip.id);
            view! {
                <Show when=move || holds(&tip.when)>
                    <section class="card plg-tip" aria-labelledby=head.clone()>
                        <span class="plg-tip-icon"><Icon icon=tip.icon size=22 /></span>
                        <div class="plg-tip-text">
                            <h2 id=head.clone()><span class="chip accent2"><Icon icon=icons::SPARKLES size=12 />{tr("plg.tip.new")}</span>{tr(tip.title)}</h2>
                            <p class="muted small">{tr(tip.text)}</p>
                        </div>
                        <a class="btn primary sm" href=tip.href>{tr(tip.go)}</a>
                        <button type="button" class="icon-btn sm" aria-label=tr("close") title=tr("close") on:click=move |_| dismiss(tip.id)>
                            <Icon icon=icons::X size=16 />
                        </button>
                    </section>
                </Show>
            }
        })
        .collect_view()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_ordered_and_known() {
        let vs: Vec<_> = RELEASES.iter().map(|r| version_parts(r.version).expect(r.version)).collect();
        assert!(vs.windows(2).all(|w| w[0] > w[1]), "newest first, no repeats");
        assert!(vs[0] <= version_parts(VERSION).unwrap(), "no entry for a future release");
        for r in RELEASES {
            assert!(!r.items.is_empty(), "{}", r.version);
            for i in r.items {
                for k in [i.title, i.text] {
                    assert!(crate::i18n::texts_of(k).len() > 1, "{k}: missing or untranslated");
                }
            }
        }
        let mut ids: Vec<_> = TIPS.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), TIPS.len(), "tip ids are unique");
    }

    #[test]
    fn window_contents() {
        let cur = version_parts(VERSION).unwrap();
        // a user who never saw news: only the running release (when it has an entry)
        let only = releases(Show::Since(None), true, &|_| true);
        assert!(only.iter().all(|(v, _)| version_parts(v) == Some(cur)));
        // after 0.9.48: everything since, newest first
        let since = releases(Show::Since(Some((0, 9, 48))), true, &|_| true);
        assert!(since.iter().any(|(v, _)| *v == "0.9.49"));
        // seen the running one: nothing
        assert!(releases(Show::Since(Some(cur)), true, &|_| true).is_empty());
        // administrators' items stay hidden from the others
        let user = releases(Show::History, false, &|_| true);
        assert!(user.iter().flat_map(|(_, i)| i).all(|i| !i.admin));
        assert!(releases(Show::History, true, &|_| true).iter().flat_map(|(_, i)| i).any(|i| i.admin));
        // a plugin's items only where the plugin is
        let photos = |r: &[(&str, Vec<&Item>)]| r.iter().flat_map(|(_, i)| i).any(|i| i.section == Some(rynas_api_types::sections::PHOTOS));
        assert!(photos(&releases(Show::History, true, &|_| true)));
        assert!(!photos(&releases(Show::History, true, &|_| false)));
    }
}
