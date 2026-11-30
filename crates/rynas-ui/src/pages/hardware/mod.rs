//! Hardware: the provider-neutral overview (fans, temperatures, status LED and events), the
//! hardware module's tab where a module answers (Synology: `crate::modules::synology`), the
//! weekly power schedule ([`power`]), the UPS ([`ups`]) and the removable drives
//! ([`removable`], also `#removable`). A tab is mounted on its first visit and kept afterwards
//! (drafts survive a tab switch). The module tab exists only where the module is present
//! (G8d, D-MODULE).

mod power;
mod removable;
mod ups;
mod ups_net;
mod ups_setup;

use leptos::prelude::*;

use crate::i18n::{self, t, tr};
use crate::icons::{self, Icon};
use crate::live::{Res, use_live};
use crate::alerts;
use crate::modules::{qnap, synology};
use crate::alerts::fan_label;
use crate::pages::dashboard::{led_state, temp_label};
use crate::form::tabs_shown;
use crate::ui::{self, EmptyState, Meter, PageHeader, Pending, Status, Tone, cpu_offset, temp_limits, temp_tone};

/// Index of the hardware module's tab.
const SYN_TAB: usize = 1;
/// Index of the QNAP module's tab.
const QNAP_TAB: usize = 2;
/// Index of the removable drives tab.
const RM_TAB: usize = 5;

#[component]
pub fn Hardware() -> impl IntoView {
    let tab = crate::ui::tab_signal(6, 0);
    // `/hardware#removable` (the removable drives menu's settings link) opens that tab
    let location = leptos_router::hooks::use_location();
    Effect::new(move || {
        if location.hash.get() == "#removable" {
            tab.set(RM_TAB);
        }
    });
    let syn_known = synology::present();
    let qn_known = qnap::present();
    let syn = Memo::new(move |_| syn_known.get() == Some(true));
    let qn = Memo::new(move |_| qn_known.get() == Some(true));
    // a selected tab whose module is known to be absent falls back to the overview; while
    // presence is not known yet (a reload on the tab, the probe in flight) the tab is kept
    Effect::new(move || {
        let gone = (syn_known.get() == Some(false) && tab.get_untracked() == SYN_TAB) || (qn_known.get() == Some(false) && tab.get_untracked() == QNAP_TAB);
        if gone {
            tab.set(0);
        }
    });
    let seen = RwSignal::new([true, false, false, false, false, false]);
    Effect::new(move || {
        let i = tab.get();
        if !seen.with_untracked(|s| s[i]) {
            seen.update(|s| s[i] = true);
        }
    });
    let panel = move |i: usize, body: fn(Signal<bool>) -> AnyView| {
        let active: Signal<bool> = Memo::new(move |_| tab.get() == i).into();
        // memo: the first visit of another tab must not build this one again (drafts)
        let mounted = Memo::new(move |_| seen.with(|s| s[i]));
        view! {
            <div class="hw-panel" role="tabpanel" id=format!("hwt-p{i}") aria-labelledby=format!("hwt-t{i}") hidden=move || !active.get()>
                {move || mounted.get().then(|| body(active))}
            </div>
        }
    };
    view! {
        <div class="page">
            <PageHeader icon=icons::CPU title="nav.hardware" subtitle="hw.subtitle" />
            <div class="card hw-tabs">{tabs_shown("hwt", &["hw.tab_overview", synology::TAB, qnap::TAB, "ps.title", "ups.tab", "rm.title"], tab, "nav.hardware", move |i| (i != SYN_TAB || syn.get()) && (i != QNAP_TAB || qn.get()))}</div>
            {panel(0, overview)}
            {move || syn.get().then(|| panel(SYN_TAB, synology::panel))}
            {move || qn.get().then(|| panel(QNAP_TAB, qnap::panel))}
            {panel(3, power::panel)}
            {panel(4, ups::panel)}
            {panel(RM_TAB, removable::panel)}
        </div>
    }
}

