//! Network › Firewall (D-FIREWALL, `docs/phase2/firewall.md`): on/off, where each service may
//! be reached from (local network, VPN, internet, chosen addresses), the network cards' places,
//! ports added by hand, and the trial banner of a change (keep it or it goes back by itself).

use leptos::prelude::*;
use leptos::task::spawn_local;
use rynas_api_types::firewall::*;

use crate::api;
use crate::form::{Draft, form_error, spinner, stale_notice, switch};
use crate::i18n::{t, tf, tr};
use crate::icons::{self, Icon};
use crate::toast::toast;
use crate::ui::{self, Meter, PageHeader, Remote, Tone, WidgetHead};

const URL: &str = "/api/v1/network/firewall";

/// Services the page names itself.
const NAMED: &[(&str, &str)] = &[
    ("smb", "fw.svc.smb"),
    ("nfs", "fw.svc.nfs"),
    ("ssh", "fw.svc.ssh"),
    ("rynas", "fw.svc.rynas"),
    ("web_access", "fw.svc.web_access"),
    ("ups", "fw.svc.ups"),
    ("rsync", "fw.svc.rsync"),
    ("mdns", "fw.svc.mdns"),
    ("wsd", "fw.svc.wsd"),
    ("tailscale", "fw.svc.tailscale"),
    ("syncthing", "fw.svc.syncthing"),
    ("dns", "net.d_server"),
    ("ftp", "fw.svc.ftp"),
    ("dlna", "fw.svc.dlna"),
    ("printing", "fw.svc.printing"),
    ("ntp", "fw.svc.ntp"),
];

fn named(id: &str) -> Option<&'static str> {
    NAMED.iter().find(|(i, _)| *i == id).map(|(_, k)| *k)
}

#[derive(Clone, Copy)]
struct Page {
    st: Remote<FwState>,
    local_deadline: RwSignal<Option<f64>>,
    now: RwSignal<f64>,
    skew: RwSignal<f64>,
}

fn proto_word(p: FwProto) -> &'static str {
    match p {
        FwProto::Tcp => "TCP",
        FwProto::Udp => "UDP",
    }
}

/// "TCP 139, 445 · UDP 137-138".
pub fn ports_text(ports: &[FwPorts]) -> String {
    let mut parts = Vec::new();
    for proto in [FwProto::Tcp, FwProto::Udp] {
        let list: Vec<String> = ports
            .iter()
            .filter(|p| p.proto == proto)
            .map(|p| if p.from == p.to { p.from.to_string() } else { format!("{}-{}", p.from, p.to) })
            .collect();
        if !list.is_empty() {
            parts.push(format!("{} {}", proto_word(proto), list.join(", ")));
        }
    }
    parts.join(" · ")
}

/// Ports typed by hand: `8080`, `8000-8010`, `udp 27015`, `53/udp`, comma-separated (TCP when
/// no protocol is named). `None` when something is not a port.
pub fn parse_ports(s: &str) -> Option<Vec<FwPorts>> {
    let mut out = Vec::new();
    for item in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        let lower = item.to_ascii_lowercase();
        let (proto, rest) = if let Some(r) = lower.strip_prefix("udp") {
            (FwProto::Udp, r.trim().to_string())
        } else if let Some(r) = lower.strip_prefix("tcp") {
            (FwProto::Tcp, r.trim().to_string())
        } else if let Some(r) = lower.strip_suffix("/udp") {
            (FwProto::Udp, r.trim().to_string())
        } else if let Some(r) = lower.strip_suffix("/tcp") {
            (FwProto::Tcp, r.trim().to_string())
        } else {
            (FwProto::Tcp, lower.clone())
        };
        let (a, b) = match rest.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u16>().ok()?, b.trim().parse::<u16>().ok()?),
            None => {
                let p = rest.trim().parse::<u16>().ok()?;
                (p, p)
            }
        };
        if a == 0 || a > b {
            return None;
        }
        out.push(FwPorts { proto, from: a, to: b });
    }
    (!out.is_empty() && out.len() <= FW_MAX_PORTS).then_some(out)
}

fn kind_rank(k: FwRuleKind) -> u8 {
    match k {
        FwRuleKind::Service => 0,
        FwRuleKind::Container => 1,
        FwRuleKind::Custom => 2,
        FwRuleKind::Ping => 3,
        FwRuleKind::Other => 4,
    }
}

