#!/usr/bin/env bash
# install.sh — hardened Kleya release installer for https://dl.kleya.dev
#
# Contacts ONLY https://dl.kleya.dev (zero GitHub fallback; fails closed).
# Verifies BLAKE3 digests (b3sum) and/or Sigstore bundles (cosign) with no
# SHA-256 fallback, enforces Linux glibc >= 2.34 (Amazon Linux 2023 floor),
# and installs regular 0755 files atomically into a trusted bin_dir.

set -euo pipefail

readonly REPO="antstanley/kleya"
readonly DOWNLOAD_HOST="https://dl.kleya.dev"
readonly SIGNER_ISSUER="https://token.actions.githubusercontent.com"
readonly VERIFY_TIMEOUT="30s"
readonly MIN_GLIBC_MAJOR=2
readonly MIN_GLIBC_MINOR=34

VERSION=""
USE_PRE=false
WITH_LIST=""
BIN_DIR=""
DRY_RUN=false
TMPDIR=""
STAGED_FILES=()

cleanup() {
    if [[ -n "$TMPDIR" && -d "$TMPDIR" ]]; then
        rm -rf "$TMPDIR"
    fi
    if [[ ${#STAGED_FILES[@]} -gt 0 ]]; then
        for f in "${STAGED_FILES[@]}"; do
            if [[ -n "$f" && -e "$f" ]]; then
                rm -f "$f"
            fi
        done
    fi
}
trap cleanup EXIT INT TERM

print_help() {
    cat <<'EOF'
install.sh — install verified Kleya binaries from https://dl.kleya.dev

Usage:
  install.sh [OPTIONS]

Options:
  --version <tag>   Install a specific release tag (e.g. v0.1.0-rc.7 or 0.1.0)
  --pre             Install the latest prerelease (reads latest-prerelease.json)
  --with <list>     Comma-separated companion components to install alongside
                    kleya and kleyad: spaces, nodes, aws, enroll-aws, or all
  --bin-dir <dir>   Target installation directory (default: /usr/local/bin as
                    root, otherwise ~/.local/bin)
  --dry-run         Resolve target and version and print planned actions only
  -h, --help        Show this help message

Verification:
  Requires b3sum and/or cosign on PATH (both recommended). Refuses to install
  if neither is installed. Never falls back to SHA-256 or GitHub.
EOF
}

die() {
    echo "Error: $*" >&2
    exit 1
}

# Parse arguments
while [[ $# -gt 0 ]]; do
    case "$1" in
        --version)
            if [[ $# -lt 2 || -z "$2" ]]; then
                die "--version requires a release tag (e.g. --version v0.1.0-rc.7)"
            fi
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#*=}"
            [[ -n "$VERSION" ]] || die "--version requires a release tag"
            shift
            ;;
        --pre)
            USE_PRE=true
            shift
            ;;
        --with)
            if [[ $# -lt 2 || -z "$2" ]]; then
                die "--with requires a comma-separated list (spaces,nodes,aws,enroll-aws,all)"
            fi
            WITH_LIST="${WITH_LIST:+${WITH_LIST},}$2"
            shift 2
            ;;
        --with=*)
            val="${1#*=}"
            [[ -n "$val" ]] || die "--with requires a comma-separated list"
            WITH_LIST="${WITH_LIST:+${WITH_LIST},}${val}"
            shift
            ;;
        --bin-dir)
            if [[ $# -lt 2 || -z "$2" ]]; then
                die "--bin-dir requires a directory path"
            fi
            BIN_DIR="$2"
            shift 2
            ;;
        --bin-dir=*)
            BIN_DIR="${1#*=}"
            [[ -n "$BIN_DIR" ]] || die "--bin-dir requires a directory path"
            shift
            ;;
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        -h|--help)
            print_help
            exit 0
            ;;
        *)
            die "Unknown argument: $1 (try --help)"
            ;;
    esac
done

validate_version() {
    local version="$1"
    if [[ ! "$version" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$ ]]; then
        die "Invalid version '$version'. Expected vX.Y.Z or vX.Y.Z-prerelease."
    fi
}

if [[ "$USE_PRE" == true && -n "$VERSION" ]]; then
    die "--pre cannot be combined with --version"
fi

if [[ -n "$VERSION" ]]; then
    validate_version "$VERSION"
fi

# Resolve selected binaries (always kleya + kleyad, plus any --with components).
BINARIES=("kleya" "kleyad")
add_binary() {
    local candidate="$1" existing
    for existing in "${BINARIES[@]}"; do
        if [[ "$existing" == "$candidate" ]]; then
            return 0
        fi
    done
    BINARIES+=("$candidate")
}

if [[ -n "$WITH_LIST" ]]; then
    IFS=',' read -r -a with_items <<< "$WITH_LIST"
    for item in "${with_items[@]}"; do
        case "$item" in
            "") ;;
            spaces) add_binary "kleya-spaced" ;;
            nodes) add_binary "kleya-noded" ;;
            aws) add_binary "kleya-node-aws" ;;
            enroll-aws) add_binary "kleya-enroll-aws" ;;
            all)
                add_binary "kleya-spaced"
                add_binary "kleya-noded"
                add_binary "kleya-node-aws"
                add_binary "kleya-enroll-aws"
                ;;
            *)
                die "Unknown --with component '$item'. Valid values: spaces, nodes, aws, enroll-aws, all"
                ;;
        esac
    done
