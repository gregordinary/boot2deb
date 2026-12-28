#!/bin/sh
set -eu
# Exercise the kernel hooks that decide what a board boots: mk_extlinux (the extlinux
# loader), esp_dtb (the efi loader) and z50-rpi-firmware (the rpi-firmware boot method).
#
# Two properties are under test. A hook that cannot tell which kernels are installed
# leaves the boot configuration as it is, and fails unless that would block the removal
# of a kernel package. And what a boot configuration names is on the disk before the
# configuration is: `sync` is stubbed to record what the configuration says at the
# moment of each sync.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh loaders/test-kernel-hooks.sh

extlinux=loaders/extlinux/overlay/boot/mk_extlinux
esp=loaders/efi/overlay/etc/kernel/postinst.d/esp_dtb
rpi=boot-methods/rpi-firmware/overlay/etc/kernel/postinst.d/z50-rpi-firmware
[ -r "$extlinux" ] || { echo "run me from the boot2deb root" >&2; exit 2; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
root="$work/root"
stubs="$work/stubs"
bin="$work/bin"
log="$work/log"
mkdir -p "$stubs" "$bin"

# Copies whose absolute paths are in the scratch root.
for hook in "$extlinux" "$esp" "$rpi"; do
    sed -E "s#(^|[\"' =])/(boot/|boot\$|etc/|usr/lib/linux-image)#\1$root/\2#g" "$hook" > "$work/${hook##*/}"
done
for want in "EXTL_CONF='$root/boot/extlinux/extlinux.conf'" "esp=$root/boot/efi" "fw=$root/boot/firmware"; do
    grep -qxF "$want" "$work/mk_extlinux" "$work/esp_dtb" "$work/z50-rpi-firmware" \
        || { echo "a hook's path moved ($want); update the rewrite above" >&2; exit 2; }
done

# The real tools the hooks use for text and files, and nothing else: a removed stub is
# then an absent tool.
for t in sh awk basename cat cmp cp dirname grep head mkdir mv rm sed sort wc; do
    ln -s "$(command -v "$t")" "$bin/$t"
done
cat > "$stubs/linux-version" <<'S'
#!/bin/sh
case "$1:$STUB_LV_FAIL" in
    list:list|sort:sort) echo "linux-version: cannot $1" >&2; exit 1 ;;
esac
case "$1" in
    list) for v in $STUB_KERNELS; do echo "$v"; done ;;
    sort) shift 2
          if [ $# -gt 0 ]; then printf '%s\n' "$@"; else cat; fi | sort -r ;;
esac
S
# Each sync records its operands, the file the configuration names now, and whether a
# replacement for it is waiting.
cat > "$stubs/sync" <<'S'
#!/bin/sh
now="$(grep -hoE "$STUB_NAMES" "$STUB_CONF" 2>/dev/null | head -n1)"
waiting=no
if [ -e "$STUB_CONF.new" ]; then waiting=yes; fi
echo "sync now=${now:-none} waiting=$waiting" >> "$STUB_LOG"
S
printf '#!/bin/sh\necho 0\n' > "$stubs/id"
printf '#!/bin/sh\necho 1\n' > "$stubs/stat"
printf '#!/bin/sh\necho PARTUUID=abcd-02\n' > "$stubs/findmnt"
printf '#!/bin/sh\nexit 0\n' > "$stubs/mountpoint"
chmod +x "$stubs"/*

fails=0
# fresh: a board that boots 7.3, with 7.4 just unpacked.
fresh() {
    rm -rf "$root"
    mkdir -p "$root/boot/extlinux" "$root/boot/firmware" "$root/boot/efi/dtb/vendor" "$root/etc/boot2deb"
    for v in 7.3 7.4; do
        echo "kernel $v" > "$root/boot/vmlinuz-$v"
        echo "initrd $v" > "$root/boot/initrd.img-$v"
        mkdir -p "$root/usr/lib/linux-image-$v/vendor"
        echo "dtb $v" > "$root/usr/lib/linux-image-$v/vendor/board.dtb"
    done
    echo "PARTUUID=abcd-02 / ext4 defaults 0 1" > "$root/etc/fstab"
    cat > "$root/etc/boot2deb/board.conf" <<'C'
DTB_NAME=board.dtb
DTB_PATH=vendor/board.dtb
ESP_DTB_PATH=vendor/board.dtb
KERNEL_CMDLINE="rootwait quiet"
FIRMWARE_CONFIG="arm_64bit=0"
C
    echo "linux /boot/vmlinuz-7.3" > "$root/boot/extlinux/extlinux.conf"
    echo "kernel=vmlinuz-7.3" > "$root/boot/firmware/config.txt"
    echo "dtb 7.3" > "$root/boot/efi/dtb/vendor/board.dtb"
}
# run <hook> [NAME=value ...]
run() {
    hook="$1"; shift
    fresh
    : > "$log"
    case "$hook" in
        mk_extlinux)      conf="$root/boot/extlinux/extlinux.conf" names='vmlinuz-[0-9.]+' ;;
        esp_dtb)          conf="$root/boot/efi/dtb/vendor/board.dtb" names='dtb [0-9.]+' ;;
        z50-rpi-firmware) conf="$root/boot/firmware/config.txt" names='vmlinuz-[0-9.]+' ;;
    esac
    cp "$conf" "$work/before"
    rc=0
    (
        export STUB_KERNELS="7.3 7.4" STUB_LV_FAIL='' STUB_ABSENT='' STUB_LOG="$log" \
            STUB_CONF="$conf" STUB_NAMES="$names" DPKG_MAINTSCRIPT_NAME=postinst
        for kv; do export "$kv"; done
        rm -rf "$work/path"
        mkdir "$work/path"
        for s in "$stubs"/*; do
            [ "${s##*/}" = "$STUB_ABSENT" ] || ln -s "$s" "$work/path/${s##*/}"
        done
        PATH="$work/path:$bin" sh -e "$work/$hook" 7.4 > "$work/out" 2>&1
    ) || rc=$?
}
check() {
    what="$1"; shift
    if "$@"; then
        echo "ok    $what"
    else
        echo "FAIL  $what (exit $rc)"
        sed 's/^/        log: /' "$work/out" "$log"
        fails=$((fails + 1))
    fi
}
ok()        { [ "$rc" -eq 0 ]; }
failed()    { [ "$rc" -ne 0 ]; }
untouched() { cmp -s "$work/before" "$conf" && [ ! -e "$conf.new" ]; }
says()      { grep -qF -e "$1" "$conf"; }
synced()    { [ "$(cat "$log")" = "$1" ]; }

