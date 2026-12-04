//! Start-up and exit of the whole app with a database file: first start seeds the watchlist and
//! opens the default layout, exit saves it, the next start reopens it; `--chart` sessions and
//! unreadable layouts never overwrite the saved layout.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tenv_app::layout::{DEFAULT_LAYOUT_NAME, LAYOUT_VERSION};
use tenv_app::{ChartSpec, TradingApp};
use tenv_core::BackendHandle;
use tenv_store::{Store, DB_FILE_NAME};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tenv-app-startup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(DB_FILE_NAME)
}

/// The app on a backend that is never run (commands are only queued).
fn app(db: &Path, charts: &[ChartSpec]) -> (TradingApp, tenv_core::BackendContext) {
    let (handle, ctx) = BackendHandle::in_process(4096, Arc::new(|| {}));
    let store = Store::open(db).unwrap();
    (TradingApp::new(handle, store, None, charts, false), ctx)
}

fn summary(app: &TradingApp) -> Vec<String> {
    let mut out: Vec<String> = app
        .state()
        .panels()
        .map(|p| {
            format!(
                "chart {:?} {:?} {:?}",
                p.pending_symbol()
                    .map(str::to_owned)
                    .or_else(|| p.contract().map(|c| c.symbol.clone())),
                p.timeframe(),
                p.link()
            )
        })
        .chain(
            app.state()
                .watchlists()
                .map(|w| format!("watchlist {} {:?}", w.name(), w.link())),
        )
        .collect();
    out.sort();
    out
}

#[test]
fn layout_is_saved_on_exit_and_reopened() {
    let db = scratch("reopen");
    let (mut first, _ctx) = app(&db, &[]);
    assert_eq!(first.layout_name(), Some(DEFAULT_LAYOUT_NAME));
    assert_eq!(
        summary(&first),
        [
            "chart Some(\"AAPL\") Min5 Red",
            "chart Some(\"SPY\") Day1 None",
            "watchlist Default Red",
        ]
    );
    assert_eq!(first.dock().iter_all_tabs().count(), 3);
    assert_eq!(first.store().watchlists().unwrap().len(), 1);
    first.save_on_exit();
    let before = summary(&first);
    drop(first);

    let (mut second, _ctx) = app(&db, &[]);
    assert_eq!(second.layout_name(), Some(DEFAULT_LAYOUT_NAME));
    assert_eq!(summary(&second), before);
    // Seeding happens once.
    assert_eq!(second.store().watchlists().unwrap().len(), 1);

    // A named copy becomes the layout saved on exit and reopened next time.
    second.save_layout_as("Swing").unwrap();
    assert_eq!(second.layout_name(), Some("Swing"));
    drop(second);
    let (third, _ctx) = app(&db, &[]);
    assert_eq!(third.layout_name(), Some("Swing"));
    let names: Vec<String> = third
        .store()
        .layouts()
        .unwrap()
        .into_iter()
        .map(|l| l.name)
        .collect();
    assert_eq!(names.len(), 2);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn chart_arguments_do_not_overwrite_the_saved_layout() {
    let db = scratch("cli");
    let (mut first, _ctx) = app(&db, &[]);
    first.save_on_exit();
    let saved = summary(&first);
    drop(first);
    let charts: Vec<ChartSpec> = vec!["ES:1h".parse().unwrap()];
    let (mut cli, _ctx) = app(&db, &charts);
    assert_eq!(cli.layout_name(), None);
    assert_eq!(
        summary(&cli),
        ["chart Some(\"ES\") Hour1 Red", "watchlist Default Red"]
    );
    cli.save_on_exit();
    assert!(cli.save_layout().is_err());
    drop(cli);
    let (again, _ctx) = app(&db, &[]);
    assert_eq!(again.layout_name(), Some(DEFAULT_LAYOUT_NAME));
    assert_eq!(summary(&again), saved);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn unreadable_layout_falls_back_and_is_kept() {
    let db = scratch("bad");
    {
        let store = Store::open(&db).unwrap();
        store
            .save_layout_json("Broken", LAYOUT_VERSION, r#"{"dock":{"node":"Leaf"}}"#)
            .unwrap();
        store.set_last_layout("Broken").unwrap();
    }
    let (mut app1, _ctx) = app(&db, &[]);
    assert_eq!(app1.layout_name(), None);
    assert_eq!(app1.dock().iter_all_tabs().count(), 3);
    app1.save_on_exit();
    drop(app1);
    let store = Store::open(&db).unwrap();
    assert_eq!(store.last_layout().unwrap().as_deref(), Some("Broken"));
    assert_eq!(
        store.load_layout_json("Broken").unwrap().map(|(_, j)| j),
        Some(r#"{"dock":{"node":"Leaf"}}"#.to_owned())
    );
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