fi

# Maps executable name to Cargo package archive prefix (matches RELEASE_BINARIES
# in crates/kleya-cli/src/update/release.rs).
archive_pkg_for_bin() {
    case "$1" in
        kleya)            printf 'kleya-cli\n' ;;
        kleyad)           printf 'kleya-daemon\n' ;;
        kleya-noded)      printf 'node-daemon\n' ;;
        kleya-spaced)     printf 'space-daemon\n' ;;
        kleya-node-aws)   printf 'kleya-node-aws\n' ;;
        kleya-enroll-aws) printf 'kleya-enroll-aws\n' ;;
        *)                die "Unknown binary '$1'" ;;
    esac
}

# Detect OS and architecture (strictly the 3 supported release targets).
OS="$(uname -s)"
ARCH="$(uname -m)"
case "${OS}:${ARCH}" in
    Linux:x86_64)
        TARGET="x86_64-unknown-linux-gnu"
        ;;
    Linux:aarch64|Linux:arm64)
        TARGET="aarch64-unknown-linux-gnu"
        ;;
    Darwin:arm64|Darwin:aarch64)
        TARGET="aarch64-apple-darwin"
        ;;
    Darwin:x86_64)
        die "macOS x86_64 (Intel) is not supported. Only Apple Silicon (aarch64-apple-darwin) is supported."
        ;;
    *)
        die "Unsupported platform ${OS}/${ARCH}. Supported targets: x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu, aarch64-apple-darwin."
        ;;
esac

# Enforce Linux glibc >= 2.34 before downloading anything.
detect_glibc_version() {
    local raw=""
    if command -v getconf >/dev/null 2>&1; then
        raw="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
        if [[ "$raw" =~ glibc[[:space:]]+([0-9]+\.[0-9]+) ]]; then
            printf '%s\n' "${BASH_REMATCH[1]}"
            return 0
        fi
    fi
    if command -v ldd >/dev/null 2>&1; then
        raw="$(ldd --version 2>&1 | head -n 1 || true)"
        case "$raw" in
            *musl*) return 1 ;;
        esac
        if [[ "$raw" =~ ([0-9]+\.[0-9]+)[[:space:]]*$ ]]; then
            printf '%s\n' "${BASH_REMATCH[1]}"
            return 0
        fi
    fi
    return 1
}

if [[ "$OS" == "Linux" ]]; then
    GLIBC_VERSION="$(detect_glibc_version || true)"
    if [[ -z "$GLIBC_VERSION" ]]; then
        die "Could not detect GNU libc (glibc) version. Kleya Linux binaries require glibc >= ${MIN_GLIBC_MAJOR}.${MIN_GLIBC_MINOR} (musl is not supported)."
    fi
    GLIBC_MAJOR="${GLIBC_VERSION%%.*}"
    GLIBC_MINOR="${GLIBC_VERSION#*.}"
    GLIBC_MINOR="${GLIBC_MINOR%%.*}"
    if (( GLIBC_MAJOR < MIN_GLIBC_MAJOR || (GLIBC_MAJOR == MIN_GLIBC_MAJOR && GLIBC_MINOR < MIN_GLIBC_MINOR) )); then
        die "Detected glibc ${GLIBC_VERSION}, but Kleya Linux binaries require glibc >= ${MIN_GLIBC_MAJOR}.${MIN_GLIBC_MINOR} (compatible with Amazon Linux 2023)."
    fi
fi

# Verify required tools before making any network requests.
command -v curl >/dev/null 2>&1 || die "curl is required but not on PATH"
command -v tar >/dev/null 2>&1 || die "tar is required but not on PATH"

HAVE_B3SUM=false
HAVE_COSIGN=false
if command -v b3sum >/dev/null 2>&1; then
    HAVE_B3SUM=true
fi
if command -v cosign >/dev/null 2>&1; then
    HAVE_COSIGN=true
fi

