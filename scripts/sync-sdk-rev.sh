#!/usr/bin/env bash
#
# Lock this repo's iota-sdk-* crates to the versions the iota monorepo's Cargo.lock uses.
#
#   ./scripts/sync-sdk-rev.sh                  # sync to the monorepo rev pinned here
#   ./scripts/sync-sdk-rev.sh --check          # exit 1 if out of sync (CI)
#   ./scripts/sync-sdk-rev.sh --ref v1.37.0    # follow a tag/branch/sha instead
#   ./scripts/sync-sdk-rev.sh --with-monorepo  # bump the dev-dep rev to develop + sync
#
# Without --ref, the reference point is the monorepo rev this repo already
# pins for its dev-deps (test-cluster), so --check verifies internal
# consistency instead of chasing the develop tip. --with-monorepo defaults
# to develop because it deliberately moves that pin forward.
set -euo pipefail

MONO_REF=""
CHECK_ONLY=0
WITH_MONOREPO=0

while [ $# -gt 0 ]; do
  case "$1" in
    --check)         CHECK_ONLY=1 ;;
    --with-monorepo) WITH_MONOREPO=1 ;;
    --ref)           MONO_REF="${2:?--ref needs a value}"; shift ;;
    -h|--help)       sed -n '2,13p' "$0"; exit 0 ;;
    *)               echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

die() { echo "error: $*" >&2; exit 1; }

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || true)"
[ -n "$ROOT" ] || die "not inside a git repository"
MANIFEST="$ROOT/Cargo.toml"
LOCKFILE="$ROOT/Cargo.lock"
[ -f "$MANIFEST" ] || die "no Cargo.toml at $MANIFEST"
[ -f "$LOCKFILE" ] || die "no Cargo.lock at $LOCKFILE"

if [ -z "$MONO_REF" ]; then
  if [ "$WITH_MONOREPO" -eq 1 ]; then
    MONO_REF="develop"
  else
    PINNED_ALL="$(grep -E 'iotaledger/iota(\.git)?"' "$MANIFEST" \
      | grep -oE 'rev *= *"[0-9a-f]{40}"' | grep -oE '[0-9a-f]{40}' | sort -u)"
    PINNED_N="$(printf '%s\n' "$PINNED_ALL" | grep -c . || true)"
    [ "$PINNED_N" -le 1 ] || die "this repo pins $PINNED_N different monorepo revs; pass --ref"
    if [ "$PINNED_N" -eq 1 ]; then
      MONO_REF="$PINNED_ALL"
    else
      echo "warning: no monorepo rev pinned in $MANIFEST; falling back to develop" >&2
      MONO_REF="develop"
    fi
  fi
fi

RAW="https://raw.githubusercontent.com/iotaledger/iota/${MONO_REF}/Cargo.lock"
MONO_LOCK="$(curl -sfL "$RAW")" || die "cannot fetch $RAW"

CRATES_IO='"registry+https://github.com/rust-lang/crates.io-index"'

