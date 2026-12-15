//! Keyboard shortcuts of the Timeline screen (V4, `01-architecture.md` §9.1.3), only when the
//! focus is not in a text field and no dialog is open, the `?` sheet, and the dialog frame the
//! screen's dialogs share.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::i18n::t;
use crate::timeline::{Dialog, Tl, go_live};

/// What a key does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Play,
    Slower,
    Faster,
    /// Seconds back or forward.
    Skip(i32),
    Frame(i32),
    /// Next (1) or previous (-1) event; `true`: unreviewed only.
    Event(i32, bool),
    Day(i32),
    First,
    Last,
    ZoomIn,
    ZoomOut,
    Fit,
    Lane(usize),
    Grid,
    In,
    Out,
    Export,
    Review,
    ReviewAll,
    Mute,
    Full,
    Live,
    Escape,
    Sheet,
}

/// The action of `key` (`KeyboardEvent.key`) with or without Shift.
pub fn action(key: &str, shift: bool) -> Option<Act> {
    Some(match key {
        " " | "k" | "K" => Act::Play,
        "j" | "J" => Act::Slower,
        "l" | "L" => Act::Faster,
        "ArrowLeft" => Act::Skip(if shift { -60 } else { -10 }),
        "ArrowRight" => Act::Skip(if shift { 60 } else { 10 }),
        "," => Act::Frame(-1),
        "." => Act::Frame(1),
        "n" | "]" => Act::Event(1, false),
        "N" => Act::Event(1, true),
        "p" | "[" => Act::Event(-1, false),
        "P" => Act::Event(-1, true),
        "PageUp" => Act::Day(-1),
        "PageDown" => Act::Day(1),
        "Home" => Act::First,
        "End" => Act::Last,
        "+" | "=" => Act::ZoomIn,
        "-" | "_" => Act::ZoomOut,
        "0" => Act::Fit,
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => Act::Lane(key.parse::<usize>().ok()? - 1),
        "g" | "G" => Act::Grid,
        "i" | "I" => Act::In,
        "o" | "O" => Act::Out,
        "e" | "E" => Act::Export,
        "r" => Act::Review,
        "R" => Act::ReviewAll,
        "m" | "M" => Act::Mute,
        "f" | "F" => Act::Full,
        "v" | "V" => Act::Live,
        "Escape" => Act::Escape,
        "?" => Act::Sheet,
        _ => return None,
    })
}

/// A key typed into a field (or an editable element) is the field's own.
pub fn typing(e: &web_sys::KeyboardEvent) -> bool {
    e.target().and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok()).is_some_and(|el| {
        matches!(el.tag_name().as_str(), "INPUT" | "SELECT" | "TEXTAREA") || el.is_content_editable()
    })
}

/// `I`: the range starts at the playhead.
pub fn mark_in(tl: Tl) {
    let Some(t) = tl.playhead.get_untracked() else { return };
    tl.sel.update(|(a, b)| {
        *a = Some(t);
        if b.is_some_and(|b| b <= t) {
            *b = None;
        }
    });
}

/// `O`: the range ends at the playhead (starting a minute before when it had no start).
pub fn mark_out(tl: Tl) {
    let Some(t) = tl.playhead.get_untracked() else { return };
    tl.sel.update(|(a, b)| {
        if a.is_none_or(|a| a >= t) {
            *a = Some(t.saturating_sub(60_000));
        }
        *b = Some(t);
    });
}

/// The screen's key handler.
pub fn key(tl: Tl, e: &web_sys::KeyboardEvent) {
    if typing(e) || e.ctrl_key() || e.meta_key() || e.alt_key() || e.default_prevented() {
        return;
    }
    if tl.dialog.get_untracked() != Dialog::None {
        return;
    }
    let Some(a) = action(&e.key(), e.shift_key()) else { return };
    // Space on a focused button is that button's click
    if a == Act::Play
        && e.key() == " "
        && e.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).is_some_and(|el| matches!(el.tag_name().as_str(), "BUTTON" | "A" | "SUMMARY"))
    {
        return;
    }
    e.prevent_default();
    match a {
        Act::Play => tl.toggle_play(),
        Act::Slower => tl.speed_step(-1),
        Act::Faster => tl.speed_step(1),
        Act::Skip(s) => tl.skip(i64::from(s) * 1000),
        Act::Frame(d) => tl.step_frame(d),
        Act::Event(d, unreviewed) => tl.next_event(d, unreviewed),
        Act::Day(d) => tl.shift_day(i64::from(d)),
        Act::First => {
            if let Some(t0) = tl.first_footage() {
                tl.seek(t0, None);
            }
        }
        Act::Last => {
            if let Some(t0) = tl.last_footage() {
                tl.seek(t0, None);
            }
        }
        Act::ZoomIn => tl.zoom_by(1),
        Act::ZoomOut => tl.zoom_by(-1),
        Act::Fit => {
            tl.zoom.set(0);
            tl.center.set(None);
        }
        Act::Lane(i) => tl.lane_main(i),
        Act::Grid => tl.toggle_grid(),
        Act::In => mark_in(tl),
        Act::Out => mark_out(tl),
        Act::Export => {
            if tl.action_range().is_some() {
                tl.dialog.set(Dialog::Export);
            }
        }
        Act::Review => {
            let id = tl.selected.get_untracked().or_else(|| tl.playing_clip().map(|c| c.id));
            if let Some(id) = id {
                tl.review(vec![id]);
            }
        }
        Act::ReviewAll => tl.review_all(),
        Act::Mute => tl.show_toast(t("tl.no_audio").to_string()),
        Act::Full => {
            if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.query_selector(".sv-tl-player").ok().flatten()) {
                crate::playback::toggle_fullscreen(&el);
            }
        }
        Act::Live => go_live(tl),
        Act::Escape => {
            tl.sel.set((None, None));
            tl.selected.set(None);
            // leaves full screen too (browsers do it themselves, a headless one does not)
            if crate::playback::fullscreen()
                && let Some(b) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.body())
            {
                crate::playback::toggle_fullscreen(&b);
            }
        }
        Act::Sheet => tl.dialog.set(Dialog::Keys),
    }
}

