//! rynas web interface: Leptos CSR shell, built with trunk (see `Trunk.toml`).

mod about;
mod alerts;
mod android_app;
mod api;
mod auth;
mod chart;
mod chassis;
mod config;
#[cfg(feature = "demo")]
mod demo;
mod docker;
#[cfg(test)]
mod files_check;
mod form;
mod i18n;
#[cfg(test)]
mod i18n_check;
mod icons;
mod json;
mod layout;
mod live;
mod markdown;
mod modules;
mod new_version;
mod news;
mod notify;
mod pages;
mod palette;
mod places;
mod power;
mod prefs;
mod qr;
mod removable;
mod reorder;
mod schedule;
mod schema_form;
mod sections;
mod shell;
mod sidebar;
mod sshfp;
#[cfg(test)]
mod source_check;
#[cfg(test)]
mod style_check;
mod tasks;
mod toast;
mod ui;
mod week_grid;

fn main() {
    console_error_panic_hook::set_once();
    i18n::init();
    api::init();
    config::init();
    docker::init();
    sections::init();
    toast::init();
    // in Italian the boot screen waits for the Italian texts (briefly, see `i18n::when_ready`)
    i18n::when_ready(mount);
}

fn mount() {
    leptos::mount::mount_to_body(shell::App);
    // the static boot screen in index.html stays until the first real paint
    if let Some(boot) = leptos::prelude::document().get_element_by_id("boot") {
        boot.remove();
    }
}