# Prints "name version" for each crates.io iota-sdk-* package of a Cargo.lock.
sdk_versions() {
  awk -v crates_io="$CRATES_IO" '
    function flush() { if (name ~ /^iota-sdk-/ && src == crates_io) print name, ver }
    /^\[\[package\]\]/ { flush(); name = ver = src = ""; next }
    $1 == "name"    { name = $3; gsub(/"/, "", name) }
    $1 == "version" { ver = $3; gsub(/"/, "", ver) }
    $1 == "source"  { src = $3 }
    END { flush() }
  ' | sort -u
}

# Prints each iota-sdk-* package of a Cargo.lock that does not come from crates.io.
non_crates_io_sdk() {
  awk -v crates_io="$CRATES_IO" '
    function flush() { if (name ~ /^iota-sdk-/ && src != crates_io) print name }
    /^\[\[package\]\]/ { flush(); name = src = ""; next }
    $1 == "name"   { name = $3; gsub(/"/, "", name) }
    $1 == "source" { src = $3 }
    END { flush() }
  ' | sort -u
}

NON_CRATES_IO="$(non_crates_io_sdk < "$LOCKFILE")"
[ -z "$NON_CRATES_IO" ] || die "iota-sdk-* packages not from crates.io in Cargo.lock: $(echo $NON_CRATES_IO)"

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
WANT="$TMP/want"
printf '%s\n' "$MONO_LOCK" | sdk_versions > "$WANT"
[ -s "$WANT" ] || die "no crates.io iota-sdk-* package in the $MONO_REF Cargo.lock"

# Prints "name have want" for each package locked here at another version than the monorepo's, or "missing".
mismatches() {
  sdk_versions < "$LOCKFILE" | awk '
    FNR == NR { want[$1] = $2; next }
    !($1 in want) { print $1, $2, "missing"; next }
    $2 != want[$1] { print $1, $2, want[$1] }
  ' "$WANT" -
}

versions_of() { awk '{ print $2 }' | sort -u | tr '\n' ' '; }

REF_LABEL="$MONO_REF"
printf '%s' "$MONO_REF" | grep -qE '^[0-9a-f]{40}$' && REF_LABEL="${MONO_REF:0:12} (pinned here)"
printf '%-40s : %s\n' "monorepo ${REF_LABEL} locks" "$(versions_of < "$WANT")"
printf '%-40s : %s\n' "this repo locks" "$(sdk_versions < "$LOCKFILE" | versions_of)"

if [ -z "$(mismatches)" ] && [ "$WITH_MONOREPO" -eq 0 ]; then
  echo "already in sync."
  exit 0
fi

if [ "$CHECK_ONLY" -eq 1 ]; then
  mismatches | awk '{ printf "  %s: %s here, %s in the monorepo\n", $1, $2, $3 }' >&2
  die "out of sync with $MONO_REF -- run ./scripts/sync-sdk-rev.sh"
fi

# Point each iota-sdk-* requirement in the manifest at the monorepo's version.
awk '
  FNR == NR { want[$1] = $2; next }
  /^iota-sdk-[a-z0-9-]+ *=/ && ($1 in want) && match($0, /"[0-9]+\.[0-9]+\.[0-9]+[^"]*"/) {
    $0 = substr($0, 1, RSTART) want[$1] substr($0, RSTART + RLENGTH - 1)
  }
  { print }
' "$WANT" "$MANIFEST" > "$TMP/manifest"
cp "$TMP/manifest" "$MANIFEST"

if [ "$WITH_MONOREPO" -eq 1 ]; then
  if printf '%s' "$MONO_REF" | grep -qE '^[0-9a-f]{40}$'; then
    MONO_SHA="$MONO_REF"
  else
    MONO_SHA="$(git ls-remote https://github.com/iotaledger/iota "refs/heads/${MONO_REF}" | awk '{print $1}')"
    if [ -z "$MONO_SHA" ]; then
      MONO_SHA="$(git ls-remote https://github.com/iotaledger/iota "refs/tags/${MONO_REF}" | awk '{print $1}')"
    fi
    [ -n "$MONO_SHA" ] || die "cannot resolve iotaledger/iota ref '${MONO_REF}'"
  fi

  if grep -E 'iotaledger/iota(\.git)?"' "$MANIFEST" | grep -q 'tag *= *"'; then
    die "monorepo deps use tag = \"...\"; convert them to rev = \"...\" by hand first"
  fi

  awk -v want="$MONO_SHA" '
    /iotaledger\/iota(\.git)?"/ { gsub(/rev *= *"[0-9a-f]+"/, "rev = \"" want "\"") }
    { print }
  ' "$MANIFEST" > "$TMP/manifest"
  cp "$TMP/manifest" "$MANIFEST"
  echo "updated monorepo rev      -> $MONO_SHA  (ref: $MONO_REF)"
fi

echo
echo "running: cargo update --workspace"
(cd "$ROOT" && cargo update --workspace)

# Repeat because a package cannot drop below what another locked iota-sdk-* package needs.
while [ -n "$(mismatches)" ]; do
  BEFORE="$(mismatches)"
  while read -r name have want; do
    (cd "$ROOT" && cargo update -p "$name@$have" --precise "$want" 2>/dev/null) || true
  done <<< "$BEFORE"
  if [ "$(mismatches)" = "$BEFORE" ]; then
    printf '%s\n' "$BEFORE" >&2
    die "cannot lock these versions; run cargo update -p <name> --precise <version> to see why"
  fi
done
echo "locked iota-sdk-* -> $(versions_of < "$WANT")"

echo
echo "next: cargo check --all-targets"
