//! The QNAP module of the web interface (D-MODULE): the Hardware › QNAP tab, shown only where
//! the module's API answers (an identified machine, `docs/plugins/qnap.md`).

pub mod i18n;
mod page;

use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::i18n::t;
use crate::live::use_live;

pub use page::panel;

/// Label key of the Hardware tab.
pub const TAB: &str = "qnap.tab";

/// The module is present: the live provider is the module's, or its status answers. Probed once
/// per visit, only when the provider does not already tell (another provider, or the hardware
/// read failed). `None` while it is not known yet, so a deep link to the tab waits for the
/// answer instead of falling back to the overview.
pub fn present() -> Memo<Option<bool>> {
    let live = use_live();
    let hw = live.hardware;
    let hw_err = live.hardware_err;
    let probed = RwSignal::new(None::<bool>);
    let asked = StoredValue::new(false);
    Effect::new(move || {
        let provider = hw.with(|h| h.as_ref().map(|h| h.provider.clone()));
        let ask = match provider {
            Some(p) => p.as_deref() != Some("qnap"),
            None => hw_err.with(Option::is_some),
        };
        if !ask || asked.get_value() {
            return;
        }
        asked.set_value(true);
        spawn_local(async move {
            let ok = crate::api::get_text("/api/v1/modules/qnap/status").await.is_ok();
            let _ = probed.try_set(Some(ok));
        });
    });
    Memo::new(move |_| {
        if hw.with(|h| h.as_ref().is_some_and(|h| h.provider.as_deref() == Some("qnap"))) {
            return Some(true);
        }
        probed.get()
    })
}

/// The module's hardware provider (`HardwareStatus.provider`).
pub fn provider_label(id: &str) -> Option<&'static str> {
    (id == "qnap").then(|| t("qnap.provider"))
}

/// The module's notification sources.
pub fn source_label(source: &str) -> Option<&'static str> {
    source.starts_with("qnap:").then(|| t("nt.src.qnap"))
}
