# What the shell test harnesses share. A harness is run from the boot2deb root and
# sources this file first:
#
#     . base/test-lib.sh
#
# It gives the harness a scratch directory `$work`, removed on exit, and an empty
# directory `$stubs` in it for the stand-ins of the system's tools. A harness runs its
# script with its output in `$work/out` and its exit status in `rc`, calls `check` for
# each assertion, and ends with `finish`.
set -eu

work="$(mktemp -d)"
# A case can leave a directory unwritable.
trap 'chmod -R u+w "$work" 2>/dev/null; rm -rf "$work"' EXIT
stubs="$work/stubs"
mkdir "$stubs"
: > "$work/out"
rc=0
fails=0

# localize <script> <copy> [name=value ...]: copy a script of the image to $work/<copy>,
# to run off the board. What it sources from /usr/lib/boot2deb comes from the base
# overlay. Each `name=` line of the script gets the value here, and has to exist exactly
# once, so a harness cannot run a script that still reads the host's own paths.
localize() {
    script="$1"; copy="$work/$2"; shift 2
    sed "s#^\([[:space:]]*\)\. /usr/lib/boot2deb/#\1. $PWD/base/overlay/usr/lib/boot2deb/#" \
        "$script" > "$copy"
    for line; do
        if [ "$(grep -c "^${line%%=*}=" "$copy")" -ne 1 ]; then
            echo "$script has no single ${line%%=*}= line; update the harness" >&2
            exit 2
        fi
        sed -i "s#^${line%%=*}=.*#$line#" "$copy"
    done
}

# What a failed check prints under its name. A harness with more to show redefines it.
diagnose() {
    sed 's/^/        log: /' "$work/out"
}

pass() { echo "ok    $1"; }
fail() {
    echo "FAIL  $1 (exit $rc)"
    diagnose
    fails=$((fails + 1))
}

# check <description> <command...>: the command is the assertion.
check() {
    what="$1"; shift
    if "$@"; then pass "$what"; else fail "$what"; fi
}

finish() {
    if [ "$fails" -ne 0 ]; then
        echo "$fails check(s) failed" >&2
        exit 1
    fi
    echo "all cases passed"
}
