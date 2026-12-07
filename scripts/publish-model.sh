#!/bin/sh
# Fetch the pinned model files from Hugging Face, verify them against MODEL_MANIFEST.json and
# publish them as assets of the release named in the manifest. Run from the repo root.
# Usage: scripts/publish-model.sh [dir]   (dir defaults to ./model, git-ignored)
set -eu
DIR=${1:-model}
REV=ed5d745623472f97cfc2e6c2916ee248798fc5a8
HF=https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/$REV
TAG=$(python3 -I -c 'import json;print(json.load(open("MODEL_MANIFEST.json"))["release_tag"])')
mkdir -p "$DIR"
LIST=$(python3 -I -c 'import json;[print(f["name"],f["bytes"],f["sha256"]) for f in json.load(open("MODEL_MANIFEST.json"))["files"]]')
# A here-document, not a pipe: an exit inside the loop must stop the script before publishing.
while read -r name bytes sha; do
  [ -f "$DIR/$name" ] || curl -fL --retry 3 -C - -o "$DIR/$name" "$HF/$name"
  [ "$(stat -L -f%z "$DIR/$name")" = "$bytes" ] || { echo "size mismatch: $name"; exit 1; }
  [ "$(shasum -a 256 "$DIR/$name" | cut -d' ' -f1)" = "$sha" ] || { echo "checksum mismatch: $name"; exit 1; }
  echo "ok $name"
done <<LIST_EOF
$LIST
LIST_EOF
gh release view "$TAG" >/dev/null 2>&1 || gh release create "$TAG" --title "$TAG" \
  --notes "Parakeet TDT 0.6B v3 (NVIDIA, CC-BY-4.0), int8 ONNX export for sherpa-onnx by csukuangfj. Files are byte-identical to Hugging Face revision $REV; sizes and SHA-256 in MODEL_MANIFEST.json. Never re-upload under this tag: publish a new tag and update the manifest."
gh release upload "$TAG" "$DIR"/encoder.int8.onnx "$DIR"/decoder.int8.onnx "$DIR"/joiner.int8.onnx "$DIR"/tokens.txt
