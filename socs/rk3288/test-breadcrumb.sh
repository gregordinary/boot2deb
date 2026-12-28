#!/bin/sh
set -eu
# Exercise the RK3288 initramfs panic hook against a fixture of /dev and /proc.
#
# The property under test is what the hook writes and where: a report on every ext4
# partition of the disk the board boots from, none on any other disk, and no more than
# five on a board that fails the same way all night.
#
# The hook runs under klibc's sh and tools where the host has them, since those are what
# the initramfs has. Runs anywhere with /bin/sh; touches nothing outside a temp
# directory. Run from the boot2deb root:  sh socs/rk3288/test-breadcrumb.sh

hook=socs/rk3288/overlay-pre/etc/initramfs-tools/scripts/panic/boot2deb-breadcrumb
[ -r "$hook" ] || { echo "run me from the boot2deb root" >&2; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fx="$work/fx"
stubs="$work/stubs"
disks="$work/disks"
mkdir -p "$stubs"

# A copy that reads and writes the fixture instead of the running kernel.
sed -E 's#(^|[^A-Za-z0-9_./-])/(proc|sys|tmp|dev)/#\1@FX@/\2/#g; s#@FX@/dev/null#/dev/null#g' \
    "$hook" > "$work/marked"
if grep -vE '^[[:space:]]*#' "$work/marked" | sed 's#/dev/null##g' | grep -E '(^|[^@/a-z])/(proc|sys|tmp|dev)/'; then
    echo "a path of the hook was not rewritten; update the rewrite above" >&2
    exit 2
fi
sed "s#@FX@#$fx#g" "$work/marked" > "$work/hook"

# A partition is a directory under $disks. Mounting it puts it at the mount point, and
# a partition with no directory holds no ext4 filesystem.
cat > "$stubs/mount" <<'S'
#!/bin/sh
for a; do node=$at; at=$a; done
[ "$2" = ext4 ] || exit 0
part="$STUB_DISKS/${node##*/}"
[ -d "$part" ] || exit 1
rmdir "$at" && ln -s "$part" "$at"
S
cat > "$stubs/umount" <<'S'
#!/bin/sh
rm "$1" && mkdir "$1"
S
printf '#!/bin/sh\necho "[    0.0] boot $STUB_BOOT"\n' > "$stubs/dmesg"
printf '#!/bin/sh\necho reboot >> "$STUB_CALLS"\n' > "$stubs/reboot"
printf '#!/bin/sh\nexit 0\n' > "$stubs/sleep"
chmod +x "$stubs"/*

klibc=/usr/lib/klibc/bin
if [ -x "$klibc/sh" ]; then
    sh="$klibc/sh"
    path="$stubs:$klibc:$PATH"
else
    sh=sh
    path="$stubs:$PATH"
fi

# A board booted from the card mmcblk1, whose kernel partition is AAAA-01 and root
# AAAA-04. mmcblk0 is the eMMC, with an installed system, and mmcblk10 and sda are other
# disks.
fresh() {
    rm -rf "$fx" "$disks"
    mkdir -p "$fx/proc/sys/kernel" "$fx/sys/kernel/debug" "$fx/tmp" "$fx/dev/disk/by-partuuid" "$disks"
    for p in mmcblk0p4 mmcblk1p4 mmcblk1p5 mmcblk10p1 sda1; do
        : > "$fx/dev/$p"
        mkdir "$disks/$p"
    done
    : > "$fx/dev/mmcblk1p2"
    echo 30 > "$fx/proc/sys/kernel/panic"
    ln -s ../../mmcblk1p2 "$fx/dev/disk/by-partuuid/aaaa-01"
    ln -s ../../mmcblk1p4 "$fx/dev/disk/by-partuuid/aaaa-04"
    ln -s ../../mmcblk0p4 "$fx/dev/disk/by-partuuid/bbbb-04"
    ln -s ../../sda1 "$fx/dev/disk/by-partuuid/cccc-01"
}
boot() {
    STUB_BOOT="$1" STUB_DISKS="$disks" STUB_CALLS="$work/calls" PATH="$path" "$sh" "$work/hook" \
        > "$work/out" 2>&1 || true
}
fails=0
check() {
    what="$1"; shift
    if "$@"; then
        echo "ok    $what"
    else
        echo "FAIL  $what"
        sed 's/^/        log: /' "$work/out"
        find "$disks" -type f | sed 's/^/        file: /'
        fails=$((fails + 1))
    fi
}
reported()  { [ "$(cd "$disks" && find . -type f -name 'BOOT2DEB-PANIC.txt' | sort | tr '\n' ' ')" = "$1" ]; }
reports()   { [ "$(find "$disks/mmcblk1p4" -type f | wc -l)" -eq "$1" ]; }
of_boot()   { grep -q "boot $2\$" "$disks/mmcblk1p4/$1"; }

fresh
echo "kern_guid=AAAA-01 console=tty1 root=PARTUUID=bbbb-04" > "$fx/proc/cmdline"
: > "$work/calls"
boot 1
check "reports to every ext4 partition of the disk whose kernel the firmware loaded" \
    reported "./mmcblk1p4/BOOT2DEB-PANIC.txt ./mmcblk1p5/BOOT2DEB-PANIC.txt "
check "  ...with the kernel log" of_boot BOOT2DEB-PANIC.txt 1
check "  ...and reboots" grep -qx reboot "$work/calls"

fresh
echo "console=tty1 root=PARTUUID=aaaa-04" > "$fx/proc/cmdline"
boot 1
check "without kern_guid=, the disk is the one root= gives" \
    reported "./mmcblk1p4/BOOT2DEB-PANIC.txt ./mmcblk1p5/BOOT2DEB-PANIC.txt "

fresh
echo "kern_guid=CCCC-01 root=PARTUUID=aaaa-04" > "$fx/proc/cmdline"
boot 1
check "a USB disk's partitions are found too" reported "./sda1/BOOT2DEB-PANIC.txt "

fresh
echo "kern_guid=DDDD-01 root=PARTUUID=dddd-04" > "$fx/proc/cmdline"
boot 1
check "a boot disk that never appeared leaves the other disks alone" reported ""

fresh
echo "kern_guid=aaaa-01 root=PARTUUID=aaaa-04" > "$fx/proc/cmdline"
for n in 1 2 3 4 5 6 7 8; do boot "$n"; done
check "eight failed boots leave five reports" reports 5
check "  ...the newest under the plain name" of_boot BOOT2DEB-PANIC.txt 8
check "  ...the one before it next" of_boot BOOT2DEB-PANIC.1.txt 7
check "  ...and the oldest of the five last" of_boot BOOT2DEB-PANIC.4.txt 4

if [ "$fails" -eq 0 ]; then
    echo "all cases passed"
else
    echo "$fails check(s) failed" >&2
    exit 1
fi
