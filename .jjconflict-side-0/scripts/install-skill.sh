#!/bin/sh
# install-skill.sh — install the using-kleya agent skill across coding agents.
#
# Downloads from https://dl.kleya.dev (no GitHub fallback) and optionally
# verifies the archive's BLAKE3 digest when b3sum is installed and blake3.sum
# is reachable for the target release.
#
# Reads agent home directories under $HOME to decide where to install:
#   ~/.claude/          -> ~/.claude/skills/using-kleya/SKILL.md
#   ~/.cursor/          -> ~/.cursor/skills/using-kleya/SKILL.md
#   ~/.config/opencode/ -> ~/.config/opencode/skills/using-kleya/SKILL.md
#   ~/.agents/          -> ~/.agents/skills/using-kleya/SKILL.md
#   ~/.codex/           -> ~/.codex/AGENTS.md  (appended between markers)
#
# If none are detected the installer falls back to ~/.claude/ — that's the
# most common target for the kleya audience and matches the upstream
# Claude Code convention.
#
# Usage:
#   install-skill.sh [--target=<list>] [--version=<tag>] [--pre] [--dry-run]
#   curl -fsSL https://dl.kleya.dev/install-skill.sh | sh
#   curl -fsSL https://dl.kleya.dev/install-skill.sh | sh -s -- --pre --target=claude,opencode

set -eu

DOWNLOAD_HOST="https://dl.kleya.dev"
SKILL_NAME="using-kleya"
# Replaced with the release tag by the release-skill workflow, so a published
# installer takes the skill from its own release. Left as is (e.g. run from a
# local clone or from the root URL), the script resolves latest.json (or
# latest-prerelease.json with --pre) on https://dl.kleya.dev.
VERSION_DEFAULT="__VERSION__"

TARGET_LIST=""
VERSION="$VERSION_DEFAULT"
VERSION_EXPLICIT=0
USE_PRE=0
DRY_RUN=0

print_help() {
    cat <<'EOF'
install-skill.sh — install the using-kleya skill across coding agents.

Options:
  --target=<list>     comma-separated subset of: claude, cursor, opencode, agents, codex, all
                      (default: autodetect from $HOME/.<dir>)
  --version=<tag>     take the skill from this release tag (default: the release
                      this installer was downloaded from; otherwise latest.json)
  --pre               resolve the latest prerelease from latest-prerelease.json
  --dry-run           print what would be installed without touching the filesystem
  -h, --help          show this message
EOF
}

log() { printf '  %s\n' "$*" >&2; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --target=*)  TARGET_LIST="${1#*=}"; shift ;;
        --target)
            [ "$#" -ge 2 ] || die "--target requires a value"
            TARGET_LIST="$2"; shift 2 ;;
        --version=*) VERSION="${1#*=}"; VERSION_EXPLICIT=1; shift ;;
        --version)
            [ "$#" -ge 2 ] || die "--version requires a tag"
            VERSION="$2"; VERSION_EXPLICIT=1; shift 2 ;;
        --pre)       USE_PRE=1; shift ;;
        --dry-run)   DRY_RUN=1; shift ;;
        -h|--help)   print_help; exit 0 ;;
        *)           die "unknown argument: $1 (try --help)" ;;
    esac
done

if [ "$USE_PRE" -eq 1 ] && [ "$VERSION_EXPLICIT" -eq 1 ]; then
    die "--pre cannot be combined with --version"
fi

# If --pre was explicitly passed, override any release-baked VERSION_DEFAULT.
if [ "$USE_PRE" -eq 1 ]; then
    VERSION="latest"
fi

# If the script wasn't substituted at release time, treat as latest. The
# placeholder is split here so that the release-time substitution, which
# replaces it in VERSION_DEFAULT above, leaves this test alone.
case "$VERSION" in
    "__VER""SION__"|"") VERSION="latest" ;;
esac

# ---------------------------------------------------------------------------
# Resolve targets
# ---------------------------------------------------------------------------

