//! Start-up and exit of the whole app with a database file: first start seeds the watchlist and
//! opens the default layout, exit saves it, the next start reopens it; `--chart` sessions and
//! unreadable layouts never overwrite the saved layout.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tenv_app::confirm::PendingAction;
use tenv_app::layout::{DEFAULT_LAYOUT_NAME, LAYOUT_VERSION};
use tenv_app::watchlist::WatchlistAction;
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

fn stored_json(app: &TradingApp, name: &str) -> Option<String> {
    app.store()
        .load_layout_json(name)
        .unwrap()
        .map(|(_, json)| json)
}

fn pending(app: &TradingApp) -> Option<(PendingAction, String)> {
    app.pending_confirmation()
        .map(|c| (c.action.clone(), c.message.clone()))
}

#[test]
fn layout_actions_that_lose_data_ask_first() {
    let db = scratch("confirm");
    let (mut app, _ctx) = app(&db, &[]);
    assert!(!app.layout_has_changes(), "the start-up layout is clean");
    app.save_on_exit();
    app.save_layout_as("Swing").unwrap();
    app.new_watchlist();
    assert!(app.layout_has_changes());
    let swing_with_two = summary(&app);
    // Saving under the open layout's own name needs no confirmation.
    assert_eq!(
        app.request_save_layout_as("Swing"),
        Some(Ok("Layout `Swing` saved".to_owned()))
    );
    assert!(app.pending_confirmation().is_none());
    assert!(!app.layout_has_changes());

    // "Save as" onto another existing layout asks; cancel keeps the stored one.
    let default_json = stored_json(&app, DEFAULT_LAYOUT_NAME);
    assert_eq!(app.request_save_layout_as(DEFAULT_LAYOUT_NAME), None);
    assert_eq!(
        pending(&app),
        Some((
            PendingAction::SaveLayoutAs {
                name: DEFAULT_LAYOUT_NAME.to_owned()
            },
            "A layout named Default already exists. Replace it with the current layout?".to_owned()
        ))
    );
    app.cancel_pending();
    assert!(app.pending_confirmation().is_none());
    assert_eq!(stored_json(&app, DEFAULT_LAYOUT_NAME), default_json);
    assert_eq!(app.layout_name(), Some("Swing"));
    // A new name saves right away.
    assert!(matches!(app.request_save_layout_as("Fresh"), Some(Ok(_))));
    assert_eq!(app.layout_name(), Some("Fresh"));

    // A clean layout is replaced without asking.
    assert_eq!(
        app.request_load_layout(DEFAULT_LAYOUT_NAME),
        Some(Ok("Layout `Default` loaded".to_owned()))
    );
    assert_eq!(app.dock().iter_all_tabs().count(), 3);

    // A layout with unsaved changes is not replaced until the user confirms.
    app.new_chart();
    assert!(app.layout_has_changes());
    let dirty = summary(&app);
    assert_eq!(app.request_load_layout("Swing"), None);
    assert_eq!(
        pending(&app).map(|p| p.1),
        Some("The layout Default has unsaved changes. Discard them and load Swing?".to_owned())
    );
    app.cancel_pending();
    assert_eq!(summary(&app), dirty);
    assert_eq!(app.layout_name(), Some(DEFAULT_LAYOUT_NAME));
    // Re-loading the open layout to drop the changes asks too.
    assert_eq!(app.request_load_layout(DEFAULT_LAYOUT_NAME), None);
    assert_eq!(
        pending(&app).map(|p| p.1),
        Some("The layout Default has unsaved changes. Discard them and reload Default?".to_owned())
    );
    app.cancel_pending();
    assert_eq!(app.request_load_layout("Swing"), None);
    assert_eq!(
        app.confirm_pending(),
        Some(Ok("Layout `Swing` loaded".to_owned()))
    );
    assert_eq!(summary(&app), swing_with_two);
    assert_eq!(app.layout_name(), Some("Swing"));
    assert!(!app.layout_has_changes());

    // Deleting a saved layout asks; the open one cannot be deleted.
    assert!(matches!(app.request_delete_layout("Swing"), Some(Err(_))));
    assert!(app.pending_confirmation().is_none());
    assert_eq!(app.request_delete_layout("Fresh"), None);
    assert_eq!(
        pending(&app).map(|p| p.1),
        Some("Delete the saved layout Fresh? This cannot be undone.".to_owned())
    );
    app.cancel_pending();
    assert!(stored_json(&app, "Fresh").is_some());
    app.request_delete_layout("Fresh");
    // Another request while one is pending is dropped, not queued.
    app.request_delete_layout(DEFAULT_LAYOUT_NAME);
    assert_eq!(
        app.confirm_pending(),
        Some(Ok("Layout `Fresh` deleted".to_owned()))
    );
    assert!(stored_json(&app, "Fresh").is_none());
    assert!(stored_json(&app, DEFAULT_LAYOUT_NAME).is_some());
    assert_eq!(app.confirm_pending(), None, "nothing left to confirm");

    // The confirmed overwrite replaces the stored layout.
    assert_eq!(app.request_save_layout_as(DEFAULT_LAYOUT_NAME), None);
    assert_eq!(
        app.confirm_pending(),
        Some(Ok("Layout `Default` saved".to_owned()))
    );
    assert_ne!(stored_json(&app, DEFAULT_LAYOUT_NAME), default_json);
    assert_eq!(app.layout_name(), Some(DEFAULT_LAYOUT_NAME));
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn watchlist_deletions_ask_first() {
    let db = scratch("confirm-wl");
    let (mut app, _ctx) = app(&db, &[]);
    let wl = app.state().watchlists().next().unwrap().id();
    let rows = |app: &TradingApp| app.state().watchlist(wl).unwrap().rows().len();
    let before = rows(&app);
    let first = app.state().watchlist(wl).unwrap().rows()[0].item;
    app.state_mut()
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::RemoveItem(first));
    app.after_changes();
    assert!(app.pending_confirmation().is_some());
    app.cancel_pending();
    assert_eq!(rows(&app), before);

    app.state_mut()
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::RemoveItem(first));
    app.after_changes();
    assert_eq!(app.confirm_pending(), None);
    assert_eq!(rows(&app), before - 1);

    app.state_mut()
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::DeleteList);
    app.after_changes();
    assert!(matches!(
        pending(&app),
        Some((PendingAction::DeleteWatchlist { .. }, _))
    ));
    app.cancel_pending();
    assert_eq!(app.store().watchlists().unwrap().len(), 1);
    app.state_mut()
        .watchlist_mut(wl)
        .unwrap()
        .push_action(WatchlistAction::DeleteList);
    app.after_changes();
    app.confirm_pending();
    assert!(app.store().watchlists().unwrap().is_empty());
    assert!(app.state().watchlist(wl).unwrap().list_id().is_none());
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
