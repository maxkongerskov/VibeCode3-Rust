# Third-party notices

VibeCode3-Rust is derived from the author's own VibeCode2 project (MIT, Max Køngerskov):
the assistant-first React renderer/modules, the protocol/v0 schema and the harness/tool
semantics were copied or ported into this standalone Tauri + Rust project. No proprietary
source code, fonts, assets, copy or branding from Anthropic/Claude or any other product is
used; Claude Desktop remains clean-room inspiration for interaction values only.

The project depends on open-source packages. Their licenses remain with their authors:

- **Tauri 2** (`tauri`, `tauri-build`, `tauri-plugin-dialog`, `tauri-plugin-fs`, `wry`,
  `tao`) — Apache-2.0 OR MIT. https://github.com/tauri-apps/tauri
- **React / React DOM 19** — MIT. https://github.com/facebook/react
- **Vite 8**, `@vitejs/plugin-react` — MIT. https://github.com/vitejs/vite
- **TypeScript** — Apache-2.0. https://github.com/microsoft/TypeScript
- **Fontsource variable fonts**: Instrument Sans, Newsreader, Geist Mono — SIL Open Font
  License 1.1 (bundled via `@fontsource-variable/*`). https://fontsource.org
- **Rust crates** (Cargo.lock records exact versions): `tokio` (MIT), `reqwest`
  (MIT/Apache-2.0), `serde`/`serde_json` (MIT/Apache-2.0), `uuid` (Apache-2.0/MIT),
  `chrono` (MIT/Apache-2.0), `regex` (MIT/Apache-2.0), `glob` (MIT/Apache-2.0),
  `walkdir` (Unlicense/MIT), `sha1`/`sha2` (MIT/Apache-2.0), `hex` (MIT/Apache-2.0),
  `base64` (MIT/Apache-2.0), `thiserror` (MIT/Apache-2.0), `async-trait` (MIT/Apache-2.0),
  `futures-util` (MIT/Apache-2.0), `tokio-util` (MIT), and their transitive dependencies.
  Run `cargo metadata` / `cargo deny` for the full transitive license inventory.

The source tree under `src/` and the design tokens/components are this project's own work;
they are not copied from Claude Desktop or another closed product.
