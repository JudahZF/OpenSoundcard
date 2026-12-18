#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Usage: check-bridge.sh

Read-only check of the OpenSoundcard manager <-> HAL driver bridge for the
current user. Run it as the user who runs OpenSoundcard Manager, with the
manager open. Exits non-zero when a check fails.

Environment overrides:
  OSC_HAL_DIR   HAL plug-in install directory.
USAGE
}

if [[ $# -gt 0 ]]; then
	usage
	[[ "$1" == "-h" || "$1" == "--help" ]] && exit 0
	exit 1
fi

BUNDLE="${OSC_HAL_DIR:-/Library/Audio/Plug-Ins/HAL}/OpenSoundcard.driver"
BRIDGE_DIR="/tmp/opensoundcard"
MY_UID="$(id -u)"
MY_USER="$(id -un)"
failures=0

pass() { printf 'ok    %s\n' "$1"; }
fail() {
	printf 'FAIL  %s\n' "$1"
	failures=$((failures + 1))
}

if [[ -d "$BUNDLE" ]]; then
	pass "driver installed: $BUNDLE"
else
	fail "driver not installed: $BUNDLE"
fi

bridge_uid="$(plutil -extract OpenSoundcardBridgeUID raw "$BUNDLE/Contents/Info.plist" 2>/dev/null || true)"
if [[ "$bridge_uid" == "$MY_UID" ]]; then
	pass "driver provisioned for $MY_USER (uid $MY_UID)"
else
	fail "driver provisioned for uid '${bridge_uid:-none}', not $MY_UID; rerun install-plugin.sh"
fi

if codesign --verify --deep --strict "$BUNDLE" 2>/dev/null; then
	pass "driver signature valid"
else
	fail "driver signature invalid"
fi

if [[ -L "$BRIDGE_DIR" || ! -d "$BRIDGE_DIR" ]]; then
	fail "$BRIDGE_DIR missing or not a directory; launch OpenSoundcard Manager"
else
	read -r dir_uid dir_mode < <(/usr/bin/stat -f '%u %Lp' "$BRIDGE_DIR")
	if [[ "$dir_uid" == "$MY_UID" && "$dir_mode" == "700" ]]; then
		pass "$BRIDGE_DIR owned by $MY_USER, mode 700"
	else
		fail "$BRIDGE_DIR uid $dir_uid mode $dir_mode; expected uid $MY_UID mode 700"
	fi

	acl="$(/bin/ls -lde "$BRIDGE_DIR")"
	for user in "$MY_USER" _coreaudiod; do
		if grep -q "user:$user allow .*file_inherit" <<<"$acl"; then
			pass "inheritable ACL entry for $user"
		else
			fail "no inheritable ACL entry for $user"
		fi
	done

	status="$BRIDGE_DIR/manager_status"
	if [[ -f "$status" ]]; then
		age=$(($(date +%s) - $(/usr/bin/stat -f %m "$status")))
		if [[ "$age" -lt 3 ]]; then
			pass "driver status is fresh (${age}s old)"
		else
			fail "driver status is ${age}s old; is coreaudiod running the new driver?"
		fi
	else
		fail "no driver status yet; restart coreaudiod after install"
	fi

	if [[ -f "$BRIDGE_DIR/manager_control" ]]; then
		pass "manager config present"
	else
		fail "no manager config; change a setting in OpenSoundcard Manager"
	fi

	for fifo in pcm_bridge output_pcm_bridge; do
		if [[ -p "$BRIDGE_DIR/$fifo" ]]; then
			pass "FIFO $fifo present"
		else
			printf 'info  FIFO %s not created yet (created on first audio IO)\n' "$fifo"
		fi
	done
fi

if [[ "$failures" -gt 0 ]]; then
	echo "$failures check(s) failed."
	exit 1
fi
echo "Bridge OK."
