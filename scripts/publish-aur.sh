#!/usr/bin/env bash
# Create or update the `fast-text-bin` package on the Arch User Repository.
#
# AUR does not accept API/token pushes and has no "create package" web form:
# the first push of PKGBUILD/.SRCINFO over SSH to
# ssh://aur@aur.archlinux.org/fast-text-bin.git creates the package.
# Later releases are published automatically by GitHub Actions
# (release.yml / publish-packages.yml, KSXGitHub/github-actions-deploy-aur)
# once these repository secrets exist:
#   AUR_USERNAME, AUR_EMAIL, AUR_SSH_PRIVATE_KEY
#
# Usage:
#   scripts/publish-aur.sh [--key PATH] [--workdir DIR] [--email ADDRESS] [--yes]
#
# Before running, register the printed SSH public key in your AUR account:
#   https://aur.archlinux.org/account -> SSH Public Key

set -euo pipefail

KEY="${HOME}/.ssh/aur_fasttext"
WORKDIR=""
EMAIL=""
ASSUME_YES=0

usage() {
    cat <<'EOF'
Usage: scripts/publish-aur.sh [options]

Options:
  --key PATH      SSH private key to use (default: ~/.ssh/aur_fasttext)
  --workdir DIR   Directory to clone the AUR repo into
                  (default: a temp dir, removed on success)
  --email ADDR    Committer email for the AUR commit (default: git config)
  --yes           Do not prompt before pushing
  -h, --help      Show this help

Prerequisite: add the printed public key to your AUR account first:
  https://aur.archlinux.org/account -> SSH Public Key
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --key) KEY="$2"; shift 2 ;;
        --workdir) WORKDIR="$2"; shift 2 ;;
        --email) EMAIL="$2"; shift 2 ;;
        --yes) ASSUME_YES=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

command -v git >/dev/null 2>&1 || { echo "error: git is required" >&2; exit 1; }
command -v ssh-keygen >/dev/null 2>&1 || { echo "error: ssh-keygen is required" >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "error: curl is required" >&2; exit 1; }

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PKGDIR="${ROOT}/packaging/aur"
AUR_URL="ssh://aur@aur.archlinux.org/fast-text-bin.git"
PKG_URL="https://aur.archlinux.org/packages/fast-text-bin"

[ -f "${PKGDIR}/PKGBUILD" ] || { echo "error: ${PKGDIR}/PKGBUILD not found" >&2; exit 1; }
[ -f "${PKGDIR}/.SRCINFO" ] || { echo "error: ${PKGDIR}/.SRCINFO not found" >&2; exit 1; }

# --- SSH key -----------------------------------------------------------------

if [ ! -f "$KEY" ]; then
    mkdir -p "$(dirname "$KEY")"
    echo "Generating SSH key: $KEY"
    ssh-keygen -t ed25519 -f "$KEY" -N "" -C "fast-text-aur"
fi
chmod 600 "$KEY"
PUBKEY="${KEY}.pub"

echo
echo "Add this public key to your AUR account (My Account -> SSH Public Key):"
echo "------------------------------------------------------------------------"
cat "$PUBKEY"
echo "------------------------------------------------------------------------"

if [ "$ASSUME_YES" -ne 1 ]; then
    printf "Press Enter once the key above is added to your AUR account... "
    read -r _
fi

# --- Clone (empty/nonexistent package clones as an empty repo) ---------------

TMP_CLONE=0
if [ -z "$WORKDIR" ]; then
    WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/fast-text-aur.XXXXXX")"
    TMP_CLONE=1
fi
CLONE_DIR="${WORKDIR}/fast-text-bin"
mkdir -p "$WORKDIR"

cleanup() {
    if [ "$TMP_CLONE" -eq 1 ]; then
        rm -rf "$WORKDIR"
    fi
}
trap cleanup EXIT

export GIT_SSH_COMMAND="ssh -i ${KEY} -o IdentitiesOnly=yes"

if [ -d "${CLONE_DIR}/.git" ]; then
    echo "Updating existing clone in ${CLONE_DIR}"
    git -C "$CLONE_DIR" fetch origin
    git -C "$CLONE_DIR" reset --hard origin/master 2>/dev/null || true
else
    echo "Cloning ${AUR_URL} (empty output is expected for a new package)"
    git clone "$AUR_URL" "$CLONE_DIR"
fi

# --- Stage PKGBUILD + .SRCINFO ------------------------------------------------

cp "${PKGDIR}/PKGBUILD" "${CLONE_DIR}/PKGBUILD"
cp "${PKGDIR}/.SRCINFO" "${CLONE_DIR}/.SRCINFO"

cd "$CLONE_DIR"
git add PKGBUILD .SRCINFO
if git diff --cached --quiet; then
    echo "PKGBUILD and .SRCINFO are already up to date on AUR."
    exit 0
fi

VERSION="$(sed -n 's/^pkgver=//p' PKGBUILD | head -n 1)"
git config user.name "${AUR_USERNAME:-$(git config user.name || echo fast-text)}"
git config user.email "${EMAIL:-$(git config user.email || echo fast-text@localhost)}"
git commit -m "fast-text-bin ${VERSION:-update}"

if [ "$ASSUME_YES" -ne 1 ]; then
    printf "Push to AUR now? [y/N] "
    read -r answer
    case "$answer" in
        y|Y|yes|YES) ;;
        *) echo "Aborted. The commit is ready in ${CLONE_DIR}." >&2; trap - EXIT; exit 1 ;;
    esac
fi

git push origin HEAD:master

echo
echo "Published. Verify at: ${PKG_URL}"
if curl -fsS -o /dev/null "$PKG_URL" 2>/dev/null; then
    echo "AUR package page is live."
else
    echo "AUR may take a minute to index the new package; re-check ${PKG_URL}"
fi

echo
echo "Next: add these repository secrets so GitHub Actions keeps AUR updated"
echo "on future releases (Settings -> Secrets and variables -> Actions):"
echo "  AUR_USERNAME        your AUR username"
echo "  AUR_EMAIL           the commit email used above"
echo "  AUR_SSH_PRIVATE_KEY contents of ${KEY}"
