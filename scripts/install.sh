#!/usr/bin/env bash
# Download, verify and run the native ContextClip installer on Linux x64.
set -euo pipefail
umask 077

default_base="https://github.com/JoseGomis299/contextclip/releases/latest/download"
base="${CONTEXTCLIP_RELEASE_BASE_URL:-$default_base}"
base="${base%/}"
if [[ ! "$base" =~ ^https://[^[:space:]]+ && ! "$base" =~ ^http://127\.0\.0\.1(:[0-9]+)?(/.*)?$ ]]; then
  echo "Release base URL must use HTTPS (or loopback HTTP for local tests)." >&2
  exit 1
fi

if [[ -n "${CONTEXTCLIP_CACHE_DIR:-}" ]]; then
  [[ "$CONTEXTCLIP_CACHE_DIR" = /* ]] || { echo "CONTEXTCLIP_CACHE_DIR must be an absolute path." >&2; exit 1; }
  cache="$CONTEXTCLIP_CACHE_DIR"
else
  home="${HOME:-}"
  [[ -n "$home" && "$home" = /* ]] || { echo "HOME must be an absolute path." >&2; exit 1; }
  xdg="${XDG_CACHE_HOME:-}"
  if [[ -z "$xdg" || "$xdg" != /* ]]; then xdg="$home/.cache"; fi
  cache="$xdg/contextclip/npm-cache"
fi

for command in sha256sum mktemp stat; do
  command -v "$command" >/dev/null 2>&1 || { echo "Required tool not found: $command" >&2; exit 1; }
done
if command -v curl >/dev/null 2>&1; then
  fetch() { curl --fail --silent --show-error --location --max-time 1800 --output "$2" -- "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget --quiet --output-document="$2" --timeout=1800 -- "$1"; }
else
  echo "curl or wget is required to download ContextClip." >&2
  exit 1
fi

if [[ -L "$cache" || (-e "$cache" && ! -d "$cache") ]]; then
  echo "Installer cache must be a directory, not a link: $cache" >&2
  exit 1
fi
mkdir -p -- "$cache"
if [[ -L "$cache" || ! -O "$cache" ]]; then
  echo "Installer cache must be an owned directory: $cache" >&2
  exit 1
fi
chmod 700 -- "$cache" 2>/dev/null || { echo "Cannot secure installer cache: $cache" >&2; exit 1; }

asset="contextclip-installer-linux-x64"
checksum="$(mktemp "$cache/.checksum.XXXXXX")"
temporary=""
cleanup() {
  rm -f -- "$checksum"
  if [[ -n "$temporary" ]]; then rm -f -- "$temporary"; fi
}
trap cleanup EXIT

fetch "$base/$asset.sha256" "$checksum"
read -r digest _ < "$checksum" || true
if [[ ! "${digest:-}" =~ ^[0-9a-fA-F]{64}$ ]]; then
  echo "Published installer SHA-256 is malformed." >&2
  exit 1
fi
digest="${digest,,}"

cached="$cache/$asset-$digest"
if [[ -L "$cached" || (-e "$cached" && ! -f "$cached") ]]; then
  echo "Refusing unsafe installer cache entry: $cached" >&2
  exit 1
fi
if [[ ! -f "$cached" ]] || ! printf '%s  %s\n' "$digest" "$cached" | sha256sum --check --status; then
  temporary="$(mktemp "$cache/.download.XXXXXX")"
  fetch "$base/$asset" "$temporary"
  if [[ ! -f "$temporary" || -L "$temporary" ]] || ! printf '%s  %s\n' "$digest" "$temporary" | sha256sum --check --status; then
    echo "Installer SHA-256 mismatch; it was not executed." >&2
    exit 1
  fi
  chmod 700 -- "$temporary"
  mv -f -- "$temporary" "$cached"
  temporary=""
fi
if [[ ! -f "$cached" || -L "$cached" ]] || [[ "$(stat -c '%u' -- "$cached")" != "$(id -u)" ]] \
  || [[ "$(stat -c '%a' -- "$cached")" != "700" ]] \
  || ! printf '%s  %s\n' "$digest" "$cached" | sha256sum --check --status; then
  echo "Cached installer verification failed." >&2
  exit 1
fi

rm -f -- "$checksum"
trap - EXIT
set +e
"$cached" "$@"
status=$?
set -e
exit "$status"