for hook in mk_extlinux esp_dtb z50-rpi-firmware; do
    echo "-- $hook"
    run "$hook"
    check "names the new kernel" says 7.4
    check "  ...and succeeds" ok
    old=vmlinuz-7.3 new=vmlinuz-7.4
    [ "$hook" != esp_dtb ] || { old="dtb 7.3"; new="dtb 7.4"; }
    check "  ...syncing the new files before the rename, and the rename after it" \
        synced "sync now=$old waiting=yes
sync now=$new waiting=no"
    for when in postinst postrm; do
        run "$hook" STUB_LV_FAIL=list DPKG_MAINTSCRIPT_NAME=$when
        check "$when: a kernel list that fails is an error" failed
        check "  ...and changes nothing" untouched
    done
    run "$hook" STUB_LV_FAIL=sort
    check "a sort that fails is an error" failed
    check "  ...and changes nothing" untouched
    run "$hook" STUB_KERNELS='' DPKG_MAINTSCRIPT_NAME=postrm
    check "removing the last kernel does not block dpkg" ok
    check "  ...and changes nothing" untouched
    run "$hook" STUB_ABSENT=linux-version DPKG_MAINTSCRIPT_NAME=postrm
    check "a purge after linux-version is gone does not block dpkg" ok
    check "  ...and changes nothing" untouched
    run "$hook" STUB_ABSENT=linux-version
    check "an install without linux-version is an error" failed
    check "  ...and changes nothing" untouched
done

echo "-- mk_extlinux"
run mk_extlinux
check "offers the kernels newest first" \
    [ "$(grep -o 'vmlinuz-[0-9.]*' "$conf" | tr '\n' ' ')" = "vmlinuz-7.4 vmlinuz-7.3 " ]
run mk_extlinux STUB_KERNELS=''
check "no kernels outside a removal is an error" failed
check "  ...and changes nothing" untouched

echo "-- the image build's staging directory"
for hook in esp_dtb z50-rpi-firmware; do
    run "$hook" BOOT2DEB_BOOT_VOLUME_STAGED=1
    check "$hook does not sync the build host's filesystem" synced ''
    check "  ...and still writes the volume" says 7.4
done

if [ "$fails" -eq 0 ]; then
    echo "all cases passed"
else
    echo "$fails check(s) failed" >&2
    exit 1
fi
