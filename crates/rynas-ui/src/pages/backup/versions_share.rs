//! The read-only SMB share of the backup versions (docs/backup/plan.md "Browsing backups (File
//! and SMB)"): a section of the defaults drawer (`GET`/`PUT …/versions-share`, applied with
//! key `backup` together with the defaults). Off by default; administrators only; hidden
//! behind its reason when this system has no FUSE or no Samba.

use leptos::prelude::*;
use rynas_api_types::ADMIN_GROUP;
use rynas_api_types::backup::{VERSIONS_SHARE_NAME, VersionsShare, VersionsShareView};

use crate::api;
use crate::form::{In, switch, text_field};
use crate::i18n::{t, tr};
use crate::icons;
use crate::ui::{self, Remote, Tone};

pub const URL: &str = "/api/v1/backup/restic/versions-share";

/// The section's fields, filled once the settings arrive.
#[derive(Clone, Copy)]
pub struct VersionsShareForm {
    remote: Remote<VersionsShareView>,
    enabled: RwSignal<bool>,
    name: RwSignal<String>,
    access: RwSignal<Vec<String>>,
    ready: RwSignal<bool>,
}

impl VersionsShareForm {
    pub fn new() -> Self {
        let f = VersionsShareForm {
            remote: Remote::new(URL),
            enabled: RwSignal::new(false),
            name: RwSignal::new(String::new()),
            access: RwSignal::new(Vec::new()),
            ready: RwSignal::new(false),
        };
        Effect::new(move |_| {
            if let Some(v) = f.remote.data.get()
                && !f.ready.get_untracked()
            {
                f.enabled.set(v.settings.enabled);
                // the default name in the interface's language, until one is given
                let name = if v.settings.name == VERSIONS_SHARE_NAME { t("bk.vs.default_name").to_string() } else { v.settings.name.clone() };
                f.name.set(name);
                f.access.set(v.settings.access.clone());
                f.ready.set(true);
            }
        });
        f
    }

    /// The settings to save, when they were read and differ from what is set. While the
    /// share stays off nothing is saved (its fields are hidden): the name offered in the
    /// interface's language becomes the share's name when it is turned on.
    pub fn changed(&self) -> Option<VersionsShare> {
        let v = self.remote.data.get_untracked()?;
        let enabled = self.enabled.get_untracked();
        if !enabled && !v.settings.enabled {
            return None;
        }
        let name = self.name.get_untracked().trim().to_string();
        let s = VersionsShare { enabled, name: if name.is_empty() { VERSIONS_SHARE_NAME.to_string() } else { name }, access: self.access.get_untracked() };
        (s != v.settings).then_some(s)
    }

    /// Saves the share's settings (staged; the drawer applies them with the defaults).
    pub async fn save(&self) -> Result<(), String> {
        match self.changed() {
            Some(s) => api::put::<_, VersionsShare>(URL, &s).await.map(|_| ()).map_err(|e| e.text()),
            None => Ok(()),
        }
    }

    pub fn view(self) -> AnyView {
        let f = self;
        view! {
            <h3 class="form-section">{tr("bk.vs.title")}</h3>
            <p class="field-help">{tr("bk.vs.help")}</p>
            {move || match f.remote.data.get() {
                None => view! { <crate::ui::Skeleton lines=2 /> }.into_any(),
                Some(v) if !v.available => ui::note(
                    Tone::Info,
                    icons::INFO,
                    view! { <span>{tr("bk.vs.unavailable")}" "{v.reason.clone().unwrap_or_default()}</span> }.into_any(),
                ),
                Some(v) => {
                    let admins = v.administrators.clone();
                    let group = format!("@{ADMIN_GROUP}");
                    let mut choices = vec![group];
                    choices.extend(admins);
                    let boxes = choices
                        .into_iter()
                        .map(|c| {
                            let label = if c.starts_with('@') { t("bk.vs.admin_group").to_string() } else { c.clone() };
                            let (c1, c2) = (c.clone(), c.clone());
                            view! {
                                <label class="check">
                                    <input type="checkbox" prop:checked=move || f.access.with(|a| a.contains(&c1))
                                        on:change=move |ev| {
                                            let on = event_target_checked(&ev);
                                            f.access.update(|a| { a.retain(|x| *x != c2); if on { a.push(c2.clone()); a.sort(); } });
                                        } />
                                    {label}
                                </label>
                            }
                        })
                        .collect_view();
                    view! {
                        {switch("bk.vs.enabled", Some("bk.vs.enabled_help"), f.enabled.into(), Callback::new(move |on| f.enabled.set(on)))}
                        <div hidden=move || !f.enabled.get()>
                            {text_field("bk.vs.name", f.name.into(), Callback::new(move |s| f.name.set(s)), Signal::derive(|| None), In { maxlength: 80, help: Some("bk.vs.name_help"), ..In::default() })}
                            <div class="field">
                                <span class="field-label">{tr("bk.vs.access")}</span>
                                <div class="check-grid">{boxes}</div>
                                <span class="field-help">{tr("bk.vs.access_help")}</span>
                            </div>
                            {move || v.mounted.then(|| view! { <p class="field-help">{tr("bk.vs.mounted")}</p> })}
                        </div>
                    }
                    .into_any()
                }
            }}
        }
        .into_any()
    }
}
