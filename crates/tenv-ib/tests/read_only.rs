//! Guard: tenv-ib must never place, modify or cancel orders (or touch account actions).
//!
//! The app is a read-only workstation. This test scans every source file of the crate for
//! `ibapi` order/account APIs, so adding such a call fails the build's tests. If an order
//! feature is ever wanted, it needs an explicit owner decision and a change to this list.

use std::fs;
use std::path::{Path, PathBuf};

/// Identifiers of `ibapi` calls that send orders or change the account.
const FORBIDDEN: &[&str] = &[
    "place_order",
    "submit_order",
    "modify_order",
    "cancel_order",
    "global_cancel",
    "order_builder",
    "exercise_options",
    "next_valid_order_id",
    "next_order_id",
    "order_update_stream",
    "OrderBuilder",
    "ibapi::orders",
    "orders::",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn sources_contain_no_order_apis() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    assert!(
        files.len() > 5,
        "sources not found under {}",
        root.display()
    );
    let mut hits = Vec::new();
    for file in &files {
        let Ok(text) = fs::read_to_string(file) else {
            hits.push(format!("{}: unreadable", file.display()));
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for word in FORBIDDEN {
                if code.contains(word) {
                    hits.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
                }
            }
        }
    }
    assert!(hits.is_empty(), "order APIs found:\n{}", hits.join("\n"));
}
