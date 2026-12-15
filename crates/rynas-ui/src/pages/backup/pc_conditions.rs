//! When a PC's scheduled backups may start besides the schedule ([`PcPlan::home_networks`],
//! [`PcPlan::skip_on_battery`], [`PcPlan::battery_min_pct`]): only on its home networks (told
//! by the MAC of the router, added from the network the PC is on now in one click, as its
//! agent reports it), and not on battery unless charged enough. "Back up now" always runs. A
//! start held back is a skipped start, not a failure. One component for both places a PC's
//! plan is set (Backup › PCs: file backups, and the btrfs folder's Settings).

use leptos::prelude::*;
use rynas_api_types::pcagent::{MAX_HOME_NETWORKS, PcPlan, agent_follows_conditions};

use crate::form::{number_field, switch};
use crate::i18n::{t, tf, tr};
use crate::icons::{self, Icon};

/// The networks the form starts from when the switch goes on with none listed: the ones the
/// PC is on now (its agent's report), never more than the plan holds.
pub fn first_networks(listed: &[String], now: &[String]) -> Vec<String> {
    if !listed.is_empty() {
        return listed.to_vec();
    }
    now.iter().take(MAX_HOME_NETWORKS).cloned().collect()
}

/// `now`'s networks added to `listed` (once each, at most [`MAX_HOME_NETWORKS`]).
pub fn with_current(listed: &[String], now: &[String]) -> Vec<String> {
    let mut out = listed.to_vec();
    for m in now {
        if !out.contains(m) && out.len() < MAX_HOME_NETWORKS {
            out.push(m.clone());
        }
    }
    out
}

/// The charge field as typed: 0–100, `None` for anything else (an empty field included).
pub fn charge_pct(text: &str) -> Option<u8> {
    text.trim().parse::<u8>().ok().filter(|p| *p <= 100)
}

/// State of a PC's conditions in a settings dialog.
#[derive(Clone, Copy)]
pub struct ConditionsEditor {
    home: RwSignal<bool>,
    networks: RwSignal<Vec<String>>,
    battery: RwSignal<bool>,
    min_pct: RwSignal<String>,
    /// The MACs of the PC's gateways now, as its agent last reported them.
    now: StoredValue<Vec<String>>,
    agent: StoredValue<String>,
}

impl ConditionsEditor {
    /// From the saved plan; `gateways`: the network the PC is on now
    /// ([`rynas_api_types::pcagent::PcDevice::gateways`]); `agent_version`: its agent (an
    /// older one is told to update).
    pub fn new(plan: &PcPlan, gateways: &[String], agent_version: &str) -> Self {
        ConditionsEditor {
            home: RwSignal::new(!plan.home_networks.is_empty()),
            networks: RwSignal::new(plan.home_networks.clone()),
            battery: RwSignal::new(plan.skip_on_battery),
            min_pct: RwSignal::new(plan.battery_min_pct.to_string()),
            now: StoredValue::new(gateways.to_vec()),
            agent: StoredValue::new(agent_version.to_string()),
        }
    }

