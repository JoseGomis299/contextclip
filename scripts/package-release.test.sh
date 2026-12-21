#!/usr/bin/env bash
set -euo pipefail

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
temporary="$(mktemp -d "${TMPDIR:-/tmp}/contextclip-package-test.XXXXXX")"
trap 'rm -rf -- "$temporary"' EXIT

target="$temporary/target"
output="$temporary/output with spaces"
mkdir -p -- "$target/release"
printf '#!/bin/sh\nexit 11\n' > "$target/release/contextclip"
printf '#!/bin/sh\nexit 12\n' > "$target/release/contextclip-mcp"
printf '#!/bin/sh\nprintf "installer"\n' > "$target/release/contextclip-installer"
chmod 0644 -- "$target/release/contextclip" "$target/release/contextclip-mcp" "$target/release/contextclip-installer"

CARGO_TARGET_DIR="$target" "$repo/scripts/package-release.sh" --no-build --output "$output" >/dev/null

for file in contextclip-linux-x64.zip contextclip-linux-x64.zip.sha256 \
  contextclip-installer-linux-x64 contextclip-installer-linux-x64.sha256 install.sh; do
  [[ -f "$output/$file" && ! -L "$output/$file" ]] || { echo "Missing artifact: $file" >&2; exit 1; }
done
[[ "$(stat -c '%a' -- "$output/contextclip-installer-linux-x64")" == 755 ]]
[[ "$(stat -c '%a' -- "$output/install.sh")" == 755 ]]
cmp -- "$target/release/contextclip-installer" "$output/contextclip-installer-linux-x64"
cmp -- "$repo/scripts/install.sh" "$output/install.sh"
(cd -- "$output" && sha256sum --check --status contextclip-linux-x64.zip.sha256)
(cd -- "$output" && sha256sum --check --status contextclip-installer-linux-x64.sha256)

python3 - "$output/contextclip-linux-x64.zip" "$repo/crates/recorder-app/Cargo.toml" <<'PY'
import json
import re
import sys
import zipfile

path, cargo_toml = sys.argv[1], sys.argv[2]
with open(cargo_toml, encoding="utf-8") as handle:
    match = re.search(r'^version = "([^"]+)"', handle.read(), re.M)
assert match, "expected version in Cargo.toml"
expected_version = match.group(1)
with zipfile.ZipFile(path) as archive:
    names = archive.namelist()
    assert len(names) == len(set(names)), "duplicate ZIP entries"
    assert "bin/contextclip" in names and "bin/contextclip-mcp" in names
    assert "release.json" in names
    assert "extensions/pi-contextclip/index.ts" in names
    assert "extensions/openclaw-contextclip/index.ts" in names
    assert "skills/interpret-recordings/SKILL.md" in names
    assert not any(name.endswith(".test.ts") for name in names)
    assert not any(name.startswith("/") or ".." in name.split("/") for name in names)
    for required in ("bin/contextclip", "bin/contextclip-mcp"):
        info = archive.getinfo(required)
        assert info.create_system == 3
        assert (info.external_attr >> 16) == 0o100755, (required, oct(info.external_attr >> 16))
    for name in names:
        if name not in ("bin/contextclip", "bin/contextclip-mcp"):
            info = archive.getinfo(name)
            assert (info.external_attr >> 16) == 0o100644, (name, oct(info.external_attr >> 16))
    metadata = json.loads(archive.read("release.json"))
    assert metadata["name"] == "contextclip"
    assert metadata["version"] == expected_version
    assert metadata["asset"] == "contextclip-linux-x64.zip"
PY

if "$repo/scripts/package-release.sh" --no-build --unknown >/dev/null 2>&1; then
  echo "Unknown option should fail" >&2
  exit 1
fi
echo "Linux package smoke tests passed"
