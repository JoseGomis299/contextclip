#!/usr/bin/env bash
set -euo pipefail

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
temporary="$(mktemp -d "${TMPDIR:-/tmp}/contextclip-install-test.XXXXXX")"
server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
  rm -rf -- "$temporary"
}
trap cleanup EXIT

release="$temporary/release"
cache="$temporary/cache"
output="$temporary/output"
mkdir -p -- "$release" "$output"
asset="contextclip-installer-linux-x64"
cat > "$release/$asset" <<'SH'
#!/bin/sh
printf '%s\n' "$@"
printf 'fixture stderr\n' >&2
exit 7
SH
chmod 755 "$release/$asset"
digest="$(sha256sum "$release/$asset" | cut -d' ' -f1)"
printf '%s  %s\n' "$digest" "$asset" > "$release/$asset.sha256"

portfile="$temporary/port"
python3 - "$release" "$portfile" <<'PY' >/dev/null 2>&1 &
import functools
import http.server
import pathlib
import sys

class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass
class Quiet(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
server = Quiet(("127.0.0.1", 0), functools.partial(Handler, directory=sys.argv[1]))
pathlib.Path(sys.argv[2]).write_text(str(server.server_port))
server.serve_forever()
PY
server_pid=$!
for _ in $(seq 1 200); do [[ -s "$portfile" ]] && break; sleep 0.05; done
[[ -s "$portfile" ]] || { echo "Fixture server did not start" >&2; exit 1; }
base="http://127.0.0.1:$(cat "$portfile")"

status=0
CONTEXTCLIP_RELEASE_BASE_URL="$base" CONTEXTCLIP_CACHE_DIR="$cache" \
  "$repo/scripts/install.sh" --check "two words" >"$output/stdout" 2>"$output/stderr" || status=$?
[[ "$status" == 7 ]] || { echo "Expected fixture exit 7, got $status" >&2; cat "$output/stderr" >&2; exit 1; }
[[ "$(cat "$output/stdout")" == $'--check\ntwo words' ]]
cmp <(printf 'fixture stderr\n') "$output/stderr"
cached="$cache/$asset-$digest"
[[ -f "$cached" && ! -L "$cached" && "$(stat -c '%a' -- "$cached")" == 700 ]]
[[ "$(stat -c '%a' -- "$cache")" == 700 ]]
[[ "$(find "$cache" -mindepth 1 -maxdepth 1 | wc -l)" == 1 ]]

status=0
CONTEXTCLIP_RELEASE_BASE_URL="$base/" CONTEXTCLIP_CACHE_DIR="$cache" \
  "$repo/scripts/install.sh" --check "two words" >"$output/stdout" 2>"$output/stderr" || status=$?
[[ "$status" == 7 ]]
[[ "$(find "$cache" -mindepth 1 -maxdepth 1 | wc -l)" == 1 ]]

link_cache="$temporary/link-cache"
mkdir -m 700 "$link_cache"
outside="$temporary/outside"
printf '#!/bin/sh\necho executed > "%s/ran"\n' "$temporary" > "$outside"
chmod 700 "$outside"
ln -s "$outside" "$link_cache/$asset-$digest"
if CONTEXTCLIP_RELEASE_BASE_URL="$base" CONTEXTCLIP_CACHE_DIR="$link_cache" \
  "$repo/scripts/install.sh" >"$output/stdout" 2>"$output/stderr"; then
  echo "Expected symlink cache entry to be refused" >&2
  exit 1
fi
[[ ! -e "$temporary/ran" ]]
cmp <(printf '#!/bin/sh\necho executed > "%s/ran"\n' "$temporary") "$outside"

if CONTEXTCLIP_RELEASE_BASE_URL="http://example.com" CONTEXTCLIP_CACHE_DIR="$temporary/never" \
  "$repo/scripts/install.sh" >"$output/stdout" 2>"$output/stderr"; then
  echo "Expected non-HTTPS release URL to be refused" >&2
  exit 1
fi
[[ ! -e "$temporary/never" ]]

printf 'tampered bytes\n' > "$release/$asset"
mismatch_cache="$temporary/mismatch-cache"
if CONTEXTCLIP_RELEASE_BASE_URL="$base" CONTEXTCLIP_CACHE_DIR="$mismatch_cache" \
  "$repo/scripts/install.sh" >"$output/stdout" 2>"$output/stderr"; then
  echo "Expected checksum mismatch to stop" >&2
  exit 1
fi
grep -q 'SHA-256 mismatch; it was not executed' "$output/stderr"
[[ ! -e "$mismatch_cache/$asset-$digest" ]]
[[ -z "$(find "$mismatch_cache" -mindepth 1 -maxdepth 1 -print -quit)" ]]

echo "Linux installer bootstrap smoke tests passed"
