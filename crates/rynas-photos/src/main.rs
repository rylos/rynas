//! rynas-photosd: the daemon of the Photos plugin (see the crate documentation).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use rynas_photos::{activation, db, server};

#[derive(Parser)]
#[command(version, about = "Photos plugin daemon of rynas")]
struct Args {
    /// Where the index lives (systemd's StateDirectory).
    #[arg(long, default_value = "/var/lib/rynas-photos")]
    state_dir: PathBuf,
    /// Socket to bind when systemd passes none (a manual run).
    #[arg(long, default_value = "/run/rynas/plugins/photos.sock")]
    socket: PathBuf,
    /// Seconds without requests before leaving (systemd starts it again on the next one).
    #[arg(long, default_value_t = 120)]
    idle_exit: u64,
}

fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt().with_target(false).without_time().init();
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
    let conn = db::open(&args.state_dir.join("index.db"))?;
    let ctx = server::Ctx {
        db: Arc::new(std::sync::Mutex::new(conn)),
        version: env!("CARGO_PKG_VERSION"),
        activity: Arc::default(),
    };
    // one thread is plenty for the API; the index work gets its own pools in later milestones
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = server::PeerChecked {
            listener: tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?,
            allowed: server::allowed_uids(),
        };
        tracing::info!("rynas-photosd {} serving", env!("CARGO_PKG_VERSION"));
        server::serve(listener, ctx, Duration::from_secs(args.idle_exit.max(1))).await.map_err(|e| e.to_string())
    })
}
