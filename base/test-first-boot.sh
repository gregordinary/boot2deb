#!/bin/sh
set -eu
# Exercise the first-boot script against stubbed disk tools and a scratch state.
#
# The property under test is that the hooks run whatever happens to the root grow: a
# board whose disk cannot be grown still gets its SSH key, Wi-Fi and address. The
# grow is retried on the next boot, and the hooks are not run a second time for it.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh base/test-first-boot.sh

script=base/overlay/usr/lib/boot2deb/first-boot
[ -r "$script" ] || { echo "run me from the boot2deb root" >&2; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
stubs="$work/stubs"
state="$work/state"
hooks="$work/hooks"
calls="$work/calls"
mkdir -p "$stubs"

sed -e "s|^state=/var/lib/boot2deb$|state=$state|" \
    -e "s|^hooks=/etc/boot2deb/first-boot.d$|hooks=$hooks|" "$script" > "$work/script"
grep -q "^state=$state$" "$work/script" && grep -q "^hooks=$hooks$" "$work/script" \
    || { echo "the script's state= or hooks= line moved; update the rewrite above" >&2; exit 2; }

# STUB_FAIL names the one tool that fails.
for tool in ssh-keygen findmnt lsblk sfdisk partx resize2fs systemctl; do
    cat > "$stubs/$tool" <<S
#!/bin/sh
echo "$tool \$*" >> "\$STUB_CALLS"
[ "\$STUB_FAIL" != "$tool" ] || exit 1
case $tool in
    findmnt) echo /dev/mmcblk0p3 ;;
    lsblk)   echo mmcblk0 ;;
    sfdisk)  cat > /dev/null ;;
esac
S
done
chmod +x "$stubs"/*

fails=0
fresh() {
    rm -rf "$state" "$hooks"
    mkdir -p "$hooks"
    printf '#!/bin/sh\necho "hook 10" >> "$STUB_CALLS"\n' > "$hooks/10-one"
    printf '#!/bin/sh\necho "hook 20" >> "$STUB_CALLS"\n' > "$hooks/20-two"
    chmod +x "$hooks"/*
}
# boot <tool that fails, or ''>: one run of the script, as one boot makes.
boot() {
    : > "$calls"
    rc=0
    STUB_FAIL="$1" STUB_CALLS="$calls" PATH="$stubs:$PATH" \
        sh "$work/script" > "$work/out" 2>&1 || rc=$?
}
check() {
    what="$1"; shift
    if "$@"; then
        echo "ok    $what"
    else
        echo "FAIL  $what (exit $rc)"
        sed 's/^/        log: /' "$work/out"
        fails=$((fails + 1))
    fi
}
called()     { grep -qF -e "$1" "$calls"; }
not_called() { ! grep -qF -e "$1" "$calls"; }

fresh
boot ''
check "a clean first boot succeeds" [ "$rc" -eq 0 ]
check "  ...grows the partition" called "sfdisk --no-reread -f -N 3 /dev/mmcblk0"
check "  ...tells the kernel its size" called "partx --update --nr 3 /dev/mmcblk0"
check "  ...grows the filesystem" called "resize2fs /dev/mmcblk0p3"
check "  ...runs the hooks" called "hook 20"
check "  ...and marks itself done" [ -e "$state/first-boot.done" ]
check "  ...with no other state left" [ "$(ls "$state")" = first-boot.done ]

for tool in findmnt lsblk sfdisk partx resize2fs; do
    fresh
    boot "$tool"
    check "a failing $tool still runs every hook" called "hook 20"
    check "  ...reports the failure" [ "$rc" -ne 0 ]
    check "  ...and is not marked done" [ ! -e "$state/first-boot.done" ]
    boot ''
    check "  ...the next boot grows the filesystem" called "resize2fs"
    check "  ...without running the hooks again" not_called "hook"
    check "  ...and is then done" [ -e "$state/first-boot.done" ]
done

fresh
printf '#!/bin/sh\nexit 1\n' > "$hooks/10-one"
boot ''
check "a failing hook fails the run" [ "$rc" -ne 0 ]
check "  ...and is retried on the next boot" [ ! -e "$state/first-boot.hooks-done" ]
fresh
chmod -x "$hooks/20-two"
boot ''
check "a hook that is not executable fails the run" [ "$rc" -ne 0 ]
check "  ...and is not marked done" [ ! -e "$state/first-boot.done" ]

if [ "$fails" -eq 0 ]; then
    echo "all cases passed"
else
    echo "$fails check(s) failed" >&2
    exit 1
fi
