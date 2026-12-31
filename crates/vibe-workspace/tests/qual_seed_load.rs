//! Qualification helper: load() against the live seeded qualification store.
//! Run: cargo test -p vibe-workspace --test qual_seed_load -- --nocapture
use vibe_workspace::WorkspaceStore;

#[test]
fn seeded_qual_store_loads() {
    let Ok(dir) = std::env::var("VIBE3_QUAL_STORE") else {
        eprintln!("skipping: VIBE3_QUAL_STORE not set");
        return;
    };
    let store = WorkspaceStore::new(std::path::PathBuf::from(dir.clone()));
    let value = store.load();
    let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    assert!(ok, "load() must report ok");
    let sessions = value.get("sessions").and_then(|v| v.as_array()).map(|a| a.len());
    let projects = value.get("projects").and_then(|v| v.as_array()).map(|a| a.len());
    println!("sessions: {sessions:?}, projects: {projects:?}");
    println!("{}", serde_json::to_string_pretty(&value).unwrap().chars().take(4000).collect::<String>());
    assert_eq!(sessions.unwrap_or(0), 1, "the seeded session must survive sanitization");
    assert_eq!(projects.unwrap_or(0), 1, "the seeded project must survive sanitization");

    let raw: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&dir).join("settings.json")).unwrap(),
    )
    .unwrap();
    println!("validate 8807: {:?}", vibe_harness::backend::validate_backend_url("http://127.0.0.1:8807/v1", None));
    println!("settings sanitize: {:?}", vibe_workspace::parse_settings(&raw).map(|s| s.backend));
    println!("load() settings: {}", serde_json::to_string(&store.read_settings()).unwrap());
    println!("load() session[0] backend: {}", value.get("sessions").and_then(|s| s.get(0)).and_then(|s| s.get("backend")).cloned().map(|v| v.to_string()).unwrap_or_default());
}
