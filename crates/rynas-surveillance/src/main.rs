//! rynas-surveillanced: the daemon of the Surveillance plugin (see the crate documentation).

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use rynas_surveillance::{activation, db, server};

#[derive(Parser)]
#[command(version, about = "Surveillance plugin daemon of rynas")]
struct Args {
    /// Where the index lives (systemd's StateDirectory).
    #[arg(long, default_value = "/var/lib/rynas-surveillance")]
    state_dir: PathBuf,
    /// Where thumbnails and export files are kept (systemd's CacheDirectory; disposable).
    #[arg(long, default_value = "/var/cache/rynas-surveillance")]
    cache_dir: PathBuf,
    /// Socket to bind when systemd passes none (a manual run).
    #[arg(long, default_value = "/run/rynas/plugins/surveillance.sock")]
    socket: PathBuf,
    /// Seconds without requests before leaving while no camera is enabled (systemd starts it
    /// again on the next request); with a camera enabled it stays.
    #[arg(long, default_value_t = 120)]
    idle_exit: u64,
    /// rynasd's access list (users, groups, administrators); another file only on a test bench.
    #[arg(long, default_value = rynas_api_types::surveillance::internal::ACCESS_FILE)]
    access_file: PathBuf,
    /// rynasd's storage file (the recordings folder); another file only on a test bench.
    #[arg(long, default_value = rynas_api_types::surveillance::internal::STORAGE_FILE)]
    storage_file: PathBuf,
    /// Test bench only: a uid besides root allowed on the internal routes (a `--dry-system`
    /// rynasd running as an ordinary user). Never set by the package's unit.
    #[arg(long, hide = true)]
    trust_uid: Option<u32>,
    /// Test bench only (with `--trust-uid`): the automatic camera restart's timers,
    /// `missing_s,every_s,verify_s,tick_s` instead of 600,21600,600,30.
    #[arg(long, hide = true)]
    test_restart_timers: Option<String>,
}

fn main() -> std::process::ExitCode {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter = Targets::new()
        .with_target("rynas_surveillance", LevelFilter::INFO)
        .with_target("rynas_surveillanced", LevelFilter::INFO)
        .with_default(LevelFilter::WARN);
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_target(false)
        .without_time()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .finish()
        .with(filter)
        .init();
    match run(Args::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// The packaged system user (packaging/surveillance/rynas-surveillance.sysusers).
const SYSTEM_USER: &str = "rynas-surveillance";

/// Whether `--trust-uid` may be honoured by a process running as `uid`: it is a test-bench
/// switch (an ordinary user's `--dry-system` rynasd), so never as root nor as the packaged
/// user (`system_uid`), where it would open the credential routes to another uid.
fn check_trust_uid(uid: u32, system_uid: Option<u32>) -> Result<(), String> {
    if uid == 0 {
        return Err("--trust-uid is for the test bench only: refused when running as root".into());
    }
    if system_uid == Some(uid) {
        return Err(format!("--trust-uid is for the test bench only: refused when running as the {SYSTEM_USER} system user"));
    }
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    if args.trust_uid.is_some() {
        let system_uid = nix::unistd::User::from_name(SYSTEM_USER).ok().flatten().map(|u| u.uid.as_raw());
        check_trust_uid(nix::unistd::getuid().as_raw(), system_uid)?;
        check_trust_uid(nix::unistd::geteuid().as_raw(), system_uid)?;
    }
    if let Some(spec) = &args.test_restart_timers {
        if args.trust_uid.is_none() {
            return Err("--test-restart-timers is for the test bench only: it needs --trust-uid".into());
        }
        let t = rynas_surveillance::restart::set_test_timers(spec)?;
        tracing::warn!("test bench: camera restart timers {t:?}");
    }
    let listener = match activation::from_systemd()? {
        Some(l) => l,
        None => activation::bind(&args.socket)?,
    };
    // the cache holds nothing yet (V0); thumbnails and exports come with V2/V4
    let _ = &args.cache_dir;
    let conn = db::open(&args.state_dir.join(db::FILE))?;
    let (cameras, enabled) = db::camera_counts(&conn)?;
    let ctx = server::Ctx::new(conn, env!("CARGO_PKG_VERSION"))?;
    ctx.activity.set_enabled(enabled);
    let conn = ctx.db.clone();
    // I/O only on the runtime: two workers (RTSP sessions and live viewers from V2/V3); disk
    // and SQLite work goes to blocking threads, few of them (the unit's TasksMax)
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = server::PeerChecked {
            listener: tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?,
            allowed: server::allowed_uids(),
        };
        // V1: rynasd's access list, then the cameras and their event sources (credentials
        // arrive with rynasd's first delivery; until then the cameras show "no credentials")
        ctx.access.set_path(args.access_file.clone());
        if let Some(uid) = args.trust_uid {
            rynas_surveillance::api::internal::trust_uid(uid);
        }
        if let Err(e) = ctx.access.reload_default() {
            tracing::warn!("access list: {e}");
        }
        // V2: the recordings folder, then crash recovery (files left open by a crash are cut
        // to their last complete fragment) before any recorder starts
        ctx.pipeline.storage.set_path(args.storage_file.clone());
        if let Err(e) = ctx.pipeline.storage.reload() {
            tracing::warn!("recordings folder: {e}");
        }
        let recorder = ctx.pipeline.recorder.clone();
        match tokio::task::spawn_blocking(move || recorder.recover()).await.map_err(|e| e.to_string())? {
            Ok(r) if r != rynas_surveillance::record::RecoveryReport::default() => tracing::info!("recordings recovered: {r:?}"),
            Ok(_) => {}
            Err(e) => tracing::error!("recordings recovery: {e}"),
        }
        // V5: alerts (snapshots in the state folder, on the system volume) get every event
        // from the cameras' start on (events before `attach` are ignored), then MQTT, which
        // follows the alerts
        ctx.alerts.set_dir(args.state_dir.join("alerts"));
        ctx.pipeline.set_alerts(ctx.alerts.clone());
        rynas_surveillance::camera::init(&ctx)?;
        // the daily cleanup (the recovery above was the start's): keep days and quotas of
        // every camera, stopped, offline and removed ones too; index reads only when nothing
        // expires
        {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(rynas_surveillance::record::CLEANUP_EVERY).await;
                    let rec = ctx.pipeline.recorder.clone();
                    let _ = tokio::task::spawn_blocking(move || rec.cleanup()).await;
                    rynas_surveillance::camera::refresh_removed(&ctx).await;
                }
            });
        }
        ctx.alerts.attach(&ctx);
        ctx.mqtt.attach(&ctx);
        tracing::info!("rynas-surveillanced {} serving ({cameras} cameras, {enabled} enabled)", env!("CARGO_PKG_VERSION"));
        server::serve(listener, ctx, Duration::from_secs(args.idle_exit.max(1))).await.map_err(|e| e.to_string())
    })?;
    if let Ok(c) = conn.lock() {
        db::tidy(&c);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_uid_only_on_a_bench() {
        assert!(check_trust_uid(1000, Some(990)).is_ok());
        assert!(check_trust_uid(1000, None).is_ok());
        let root = check_trust_uid(0, Some(990)).unwrap_err();
        assert!(root.contains("root"), "{root}");
        let system = check_trust_uid(990, Some(990)).unwrap_err();
        assert!(system.contains(SYSTEM_USER), "{system}");
    }
}
