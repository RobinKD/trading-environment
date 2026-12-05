//! `trading-environment` binary.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context as _};
use clap::Parser;
use tenv_app::connection::{self, ConnectionSetup};
use tenv_app::storage::open_store;
use tenv_app::{Args, TradingApp};
use tenv_core::{spawn_backend, BackendHandle, WakeFn, DEFAULT_EVENT_CAPACITY};
use tenv_ib::{MaskingWriter, TwsBackend};
use tenv_mock::{MockBackend, MockConfig};
use tracing_subscriber::filter::{EnvFilter, LevelFilter, Targets};
use tracing_subscriber::prelude::*;

/// The market-data backend chosen on the command line.
enum Backend {
    Mock(MockBackend),
    Tws(TwsBackend),
}

impl Backend {
    fn spawn(self, wake: WakeFn) -> anyhow::Result<BackendHandle> {
        Ok(match self {
            Backend::Mock(b) => spawn_backend(b, wake, DEFAULT_EVENT_CAPACITY)?,
            Backend::Tws(b) => spawn_backend(b, wake, DEFAULT_EVENT_CAPACITY)?,
        })
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    init_logging(args.log_tws.as_deref())?;
    // Check the command line before touching the data directory, so invalid options leave
    // nothing behind (as before the store existed).
    let mock = if args.mock {
        Some(
            MockBackend::new(MockConfig {
                seed: args.seed,
                speed: args.speed,
                always_open: args.always_open,
                ..MockConfig::default()
            })
            .context("invalid mock configuration")?,
        )
    } else {
        args.connection(tenv_core::ConnectionConfig::default())
            .validate()
            .map_err(|e| anyhow!("invalid connection options: {e}"))?;
        None
    };
    // A database that cannot be opened is not fatal: the app runs on an in-memory store and
    // shows why in the status bar.
    let opened = open_store(args.data_dir.as_deref()).context("cannot create any database")?;
    let (backend, setup) = match mock {
        Some(mock) => (Backend::Mock(mock), ConnectionSetup::mock()),
        None => {
            let (stored, warning) = connection::load_config(&opened.store);
            if let Some(w) = warning {
                tracing::warn!("{w}");
            }
            let config = args.connection(stored);
            config
                .validate()
                .map_err(|e| anyhow!("invalid connection options: {e}"))?;
            (
                Backend::Tws(TwsBackend::new()),
                ConnectionSetup::tws(config),
            )
        }
    };
    let mut store = Some(opened.store);
    let store_error = opened.error;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Trading Environment")
            .with_app_id("trading-environment")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    let charts = args.charts.clone();
    let always_open = args.always_open;
    let mut backend = Some(backend);
    eframe::run_native(
        "Trading Environment",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let ctx = cc.egui_ctx.clone();
            let wake: WakeFn = Arc::new(move || ctx.request_repaint());
            let backend = backend
                .take()
                .ok_or_else(|| anyhow!("the app was created twice"))?
                .spawn(wake)?;
            let store = store
                .take()
                .ok_or_else(|| anyhow!("the app was created twice"))?;
            Ok(Box::new(TradingApp::with_connection(
                backend,
                store,
                store_error.clone(),
                &charts,
                always_open,
                setup.clone(),
            )))
        }),
    )
    .map_err(|e| anyhow!("UI error: {e}"))
}

/// Logs to stderr (level from `RUST_LOG`, default `warn`, account ids masked) and, with `--log-tws FILE`, the TWS
/// connection at debug level to FILE (appended, account ids masked, readable by the user only).
fn init_logging(log_tws: Option<&Path>) -> anyhow::Result<()> {
    let stderr = tracing_subscriber::fmt::layer()
        // Masked too: `RUST_LOG=debug` passes ibapi's raw message dumps (managed accounts).
        .with_writer(|| MaskingWriter::new(std::io::stderr()))
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")));
    let file = match log_tws {
        Some(path) => {
            let file = tenv_app::logfile::open_private_append(path)
                .with_context(|| format!("cannot open the TWS log {}", path.display()))?;
            let targets = Targets::new()
                .with_target("tenv_ib", LevelFilter::DEBUG)
                .with_target("ibapi", LevelFilter::DEBUG);
            Some(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(Mutex::new(MaskingWriter::new(file)))
                    .with_filter(targets),
            )
        }
        None => None,
    };
    tracing_subscriber::registry()
        .with(stderr)
        .with(file)
        .try_init()
        .map_err(|e| anyhow!("cannot set up logging: {e}"))
}