/// The rows the page edits: the saved ones, one more for every service or container that
/// listens and has none (as "everything else" says now), the ports of what listens brought up
/// to date; in the page's order.
pub fn rows_of(st: &FwState) -> FwSettings {
    let mut s = st.settings.clone();
    let other = s.rules.iter().find(|r| r.kind == FwRuleKind::Other).map(|r| r.allow.clone()).unwrap_or_default();
    for svc in &st.services {
        let id = format!("svc:{}", svc.id);
        match s.rules.iter_mut().find(|r| r.id == id) {
            Some(r) => r.ports = svc.ports.clone(),
            None => s.rules.push(FwRule { id, kind: FwRuleKind::Service, label: String::new(), ports: svc.ports.clone(), allow: other.clone() }),
        }
    }
    for c in st.containers.iter().filter(|c| !c.ports.is_empty()) {
        let id = format!("ctr:{}", c.name);
        match s.rules.iter_mut().find(|r| r.id == id) {
            Some(r) => r.ports = c.ports.clone(),
            None => s.rules.push(FwRule { id, kind: FwRuleKind::Container, label: String::new(), ports: c.ports.clone(), allow: other.clone() }),
        }
    }
    for r in &mut s.rules {
        r.ports.sort_unstable();
    }
    s.rules.sort_by(|a, b| (kind_rank(a.kind), &a.id).cmp(&(kind_rank(b.kind), &b.id)));
    s
}

fn zone_key(z: FwZone) -> &'static str {
    match z {
        FwZone::Lan => "fw.zone_lan",
        FwZone::Vpn => "fw.zone_vpn",
        FwZone::Internet => "fw.zone_internet",
    }
}

/// The row's name.
fn row_name(r: &FwRule) -> String {
    match r.kind {
        FwRuleKind::Service => {
            let id = r.id.trim_start_matches("svc:");
            if let Some(k) = named(id) {
                t(k).to_string()
            } else if let Some(p) = id.strip_prefix("proc:") {
                p.to_string()
            } else if let Some(p) = id.strip_prefix("port:") {
                tf("fw.port_named", &[("port", &p.replace('/', " ").to_uppercase())])
            } else {
                id.to_string()
            }
        }
        FwRuleKind::Container => r.id.trim_start_matches("ctr:").to_string(),
        FwRuleKind::Custom => r.label.clone(),
        FwRuleKind::Ping => t("fw.ping").to_string(),
        FwRuleKind::Other => t("fw.other").to_string(),
    }
}

#[component]
pub fn Firewall() -> impl IntoView {
    let pg = Page { st: Remote::<FwState>::new(URL), local_deadline: RwSignal::new(None), now: RwSignal::new(js_sys::Date::now()), skew: RwSignal::new(0.0) };
    // a trial this browser just started brings its banner into view (Save sits at the bottom)
    let shown_trial = StoredValue::new(false);
    Effect::new(move || {
        let Some(no_trial) = pg.st.data.with(|s| s.as_ref().map(|s| s.trial.is_none())) else { return };
        if no_trial && let Some(d) = pg.local_deadline.get_untracked() {
            // nobody kept it in time (Keep and Undo clear the deadline themselves)
            if js_sys::Date::now() >= d {
                toast(Tone::Warn, t("fw.undone").to_string());
            }
            pg.local_deadline.set(None);
        }
        let started_here = !no_trial && pg.local_deadline.get_untracked().is_some();
        if started_here && !shown_trial.get_value() {
            request_animation_frame(|| {
                if let Some(el) = document().query_selector(".net-trial").ok().flatten() {
                    let o = web_sys::ScrollIntoViewOptions::new();
                    o.set_block(web_sys::ScrollLogicalPosition::Center);
                    el.scroll_into_view_with_scroll_into_view_options(&o);
                }
            });
        }
        shown_trial.set_value(started_here);
        if let Some(d) = api::last_server_date() {
            pg.skew.set(d - js_sys::Date::now());
        }
    });
    // the countdown and a read every 5 s while a change waits, never in a hidden tab
    let tick = StoredValue::new(0u32);
    if let Ok(h) = set_interval_with_handle(
        move || {
            if pg.st.data.with_untracked(|s| s.as_ref().is_some_and(|s| s.trial.is_some())) || pg.local_deadline.with_untracked(Option::is_some) {
                pg.now.set(js_sys::Date::now());
                let n = tick.get_value().wrapping_add(1);
                tick.set_value(n);
                if n.is_multiple_of(5) && !document().hidden() {
                    pg.st.reload();
                }
            }
        },
        std::time::Duration::from_secs(1),
    ) {
        on_cleanup(move || h.clear());
    }
    view! {
        <div class="page">
            <PageHeader icon=icons::SHIELD_CHECK title="fw.title" subtitle="fw.subtitle">
                <button class="btn ghost" on:click=move |_| pg.st.reload()>
                    <Icon icon=icons::REFRESH_CW size=16 /><span class="btn-label">{tr("cfg.refresh")}</span>
                </button>
            </PageHeader>
            {move || trial_banner(pg)}
            {move || pg.st.gate(8).unwrap_or_else(|| {
                let st = pg.st.data.get_untracked().unwrap_or_default();
                editor(pg, rows_of(&st))
            })}
        </div>
    }
}

