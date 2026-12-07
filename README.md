# pancracio-voice

Voice input engine for [Pancracio](https://github.com/LudoBermejoES/claude-assistant): push-to-talk
speech to text with a local Parakeet model through sherpa-onnx. Vendored as a git submodule at
`src-tauri/vendor/pancracio-voice` in the main repo.

This repo holds the Rust crate (protocol, model manifest, download and verification) and the
**source of truth for the model files**: `MODEL_MANIFEST.json`. The model itself is **not** in git:
its four files are published as assets of a GitHub Release and downloaded by the app on demand
(an optional download of about 670 MB), then checked against the manifest's sizes and SHA-256.

## Crates

- `voice/` (`pancracio-voice-core`): library with no audio or engine dependencies. `protocol` has the
  line-delimited JSON messages, error codes, level maths and turn limits; `model` has the embedded
  manifest, resumable download (Range, SHA-256 before rename), status and delete. Test with
  `cd voice && cargo test && cargo clippy --all-targets -- -D warnings` (no network needed).
- `sidecar/` (the `pancracio-voice` binary): the turn state machine over `AudioSource` and
  `Recognizer` traits, stdin/stdout plumbing and scripted fakes. Real audio (cpal) and the real
  engine (sherpa-onnx) are not wired in yet. Test with `cd sidecar && cargo test && cargo clippy
  --all-targets -- -D warnings`.

There is deliberately no root `[workspace]`: Pancracio's workspace lists these crates by path.

## The model

| | |
|---|---|
| Model | Parakeet TDT 0.6B v3 (NVIDIA), int8 ONNX export for sherpa-onnx |
| Upstream | `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8`, Hugging Face revision `ed5d7456…` |
| Release | [`parakeet-tdt-0.6b-v3-int8-r1`](../../releases/tag/parakeet-tdt-0.6b-v3-int8-r1) |
| Size | 670,576,784 bytes (4 files) |
| Languages | 25 European languages, language detected by the model, punctuation included |

Release assets are byte-identical to the pinned upstream revision. A tag is never re-uploaded:
a new model version gets a new tag and a new manifest, and the app ships the new manifest.

## Publishing the model

```sh
scripts/publish-model.sh        # fetch from Hugging Face, verify, create the release, upload
```

## Licensing

- Model weights: **CC-BY-4.0**, © NVIDIA (Parakeet TDT 0.6B v3). The ONNX export is by
  csukuangfj (k2-fsa / sherpa-onnx). Pancracio shows this attribution in Settings → Claude → Voice.
- sherpa-onnx: Apache-2.0.
