#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Usage: install-plugin.sh [--dry-run] [--user] [--system] [--bridge-user NAME]

Installs the built OpenSoundcard CoreAudio HAL driver and provisions the
manager bridge for one macOS user.

The driver (running as _coreaudiod) only trusts the shared bridge directory
/tmp/opensoundcard when that user owns it. The installer writes the user's UID
into the bundle's Info.plist (OpenSoundcardBridgeUID) and re-signs the bundle
ad hoc. The manager app, running as that user, creates the directory (0700)
with an inheritable ACL for itself and _coreaudiod.

Defaults to the system HAL plug-in directory:
  /Library/Audio/Plug-Ins/HAL

Options:
  --dry-run   Print actions without copying files.
  --user      Install to ~/Library/Audio/Plug-Ins/HAL.
  --system    Install to /Library/Audio/Plug-Ins/HAL. This usually needs sudo.
  --bridge-user NAME
              User who runs OpenSoundcard Manager. Defaults to $SUDO_USER when
              run with sudo, else the current user.

Environment overrides:
  OSC_BUILD_DIR   Build directory containing OpenSoundcard.driver.
  OSC_HAL_DIR     HAL plug-in install directory.
USAGE
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
BUNDLE_NAME="OpenSoundcard.driver"
BUILD_ROOT="${OSC_BUILD_DIR:-$REPO_ROOT/target/macos}"
SOURCE_BUNDLE="$BUILD_ROOT/$BUNDLE_NAME"
INSTALL_DIR="${OSC_HAL_DIR:-/Library/Audio/Plug-Ins/HAL}"
DRY_RUN=0
BRIDGE_USER=""
BRIDGE_DIR="/tmp/opensoundcard"
BRIDGE_UID_KEY="OpenSoundcardBridgeUID"

while [[ $# -gt 0 ]]; do
	case "$1" in
	--dry-run)
		DRY_RUN=1
		;;
	--user)
		INSTALL_DIR="$HOME/Library/Audio/Plug-Ins/HAL"
		;;
	--system)
		INSTALL_DIR="/Library/Audio/Plug-Ins/HAL"
		;;
	--bridge-user)
		if [[ $# -lt 2 ]]; then
			echo "error: --bridge-user needs a user name" >&2
			exit 1
		fi
		BRIDGE_USER="$2"
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		echo "error: unknown argument: $1" >&2
		usage >&2
		exit 1
		;;
	esac
	shift
done

DEST_BUNDLE="$INSTALL_DIR/$BUNDLE_NAME"
TEMP_BUNDLE="$INSTALL_DIR/.$BUNDLE_NAME.tmp"

run() {
	if [[ "$DRY_RUN" -eq 1 ]]; then
		printf 'dry-run:'
		printf ' %q' "$@"
		printf '\n'
		return 0
	fi

	"$@"
}

run_with_optional_sudo() {
	if [[ "$DRY_RUN" -eq 1 ]]; then
		run "$@"
		return 0
	fi

	if [[ "$INSTALL_DIR" != /Library/* || (-d "$INSTALL_DIR" && -w "$INSTALL_DIR") ]]; then
		"$@"
		return 0
	fi

	echo "Using sudo because $INSTALL_DIR is not writable by the current user."
	sudo "$@"
}

if [[ ! -d "$SOURCE_BUNDLE" ]]; then
	echo "error: built bundle not found: $SOURCE_BUNDLE" >&2
	echo "Run: $SCRIPT_DIR/build-macos.sh" >&2
	exit 1
fi

if [[ -z "$BRIDGE_USER" ]]; then
	if [[ "$(id -u)" -eq 0 && -n "${SUDO_USER:-}" ]]; then
		BRIDGE_USER="$SUDO_USER"
	else
		BRIDGE_USER="$(id -un)"
	fi
fi

if ! BRIDGE_UID="$(id -u "$BRIDGE_USER" 2>/dev/null)"; then
	echo "error: unknown bridge user: $BRIDGE_USER" >&2
	exit 1
fi
if [[ "$BRIDGE_UID" -eq 0 || "$BRIDGE_USER" == "_coreaudiod" ]]; then
	echo "error: bridge user must be the macOS user who runs the manager, not $BRIDGE_USER" >&2
	echo "Use --bridge-user NAME." >&2
	exit 1
fi

if [[ "$INSTALL_DIR" == /Library/* ]]; then
	echo "Installing to the system HAL directory. macOS usually requires sudo here."
fi
echo "Provisioning bridge for user $BRIDGE_USER (uid $BRIDGE_UID)."

run_with_optional_sudo mkdir -p "$INSTALL_DIR"
run_with_optional_sudo rm -rf "$TEMP_BUNDLE"
run_with_optional_sudo cp -R "$SOURCE_BUNDLE" "$TEMP_BUNDLE"
run_with_optional_sudo plutil -replace "$BRIDGE_UID_KEY" -integer "$BRIDGE_UID" \
	"$TEMP_BUNDLE/Contents/Info.plist"
run_with_optional_sudo codesign --force --sign - "$TEMP_BUNDLE"
run_with_optional_sudo codesign --verify --deep --strict "$TEMP_BUNDLE"
run_with_optional_sudo rm -rf "$DEST_BUNDLE"
run_with_optional_sudo mv "$TEMP_BUNDLE" "$DEST_BUNDLE"

# A bridge directory owned by anyone else blocks the manager and is never
# trusted by the driver. Report it; do not delete another user's files.
if [[ -e "$BRIDGE_DIR" || -L "$BRIDGE_DIR" ]]; then
	bridge_owner_uid="$(/usr/bin/stat -f %u "$BRIDGE_DIR")"
	if [[ -L "$BRIDGE_DIR" || "$bridge_owner_uid" != "$BRIDGE_UID" ]]; then
		echo "warning: $BRIDGE_DIR is not a directory owned by $BRIDGE_USER." >&2
		echo "Remove it, then relaunch OpenSoundcard Manager." >&2
	fi
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
	install_status="Would install"
	"$SCRIPT_DIR/restart-coreaudiod.sh" --dry-run
else
	install_status="Installed"
	"$SCRIPT_DIR/restart-coreaudiod.sh"
fi

cat <<EOF
$install_status: $DEST_BUNDLE
Bridge user: $BRIDGE_USER (uid $BRIDGE_UID)

Verify:
  system_profiler SPAudioDataType | grep -A8 -i OpenSoundcard
  $SCRIPT_DIR/check-bridge.sh
EOF