resolve_targets() {
    if [ -z "$TARGET_LIST" ]; then
        detected=""
        [ -d "$HOME/.claude" ]          && detected="${detected:+$detected }claude"
        [ -d "$HOME/.cursor" ]          && detected="${detected:+$detected }cursor"
        [ -d "$HOME/.config/opencode" ] && detected="${detected:+$detected }opencode"
        [ -d "$HOME/.agents" ]          && detected="${detected:+$detected }agents"
        [ -d "$HOME/.codex" ]           && detected="${detected:+$detected }codex"
        if [ -z "$detected" ]; then
            warn "no agent directories detected under \$HOME — defaulting to claude"
            detected="claude"
        fi
        echo "$detected"
    elif [ "$TARGET_LIST" = "all" ]; then
        echo "claude cursor opencode agents codex"
    else
        # Translate commas to spaces.
        echo "$TARGET_LIST" | tr ',' ' '
    fi
}

TARGETS=$(resolve_targets)

# ---------------------------------------------------------------------------
# Download + verify + extract the skill artifact
# ---------------------------------------------------------------------------

require_cmd() { command -v "$1" >/dev/null 2>&1 || die "$1 is required but not on PATH"; }
require_cmd curl
require_cmd unzip
require_cmd awk
require_cmd sed
require_cmd mkdir
require_cmd cp

curl_fetch() {
    curl --proto '=https' --tlsv1.2 -fsSL "$@"
}

if [ "$VERSION" = "latest" ]; then
    if [ "$USE_PRE" -eq 1 ]; then
        POINTER="latest-prerelease.json"
    else
        POINTER="latest.json"
    fi
    log "resolving version from $DOWNLOAD_HOST/$POINTER"
    POINTER_JSON=$(curl_fetch "$DOWNLOAD_HOST/$POINTER" 2>/dev/null || true)
    VERSION=$(printf '%s\n' "$POINTER_JSON" \
        | grep -oE '"version"[[:space:]]*:[[:space:]]*"[^"]+"' \
        | head -n 1 \
        | sed -E 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/' || true)
    if [ -z "$VERSION" ]; then
        if [ "$USE_PRE" -eq 0 ]; then
            die "could not determine latest version from $DOWNLOAD_HOST/$POINTER (try --pre or --version=<tag>)"
        fi
        die "could not determine latest prerelease version from $DOWNLOAD_HOST/$POINTER"
    fi
fi

# Release prefixes on dl.kleya.dev are always v-prefixed.
case "$VERSION" in
    v*) ;;
    *)  VERSION="v$VERSION" ;;
esac

case "$VERSION" in
    -*|*[!A-Za-z0-9._+-]*)
        die "invalid release version: $VERSION" ;;
esac

RELEASE_BASE="$DOWNLOAD_HOST/releases/$VERSION"
URL="$RELEASE_BASE/$SKILL_NAME.skill"

TMP=$(mktemp -d 2>/dev/null || mktemp -d -t kleya-skill)
trap 'rm -rf "$TMP"' EXIT INT TERM

lookup_blake3_digest() {
    awk -v want="$2" '
        {
            if (match($0, /^[0-9A-Fa-f]{64} [ *]/)) {
                digest = tolower(substr($0, 1, 64))
                name = substr($0, 67)
                sub(/\r$/, "", name)
                if (name == want) {
                    print digest
                    found = 1
                    exit 0
                }
            }
        }
        END { if (!found) exit 1 }
    ' "$1"
}

