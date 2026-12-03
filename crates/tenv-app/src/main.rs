//! `trading-environment` binary.

use std::sync::Arc;

use anyhow::{anyhow, Context as _};
use clap::Parser;
use tenv_app::{Args, TradingApp};
use tenv_core::{spawn_backend, WakeFn, DEFAULT_EVENT_CAPACITY};
use tenv_mock::{MockBackend, MockConfig};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let args = Args::parse();
    if !args.mock {
        eprintln!(
            "trading-environment: the TWS backend is not available yet (it arrives in a later \
             increment).\nRun with --mock to use simulated market data, e.g.\n\n    \
             trading-environment --mock\n"
        );
        std::process::exit(2);
    }
    let mock = MockBackend::new(MockConfig {
        seed: args.seed,
        speed: args.speed,
        always_open: args.always_open,
        ..MockConfig::default()
    })
    .context("invalid mock configuration")?;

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
    eframe::run_native(
        "Trading Environment",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let ctx = cc.egui_ctx.clone();
            let wake: WakeFn = Arc::new(move || ctx.request_repaint());
            let backend = spawn_backend(mock, wake, DEFAULT_EVENT_CAPACITY)?;
            Ok(Box::new(TradingApp::new(backend, &charts, always_open)))
        }),
    )
    .map_err(|e| anyhow!("UI error: {e}"))
}
