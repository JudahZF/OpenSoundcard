#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Usage: uninstall-plugin.sh [--dry-run] [--user] [--system]

Removes the installed OpenSoundcard CoreAudio HAL driver, the shared bridge
directory (/tmp/opensoundcard) and the driver's persisted config copy in the
_coreaudiod cache directory.

Defaults to the system HAL plug-in directory:
  /Library/Audio/Plug-Ins/HAL

Options:
  --dry-run   Print actions without removing files.
  --user      Remove from ~/Library/Audio/Plug-Ins/HAL.
  --system    Remove from /Library/Audio/Plug-Ins/HAL. This usually needs sudo.

Environment overrides:
  OSC_HAL_DIR   HAL plug-in install directory.
USAGE
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUNDLE_NAME="OpenSoundcard.driver"
INSTALL_DIR="${OSC_HAL_DIR:-/Library/Audio/Plug-Ins/HAL}"
DRY_RUN=0
BRIDGE_DIR="/tmp/opensoundcard"
PERSISTED_CONFIG_NAME="org.opensoundcard.manager_control"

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

	if [[ ! -e "$DEST_BUNDLE" || -w "$INSTALL_DIR" ]]; then
		"$@"
		return 0
	fi

	echo "Using sudo because $INSTALL_DIR is not writable by the current user."
	sudo "$@"
}

if [[ "$INSTALL_DIR" == /Library/* ]]; then
	echo "Removing from the system HAL directory. macOS usually requires sudo here."
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
	run rm -rf "$DEST_BUNDLE"
	echo "Would remove: $DEST_BUNDLE"
elif [[ ! -e "$DEST_BUNDLE" ]]; then
	echo "No installed bundle found at: $DEST_BUNDLE"
else
	run_with_optional_sudo rm -rf "$DEST_BUNDLE"
	echo "Removed: $DEST_BUNDLE"
fi

# Clean up and restart even when the bundle is already gone, so a second run
# completes an uninstall whose restart failed.
# The persisted copy lives in _coreaudiod's per-user cache directory.
if [[ "$DRY_RUN" -eq 1 ]]; then
	echo "dry-run: sudo -u _coreaudiod sh -c 'rm -f \"\$(getconf DARWIN_USER_CACHE_DIR)$PERSISTED_CONFIG_NAME\"'"
else
	sudo -u _coreaudiod /bin/sh -c \
		'cache_dir="$(/usr/bin/getconf DARWIN_USER_CACHE_DIR)" && /bin/rm -f "${cache_dir}$1"' \
		sh "$PERSISTED_CONFIG_NAME" ||
		echo "warning: could not remove the persisted driver config." >&2
fi

# Only clean up our own IPC entries. Never recursively remove a shared path.
if [[ ! -L "$BRIDGE_DIR" && -d "$BRIDGE_DIR" && -O "$BRIDGE_DIR" ]]; then
	run rm -f "$BRIDGE_DIR"/{manager_control,manager_status,pcm_bridge,output_pcm_bridge}
	run rmdir "$BRIDGE_DIR" || echo "Leaving nonempty $BRIDGE_DIR in place." >&2
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
	"$SCRIPT_DIR/restart-coreaudiod.sh" --dry-run
else
	"$SCRIPT_DIR/restart-coreaudiod.sh"
fi

cat <<EOF

Verify removal:
  system_profiler SPAudioDataType | grep -A8 -i OpenSoundcard
EOF