log "downloading $URL"
if [ "$DRY_RUN" -eq 0 ]; then
    curl_fetch "$URL" -o "$TMP/skill.zip" \
        || die "failed to download $URL"
    if command -v b3sum >/dev/null 2>&1; then
        if curl_fetch "$RELEASE_BASE/blake3.sum" -o "$TMP/blake3.sum" 2>/dev/null; then
            expected=$(lookup_blake3_digest "$TMP/blake3.sum" "$SKILL_NAME.skill" || true)
            if [ -n "$expected" ]; then
                actual=$(b3sum "$TMP/skill.zip" | awk '{print tolower($1)}')
                if [ "$actual" != "$expected" ]; then
                    die "BLAKE3 verification failed for $SKILL_NAME.skill (expected $expected, got $actual)"
                fi
                log "verified BLAKE3 digest for $SKILL_NAME.skill"
            else
                warn "blake3.sum did not list $SKILL_NAME.skill; skipping BLAKE3 check"
            fi
        else
            warn "blake3.sum not reachable at $RELEASE_BASE/blake3.sum; skipping BLAKE3 check"
        fi
    fi
    unzip -q "$TMP/skill.zip" -d "$TMP/extracted" \
        || die "failed to unzip $TMP/skill.zip"
fi
SKILL_SRC="$TMP/extracted/$SKILL_NAME"

# ---------------------------------------------------------------------------
# Install helpers
# ---------------------------------------------------------------------------

# Strip a leading YAML frontmatter block (delimited by `---` lines) from $1
# on stdout. If there's no frontmatter, the file passes through unchanged.
strip_frontmatter() {
    awk '
        BEGIN { in_fm = 0; saw_fm = 0; line = 0 }
        {
            line++
            if (line == 1 && $0 == "---") { in_fm = 1; saw_fm = 1; next }
            if (in_fm && $0 == "---")     { in_fm = 0; next }
            if (in_fm)                    { next }
            print
        }
    ' "$1"
}

install_skill_dir() {
    label="$1"
    dest_dir="$2"
    dest="$dest_dir/SKILL.md"
    log "$label: installing to $dest"
    if [ "$DRY_RUN" -eq 0 ]; then
        mkdir -p "$dest_dir"
        cp "$SKILL_SRC/SKILL.md" "$dest"
    fi
}

install_codex() {
    agents="$HOME/.codex/AGENTS.md"
    marker_start="<!-- BEGIN: $SKILL_NAME skill (managed by install-skill.sh) -->"
    marker_end="<!-- END: $SKILL_NAME skill -->"
    log "codex: updating $agents (between idempotent markers)"
    if [ "$DRY_RUN" -eq 1 ]; then return; fi
    mkdir -p "$HOME/.codex"
    tmp=$(mktemp)
    if [ -f "$agents" ]; then
        # Drop any existing managed block AND any trailing blank lines, so
        # the rebuild produces byte-identical output on every run.
        awk -v s="$marker_start" -v e="$marker_end" '
            $0 == s { skip = 1; next }
            $0 == e { skip = 0; next }
            skip    { next }
            /./     { for (i = 0; i < bc; i++) print ""; bc = 0; print; next }
                    { bc++ }
        ' "$agents" > "$tmp"
    fi
    {
        if [ -s "$tmp" ]; then echo; fi
        echo "$marker_start"
        strip_frontmatter "$SKILL_SRC/SKILL.md"
        echo "$marker_end"
    } >> "$tmp"
    mv "$tmp" "$agents"
}

# ---------------------------------------------------------------------------
# Run
# ---------------------------------------------------------------------------

log "kleya skill installer (version=$VERSION, targets:$TARGETS)"

for target in $TARGETS; do
    case "$target" in
        claude)   install_skill_dir "claude"   "$HOME/.claude/skills/$SKILL_NAME" ;;
        cursor)   install_skill_dir "cursor"   "$HOME/.cursor/skills/$SKILL_NAME" ;;
        opencode) install_skill_dir "opencode" "$HOME/.config/opencode/skills/$SKILL_NAME" ;;
        agents)   install_skill_dir "agents"   "$HOME/.agents/skills/$SKILL_NAME" ;;
        codex)    install_codex ;;
        "")       ;;
        *)        warn "unknown target '$target' (skipping)" ;;
    esac
done

log "done. restart your agent for changes to take effect."