fn status_pill(st: &FwState) -> AnyView {
    match (st.settings.enabled, st.active) {
        (true, true) => ui::status(Tone::Ok, t("fw.on").to_string()),
        (true, false) => ui::status(Tone::Warn, t("fw.not_loaded").to_string()),
        (false, true) => ui::status(Tone::Warn, t("fw.still_loaded").to_string()),
        (false, false) => ui::status(Tone::Unknown, t("fw.off").to_string()),
    }
}

fn problem_text(p: &FwProblem, st: &FwState) -> (Tone, String) {
    let s = p.subject.clone().unwrap_or_default();
    match p.code {
        FwProblemCode::NftMissing => (Tone::Warn, t("fw.p.nft_missing").to_string()),
        FwProblemCode::OtherFirewall => (Tone::Warn, tf("fw.p.other_firewall", &[("name", &s)])),
        FwProblemCode::NotLoaded => (Tone::Err, t("fw.p.not_loaded").to_string()),
        FwProblemCode::PortsChanged => {
            let names: Vec<String> = s
                .split(',')
                .map(|id| st.settings.rules.iter().find(|r| r.id == id).map(row_name).unwrap_or_else(|| id.to_string()))
                .collect();
            (Tone::Info, tf("fw.p.ports_changed", &[("rows", &names.join(", "))]))
        }
    }
}

// ------------------------------------------------------------------ trial

