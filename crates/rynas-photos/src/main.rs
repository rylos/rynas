//! rynas-photosd: the daemon of the Photos plugin (see the crate documentation).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use rynas_photos::{activation, db, server, work};

#[derive(Parser)]
#[command(version, about = "Photos plugin daemon of rynas")]
struct Args {
    /// Where the index lives (systemd's StateDirectory).
    #[arg(long, default_value = "/var/lib/rynas-photos")]
    state_dir: PathBuf,
    /// Where thumbnails and previews are kept (systemd's CacheDirectory; disposable).
    #[arg(long, default_value = "/var/cache/rynas-photos")]
    cache_dir: PathBuf,
    /// Socket to bind when systemd passes none (a manual run).
    #[arg(long, default_value = "/run/rynas/plugins/photos.sock")]
    socket: PathBuf,
    /// Seconds without requests or index work before leaving (systemd starts it again on
    /// the next request).
    #[arg(long, default_value_t = 120)]
    idle_exit: u64,
    /// The libraries rynasd decides (read at start and on `POST internal/sync`).
    #[arg(long, default_value = rynas_api_types::photos::internal::LIBRARIES_FILE)]
    libraries_file: PathBuf,
    /// The places for offline reverse geocoding (GeoNames' cities500, `tools/geo`).
    #[arg(long, default_value = rynas_photos::geo::DEFAULT_FILE)]
    places_file: PathBuf,
    /// Video copies on the GPU (VAAPI) when it works (`on`), or always on the processor (`off`).
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    video_hardware: String,
    /// Where rynasd keeps the offline map.
    #[arg(long, default_value = rynas_api_types::photos::map::DIR)]
    map_dir: String,
    /// Where rynasd keeps the face models.
    #[arg(long, default_value = rynas_api_types::photos::faces::DIR)]
    faces_dir: String,
}

fn main() -> std::process::ExitCode {
    // the plugin's own lines from INFO; libraries only from WARN (the metadata reader logs
    // every tag it walks at INFO: a line per tag per photo), and the metadata reader only from
    // ERROR: it warns about ordinary files (a photo without GPS, a video's container brand)
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter = Targets::new()
        .with_target("rynas_photos", LevelFilter::INFO)
        .with_target("rynas_photosd", LevelFilter::INFO)
        .with_target("nom_exif", LevelFilter::ERROR)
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
    let index = args.state_dir.join("index.db");
    rynas_photos::geo::set_file(args.places_file.clone());
    rynas_photos::video::set_hardware(args.video_hardware == "on");
    let _ = rynas_photos::server::MAP_DIR.set(args.map_dir.clone());
    let _ = rynas_photos::people::DIR.set(args.faces_dir.clone());
    db::warm(&index);
    let conn = Arc::new(std::sync::Mutex::new(db::open(&index)?));
    let activity: Arc<server::Activity> = Arc::default();
    // the index work: its own threads, never the async runtime's
    let work = work::start(index.clone(), args.libraries_file, args.cache_dir.clone(), activity.clone())?;
    let ctx = server::Ctx {
        db: conn.clone(),
        version: env!("CARGO_PKG_VERSION"),
        activity,
        work,
        cache: Arc::new(args.cache_dir),
    };
    // one thread is plenty for the API
    let rt = tokio::runtime::Builder::new_current_thread()
        // few blocking threads: requests wait on the index lock anyway, and the unit's
        // TasksMax must leave room for the decoders' own threads
        .max_blocking_threads(8)
        .enable_all()
        .build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = server::PeerChecked {
            listener: tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?,
            allowed: server::allowed_uids(),
        };
        tracing::info!("rynas-photosd {} serving", env!("CARGO_PKG_VERSION"));
        server::serve(listener, ctx, Duration::from_secs(args.idle_exit.max(1))).await.map_err(|e| e.to_string())
    })?;
    if let Ok(c) = conn.lock() {
        db::tidy(&c, &index);
    }
    Ok(())
}
