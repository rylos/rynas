//! "Android app": where to get the phone apps (`docs/phase2/mobile-devices.md` §6), the
//! management app and, for a user with Photos or Surveillance, RyNAS Photos and RyNAS
//! Surveillance. One box per app, used on the
//! Devices page, in "Pair a device" (management only), in a dialog from the user menu and in
//! the same dialog opened from Photos (RyNAS Photos only): a QR code
//! of the APK's fixed address, a plain link to it (works when the NAS cannot read the
//! metadata), and, when it could, the version, the size and the signing certificate; when it
//! could not, a line saying whether GitHub was out of reach or the published file was refused.

use leptos::prelude::*;
use rynas_api_types::devices::{ANDROID_APK_URL, ANDROID_PHOTOS_APK_URL, ANDROID_SURVEILLANCE_APK_URL, AndroidApp};

use crate::i18n::{self, t, tf, tr};
use crate::icons::{self, Icon};
use crate::qr::QrSvg;
use crate::ui::{Modal, Remote, WidgetHead, close_foot};

const URL: &str = "/api/v1/devices/android-app";
const PHOTOS_URL: &str = "/api/v1/devices/android-app?app=photos";
const SURVEILLANCE_URL: &str = "/api/v1/devices/android-app?app=surveillance";

/// A SHA-256 in hex as Android prints certificate fingerprints: `AB:CD:…`.
fn fingerprint(hex: &str) -> String {
    hex.as_bytes()
        .chunks(2)
        .map(|p| String::from_utf8_lossy(p).to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join(":")
}

/// Which app's QR code is shown, shared by the boxes of one page or dialog: one code at a
/// time, so the phone's camera never picks the wrong one.
#[derive(Clone, Copy)]
struct ShownQr(RwSignal<Option<&'static str>>);

/// Shares one [`ShownQr`] among the boxes below, none shown (or `first` shown).
fn provide_shown(first: Option<&'static str>) {
    provide_context(ShownQr(RwSignal::new(first)));
}

/// What the NAS knows of the published app, the download link and, on request, its QR code
/// (large, one at a time among the boxes sharing a [`ShownQr`]).
#[component]
pub fn AndroidAppBox(
    /// The RyNAS Photos app instead of the management app.
    #[prop(optional)]
    photos: bool,
    /// The RyNAS Surveillance app instead of the management app.
    #[prop(optional)]
    surveillance: bool,
) -> impl IntoView {
    let (url, apk, qr_label) = if surveillance {
        (SURVEILLANCE_URL, ANDROID_SURVEILLANCE_APK_URL, "dev.surveillance_app_qr")
    } else if photos {
        (PHOTOS_URL, ANDROID_PHOTOS_APK_URL, "dev.photos_app_qr")
    } else {
        (URL, ANDROID_APK_URL, "dev.app_qr")
    };
    let shown = use_context::<ShownQr>().unwrap_or_else(|| ShownQr(RwSignal::new(None))).0;
    let open = move || shown.get() == Some(apk);
    let app = Remote::<AndroidApp>::new(url);
    let release = move || match app.data.get() {
        Some(AndroidApp::Available(r)) => Some(r),
        _ => None,
    };
    view! {
        <div class="apk">
            <div class="apk-body">
                {move || release().map(|r| view! {
                    <p class="muted small tnum">{tf("about.version", &[("version", &r.version)])}" · "{i18n::bytes_si(r.size)}</p>
                })}
                {move || {
                    let key = match app.data.get() {
                        Some(AndroidApp::Unavailable) => "dev.app_unreachable",
                        Some(AndroidApp::Invalid) => "dev.app_invalid",
                        _ => return None,
                    };
                    Some(view! { <p class="muted small">{tr(key)}</p> })
                }}
                <div class="apk-actions">
                    <button type="button" class=move || if open() { "btn" } else { "btn primary" } aria-expanded=move || open().to_string()
                        on:click=move |_| shown.update(|s| *s = if *s == Some(apk) { None } else { Some(apk) })>
                        <Icon icon=icons::QR_CODE size=16 />
                        <span class="btn-label">{move || tr(if open() { "dev.app_qr_hide" } else { "dev.app_qr_show" })}</span>
                    </button>
                    <a class="btn ghost" href=apk rel="noopener noreferrer">
                        <Icon icon=icons::DOWNLOAD size=16 /><span class="btn-label">{tr("dev.app_download")}</span>
                    </a>
                </div>
                <Show when=open>
                    <div class="apk-qr">
                        <QrSvg text=apk label=qr_label />
                        <strong>{tr("dev.app_scan")}</strong>
                    </div>
                </Show>
                {move || release().map(|r| view! {
                    <details class="fold sub">
                        <summary><Icon icon=icons::CHEVRON_RIGHT size=14 />{tr("dev.app_signer")}</summary>
                        <code class="mono small apk-fp">{fingerprint(&r.signer_sha256)}</code>
                    </details>
                })}
            </div>
        </div>
    }
}

/// The boxes as cards of the Devices page (RyNAS Photos only for a user with Photos, RyNAS
/// Surveillance only for a user with Surveillance).
#[component]
pub fn AndroidAppCard() -> impl IntoView {
    provide_shown(None);
    view! {
        <section class="card widget" style="--i:0">
            <WidgetHead icon=icons::SMARTPHONE title="dev.app" />
            <AndroidAppBox />
        </section>
        <Show when=photos_on>
            <section class="card widget" style="--i:0">
                <WidgetHead icon=icons::IMAGES title="dev.photos_app" />
                <AndroidAppBox photos=true />
            </section>
        </Show>
        <Show when=surveillance_on>
            <section class="card widget" style="--i:0">
                <WidgetHead icon=icons::CCTV title="dev.surveillance_app" />
                <AndroidAppBox surveillance=true />
            </section>
        </Show>
    }
}

/// The boxes in a dialog: from the user menu every app the user can use (RyNAS Photos only
/// with Photos, RyNAS Surveillance only with Surveillance), from Photos only RyNAS Photos.
#[component]
pub fn AndroidAppDialog(
    on_close: Callback<()>,
    /// Only the RyNAS Photos app (asked from Photos).
    #[prop(optional)]
    photos_only: bool,
) -> impl IntoView {
    // a single app shows its code at once; several wait for the one asked
    provide_shown(photos_only.then_some(ANDROID_PHOTOS_APK_URL));
    let both = move || !photos_only && photos_on();
    let cams = move || !photos_only && surveillance_on();
    let several = move || both() || cams();
    view! {
        <Modal title=Signal::derive(move || t(if photos_only { "dev.photos_app" } else { "dev.app" }).to_string()) on_close=on_close foot=move || close_foot(on_close)>
            {if photos_only {
                view! { <AndroidAppBox photos=true /> }.into_any()
            } else {
                view! {
                    <Show when=several><h3 class="apk-head">{tr("dev.manage_app")}</h3></Show>
                    <AndroidAppBox />
                    <Show when=both>
                        <h3 class="apk-head">{tr("dev.photos_app")}</h3>
                        <AndroidAppBox photos=true />
                    </Show>
                    <Show when=cams>
                        <h3 class="apk-head">{tr("dev.surveillance_app")}</h3>
                        <AndroidAppBox surveillance=true />
                    </Show>
                }
                .into_any()
            }}
        </Modal>
    }
}

/// Whether this user has Photos (the plugin is installed and open to them).
fn photos_on() -> bool {
    crate::sections::has(rynas_api_types::sections::PHOTOS).unwrap_or(false)
}

/// Whether this user has Surveillance (the plugin is installed and open to them).
fn surveillance_on() -> bool {
    crate::sections::has(rynas_api_types::sections::SURVEILLANCE).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fingerprints_are_colon_separated_pairs() {
        assert_eq!(super::fingerprint("0a1bff"), "0A:1B:FF");
        assert_eq!(super::fingerprint(""), "");
    }
}
