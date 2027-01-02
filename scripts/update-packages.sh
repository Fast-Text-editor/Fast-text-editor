#!/usr/bin/env bash
# Refresh packaging manifests for a Fast Text GitHub release tag.
#
# Usage:
#   scripts/update-packages.sh v0.9.7
#
# Downloads the five published .sha256 files for the tag, validates the hashes
# and updates:
#   packaging/homebrew/fast-text.rb
#   packaging/scoop/fast-text.json
#   packaging/aur/PKGBUILD and packaging/aur/.SRCINFO
#   packaging/winget/*.yaml
#   flake.nix (version and per-system tarball SHA256)
#
# Requires bash, curl or wget, awk, grep, and the usual coreutils.

set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/update-packages.sh <tag>

Example:
  scripts/update-packages.sh v0.9.7

Environment:
  FAST_TEXT_REPO          GitHub repository (default: Fast-Text-editor/Fast-text-editor)
  FAST_TEXT_RELEASE_BASE  Base URL holding <tag>/<asset>.sha256
                          (default: https://github.com/<repo>/releases/download)
EOF
}

case "${1:-}" in
    -h|--help)
        usage
        exit 0
        ;;
esac

if [ "$#" -ne 1 ]; then
    usage >&2
    exit 2
fi

TAG="${1#refs/tags/}"
REPO="${FAST_TEXT_REPO:-Fast-Text-editor/Fast-text-editor}"
RELEASE_BASE="${FAST_TEXT_RELEASE_BASE:-https://github.com/${REPO}/releases/download}"

if ! printf '%s\n' "$TAG" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+([-.+][0-9A-Za-z.+-]+)?$'; then
    echo "error: tag must look like vX.Y.Z (got '$TAG')" >&2
    exit 2
fi
VERSION="${TAG#v}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/fast-text-packages.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --retry-delay 2 -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$dest" "$url"
    else
        echo "error: curl or wget is required to download release checksums" >&2
        exit 1
    fi
}

fetch_hash() {
    asset="$1"
    sha_file="${TMP_DIR}/${asset}.sha256"
    url="${RELEASE_BASE}/${TAG}/${asset}.sha256"
    if ! download "$url" "$sha_file"; then
        echo "error: could not download $url" >&2
        exit 1
    fi
    hash="$(grep -Eo '[0-9A-Fa-f]{64}' "$sha_file" | head -n 1 | tr 'A-F' 'a-f')"
    if ! printf '%s\n' "$hash" | grep -Eq '^[0-9a-f]{64}$'; then
        echo "error: no clean 64-character SHA256 found in $url" >&2
        exit 1
    fi
    printf '%s\n' "$hash"
}

sha_linux_x64="$(fetch_hash fast-text-x86_64-unknown-linux-gnu.tar.gz)"
sha_linux_arm64="$(fetch_hash fast-text-aarch64-unknown-linux-gnu.tar.gz)"
sha_macos_x64="$(fetch_hash fast-text-x86_64-apple-darwin.tar.gz)"
sha_macos_arm64="$(fetch_hash fast-text-aarch64-apple-darwin.tar.gz)"
sha_windows_x64="$(fetch_hash fast-text-x86_64-pc-windows-msvc.zip)"

# --- Homebrew --------------------------------------------------------------

rewrite_file() {
    file="$1"
    tmp="${file}.tmp.$$"
    cat > "$tmp"
    mv "$tmp" "$file"
}

FORMULA="${ROOT}/packaging/homebrew/fast-text.rb"
cat "$FORMULA" | awk \
    -v version="$VERSION" \
    -v sha_macos_arm64="$sha_macos_arm64" \
    -v sha_macos_x64="$sha_macos_x64" \
    -v sha_linux_arm64="$sha_linux_arm64" \
    -v sha_linux_x64="$sha_linux_x64" '
    /^[[:space:]]*version[[:space:]]+"/ {
        sub(/"[^"]*"/, "\"" version "\"")
        print
        next
    }
    /fast-text-aarch64-apple-darwin\.tar\.gz"/ { pending = sha_macos_arm64 }
    /fast-text-x86_64-apple-darwin\.tar\.gz"/ { pending = sha_macos_x64 }
    /fast-text-aarch64-unknown-linux-gnu\.tar\.gz"/ { pending = sha_linux_arm64 }
    /fast-text-x86_64-unknown-linux-gnu\.tar\.gz"/ { pending = sha_linux_x64 }
    /^[[:space:]]*sha256[[:space:]]+"/ {
        if (pending != "") {
            sub(/"[^"]*"/, "\"" pending "\"")
            pending = ""
        }
    }
    { print }
' | rewrite_file "$FORMULA"

# --- Scoop -----------------------------------------------------------------

SCOOP="${ROOT}/packaging/scoop/fast-text.json"
cat "$SCOOP" | awk \
    -v version="$VERSION" \
    -v hash="$sha_windows_x64" '
    /^[[:space:]]*"version"[[:space:]]*:/ {
        sub(/: *"[^"]*"/, ": \"" version "\"")
        print
        next
    }
    /^[[:space:]]*"hash"[[:space:]]*:[[:space:]]*"[0-9A-Fa-f]+"/ {
        sub(/"[0-9A-Fa-f]+"/, "\"" hash "\"")
        print
        next
    }
    /releases\/download\/v[0-9]/ {
        sub(/\/v[0-9][^\/]*\/fast-text-x86_64-pc-windows-msvc\.zip/, "/v" version "/fast-text-x86_64-pc-windows-msvc.zip")
        print
        next
    }
    { print }