fn overview(_active: Signal<bool>) -> AnyView {
    let live = use_live();
    let hw = live.hardware;
    let loaded = move || hw.with(Option::is_some);
    let has_provider = move || hw.with(|h| h.as_ref().is_some_and(|h| h.provider.is_some()));
    // each field is read in place: the status changes with every reading, and a clone of all
    // of it per field would be wasted
    // the provider id ("synology") is the backend's: shown by the module's own label
    let provider = move || hw.with(|h| crate::modules::provider_label(h.as_ref().and_then(|h| h.provider.as_deref()).unwrap_or_default()));
    let model = move || hw.with(|h| h.as_ref().map(|h| h.model.clone()).unwrap_or_default());
    let duty = move || hw.with(|h| h.as_ref().and_then(|h| h.fan_duty));
    let age = move || hw.with(|h| h.as_ref().and_then(|h| h.age_s));
    let fan_fail = Memo::new(move |_| hw.with(|h| h.as_ref().is_some_and(|h| h.fan_fail)));
    let events = Memo::new(move |_| hw.with(|h| h.as_ref().map(|h| h.events.clone()).unwrap_or_default()));
    // the status changes with every reading: the LED pill is built again only when it changes
    let led = Memo::new(move |_| hw.with(|h| h.as_ref().and_then(|h| h.status_led.clone())));
    // the fans and sensors present, not their readings: a reading changes the numbers of a
    // card or row, not the card (its fan keeps spinning) nor the list
    let fan_names = Memo::new(move |_| hw.with(|h| h.as_ref().map(|h| h.fans.iter().map(|f| f.label.clone()).enumerate().collect::<Vec<_>>()).unwrap_or_default()));
    // every temperature once per sample, shared by the rows
    let temps = Memo::new(move |_| hw.with(|h| live.sample.with(|s| alerts::all_temps(s.as_ref(), h.as_ref()))));
    let temp_names = Memo::new(move |_| temps.with(|v| v.iter().map(|t| (t.0.clone(), t.1.clone())).collect::<Vec<_>>()));

    view! {
        <div class="hw-panel">
            <Show when=loaded fallback=|| view! { <div class="card"><Pending lines=6 res=Res::Hardware /></div> }>
                <Show
                    when=has_provider
                    fallback=|| view! {
                        <div class="card soon">
                            <EmptyState
                                icon=icons::CPU
                                title=Signal::derive(|| t("hw.none_title").to_string())
                                text=Signal::derive(|| t("hw.none_text").to_string())
                            >
                                <a class="btn ghost" href="/">{tr("back_home")}</a>
                            </EmptyState>
                        </div>
                    }
                >
                    <div class="hw-summary card" style="--i:0">
                        <div class="hw-sum-item">
                            <span class="muted small">{tr("hw.provider")}</span>
                            <strong>{provider}</strong>
                        </div>
                        <div class="hw-sum-item">
                            <span class="muted small">{tr("f.model")}</span>
                            <strong>{model}</strong>
                        </div>
                        <div class="hw-sum-item">
                            <span class="muted small">{tr("hw.led")}</span>
                            {move || match led.get() {
                                Some(l) => {
                                    let (tone, state, colour) = led_state(&l);
                                    view! {
                                        <span class="led-big" title=colour>
                                            <span class=format!("led-dot {l}") aria-hidden="true"></span>
                                            <Status tone=tone text=state />
                                        </span>
                                    }.into_any()
                                }
                                None => view! { <span>{ui::DASH}</span> }.into_any(),
                            }}
                        </div>
                        <div class="hw-sum-item">
                            <span class="muted small">{tr("hw.duty")}</span>
                            <strong class="tnum">{move || duty().map(|d| i18n::pct(f64::from(d))).unwrap_or_else(|| ui::DASH.into())}</strong>
                        </div>
                        <div class="hw-sum-item">
                            <span class="muted small">{tr("hw.updated")}</span>
                            {move || {
                                let age = age();
                                let stale = age.is_some_and(|a| a > 30);
                                let txt = age.map(i18n::ago).unwrap_or_else(|| ui::DASH.into());
                                if stale {
                                    view! { <Status tone=Tone::Warn text=format!("{} · {txt}", t("hw.stale")) /> }.into_any()
                                } else {
                                    view! { <strong class="tnum">{txt}</strong> }.into_any()
                                }
                            }}
                        </div>
                    </div>
                    {move || fan_fail.get().then(|| view! {
                        {ui::note(Tone::Err, icons::TRIANGLE_ALERT, view! { {t("hw.fan_fail")} }.into_any())}
                    })}
                    <div class="grid">
                        <section class="card widget w-6" style="--i:1">
                            <div class="w-head">
                                <span class="w-icon"><Icon icon=icons::FAN size=16 /></span>
                                <h2 class="w-title">{tr("hw.fans")}</h2>
                            </div>
                            <div class="fans">
                                <For each=move || fan_names.get() key=|f| f.clone() let:fan>
                                    {
                                        let (i, label) = fan;
                                        let f = Memo::new(move |_| hw.with(|h| h.as_ref().and_then(|h| h.fans.get(i)).map(|f| (f.rpm, f.alarm))).unwrap_or_default());
                                        // spin speed follows rpm (purely decorative)
                                        let dur = move || match f.get().0 {
                                            Some(rpm) if rpm > 0 => format!("{:.2}s", 60.0 / rpm as f64 * 12.0),
                                            _ => "0s".into(),
                                        };
                                        view! {
                                            <div class=move || if f.get().1 { "fan-card alarm" } else { "fan-card" }>
                                                <span class="fan-big spin" style:animation-duration=dur><Icon icon=icons::FAN size=32 /></span>
                                                <div>
                                                    <div class="fan-label">{move || fan_label(&label)}</div>
                                                    <div class="fan-rpm tnum">{move || f.get().0.map(|r| r.to_string()).unwrap_or_else(|| ui::DASH.into())}<span class="kpi-unit">" "{move || t("fmt.unit.rpm")}</span></div>
                                                </div>
                                                {move || f.get().1.then(|| view! { <Status tone=Tone::Err text=t("hw.alarm").to_string() /> })}
                                            </div>
                                        }
                                    }
                                </For>
                            </div>
                        </section>
                        <section class="card widget w-6" style="--i:2">
                            <div class="w-head">
                                <span class="w-icon"><Icon icon=icons::THERMOMETER size=16 /></span>
                                <h2 class="w-title">{tr("hw.temps")}</h2>
                            </div>
                            <ul class="temps">
                                <For each=move || temp_names.get() key=|t| t.0.clone() let:sensor>
                                    {
                                        let (id, label) = sensor;
                                        let (id2, id3, id4) = (id.clone(), id.clone(), id.clone());
                                        let c = Memo::new(move |_| temps.with(|v| v.iter().find(|t| t.0 == id2).map(|t| t.2).unwrap_or(f32::NAN)));
                                        let tone = Signal::derive(move || temp_tone(&id3, c.get()));
                                        let pct = Signal::derive(move || (c.get() as f64 / temp_limits(&id4, cpu_offset()).1 as f64 * 100.0).min(100.0));
                                        view! {
                                            <li class="temp-row">
                                                <span>{move || temp_label(&id, &label)}</span>
                                                <Meter pct=pct tone=tone />
                                                <span class=move || format!("tnum temp-val {}", tone.get().class())>{move || i18n::celsius(c.get())}</span>
                                            </li>
                                        }
                                    }
                                </For>
                            </ul>
                        </section>
                        <section class="card widget w-12" style="--i:3">
                            <div class="w-head">
                                <span class="w-icon"><Icon icon=icons::HISTORY size=16 /></span>
                                <h2 class="w-title">{tr("hw.events")}</h2>
                            </div>
                            <ul class="events">
                                {move || {
                                    let ev = events.get();
                                    if ev.is_empty() {
                                        return view! { <li class="muted">{t("hw.no_events")}</li> }.into_any();
                                    }
                                    // the provider's local time, shown like the dashboard's
                                    // (today as the time, in the 12/24 h format chosen)
                                    ev.into_iter().rev().map(|(ts, txt)| view! {
                                        <li><span class="mono small muted">{i18n::wall_when(&ts)}</span><span>{txt}</span></li>
                                    }).collect_view().into_any()
                                }}
                            </ul>
                        </section>
                    </div>
                </Show>
            </Show>
        </div>
    }
    .into_any()
}
