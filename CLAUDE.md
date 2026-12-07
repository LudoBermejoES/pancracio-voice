# Notes for AI agents

- **No root `[workspace]`.** Pancracio's `src-tauri/Cargo.toml` lists `vendor/pancracio-voice/voice`
  (and later `sidecar`) as members; a nested workspace root here would break that. Each crate is
  built standalone with its own git-ignored `Cargo.lock`; inside Pancracio the app's lock rules.
- **Dependency versions follow Pancracio's `src-tauri/Cargo.lock`** (serde, serde_json, sha2 0.10,
  reqwest 0.12, tokio, tokio-util 0.7, axum 0.8 for tests). Check it before adding or bumping, so
  the app's lock does not fork.
- **Never re-upload a release tag.** `MODEL_MANIFEST.json` pins sizes and SHA-256 of the assets of
  `parakeet-tdt-0.6b-v3-int8-r1`; a new model gets a new tag and a new manifest.
- Gates: `cargo test` and `cargo clippy --all-targets -- -D warnings` in `voice/`. Tests use a local
  server, never the network.