' | rewrite_file "$SCOOP"

# --- AUR -------------------------------------------------------------------

PKGBUILD="${ROOT}/packaging/aur/PKGBUILD"
cat "$PKGBUILD" | awk \
    -v version="$VERSION" \
    -v sha_x64="$sha_linux_x64" \
    -v sha_arm64="$sha_linux_arm64" '
    /^pkgver=/ {
        print "pkgver=" version
        next
    }
    /^pkgrel=/ {
        print "pkgrel=1"
        next
    }
    /^sha256sums_x86_64=/ {
        print "sha256sums_x86_64=(\047" sha_x64 "\047)"
        next
    }
    /^sha256sums_aarch64=/ {
        print "sha256sums_aarch64=(\047" sha_arm64 "\047)"
        next
    }
    { print }
' | rewrite_file "$PKGBUILD"

update_srcinfo_fallback() {
    SRCINFO="${ROOT}/packaging/aur/.SRCINFO"
    cat "$SRCINFO" | awk \
        -v version="$VERSION" \
        -v sha_x64="$sha_linux_x64" \
        -v sha_arm64="$sha_linux_arm64" '
        /^[[:space:]]*pkgver = / {
            print "\tpkgver = " version
            next
        }
        /^[[:space:]]*pkgrel = / {
            print "\tpkgrel = 1"
            next
        }
        /^[[:space:]]*source_x86_64 = / {
            sub(/\/v[^\/]*\//, "/v" version "/")
            print
            next
        }
        /^[[:space:]]*source_aarch64 = / {
            sub(/\/v[^\/]*\//, "/v" version "/")
            print
            next
        }
        /^[[:space:]]*sha256sums_x86_64 = / {
            print "\tsha256sums_x86_64 = " sha_x64
            next
        }
        /^[[:space:]]*sha256sums_aarch64 = / {
            print "\tsha256sums_aarch64 = " sha_arm64
            next
        }
        { print }
    ' | rewrite_file "$SRCINFO"
}

if command -v makepkg >/dev/null 2>&1; then
    if (cd "${ROOT}/packaging/aur" && makepkg --printsrcinfo > "${TMP_DIR}/SRCINFO" 2>"${TMP_DIR}/makepkg.err"); then
        mv "${TMP_DIR}/SRCINFO" "${ROOT}/packaging/aur/.SRCINFO"
    else
        echo "warning: makepkg --printsrcinfo failed; updating .SRCINFO directly" >&2
        update_srcinfo_fallback
    fi
else
    update_srcinfo_fallback
fi

# --- WinGet ----------------------------------------------------------------

for file in "${ROOT}"/packaging/winget/*.yaml; do
    [ -f "$file" ] || continue
    cat "$file" | awk \
        -v version="$VERSION" \
        -v hash="$sha_windows_x64" '
        /^[[:space:]]*PackageVersion:/ {
            sub(/:.*$/, ": " version)
            print
            next
        }
        /^[[:space:]]*InstallerUrl:/ {
            sub(/\/releases\/download\/v[0-9][^\/]*\//, "/releases/download/v" version "/")
            print
            next
        }
        /^[[:space:]]*InstallerSha256:/ {
            sub(/:.*$/, ": " hash)
            print
            next
        }
        /^[[:space:]]*ReleaseNotesUrl:/ {
            sub(/\/releases\/tag\/v[^[:space:]]*/, "/releases/tag/v" version)
            print
            next
        }
        { print }
    ' | rewrite_file "$file"
done

# --- Nix flake ------------------------------------------------------------

FLAKE="${ROOT}/flake.nix"
cat "$FLAKE" | awk \
    -v version="$VERSION" \
    -v sha_linux_x64="$sha_linux_x64" \
    -v sha_linux_arm64="$sha_linux_arm64" \
    -v sha_macos_x64="$sha_macos_x64" \
    -v sha_macos_arm64="$sha_macos_arm64" '
    /^ *version = "[0-9]/ {
        sub(/"[^"]*"/, "\"" version "\"")
        print
        next
    }
    /target = "x86_64-unknown-linux-gnu"/ { pending = sha_linux_x64 }
    /target = "aarch64-unknown-linux-gnu"/ { pending = sha_linux_arm64 }
    /target = "x86_64-apple-darwin"/ { pending = sha_macos_x64 }
    /target = "aarch64-apple-darwin"/ { pending = sha_macos_arm64 }
    /sha256 = "[0-9a-f]+"/ {
        if (pending != "") {
            sub(/"[^"]*"/, "\"" pending "\"")
            pending = ""
        }
    }
    { print }
' | rewrite_file "$FLAKE"

echo "Updated packaging manifests for ${TAG}"
echo "  Homebrew macOS arm64: ${sha_macos_arm64}"
echo "  Homebrew macOS x64:   ${sha_macos_x64}"
echo "  Homebrew Linux arm64: ${sha_linux_arm64}"
echo "  Homebrew Linux x64:   ${sha_linux_x64}"
echo "  Scoop/WinGet Windows: ${sha_windows_x64}"
