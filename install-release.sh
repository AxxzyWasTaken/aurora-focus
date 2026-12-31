#!/usr/bin/env bash
# Download and install a prebuilt aurora-focus release from GitHub Releases.
# No Blood toolchain required.
#
#   curl -fsSL https://github.com/AxxzyWasTaken/aurora-focus/releases/latest/download/install-release.sh | bash
#   curl -fsSL https://github.com/AxxzyWasTaken/aurora-focus/releases/latest/download/install-release.sh | bash -s -- --no-start
#   AURORA_FOCUS_VERSION=v0.3.0 ./install-release.sh
set -euo pipefail

REPO="${AURORA_FOCUS_REPO:-AxxzyWasTaken/aurora-focus}"
VERSION="${AURORA_FOCUS_VERSION:-}"
NO_START=0
DRY_RUN=0

die() {
	echo "install-release: $*" >&2
	exit 1
}

usage() {
	cat <<'EOF'
Usage: install-release.sh [OPTIONS]

Download and install a prebuilt aurora-focus release from GitHub Releases.

Options:
  --version TAG   Install a specific release tag (e.g. v0.2.0); defaults to latest
  --no-start      Pass --no-start to install.sh (install files only)
  --dry-run       Print resolved release tag, architecture, and download URL without installing
  -h, --help      Show this help message

Environment:
  AURORA_FOCUS_VERSION  Same as --version
  AURORA_FOCUS_REPO     GitHub repo (default: AxxzyWasTaken/aurora-focus)
EOF
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--version)
		[[ $# -ge 2 ]] || die "--version requires a tag argument"
		shift
		VERSION="$1"
		;;
	--version=*)
		VERSION="${1#*=}"
		[[ -n "$VERSION" ]] || die "--version requires a tag argument"
		;;
	--no-start)
		NO_START=1
		;;
	--dry-run)
		DRY_RUN=1
		;;
	-h|--help)
		usage
		exit 0
		;;
	*)
		die "unknown option: $1 (try --help)"
		;;
	esac
	shift
done

os="$(uname -s)"
[[ "$os" == "Linux" ]] || die "unsupported OS: $os (Linux required)"

raw_arch="$(uname -m)"
case "$raw_arch" in
aarch64|arm64)
	ARCH="aarch64"
	;;
x86_64|amd64)
	ARCH="x86_64"
	;;
*)
	die "unsupported architecture: $raw_arch (supported: aarch64, x86_64)"
	;;
esac

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar >/dev/null 2>&1 || die "tar is required"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"

if [[ -n "$VERSION" ]]; then
	[[ "$VERSION" == v* ]] || VERSION="v${VERSION}"
else
	latest_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")" ||
		die "failed to resolve latest release for ${REPO}"
	VERSION="${latest_url##*/}"
	if [[ -z "$VERSION" || "$VERSION" == "releases" || "$VERSION" == "latest" ]]; then
		die "could not determine latest release tag from ${latest_url}"
	fi
fi

TARBALL="aurora-focus-${VERSION}-linux-${ARCH}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
TARBALL_URL="${BASE_URL}/${TARBALL}"
SUMS_URL="${BASE_URL}/SHA256SUMS.txt"

if [[ "$DRY_RUN" == "1" ]]; then
	echo "repo:    ${REPO}"
	echo "version: ${VERSION}"
	echo "arch:    ${ARCH}"
	echo "tarball: ${TARBALL_URL}"
	echo "sums:    ${SUMS_URL}"
	exit 0
fi

if [[ "$(id -u)" == "0" ]]; then
	die "run this as the desktop user, not root"
fi

TMPDIR_WORK="$(mktemp -d)"
cleanup() {
	rm -rf "$TMPDIR_WORK"
}
trap cleanup EXIT

echo "Downloading aurora-focus ${VERSION} (${ARCH})..."
curl -fsSL --retry 3 -o "${TMPDIR_WORK}/${TARBALL}" "${TARBALL_URL}" ||
	die "failed to download ${TARBALL_URL}"
curl -fsSL --retry 3 -o "${TMPDIR_WORK}/SHA256SUMS.txt" "${SUMS_URL}" ||
	die "failed to download ${SUMS_URL}"

echo "Verifying SHA-256 checksum..."
expected_line="$(grep -E "[[:space:]]${TARBALL}$" "${TMPDIR_WORK}/SHA256SUMS.txt" || true)"
[[ -n "$expected_line" ]] || die "${TARBALL} not found in SHA256SUMS.txt"
(cd "$TMPDIR_WORK" && printf '%s\n' "$expected_line" | sha256sum -c -) ||
	die "checksum verification failed for ${TARBALL}"

mkdir -p "${TMPDIR_WORK}/extract"
tar -xzf "${TMPDIR_WORK}/${TARBALL}" -C "${TMPDIR_WORK}/extract"

SRC_DIR="${TMPDIR_WORK}/extract/aurora-focus-${VERSION}-linux-${ARCH}"
if [[ ! -d "$SRC_DIR" ]]; then
	SRC_DIR="${TMPDIR_WORK}/extract"
fi
[[ -x "${SRC_DIR}/install.sh" ]] || die "install.sh not found in archive"
[[ -x "${SRC_DIR}/aurora-focus" ]] || die "aurora-focus binary not found in archive"

install_args=(--prebuilt "${SRC_DIR}/aurora-focus")
if [[ "$NO_START" == "1" ]]; then
	install_args+=(--no-start)
fi

exec "${SRC_DIR}/install.sh" "${install_args[@]}"
