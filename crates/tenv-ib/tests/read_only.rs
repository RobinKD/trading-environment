//! Guard: tenv-ib must never place, modify or cancel orders (or touch account actions).
//!
//! The app is a read-only workstation. This test scans every source file of the crate for
//! `ibapi` order/account APIs, so adding such a call fails the build's tests, and checks that no
//! other crate of the workspace depends on `ibapi` (it could call them without this scan). If an
//! order feature is ever wanted, it needs an explicit owner decision and a change to this list.

use std::fs;
use std::path::{Path, PathBuf};

/// Identifiers of `ibapi` calls that send orders or change the account, matched against code
/// with all whitespace removed.
const FORBIDDEN: &[&str] = &[
    "place_order",
    "submit_order",
    "submit_oca_orders",
    "modify_order",
    "cancel_order",
    "global_cancel",
    "analyze_order",
    "send_order",
    "order_builder",
    "exercise_options",
    "next_valid_order_id",
    "next_order_id",
    "order_update_stream",
    "order_status_stream",
    "wait_for_fill",
    "OrderBuilder",
    "OrderCancel",
    "ibapi::orders",
    "orders::",
    // The fluent order builder: `client.order(&contract).buy(100).market().submit()`.
    ".order(",
    "::order(",
    // The prelude re-exports the order builder; a glob import would hide its use.
    "ibapi::prelude",
];

/// Lines of `text` that use a forbidden API, as `line: code`. Whole-line comments are skipped.
fn violations(text: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let code: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if FORBIDDEN.iter().any(|word| code.contains(word)) {
            hits.push(format!("{}: {}", n + 1, line.trim()));
        }
    }
    hits
}

fn files(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, extension, out);
        } else if path.extension().is_some_and(|e| e == extension) {
            out.push(path);
        }
    }
}

#[test]
fn sources_contain_no_order_apis() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    files(&root.join("src"), "rs", &mut sources);
    assert!(
        sources.len() > 5,
        "sources not found under {}",
        root.display()
    );
    let mut hits = Vec::new();
    for file in &sources {
        let Ok(text) = fs::read_to_string(file) else {
            hits.push(format!("{}: unreadable", file.display()));
            continue;
        };
        hits.extend(
            violations(&text)
                .into_iter()
                .map(|h| format!("{}:{h}", file.display())),
        );
    }
    assert!(hits.is_empty(), "order APIs found:\n{}", hits.join("\n"));
}

#[test]
fn only_tenv_ib_depends_on_ibapi() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory");
    let mut manifests = Vec::new();
    for entry in fs::read_dir(crates).expect("crates directory").flatten() {
        let manifest = entry.path().join("Cargo.toml");
        if manifest.is_file() {
            manifests.push(manifest);
        }
    }
    assert!(manifests.len() > 5, "manifests not found");
    let users: Vec<String> = manifests
        .iter()
        .filter(|m| !m.starts_with(env!("CARGO_MANIFEST_DIR")))
        .filter(|m| {
            fs::read_to_string(m)
                .map(|t| {
                    t.lines()
                        .any(|l| !l.trim_start().starts_with('#') && l.contains("ibapi"))
                })
                .unwrap_or(true)
        })
        .map(|m| m.display().to_string())
        .collect();
    assert!(
        users.is_empty(),
        "only tenv-ib may use ibapi (its sources are scanned for order APIs): {users:?}"
    );
}

#[test]
fn guard_catches_order_calls() {
    for snippet in [
        "client.place_order(id, &contract, &order).await",
        "let id = client.order(&contract).buy(100).market().submit().await?;",
        "client\n    .order(&contract)\n    .sell(1)",
        "client.order (&c)",
        "client.submit_oca_orders(\"g\", t, legs).await",
        "client.analyze_order(id, &c, &o).await",
        "client.cancel_order_with(id, &cancel).await",
        "client.global_cancel_with(&c).await",
        "use ibapi::orders::{order_builder, Action};",
        "use ibapi::prelude::*;",
        "use ibapi::{orders, Client};\nlet o = orders::Order::default();",
        "let x = 1; client.place_order(1, &c, &o) // trailing comment",
    ] {
        assert!(!violations(snippet).is_empty(), "not caught: {snippet}");
    }
    for fine in [
        "// never calls place_order",
        "/// Orders are never placed.",
        "client.market_data(&contract).subscribe().await",
        "let ordered = rows.sort_by_key(|r| r.order);",
        "border(1.0)",
    ] {
        assert!(violations(fine).is_empty(), "false positive: {fine}");
    }
}
