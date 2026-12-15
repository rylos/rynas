//! "Android app": where to get RyNAS Surveillance for the phone (live view, recordings, motion
//! alerts that open the clip). A button at the foot of the rail opens a dialog with a QR code of
//! the APK's fixed address on the public `android-surveillance` release and a plain link to it.
//! The link works without the NAS reaching GitHub; when rynasd could read the published metadata
//! (`GET /api/v1/devices/android-app?app=surveillance`, the same answer the app checks for its
//! own updates) the dialog also shows the version and the size.

use leptos::prelude::*;
use qrcodegen::{QrCode, QrCodeEcc};
use rynas_api_types::devices::{ANDROID_SURVEILLANCE_APK_URL, AndroidApp, AndroidRelease};

use crate::i18n::{t, tf};

/// The APK of the latest RyNAS Surveillance release (updated in place, never marked Latest).
pub const APK_URL: &str = ANDROID_SURVEILLANCE_APK_URL;
/// What rynasd last read of it.
const METADATA: &str = "/api/v1/devices/android-app?app=surveillance";

/// SVG path data of `qr`: one 1-module-high rectangle per run of dark modules, 4-module quiet zone.
fn path(qr: &QrCode) -> String {
    let n = qr.size();
    let mut d = String::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        let mut x = 0;
        while x < n {
            if qr.get_module(x, y) {
                let start = x;
                while x < n && qr.get_module(x, y) {
                    x += 1;
                }
                d.push_str(&format!("M{},{}h{}v1h-{}z", start + 4, y + 4, x - start, x - start));
            } else {
                x += 1;
            }
        }
    }
    d
}

/// The QR code of `text`, always dark on white (scanners need it, in the dark theme too).
#[component]
fn Qr(text: &'static str) -> impl IntoView {
    QrCode::encode_text(text, QrCodeEcc::Medium).ok().map(|qr| {
        let size = qr.size() + 8;
        view! {
            <svg class="sv-qr" viewBox=format!("0 0 {size} {size}") role="img" aria-label=move || t("app.qr") shape-rendering="crispEdges">
                <rect width=size height=size fill="#fff" />
                <path d=path(&qr) fill="#000" />
            </svg>
        }
    })
}

/// The rail's button and its dialog.
#[component]
pub fn AndroidAppButton() -> impl IntoView {
    let dlg = NodeRef::<leptos::html::Dialog>::new();
    // what the NAS last read of the published app, asked once when the dialog first opens
    let release = RwSignal::new(None::<AndroidRelease>);
    let asked = StoredValue::new(false);
    let open = move |_| {
        if let Some(d) = dlg.get() {
            let _ = d.show_modal();
        }
        if !asked.get_value() {
            asked.set_value(true);
            leptos::task::spawn_local(async move {
                if let Ok(AndroidApp::Available(r)) = crate::api::api_get::<AndroidApp>(METADATA).await {
                    release.set(Some(r));
                }
            });
        }
    };
    let close = move |_| {
        if let Some(d) = dlg.get() {
            d.close();
        }
    };
    view! {
        <button type="button" class="sv-rail-item sv-rail-app" on:click=open>{move || t("app.button")}</button>
        <dialog node_ref=dlg class="sv-dialog sv-app-dialog" aria-labelledby="sv-dlg-app">
            <div class="sv-dlg-head">
                <h3 class="sv-h3" id="sv-dlg-app">{move || t("app.title")}</h3>
                <button type="button" class="sv-button sv-small sv-ghost sv-dlg-close" aria-label=move || t("tl.close") on:click=close>
                    <span aria-hidden="true">"✕"</span>
                </button>
            </div>
            <div class="sv-app-box">
                <Qr text=APK_URL />
                <div class="sv-app-body">
                    <p>{move || t("app.lead")}</p>
                    {move || release.get().map(|r| view! {
                        <p class="sv-help">{tf("app.version", &[("version", &r.version), ("size", &crate::events::size_text(r.size))])}</p>
                    })}
                    <p class="sv-help">{move || t("app.scan")}</p>
                    <a class="sv-button" href=APK_URL rel="noopener noreferrer">{move || t("app.download")}</a>
                    <p class="sv-help">{move || t("app.requires")}</p>
                </div>
            </div>
        </dialog>
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_apk_address_encodes() {
        let qr = qrcodegen::QrCode::encode_text(super::APK_URL, qrcodegen::QrCodeEcc::Medium).unwrap();
        assert!(super::path(&qr).starts_with('M'));
        assert!(super::APK_URL.ends_with("/android-surveillance/rynas-surveillance-android.apk"));
    }
}
