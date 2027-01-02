# Store accepts vibecode3/ and legacy vibecode2/ worktree branches

The TS/Swift store sanitizers only knew the `vibecode2/` branch prefix; the
rename to `vibecode3/<session>` (decision §12.3, commit `380d3ed`) initially
made those sessions unsavable until audit F1 caught it. VibeCode3's store
accepts both prefixes — `vibecode3/` as current, `vibecode2/` as legacy.

## Citations

- rust: crates/vibe-workspace/src/store.rs : `Both the vibecode3/ prefix (this harness) and the legacy`
- spec: docs/ARCHITECTURE.md : `accepted back as a legacy prefix when audit F1 exposed it`
