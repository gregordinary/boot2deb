#!/bin/sh
# Exercise the first-boot script against stubbed disk tools and a scratch state.
#
# The property under test is that the hooks run whatever happens to the root grow: a
# board whose disk cannot be grown still gets its SSH key, Wi-Fi and address. The
# grow is retried on the next boot, and the hooks are not run a second time for it.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh base/test-first-boot.sh

. base/test-lib.sh

script=base/overlay/usr/lib/boot2deb/first-boot
state="$work/state"
hooks="$work/hooks"
calls="$work/calls"

localize "$script" script "state=$state" "hooks=$hooks"

# STUB_FAIL names the one tool that fails.
for tool in ssh-keygen findmnt lsblk sfdisk partx resize2fs systemctl; do
    cat > "$stubs/$tool" <<S
#!/bin/sh
echo "$tool \$*" >> "\$STUB_CALLS"
[ "\$STUB_FAIL" != "$tool" ] || exit 1
case "$tool \$*" in
    "findmnt -nvo SOURCE /")
        echo "\$STUB_ROOT_SRC" ;;
    "lsblk -rnso MAJ:MIN,TYPE,PATH \$STUB_ROOT_SRC")
        printf '%b' "\$STUB_ROOT_CHAIN" ;;
    findmnt*|lsblk*)
        echo "$tool stub: unmodeled query: \$*" >&2; exit 99 ;;
    sfdisk*)
        cat > /dev/null ;;
esac
S
done
chmod +x "$stubs"/*

fresh() {
    rm -rf "$state" "$hooks"
    mkdir -p "$hooks"
    printf '#!/bin/sh\necho "hook 10" >> "$STUB_CALLS"\n' > "$hooks/10-one"
    printf '#!/bin/sh\necho "hook 20" >> "$STUB_CALLS"\n' > "$hooks/20-two"
    chmod +x "$hooks"/*
}
# boot <tool that fails, or ''> [STUB_X=y ...]: one run of the script, as one boot makes.
boot() {
    : > "$calls"
    rc=0
    (
        export STUB_FAIL="$1" STUB_CALLS="$calls" STUB_ROOT_SRC=/dev/mmcblk0p3 \
            STUB_ROOT_CHAIN='179:3 part /dev/mmcblk0p3\n179:0 disk /dev/mmcblk0\n'
        shift
        for kv; do export "$kv"; done
        PATH="$stubs:$PATH" sh "$work/script" > "$work/out" 2>&1
    ) || rc=$?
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
boot '' STUB_ROOT_SRC=/dev/nvme0n1p12 \
    STUB_ROOT_CHAIN='259:12 part /dev/nvme0n1p12\n259:0 disk /dev/nvme0n1\n'
check "a two-digit partition of a disk whose name ends in a digit is found" \
    called "sfdisk --no-reread -f -N 12 /dev/nvme0n1"

# No image has these layouts. The script rewrites a partition table, so what it does not
# recognize it leaves alone.
leaves_alone() {
    what="$1"; shift
    fresh
    boot '' "$@"
    check "$what is left alone" not_called "sfdisk"
    check "  ...and so is its filesystem" not_called "resize2fs"
    check "  ...reported" [ "$rc" -ne 0 ]
    check "  ...and the hooks still run" called "hook 20"
}
leaves_alone "a root on a mapped device" STUB_ROOT_SRC=/dev/mapper/vg-root1 \
    STUB_ROOT_CHAIN='253:0 lvm /dev/mapper/vg-root1\n179:3 part /dev/mmcblk0p3\n179:0 disk /dev/mmcblk0\n'
leaves_alone "a root on a whole disk" STUB_ROOT_SRC=/dev/nvme0n1 \
    STUB_ROOT_CHAIN='259:0 disk /dev/nvme0n1\n'
leaves_alone "a partition of a RAID device" STUB_ROOT_SRC=/dev/md0p1 \
    STUB_ROOT_CHAIN='259:9 part /dev/md0p1\n9:0 raid1 /dev/md0\n8:0 disk /dev/sda\n8:16 disk /dev/sdb\n'
leaves_alone "a root on no block device" STUB_ROOT_SRC=overlay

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

finish