if [[ "$HAVE_B3SUM" != true && "$HAVE_COSIGN" != true ]]; then
    echo "Error: Neither b3sum nor cosign is installed; refusing to install unverified binaries (SHA-256 fallback is disabled)." >&2
    echo "Install b3sum and/or cosign (both recommended) and re-run:" >&2
    echo "  Homebrew: brew install b3sum cosign" >&2
    echo "  Cargo:    cargo install b3sum --locked" >&2
    echo "  Cosign:   https://docs.sigstore.dev/cosign/system_config/installation/" >&2
    exit 1
fi

curl_fetch() {
    curl --proto '=https' --tlsv1.2 -fsSL "$@"
}

# Resolve target release version strictly from https://dl.kleya.dev.
if [[ -z "$VERSION" ]]; then
    if [[ "$USE_PRE" == true ]]; then
        POINTER="latest-prerelease.json"
    else
        POINTER="latest.json"
    fi
    echo "Fetching ${POINTER} from ${DOWNLOAD_HOST}..."
    POINTER_JSON="$(curl_fetch "${DOWNLOAD_HOST}/${POINTER}" 2>/dev/null || true)"
    VERSION="$(printf '%s\n' "$POINTER_JSON" | grep -oE '"version"[[:space:]]*:[[:space:]]*"[^"]+"' | head -n 1 | sed -E 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/' || true)"
    if [[ -z "$VERSION" ]]; then
        if [[ "$USE_PRE" != true ]]; then
            die "Could not determine latest version from ${DOWNLOAD_HOST}/${POINTER}. If only prereleases are published, pass --pre or --version <tag>."
        fi
        die "Could not determine latest prerelease version from ${DOWNLOAD_HOST}/${POINTER}."
    fi
    validate_version "$VERSION"
fi

# Release tags and download-host prefixes are always v-prefixed.
[[ "$VERSION" == v* ]] || VERSION="v${VERSION}"

# Determine install directory.
if [[ -n "$BIN_DIR" ]]; then
    case "$BIN_DIR" in
        "~") INSTALL_DIR="$HOME" ;;
        "~/"*) INSTALL_DIR="${HOME}/${BIN_DIR#~/}" ;;
        *) INSTALL_DIR="$BIN_DIR" ;;
    esac
elif [[ "$(id -u)" -eq 0 ]]; then
    INSTALL_DIR="/usr/local/bin"
else
    INSTALL_DIR="${HOME}/.local/bin"
fi

DOWNLOAD_BASE="${DOWNLOAD_HOST}/releases/${VERSION}"
SIGNER_IDENTITY="https://github.com/${REPO}/.github/workflows/release.yml@refs/tags/${VERSION}"

if [[ "$DRY_RUN" == true ]]; then
    echo "Dry run — no files will be downloaded or modified."
    echo "  Version:     ${VERSION}"
    echo "  Target:      ${TARGET}"
    echo "  Install dir: ${INSTALL_DIR}"
    echo "  Verifiers:   b3sum=${HAVE_B3SUM} cosign=${HAVE_COSIGN}"
    echo "  Manifest:    ${DOWNLOAD_BASE}/blake3.sum"
    for bin in "${BINARIES[@]}"; do
        pkg="$(archive_pkg_for_bin "$bin")"
        echo "  Binary:      ${bin} <- ${DOWNLOAD_BASE}/${pkg}-${TARGET}.tar.xz"
    done
    exit 0
fi

run_with_timeout() {
    if command -v timeout >/dev/null 2>&1; then
        timeout "$VERIFY_TIMEOUT" "$@"
    else
        "$@"
    fi
}

lookup_blake3_digest() {
    local sums_file="$1" target_name="$2"
    awk -v want="$target_name" '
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
    ' "$sums_file"
}

check_dir_not_group_world_writable() {
    local dir="$1" perms=""
    perms="$(ls -ld "$dir" | awk '{print $1}')"
    case "$perms" in
        ?????w*|????????w*)
            die "Install directory '${dir}' is group- or world-writable (${perms}); Kleya requires a trusted bin_dir (chmod 755 or 700)."
            ;;
    esac
}

echo "Installing Kleya ${VERSION} (${TARGET}): ${BINARIES[*]}"

TMPDIR="$(mktemp -d)"

# Download and optionally Sigstore-verify blake3.sum.
echo "Downloading blake3.sum..."
if ! curl_fetch -o "${TMPDIR}/blake3.sum" "${DOWNLOAD_BASE}/blake3.sum"; then
    die "Could not download blake3.sum for ${VERSION} from ${DOWNLOAD_BASE}"
fi

if [[ "$HAVE_COSIGN" == true ]]; then
    echo "Verifying blake3.sum Sigstore signature..."
    if ! curl_fetch -o "${TMPDIR}/blake3.sum.sigstore.bundle" "${DOWNLOAD_BASE}/blake3.sum.sigstore.bundle"; then
        die "Could not download blake3.sum.sigstore.bundle from ${DOWNLOAD_BASE}"
    fi
    run_with_timeout cosign verify-blob \
        --bundle "${TMPDIR}/blake3.sum.sigstore.bundle" \
        --certificate-identity "$SIGNER_IDENTITY" \
        --certificate-oidc-issuer "$SIGNER_ISSUER" \
        "${TMPDIR}/blake3.sum" >/dev/null \
        || die "Sigstore signature verification failed for blake3.sum"