fn clock(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn trial_banner(pg: Page) -> Option<AnyView> {
    let trial = pg.st.data.with(|s| s.as_ref().and_then(|s| s.trial.clone()))?;
    let mine = !trial.token.is_empty();
    let local = pg.local_deadline.get().filter(|_| mine);
    let server_deadline = trial.deadline_ms as f64;
    let left = Memo::new(move |_| {
        let deadline = local.unwrap_or_else(|| server_deadline - pg.skew.get());
        ((deadline - pg.now.get()) / 1000.0).max(0.0).ceil() as u64
    });
    let timeout = trial.timeout_s.max(1) as f64;
    let pct = Signal::derive(move || left.get() as f64 * 100.0 / timeout);
    let tone = Signal::derive(move || if left.get() <= 30 { Tone::Err } else { Tone::Warn });
    let spoken = Memo::new(move |_| left.get().div_ceil(30) * 30);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let token = trial.token.clone();
    let keep = move |_| {
        let token = token.clone();
        busy.set(true);
        spawn_local(async move {
            let r = api::post_empty(&format!("{URL}/confirm"), Some(&FwConfirm { token })).await;
            busy.set(false);
            match r {
                Ok(()) => {
                    pg.local_deadline.set(None);
                    toast(Tone::Ok, t("fw.kept").to_string());
                }
                // too late, the change is undone already: the banner goes with the next read,
                // so the reason must not be in it
                Err(e) if e.status() == 409 => toast(Tone::Err, e.text()),
                Err(e) => error.set(Some(e.text())),
            }
            pg.st.reload();
        });
    };
    let undo = move |_| {
        busy.set(true);
        spawn_local(async move {
            let r = api::post_empty::<()>(&format!("{URL}/rollback"), None).await;
            busy.set(false);
            match r {
                Ok(()) => {
                    pg.local_deadline.set(None);
                    toast(Tone::Info, t("fw.undone").to_string());
                }
                Err(e) => error.set(Some(e.text())),
            }
            pg.st.reload();
        });
    };
    Some(
        view! {
            <section class="card net-trial" aria-labelledby="fw-trial-h">
                <div class="net-trial-head">
                    <span class="net-trial-icon"><Icon icon=icons::TIMER size=18 /></span>
                    <div class="net-trial-text">
                        <h2 id="fw-trial-h">{tr("fw.trial_title")}</h2>
                        <p>{if mine { t("fw.trial_text").to_string() } else { tf("fw.trial_other", &[("user", &trial.owner)]) }}</p>
                    </div>
                    <div class="net-trial-count tnum" class:urgent=move || left.get() <= 30 aria-hidden="true">{move || clock(left.get())}</div>
                    <span class="sr-only" aria-live="polite">{move || tf("ssh.left_sr", &[("n", &spoken.get().to_string())])}</span>
                </div>
                <Meter pct=pct tone=tone />
                {form_error(error)}
                <div class="net-trial-actions">
                    {mine.then(|| view! {
                        <button class="btn primary" disabled=move || busy.get() on:click=keep.clone()>
                            {spinner(busy)}<Icon icon=icons::CHECK size=18 />{tr("fw.keep")}
                        </button>
                    })}
                    <button class="btn ghost" disabled=move || busy.get() on:click=undo>
                        <Icon icon=icons::ROTATE_CCW size=18 />{tr("rollback_now")}
                    </button>
                </div>
            </section>
        }
        .into_any(),
    )
}

// ------------------------------------------------------------------ editor

fn editor(pg: Page, init: FwSettings) -> AnyView {
    let server = Signal::derive(move || pg.st.data.with(|s| s.as_ref().map(rows_of)));
    let draft = Draft::new(init, move || server.get());
    let d = draft.d;
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let dirty = draft.dirty();
    let trial_on = Signal::derive(move || pg.st.data.with(|s| s.as_ref().is_some_and(|s| s.trial.is_some())));
    let enabled = Signal::derive(move || d.with(|s| s.enabled));
    let set_enabled = Callback::new(move |v: bool| d.update(|s| s.enabled = v));
    // the server's lockout guard, live
    let lockout = Signal::derive(move || {
        let Some(c) = pg.st.data.with(|s| s.as_ref().and_then(|s| s.client.clone())) else { return false };
        let Ok(ip) = c.address.parse::<std::net::IpAddr>() else { return false };
        !ip.is_loopback() && d.with(|s| s.enabled && !allows(s, c.zone, &ip, FwProto::Tcp, c.port))
    });
    let reset = Callback::new(move |_| {
        draft.reset();
        error.set(None);
    });
    let save = move || {
        busy.set(true);
        error.set(None);
        let body = FwApply { settings: d.get_untracked(), timeout_s: None };
        spawn_local(async move {
            let started = js_sys::Date::now();
            match api::put::<_, FwApplied>(URL, &body).await {
                Ok(a) => match a.trial {
                    Some(tr) => {
                        // the clock only ticks while a change waits: start it from now
                        pg.now.set(js_sys::Date::now());
                        pg.local_deadline.set(Some(started + f64::from(tr.timeout_s) * 1000.0));
                    }
                    None => toast(Tone::Ok, t("fw.saved").to_string()),
                },
                Err(e) => error.set(Some(e.text())),
            }
            let _ = busy.try_set(false);
            pg.st.reload();
        });
    };
    let problems = move || {
        pg.st.data.with(|s| {
            s.as_ref().map(|st| {
                st.problems
                    .iter()
                    .map(|p| {
                        let (tone, text) = problem_text(p, st);
                        ui::note(tone, if tone == Tone::Info { icons::INFO } else { icons::TRIANGLE_ALERT }, ui::text_code(&text))
                    })
                    .collect_view()
            })
        })
    };
    let client = move || {
        pg.st.data.with(|s| {
            s.as_ref().and_then(|s| s.client.clone()).map(|c| {
                view! {
                    <p class="muted small">{tf("fw.client", &[("address", &c.address), ("place", t(zone_key(c.zone))), ("port", &c.port.to_string())])}</p>
                }
            })
        })
    };
    let first = Signal::derive(move || pg.st.data.with(|s| s.as_ref().is_some_and(|s| !s.configured)));
    // rules not loaded, services on other ports: "Save" repairs them (the notes say so) though
    // nothing was edited (the draft already holds the new ports)
    let repair = Signal::derive(move || {
        pg.st.data.with(|s| {
            s.as_ref().is_some_and(|s| s.problems.iter().any(|p| matches!(p.code, FwProblemCode::NotLoaded | FwProblemCode::PortsChanged)))
        })
    });
    let can_save = Signal::derive(move || dirty.get() || (enabled.get() && first.get()) || repair.get());
    // what the list is built from: the rows with their ports, and whether each one still listens
    let row_ids = Memo::new(move |_| {
        let listening = pg.st.data.with(|s| {
            s.as_ref().map(|s| (s.services.iter().map(|x| x.id.clone()).collect::<Vec<_>>(), s.containers.iter().map(|x| x.name.clone()).collect::<Vec<_>>()))
        });
        (d.with(|s| s.rules.iter().map(|r| (r.id.clone(), r.ports.clone())).collect::<Vec<_>>()), listening)
    });
    view! {
        <form class="grid" on:submit=move |ev| { ev.prevent_default(); save(); }>
            <section class="card widget w-12">
                <WidgetHead icon=icons::SHIELD_CHECK title="fw.state">
                    {move || pg.st.data.with(|s| s.as_ref().map(status_pill))}
                </WidgetHead>
                {problems}
                {switch("fw.enabled", Some("fw.enabled_help"), enabled, set_enabled)}
                {client}
                {move || first.get().then(|| ui::note(Tone::Info, icons::INFO, ui::text(t("fw.first").to_string())))}
            </section>
            <section class="card widget w-12">
                <WidgetHead icon=icons::LIST_CHECKS title="fw.rows" />
                <p class="muted small">{tr("fw.rows_help")}</p>
                {move || {
                    // read, not only tracked: a memo never read computes nothing and never changes
                    row_ids.with(|_| ());
                    rows_list(pg, d)
                }}
                {add_custom(d)}
            </section>
            <section class="card widget w-12">
                <WidgetHead icon=icons::NETWORK title="fw.cards" />
                <p class="muted small">{tr("fw.cards_help")}</p>
                {move || cards_list(pg, d)}
                {local_networks_field(d)}
            </section>
            <section class="card widget w-12 fw-save">
                {move || lockout.get().then(|| ui::note(Tone::Err, icons::SHIELD_ALERT, ui::text(t("fw.lockout").to_string())))}
                {move || (dirty.get() && enabled.get() && !lockout.get()).then(|| ui::note(Tone::Info, icons::TIMER, ui::text(t("fw.trial_note").to_string())))}
                {stale_notice(draft.stale, reset)}
                {form_error(error)}
                <div class="sec-actions">
                    <button type="submit" class="btn primary" disabled=move || busy.get() || !can_save.get() || lockout.get() || trial_on.get()>
                        {spinner(busy)}{tr("save")}
                    </button>
                    <button type="button" class="btn ghost" disabled=move || !dirty.get() on:click=move |_| reset.run(())>{tr("reset")}</button>
                </div>
            </section>
        </form>
    }
    .into_any()
}

/// One checkbox pill per place.
fn zone_pills(d: RwSignal<FwSettings>, idx: usize) -> AnyView {
    FwZone::ALL
        .into_iter()
        .map(|z| {
            let on = Signal::derive(move || d.with(|s| s.rules.get(idx).is_some_and(|r| r.allow.zones.contains(&z))));
            view! {
                <label class="fw-zone">
                    <input type="checkbox" prop:checked=move || on.get() on:change=move |ev| {
                        let v = event_target_checked(&ev);
                        d.update(|s| if let Some(r) = s.rules.get_mut(idx) {
                            r.allow.zones.retain(|x| *x != z);
                            if v {
                                r.allow.zones.push(z);
                                r.allow.zones.sort_unstable();
                            }
                        });
                    } />
                    <span>{tr(zone_key(z))}</span>
                </label>
            }
        })
        .collect_view()
        .into_any()
}

/// The rows; rebuilt only when rows come or go (the pills and address fields edit the draft
/// in place, so a click or a key never rebuilds the list under the cursor).
fn rows_list(pg: Page, d: RwSignal<FwSettings>) -> AnyView {
    let rows = d.with_untracked(|s| s.rules.iter().map(|r| (r.id.clone(), r.kind)).collect::<Vec<_>>());
    let st = pg.st.data.get_untracked().unwrap_or_default();
    let items = rows
        .into_iter()
        .enumerate()
        .map(|(idx, (id, kind))| {
            let rule = d.with_untracked(|s| s.rules[idx].clone());
            let name = row_name(&rule);
            let listening = match kind {
                FwRuleKind::Service => st.services.iter().any(|x| id.strip_prefix("svc:") == Some(x.id.as_str())),
                FwRuleKind::Container => st.containers.iter().any(|x| id.strip_prefix("ctr:") == Some(x.name.as_str())),
                _ => true,
            };
            let programs = st.services.iter().find(|x| id.strip_prefix("svc:") == Some(x.id.as_str())).map(|x| x.programs.join(", ")).unwrap_or_default();
            let mut sub = Vec::new();
            match kind {
                FwRuleKind::Ping => sub.push(t("fw.ping_help").to_string()),
                FwRuleKind::Other => sub.push(t("fw.other_help").to_string()),
                _ => sub.push(ports_text(&rule.ports)),
            }
            if !programs.is_empty() && named(id.trim_start_matches("svc:")).is_none() {
                sub.push(programs);
            }
            let removable = kind == FwRuleKind::Custom || !listening;
            let open = RwSignal::new(!rule.allow.addresses.is_empty());
            let addrs = RwSignal::new(rule.allow.addresses.join(", "));
            // a reset or a reload brings the draft back: the field follows, a text being typed
            // (the same addresses) stays as it is
            Effect::new(move |_| {
                let Some(joined) = d.with(|s| s.rules.get(idx).map(|r| r.allow.addresses.join(", "))) else { return };
                if addrs.with_untracked(|a| typed_list(a)).join(", ") != joined {
                    addrs.set(joined);
                }
            });
            let bad = Signal::derive(move || {
                addrs.with(|a| a.split(',').map(str::trim).filter(|x| !x.is_empty()).any(|x| !valid_net(x))).then(|| t("fw.v.address").to_string())
            });
            let set_addrs = move |v: String| {
                let list = typed_list(&v);
                addrs.set(v);
                d.update(|s| if let Some(r) = s.rules.get_mut(idx) { r.allow.addresses = list });
            };
            let input_id = format!("fw-addr-{idx}");
            view! {
                <li class="fw-row">
                    <div class="fw-row-main">
                        <span class="cell-main">
                            {name.clone()}
                            {(kind == FwRuleKind::Container).then(|| ui::chip(Tone::Unknown, ui::text(t("fw.container").to_string())))}
                            {(!listening).then(|| ui::chip(Tone::Warn, ui::text(t("fw.not_listening").to_string())))}
                        </span>
                        <span class="cell-sub">{sub.join(" · ")}</span>
                    </div>
                    <div class="fw-zones" role="group" aria-label=name.clone()>
                        {zone_pills(d, idx)}
                        <button type="button" class="btn ghost sm" aria-expanded=move || open.get().to_string() aria-controls=input_id.clone() on:click=move |_| open.update(|o| *o = !*o)>
                            <Icon icon=icons::PLUS size=14 />{tr("fw.addresses")}
                        </button>
                        {removable.then(|| view! {
                            <button type="button" class="btn ghost sm" title=t("fw.remove_row").to_string() aria-label=t("fw.remove_row").to_string()
                                on:click=move |_| d.update(|s| { if idx < s.rules.len() { s.rules.remove(idx); } })>
                                <Icon icon=icons::TRASH_2 size=14 />
                            </button>
                        })}
                    </div>
                    <div class="fw-addr" hidden=move || !open.get()>
                        <label class="field-label" for=format!("fw-addr-{idx}")>{tr("fw.addresses_label")}</label>
                        <input id=format!("fw-addr-{idx}") class="input mono" placeholder="203.0.113.7, 198.51.100.0/24"
                            prop:value=move || addrs.get() on:input=move |ev| set_addrs(event_target_value(&ev)) />
                        {move || bad.get().map(|e| view! { <span class="field-error">{e}</span> })}
                    </div>
                </li>
            }
        })
        .collect_view();
    view! { <ul class="plain-list fw-rows">{items}</ul> }.into_any()
}

/// The items of a comma-separated field.
fn typed_list(s: &str) -> Vec<String> {
    s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()
}

/// An address or network as the server takes it.
fn valid_net(s: &str) -> bool {
    let (base, len) = match s.split_once('/') {
        Some((b, l)) => (b, l.parse::<u8>().ok()),
        None => (s, Some(0)),
    };
    match (base.parse::<std::net::IpAddr>(), len) {
        (Ok(std::net::IpAddr::V4(_)), Some(l)) => l <= 32,
        (Ok(std::net::IpAddr::V6(_)), Some(l)) => l <= 128,
        _ => false,
    }
}

fn add_custom(d: RwSignal<FwSettings>) -> AnyView {
    let open = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let ports = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    let add = move |_| {
        let label = name.get_untracked().trim().to_string();
        let Some(p) = parse_ports(&ports.get_untracked()) else {
            error.set(Some(t("fw.v.ports").to_string()));
            return;
        };
        if label.is_empty() || label.chars().count() > 64 {
            error.set(Some(t("fw.v.name").to_string()));
            return;
        }
        d.update(|s| {
            let n = (1..).find(|n| !s.rules.iter().any(|r| r.id == format!("custom:{n}"))).unwrap_or(1);
            let pos = s.rules.iter().position(|r| matches!(r.kind, FwRuleKind::Ping | FwRuleKind::Other)).unwrap_or(s.rules.len());
            s.rules.insert(pos, FwRule {
                id: format!("custom:{n}"),
                kind: FwRuleKind::Custom,
                label,
                ports: p,
                allow: FwAllow { zones: vec![FwZone::Lan, FwZone::Vpn], addresses: vec![] },
            });
        });
        name.set(String::new());
        ports.set(String::new());
        error.set(None);
        open.set(false);
    };
    view! {
        <div class="fw-add">
            <button type="button" class="btn ghost" hidden=move || open.get() on:click=move |_| open.set(true)>
                <Icon icon=icons::PLUS size=16 />{tr("fw.add")}
            </button>
            <div class="form" hidden=move || !open.get()>
                <div class="form-row">
                    <div class="field">
                        <label class="field-label" for="fw-new-name">{tr("fw.new_name")}</label>
                        <input id="fw-new-name" class="input" maxlength="64" prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev)) />
                    </div>
                    <div class="field">
                        <label class="field-label" for="fw-new-ports">{tr("fw.new_ports")}</label>
                        <input id="fw-new-ports" class="input mono" placeholder="8080, 8000-8010, udp 27015" prop:value=move || ports.get() on:input=move |ev| ports.set(event_target_value(&ev)) />
                        <span class="field-help">{tr("fw.new_ports_help")}</span>
                    </div>
                </div>
                {form_error(error)}
                <div class="sec-actions">
                    <button type="button" class="btn primary" on:click=add>{tr("fw.add_row")}</button>
                    <button type="button" class="btn ghost" on:click=move |_| { open.set(false); error.set(None); }>{tr("cancel")}</button>
                </div>
            </div>
        </div>
    }
    .into_any()
}

