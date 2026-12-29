# The steps the kernel hooks share. A hook sources this file, which only defines
# functions.
#
# Every hook follows one policy. A hook that cannot establish what it needs fails, with
# a message, before it changes what the board boots. dpkg then reports the kernel
# package as not configured. There is one exception. A kernel package's postrm can run
# after the last kernel, linux-version or the boot parameters are gone. A failure there
# would leave the package half removed, so the hook says what it left alone and succeeds.
#
# The hook's own name, for its messages. run-parts runs a hook by its path.
self="${0##*/}"

# Stop the hook, with a message.
hook_fail() {
	echo >&2 "E: ${self}: $1"
	exit 1
}

# Stop the hook where something it works from is not installed. That is a success in a
# kernel package's postrm, and a failure anywhere else.
hook_missing() {
	if [ "${DPKG_MAINTSCRIPT_NAME:-}" = postrm ]; then
		echo "W: ${self}: $1; leaving the boot files as they are"
		exit 0
	fi
	hook_fail "$1; the boot files are as they were"
}

# Set `version` to $1, the kernel release run-parts passes the hook.
require_version() {
	[ -n "${1:-}" ] || hook_fail "${DPKG_MAINTSCRIPT_PACKAGE:-the caller} passed no kernel release"
	version="$1"
}

# Read the board's boot parameters, which the build generates from the device. Each
# argument is a parameter the hook cannot work without.
load_board_conf() {
	[ -r /etc/boot2deb/board.conf ] \
		|| hook_missing "/etc/boot2deb/board.conf is missing, so the board's boot parameters are unknown"
	. /etc/boot2deb/board.conf
	for parameter; do
		eval "[ -n \"\${${parameter}:-}\" ]" \
			|| hook_fail "/etc/boot2deb/board.conf does not set ${parameter}"
	done
}

# Set `kernels` to the installed kernel releases, newest first, and `newest` to the
# first of them. Each command is tested by itself, because a pipeline reports only its
# last one.
find_kernels() {
	command -v linux-version >/dev/null || hook_missing 'linux-version is not installed'
	kernels="$(linux-version list)" || hook_fail 'linux-version cannot list the installed kernels'
	[ -n "${kernels}" ] || hook_missing 'no kernel is installed'
	kernels="$(printf '%s\n' "${kernels}" | linux-version sort --reverse)" \
		|| hook_fail 'linux-version cannot sort the installed kernels'
	newest="$(printf '%s\n' "${kernels}" | head -n1)"
	[ -n "${newest}" ] || hook_fail 'linux-version sorted the installed kernels into nothing'
}

# Require the boot volume at $1 to be mounted. A file written to an empty mount point is
# one the firmware never reads. The image build writes into the directory before the
# volume exists, and says so with BOOT2DEB_BOOT_VOLUME_STAGED.
require_boot_volume() {
	[ -n "${BOOT2DEB_BOOT_VOLUME_STAGED:-}" ] || mountpoint -q "$1" \
		|| hook_fail "$1 is not mounted; mount the boot volume and reinstall the kernel"
}

# Write everything on the volume at $1 to the disk. The image build's staging directory
# is not a volume, and the build syncs what it makes from it.
sync_volume() {
	[ -n "${BOOT2DEB_BOOT_VOLUME_STAGED:-}" ] || sync -f "$1"
}
