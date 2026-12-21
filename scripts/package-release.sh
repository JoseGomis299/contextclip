#!/usr/bin/env bash
# Build and package the Linux x64 ContextClip release artifacts locally.
set -euo pipefail
umask 022

usage() {
  cat <<'EOF'
Usage: scripts/package-release.sh [--output DIR] [--no-build]

Builds with `cargo build --workspace --release` unless --no-build is given, then writes:
  contextclip-installer-linux-x64  (native Rust installer)
  contextclip-installer-linux-x64.sha256
  contextclip-linux-x64.zip
  contextclip-linux-x64.zip.sha256
  install.sh

The ZIP contains extensionless bin/contextclip and bin/contextclip-mcp with mode 0755,
both extensions (without *.test.ts), skills/interpret-recordings, and release.json.
This script only creates local files; it never publishes a release.
EOF
}

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
output="$repo/target/package"
build=1
while (($#)); do
  case "$1" in
    --output) (($# >= 2)) || { echo "Missing value for --output" >&2; exit 2; }; output="$2"; shift 2 ;;
    --output=*) output="${1#*=}"; [[ -n "$output" ]] || { echo "Missing value for --output" >&2; exit 2; }; shift ;;
    --no-build) build=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

for command in python3 sha256sum install; do
  command -v "$command" >/dev/null 2>&1 || { echo "Required tool not found: $command" >&2; exit 1; }
done
[[ -f "$repo/crates/recorder-app/Cargo.toml" ]] || { echo "Not a ContextClip checkout: $repo" >&2; exit 1; }

if ((build)); then
  command -v cargo >/dev/null 2>&1 || { echo "cargo was not found on PATH (or pass --no-build)" >&2; exit 1; }
  echo "Building: cargo build --workspace --release"
  (cd "$repo" && cargo build --workspace --release)
fi

target_dir="${CARGO_TARGET_DIR:-$repo/target}"
[[ "$target_dir" = /* ]] || target_dir="$repo/$target_dir"
release="$target_dir/release"
version="$(tr -d '\r' < "$repo/crates/recorder-app/Cargo.toml" | sed -n 's/^version = "\([^"]*\)"$/\1/p' | head -n1)"
version="${version:-0.0.0}"
[[ "$version" =~ ^[0-9A-Za-z.+-]+$ ]] || { echo "Invalid package version: $version" >&2; exit 1; }

for file in "$release/contextclip" "$release/contextclip-mcp" "$release/contextclip-installer"; do
  [[ -f "$file" && ! -L "$file" ]] || { echo "Missing release binary: $file (build the release first)" >&2; exit 1; }
done

mkdir -p -- "$output"
output="$(cd -- "$output" && pwd -P)"
stage="$(mktemp -d "${TMPDIR:-/tmp}/contextclip-package.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT

cp -- "$release/contextclip" "$stage/contextclip"
cp -- "$release/contextclip-mcp" "$stage/contextclip-mcp"
chmod 0755 "$stage/contextclip" "$stage/contextclip-mcp"

for dir in extensions/pi-contextclip extensions/openclaw-contextclip skills/interpret-recordings; do
  source_dir="$repo/$dir"
  [[ -d "$source_dir" && ! -L "$source_dir" ]] || { echo "Missing payload directory: $source_dir" >&2; exit 1; }
  while IFS= read -r -d '' file; do
    relative="${file#"$source_dir"/}"
    [[ "$dir" == extensions/* && "$relative" == *.test.ts ]] && continue
    mkdir -p -- "$stage/$dir/$(dirname -- "$relative")"
    cp -- "$file" "$stage/$dir/$relative"
    chmod 0644 "$stage/$dir/$relative"
  done < <(find "$source_dir" -type f -print0)
done

printf '{"name":"contextclip","version":"%s","asset":"contextclip-linux-x64.zip"}\n' "$version" > "$stage/release.json"
chmod 0644 "$stage/release.json"

asset="contextclip-linux-x64.zip"
zip_path="$output/$asset"
rm -f -- "$zip_path" "$zip_path.sha256" "$output/contextclip-installer-linux-x64" \
  "$output/contextclip-installer-linux-x64.sha256" "$output/install.sh"
python3 - "$stage" "$zip_path" "$asset" <<'PY'
import os
import sys
import zipfile

stage, destination, asset = sys.argv[1:]
with zipfile.ZipFile(destination, "x", compression=zipfile.ZIP_DEFLATED) as archive:
    for root, directories, files in os.walk(stage):
        directories.sort()
        for name in sorted(files):
            source = os.path.join(root, name)
            relative = os.path.relpath(source, stage)
            if relative in ("contextclip", "contextclip-mcp"):
                relative = "bin/" + relative
                mode = 0o100755
            else:
                mode = 0o100644
            info = zipfile.ZipInfo(relative, date_time=(1980, 1, 1, 0, 0, 0))
            info.create_system = 3
            info.external_attr = mode << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(source, "rb") as handle:
                archive.writestr(info, handle.read())
PY

(cd -- "$output" && sha256sum "$asset" > "$asset.sha256")
native="contextclip-installer-linux-x64"
install -m 0755 -- "$release/contextclip-installer" "$output/$native"
(cd -- "$output" && sha256sum "$native" > "$native.sha256")
install -m 0755 -- "$repo/scripts/install.sh" "$output/install.sh"

echo "Packaged contextclip $version"
echo "  $zip_path"
echo "  $zip_path.sha256"
echo "  $output/$native"
echo "  $output/$native.sha256"
echo "  $output/install.sh"
echo "  SHA-256 $(cut -d' ' -f1 < "$zip_path.sha256")"