/// The home's other networks behind its router (the NAS sees only its own cards' networks).
fn local_networks_field(d: RwSignal<FwSettings>) -> AnyView {
    let text = RwSignal::new(d.with_untracked(|s| s.local_networks.join(", ")));
    // a reset or a reload brings the draft back: the field follows unless it is being edited
    Effect::new(move |_| {
        let joined = d.with(|s| s.local_networks.join(", "));
        let typed: Vec<String> = text.with_untracked(|t| t.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect());
        if typed.join(", ") != joined {
            text.set(joined);
        }
    });
    let bad = Signal::derive(move || {
        text.with(|a| a.split(',').map(str::trim).filter(|x| !x.is_empty()).any(|x| !valid_net(x))).then(|| t("fw.v.address").to_string())
    });
    view! {
        <div class="field fw-local">
            <label class="field-label" for="fw-local-nets">{tr("fw.local_networks")}</label>
            <input id="fw-local-nets" class="input mono" placeholder="192.168.20.0/24, 2001:db8:5::/48" prop:value=move || text.get()
                on:input=move |ev| {
                    let v = event_target_value(&ev);
                    text.set(v.clone());
                    let list: Vec<String> = v.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect();
                    d.update(|s| s.local_networks = list);
                } />
            <span class="field-help">{tr("fw.local_networks_help")}</span>
            {move || bad.get().map(|e| view! { <span class="field-error">{e}</span> })}
        </div>
    }
    .into_any()
}