fi

# Download and verify EVERY selected archive before unpacking or installing anything.
mkdir -p "${TMPDIR}/extract"
for bin in "${BINARIES[@]}"; do
    pkg="$(archive_pkg_for_bin "$bin")"
    archive="${pkg}-${TARGET}.tar.xz"
    member="${pkg}-${TARGET}/${bin}"

    echo "Downloading ${archive}..."
    if ! curl_fetch -o "${TMPDIR}/${archive}" "${DOWNLOAD_BASE}/${archive}"; then
        die "Could not download ${archive} for ${VERSION} from ${DOWNLOAD_BASE}"
    fi

    if [[ "$HAVE_B3SUM" == true ]]; then
        expected="$(lookup_blake3_digest "${TMPDIR}/blake3.sum" "$archive" || true)"
        if [[ -z "$expected" ]]; then
            die "blake3.sum for ${VERSION} does not list a valid 64-hex digest for ${archive}"
        fi
        actual="$(b3sum "${TMPDIR}/${archive}" | awk '{print tolower($1)}')"
        if [[ ! "$actual" =~ ^[0-9a-f]{64}$ || "$actual" != "$expected" ]]; then
            die "BLAKE3 verification failed for ${archive} (expected ${expected}, got ${actual:-<empty>})"
        fi
        echo "  Verified BLAKE3 digest for ${archive}"
    fi

    if [[ "$HAVE_COSIGN" == true ]]; then
        if ! curl_fetch -o "${TMPDIR}/${archive}.sigstore.bundle" "${DOWNLOAD_BASE}/${archive}.sigstore.bundle"; then
            die "Could not download ${archive}.sigstore.bundle from ${DOWNLOAD_BASE}"
        fi
        run_with_timeout cosign verify-blob \
            --bundle "${TMPDIR}/${archive}.sigstore.bundle" \
            --certificate-identity "$SIGNER_IDENTITY" \
            --certificate-oidc-issuer "$SIGNER_ISSUER" \
            "${TMPDIR}/${archive}" >/dev/null \
            || die "Sigstore signature verification failed for ${archive}"
        echo "  Verified Sigstore signature for ${archive}"
    fi

    tar -xJf "${TMPDIR}/${archive}" -C "${TMPDIR}/extract" "$member" \
        || die "Could not extract ${member} from ${archive}"
    extracted="${TMPDIR}/extract/${member}"
    if [[ ! -f "$extracted" || -L "$extracted" ]]; then
        die "Archive ${archive} did not contain a regular executable file at ${member}"
    fi
done

if [[ "$HAVE_COSIGN" != true ]]; then
    echo "Warning: cosign not found; BLAKE3 checksums verify integrity only and do not authenticate the release. Install cosign (https://docs.sigstore.dev/cosign/system_config/installation/) to verify Sigstore signatures." >&2
fi

# Validate and prepare trusted bin_dir.
if [[ -L "$INSTALL_DIR" ]]; then
    die "Install directory '${INSTALL_DIR}' is a symlink; Kleya requires a real directory for trusted bin_dir."
fi
mkdir -p "$INSTALL_DIR"
chmod go-w "$INSTALL_DIR" 2>/dev/null || true
check_dir_not_group_world_writable "$INSTALL_DIR"

# Install every binary atomically as a 0755 regular file (never a symlink).
for bin in "${BINARIES[@]}"; do
    pkg="$(archive_pkg_for_bin "$bin")"
    extracted="${TMPDIR}/extract/${pkg}-${TARGET}/${bin}"
    staged="$(mktemp "${INSTALL_DIR}/.${bin}.kleya-install.XXXXXX")"
    STAGED_FILES+=("$staged")
    cp "$extracted" "$staged"
    chmod 0755 "$staged"
    if [[ ! -f "$staged" || -L "$staged" ]]; then
        die "Refusing to install non-regular file for ${bin}"
    fi
    mv -f "$staged" "${INSTALL_DIR}/${bin}"
done

echo ""
echo "Installed Kleya ${VERSION} (${BINARIES[*]}) to ${INSTALL_DIR}"

if ! echo "$PATH" | tr ':' '\n' | grep -qx "$INSTALL_DIR"; then
    echo ""
    echo "Warning: ${INSTALL_DIR} is not in your PATH."
    echo "Add it by running:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    echo ""
    echo "To make this permanent, add the line above to your shell profile (~/.bashrc, ~/.zshrc, etc.)"
fi