/// A modal dialog of the screen, open while `tl.dialog` is `kind`.
#[component]
pub fn Modal(tl: Tl, kind: Dialog, title: &'static str, class: &'static str, children: Children) -> impl IntoView {
    let dlg = NodeRef::<leptos::html::Dialog>::new();
    Effect::new(move |_| {
        let open = tl.dialog.get() == kind;
        if let Some(d) = dlg.get() {
            if open && !d.open() {
                let _ = d.show_modal();
            } else if !open && d.open() {
                d.close();
            }
        }
    });
    let id = format!("sv-dlg-{class}");
    let labelled = id.clone();
    view! {
        <dialog
            node_ref=dlg
            class=format!("sv-dialog sv-tl-dialog {class}")
            aria-labelledby=labelled
            on:close=move |_| {
                if tl.dialog.get_untracked() == kind {
                    tl.dialog.set(Dialog::None);
                }
            }
        >
            <div class="sv-dlg-head">
                <h3 class="sv-h3" id=id>{move || t(title)}</h3>
                <button type="button" class="sv-button sv-small sv-ghost sv-dlg-close" aria-label=move || t("tl.close") on:click=move |_| tl.dialog.set(Dialog::None)>
                    <span aria-hidden="true">"✕"</span>
                </button>
            </div>
            {children()}
        </dialog>
    }
}

/// The rows of the sheet: keys, what they do.
const SHEET: [(&str, &str); 19] = [
    ("Space · K", "tl.keys.play"),
    ("J · L", "tl.keys.speed"),
    ("← · →", "tl.keys.skip10"),
    ("Shift + ← · →", "tl.keys.skip60"),
    (", · .", "tl.keys.frame"),
    ("N · P · ] · [", "tl.keys.event"),
    ("Shift + N · P", "tl.keys.unreviewed"),
    ("PageUp · PageDown", "tl.keys.day"),
    ("Home · End", "tl.keys.ends"),
    ("+ · − · 0", "tl.keys.zoom"),
    ("1 … 9", "tl.keys.lane"),
    ("G", "tl.keys.grid"),
    ("I · O · E", "tl.keys.range"),
    ("R · Shift + R", "tl.keys.review"),
    ("M", "tl.keys.mute"),
    ("F", "tl.keys.full"),
    ("V", "tl.keys.live"),
    ("Esc", "tl.keys.esc"),
    ("?", "tl.keys.sheet"),
];

/// The `?` sheet.
#[component]
pub fn KeysDialog(tl: Tl) -> impl IntoView {
    view! {
        <Modal tl=tl kind=Dialog::Keys title="tl.keys.title" class="sv-keys">
            <p class="sv-help">{move || t("tl.keys.lead")}</p>
            <dl class="sv-keys-list">
                {SHEET
                    .iter()
                    .map(|&(k, what)| view! {
                        <div class="sv-keys-row">
                            <dt><kbd>{k}</kbd></dt>
                            <dd>{move || t(what)}</dd>
                        </div>
                    })
                    .collect_view()}
            </dl>
        </Modal>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_of_the_table() {
        assert_eq!(action(" ", false), Some(Act::Play));
        assert_eq!(action("K", true), Some(Act::Play));
        assert_eq!(action("ArrowLeft", true), Some(Act::Skip(-60)));
        assert_eq!(action("ArrowRight", false), Some(Act::Skip(10)));
        assert_eq!(action("N", true), Some(Act::Event(1, true)));
        assert_eq!(action("[", false), Some(Act::Event(-1, false)));
        assert_eq!(action("3", false), Some(Act::Lane(2)));
        assert_eq!(action("R", true), Some(Act::ReviewAll));
        assert_eq!(action("r", false), Some(Act::Review));
        assert_eq!(action("PageDown", false), Some(Act::Day(1)));
        assert_eq!(action("?", true), Some(Act::Sheet));
        assert_eq!(action("x", false), None);
        assert_eq!(action("Tab", false), None);
    }
}