const CARD_OPTS: &[(&str, &str)] = &[("auto", "fw.card_auto"), ("lan", "fw.zone_lan"), ("vpn", "fw.zone_vpn"), ("internet", "fw.zone_internet")];

fn card_zone_str(z: FwIfaceZone) -> &'static str {
    match z {
        FwIfaceZone::Auto => "auto",
        FwIfaceZone::Lan => "lan",
        FwIfaceZone::Vpn => "vpn",
        FwIfaceZone::Internet => "internet",
    }
}

fn cards_list(pg: Page, d: RwSignal<FwSettings>) -> AnyView {
    let cards = pg.st.data.with(|s| s.as_ref().map(|s| s.interfaces.clone()).unwrap_or_default());
    if cards.is_empty() {
        return ui::note(Tone::Info, icons::INFO, ui::text(t("fw.no_cards").to_string()));
    }
    let items = cards
        .into_iter()
        .map(|c| {
            let name = c.name.clone();
            let n2 = name.clone();
            let value = Signal::derive(move || {
                d.with(|s| card_zone_str(s.interfaces.iter().find(|i| i.name == n2).map(|i| i.zone).unwrap_or_default()).to_string())
            });
            let n3 = name.clone();
            let set = move |v: String| {
                let zone = match v.as_str() {
                    "lan" => FwIfaceZone::Lan,
                    "vpn" => FwIfaceZone::Vpn,
                    "internet" => FwIfaceZone::Internet,
                    _ => FwIfaceZone::Auto,
                };
                d.update(|s| {
                    s.interfaces.retain(|i| i.name != n3);
                    if zone != FwIfaceZone::Auto {
                        s.interfaces.push(FwIface { name: n3.clone(), zone });
                        s.interfaces.sort_by(|a, b| a.name.cmp(&b.name));
                    }
                });
            };
            let auto = if c.auto_vpn { t("fw.card_auto_vpn") } else { t("fw.card_auto_home") };
            let mut sub = c.addresses.join(", ");
            if !c.up {
                sub = if sub.is_empty() { t("fw.card_down").to_string() } else { format!("{} · {sub}", t("fw.card_down")) };
            }
            let id = format!("fw-card-{name}");
            view! {
                <li class="fw-row">
                    <div class="fw-row-main">
                        <label class="cell-main mono" for=id.clone()>{name.clone()}</label>
                        <span class="cell-sub">{sub}</span>
                    </div>
                    <div class="fw-card-zone">
                        <select id=id class="input" on:change=move |ev| set(event_target_value(&ev))>
                            {CARD_OPTS.iter().map(|(v, k)| view! { <option value=*v selected=move || value.with(|x| x == v)>{tr(k)}</option> }).collect_view()}
                        </select>
                        <span class="field-help">{move || if value.with(|v| v == "auto") { auto.to_string() } else { String::new() }}</span>
                    </div>
                </li>
            }
        })
        .collect_view();
    view! { <ul class="plain-list fw-rows">{items}</ul> }.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_typed_by_hand() {
        let p = parse_ports("8080, 8000-8010, udp 27015, 53/udp").unwrap();
        assert_eq!(p.len(), 4);
        assert_eq!(p[2], FwPorts::one(FwProto::Udp, 27015));
        assert_eq!(p[3], FwPorts::one(FwProto::Udp, 53));
        assert!(parse_ports("0").is_none() && parse_ports("9-1").is_none() && parse_ports("http").is_none() && parse_ports("").is_none());
        assert_eq!(ports_text(&p), "TCP 8080, 8000-8010 · UDP 27015, 53");
    }

    #[test]
    fn every_listening_thing_gets_a_row() {
        let other = FwRule { id: "other".into(), kind: FwRuleKind::Other, label: String::new(), ports: vec![], allow: FwAllow { zones: vec![FwZone::Lan], addresses: vec![] } };
        let st = FwState {
            settings: FwSettings { enabled: true, interfaces: vec![], rules: vec![other], local_networks: vec![] },
            services: vec![FwService { id: "ssh".into(), programs: vec!["sshd".into()], ports: vec![FwPorts::one(FwProto::Tcp, 22)] }],
            containers: vec![FwContainer { name: "web".into(), running: true, ports: vec![FwPorts::one(FwProto::Tcp, 8080)] }],
            ..FwState::default()
        };
        let s = rows_of(&st);
        assert_eq!(s.rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["svc:ssh", "ctr:web", "other"]);
        assert_eq!(s.rules[0].allow.zones, [FwZone::Lan], "as everything else says");
        assert!(valid_net("198.51.100.0/24") && valid_net("2001:db8::1") && !valid_net("1.2.3.4/40") && !valid_net("x"));
    }
}
