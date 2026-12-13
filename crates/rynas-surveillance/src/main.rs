//! rynas-surveillanced: the daemon of the Surveillance plugin (see the crate documentation).

use std::path::PathBuf;
use std::sync::Arc;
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

fn run(args: Args) -> Result<(), String> {
    let listener = match activation::from_systemd()? {
        Some(l) => l,
        None => activation::bind(&args.socket)?,
    };
    // the cache holds nothing yet (V0); thumbnails and exports come with V2/V4
    let _ = &args.cache_dir;
    let conn = db::open(&args.state_dir.join(db::FILE))?;
    let (cameras, enabled) = db::camera_counts(&conn)?;
    let conn = Arc::new(std::sync::Mutex::new(conn));
    let activity: Arc<server::Activity> = Arc::default();
    activity.set_enabled(enabled);
    let ctx = server::Ctx { db: conn.clone(), version: env!("CARGO_PKG_VERSION"), activity };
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
        tracing::info!("rynas-surveillanced {} serving ({cameras} cameras, {enabled} enabled)", env!("CARGO_PKG_VERSION"));
        server::serve(listener, ctx, Duration::from_secs(args.idle_exit.max(1))).await.map_err(|e| e.to_string())
    })?;
    if let Ok(c) = conn.lock() {
        db::tidy(&c);
    }
    Ok(())
}
