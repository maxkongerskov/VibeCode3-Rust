//! Group 5 — bundle size.
//!
//! Measures the `cargo tauri build` artifacts on disk: the `.app` bundle
//! (total size, file count, main binary), the DMG, and the raw release
//! binary. The VibeCode2 comparison lives in the performance doc: the
//! reference build's DMG size (137,054,564 bytes) is documented in
//! `dist/latest-mac.json` in the VibeCode2 repo; its app bundle and Swift
//! sidecar sizes were measured from the same reference dist on 2026-12-31.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use walkdir::WalkDir;

use crate::BenchCtx;

fn dir_kib(path: &Path) -> u64 {
    // `du -sk` reports allocated size in KiB; app bundles are
    // directory trees, so this is the honest on-disk footprint.
    let output = std::process::Command::new("du")
        .arg("-sk")
        .arg(path)
        .output();
    let Ok(output) = output else {
        return 0;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .next()
        .and_then(|kib| kib.parse::<u64>().ok())
        .unwrap_or(0)
}

fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn file_count(path: &Path) -> u64 {
    WalkDir::new(path)
        .into_iter()
        .filter_map(Result::ok)
        .count() as u64
}

fn measure_app(path: &Path) -> Value {
    let binary = path.join("Contents/MacOS/VibeCode3");
    json!({
        "path": path.display().to_string(),
        "total_kib": dir_kib(path),
        "files": file_count(path),
        "main_binary_bytes": file_bytes(&binary),
    })
}

pub fn run(ctx: &BenchCtx) -> Value {
    let mut group = Map::new();

    let bundle_root = ctx.repo_root.join("target/release/bundle");
    let app_path = ctx
        .app_bundle
        .clone()
        .unwrap_or_else(|| bundle_root.join("macos/VibeCode3.app"));
    if app_path.exists() {
        group.insert("app_bundle".into(), measure_app(&app_path));
    } else {
        group.insert(
            "app_bundle".into(),
            json!({"status": "skipped", "reason": "run `cargo tauri build` to produce the app bundle"}),
        );
    }

    let dmg = ctx.dmg.clone().unwrap_or_else(|| {
        // cargo tauri build names the DMG after product + version + arch.
        let mut found = PathBuf::new();
        if let Ok(entries) = std::fs::read_dir(bundle_root.join("dmg")) {
            for entry in entries.filter_map(Result::ok) {
                if entry.path().extension().is_some_and(|ext| ext == "dmg") {
                    found = entry.path();
                }
            }
        }
        found
    });
    if dmg.exists() {
        group.insert(
            "dmg".into(),
            json!({
                "path": dmg.display().to_string(),
                "bytes": file_bytes(&dmg),
            }),
        );
    } else {
        group.insert(
            "dmg".into(),
            json!({"status": "skipped", "reason": "run `cargo tauri build` to produce the DMG"}),
        );
    }

    let raw_binary = ctx.repo_root.join("target/release/vibecode3");
    if raw_binary.exists() {
        group.insert(
            "raw_release_binary".into(),
            json!({
                "path": raw_binary.display().to_string(),
                "bytes": file_bytes(&raw_binary),
            }),
        );
    } else {
        group.insert(
            "raw_release_binary".into(),
            json!({"status": "skipped", "reason": "run `cargo tauri build`"}),
        );
    }

    group.insert(
        "vibecode2_reference".into(),
        json!({
            "dmg_bytes": 137_054_564,
            "dmg_source": "VibeCode2 dist/latest-mac.json (documented in the VibeCode2 repo)",
            "app_bundle_kib": 276_544,
            "app_bundle_source": "measured from the VibeCode2 reference dist on 2026-12-31",
            "electron_framework_bytes": 207_124_352,
            "electron_framework_source": "Electron Framework binary, VibeCode2 reference dist",
            "swift_sidecar_bytes": 15_920_320,
            "swift_sidecar_source": "Resources/sidecar/vibecode2-headless, VibeCode2 reference dist",
        }),
    );
    Value::Object(group)
}