    /// What keeps the form from being saved (an i18n key).
    pub fn problem(&self) -> Option<&'static str> {
        if self.home.get_untracked() && self.networks.with_untracked(Vec::is_empty) {
            return Some("pca.c.no_network");
        }
        if self.battery.get_untracked() && charge_pct(&self.min_pct.get_untracked()).is_none() {
            return Some("pca.c.charge_invalid");
        }
        None
    }

    pub fn apply(self, plan: &mut PcPlan) {
        plan.home_networks = if self.home.get_untracked() { self.networks.get_untracked() } else { Vec::new() };
        plan.skip_on_battery = self.battery.get_untracked();
        plan.battery_min_pct = if plan.skip_on_battery { charge_pct(&self.min_pct.get_untracked()).unwrap_or(0) } else { 0 };
    }

    pub fn view(self) -> AnyView {
        let e = self;
        let old = e.agent.with_value(|v| !agent_follows_conditions(v));
        let set_home = Callback::new(move |on: bool| {
            e.home.set(on);
            if on {
                let now = e.now.get_value();
                e.networks.update(|n| *n = first_networks(n, &now));
            }
        });
        let add_now = move |_| {
            let now = e.now.get_value();
            e.networks.update(|n| *n = with_current(n, &now));
        };
        // nothing to add: no report of the PC's network yet, or it is listed already
        let nothing_new = move || e.now.with_value(|now| now.is_empty() || e.networks.with(|n| now.iter().all(|m| n.contains(m))));
        let rows = move || {
            let now = e.now.get_value();
            e.networks
                .get()
                .into_iter()
                .map(|m| {
                    let here = now.contains(&m);
                    let gone = m.clone();
                    let label = tf("pca.c.remove", &[("mac", &m)]);
                    view! {
                        <li class="pc-net">
                            <Icon icon=icons::NETWORK size=16 />
                            <span class="pc-net-text">
                                <span class="mono">{m.clone()}</span>
                                {here.then(|| view! { <span class="muted small">{tr("pca.c.here")}</span> })}
                            </span>
                            <button type="button" class="icon-btn sm" title=label.clone() aria-label=label
                                on:click=move |_| e.networks.update(|n| n.retain(|x| *x != gone))>
                                <Icon icon=icons::X size=16 />
                            </button>
                        </li>
                    }
                })
                .collect_view()
        };
        view! {
            <h3 class="mini-title">{tr("pca.c.title")}</h3>
            {switch("pca.c.home", Some("pca.c.home_help"), e.home.into(), set_home)}
            <Show when=move || e.home.get()>
                <div class="field">
                    <ul class="plain-list pc-nets">{rows}</ul>
                    <div>
                        <button type="button" class="btn ghost sm" disabled=nothing_new on:click=add_now>
                            <Icon icon=icons::PLUS size=14 />{tr("pca.c.add_now")}
                        </button>
                    </div>
                    <span class="field-help">{move || if e.now.with_value(Vec::is_empty) { t("pca.c.now_unknown") } else { t("pca.c.list_help") }}</span>
                </div>
            </Show>
            {switch("pca.c.battery", Some("pca.c.battery_help"), e.battery.into(), Callback::new(move |v| e.battery.set(v)))}
            <Show when=move || e.battery.get()>
                {number_field("pca.c.min_pct", Some("pca.c.min_pct_help"), e.min_pct.into(), Callback::new(move |v| e.min_pct.set(v)), 0, 100)}
            </Show>
            {move || (old && (e.home.get() || e.battery.get())).then(|| view! {
                <p class="field-help warn-text">{e.agent.with_value(|v| tf("pca.c.old_agent", &[("version", v)]))}</p>
            })}
        }
        .into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_from_the_pc() {
        let now = vec!["a8:bb:cc:00:00:01".to_string()];
        // the switch goes on: the network the PC is on now
        assert_eq!(first_networks(&[], &now), now);
        // a list already there stays
        let listed = vec!["a8:bb:cc:00:00:09".to_string()];
        assert_eq!(first_networks(&listed, &now), listed);
        // "use the network this PC is on now": added once
        let both = with_current(&listed, &now);
        assert_eq!(both, vec!["a8:bb:cc:00:00:09".to_string(), "a8:bb:cc:00:00:01".to_string()]);
        assert_eq!(with_current(&both, &now), both);
        let full: Vec<String> = (0..MAX_HOME_NETWORKS).map(|i| format!("a8:bb:cc:00:01:{i:02x}")).collect();
        assert_eq!(with_current(&full, &now).len(), MAX_HOME_NETWORKS);
    }

    #[test]
    fn charge_field() {
        assert_eq!(charge_pct(" 40 "), Some(40));
        assert_eq!(charge_pct("0"), Some(0));
        assert_eq!(charge_pct("101"), None);
        assert_eq!(charge_pct(""), None);
    }
}
