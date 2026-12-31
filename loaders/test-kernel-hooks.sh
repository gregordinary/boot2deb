#!/bin/sh
# Exercise the kernel hooks: the ones that decide what a board boots, which are
# mk_extlinux (the extlinux loader), esp_dtb (the efi loader) and z50-rpi-firmware (the
# rpi-firmware boot method), and the smaller ones beside them.
#
# Three properties are under test. Every hook follows the one failure policy that
# kernel-hook.sh states: without the kernel release or the board's boot parameters it
# fails and changes nothing. A hook that cannot tell which kernels are installed leaves
# the boot configuration as it is, and fails unless that would block the removal of a
# kernel package. And what a boot configuration names is on the disk before the
# configuration is: `sync` is stubbed to record what the configuration says at the
# moment of each sync.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh loaders/test-kernel-hooks.sh

. base/test-lib.sh

lib=base/overlay/usr/lib/boot2deb/kernel-hook.sh
extlinux=loaders/extlinux/overlay/boot/mk_extlinux
esp=loaders/efi/overlay/etc/kernel/postinst.d/esp_dtb
rpi=boot-methods/rpi-firmware/overlay/etc/kernel/postinst.d/z50-rpi-firmware
small="loaders/extlinux/overlay/etc/kernel/postinst.d/dtb_cp
    loaders/extlinux/overlay/etc/kernel/postinst.d/kernel_chmod
    loaders/extlinux/overlay/etc/kernel/postrm.d/dtb_rm
    base/overlay/etc/kernel/postinst.d/depmod"

root="$work/root"
bin="$work/bin"
log="$work/log"
mkdir "$bin"

# Copies whose absolute paths are in the scratch root.
for hook in "$lib" "$extlinux" "$esp" "$rpi" $small; do
    sed -E -e "s#(^|[\"' =])/(boot/|boot\$|etc/|usr/lib/linux-image|lib/modules)#\1$root/\2#g" \
        -e "s#^\. /usr/lib/boot2deb/kernel-hook.sh#. $work/kernel-hook.sh#" \
        "$hook" > "$work/${hook##*/}"
done
for want in "EXTL_CONF='$root/boot/extlinux/extlinux.conf'" "esp=$root/boot/efi" "fw=$root/boot/firmware"; do
    grep -qxF "$want" "$work/mk_extlinux" "$work/esp_dtb" "$work/z50-rpi-firmware" \
        || { echo "a hook's path moved ($want); update the rewrite above" >&2; exit 2; }
done

# The real tools the hooks use for text and files, and nothing else: a removed stub is
# then an absent tool.
for t in sh awk basename cat chmod cmp cp dirname grep head install ln mkdir mktemp mv rm sed sort wc; do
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
# The device-tree tools, as z50-rpi-firmware calls them. An overlay compiles to its own
# text, and applying overlays appends each to the tree. A source that says BROKEN does
# not compile, and one that says MISFIT does not apply.
cat > "$stubs/dtc" <<'S'
#!/bin/sh
# dtc -@ -I dts -O dtb -o <out> <source>
if grep -q BROKEN "$8"; then echo "dtc: syntax error" >&2; exit 1; fi
cat "$8" > "$7"
S
cat > "$stubs/fdtoverlay" <<'S'
#!/bin/sh
# fdtoverlay -i <tree> -o <out> <overlay>...
tree="$2" out="$4"; shift 4
if grep -q MISFIT "$@"; then echo "fdtoverlay: no such symbol" >&2; exit 1; fi
cat "$tree" "$@" > "$out"
S
printf '#!/bin/sh\necho 0\n' > "$stubs/id"
printf '#!/bin/sh\necho 1\n' > "$stubs/stat"
printf '#!/bin/sh\necho PARTUUID=abcd-02\n' > "$stubs/findmnt"
printf '#!/bin/sh\nexit 0\n' > "$stubs/mountpoint"
printf '#!/bin/sh\necho "depmod $*" >> "$STUB_LOG"\n' > "$stubs/depmod"
chmod +x "$stubs"/*

# fresh: a board that boots 7.3, with 7.4 just unpacked.
fresh() {
    rm -rf "$root"
    mkdir -p "$root/boot/extlinux" "$root/boot/firmware" "$root/boot/efi/dtb/vendor" "$root/etc/boot2deb"
    for v in 7.3 7.4; do
        echo "kernel $v" > "$root/boot/vmlinuz-$v"
        echo "initrd $v" > "$root/boot/initrd.img-$v"
        echo "symbols $v" > "$root/boot/System.map-$v"
        mkdir -p "$root/lib/modules/$v"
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
    echo "dtb 7.3" > "$root/boot/board.dtb-7.3"
}
# run <hook> [NAME=value ...]
#
# RELEASE=<release>, DROP=<board.conf parameter, or all> and OVERLAYS=<names> are the
# harness's own: what run-parts passes the hook, what the board's parameters lack, and
# the device-tree overlays the board has.
run() {
    hook="$1"; shift
    fresh
    : > "$log"
    case "$hook" in
        mk_extlinux)      conf="$root/boot/extlinux/extlinux.conf" names='vmlinuz-[0-9.]+' ;;
        esp_dtb)          conf="$root/boot/efi/dtb/vendor/board.dtb" names='dtb [0-9.]+' ;;
        z50-rpi-firmware) conf="$root/boot/firmware/config.txt" names='vmlinuz-[0-9.]+' ;;
        *)                conf="$root/boot/board.dtb-7.3" names='dtb [0-9.]+' ;;
    esac
    cp "$conf" "$work/before"
    rc=0
    (
        export STUB_KERNELS="7.3 7.4" STUB_LV_FAIL='' STUB_ABSENT='' STUB_LOG="$log" \
            STUB_CONF="$conf" STUB_NAMES="$names" DPKG_MAINTSCRIPT_NAME=postinst \
            RELEASE=7.4 DROP='' OVERLAYS=''
        for kv; do export "$kv"; done
        for overlay in $OVERLAYS; do
            mkdir -p "$root/etc/boot2deb/dt-overlays"
            echo "overlay $overlay" > "$root/etc/boot2deb/dt-overlays/$overlay.dts"
        done
        case "$DROP" in
            '')  ;;
            all) rm "$root/etc/boot2deb/board.conf" ;;
            *)   sed -i "/^$DROP=/d" "$root/etc/boot2deb/board.conf" ;;
        esac
        rm -rf "$work/path"
        mkdir "$work/path"
        for s in "$stubs"/*; do
            [ "${s##*/}" = "$STUB_ABSENT" ] || ln -s "$s" "$work/path/${s##*/}"
        done
        PATH="$work/path:$bin" sh -e "$work/$hook" "$RELEASE" > "$work/out" 2>&1
    ) || rc=$?
}
diagnose() {
    sed 's/^/        log: /' "$work/out" "$log"
}
ok()        { [ "$rc" -eq 0 ]; }
failed()    { [ "$rc" -ne 0 ]; }
untouched() { cmp -s "$work/before" "$conf" && [ ! -e "$conf.new" ]; }
mode()      { [ "$(ls -l "$root/$2" | cut -c1-10)" = "$1" ]; }
says()      { grep -qF -e "$1" "$conf"; }
synced()    { [ "$(cat "$log")" = "$1" ]; }

echo "-- one policy"
# A hook that reads the parameters or lists the kernels on its own has its own policy.
for file in "$extlinux" */*/overlay/etc/kernel/*.d/* base/overlay/etc/kernel/*.d/*; do
    [ ! -L "$file" ] || continue
    check "$file uses kernel-hook.sh" grep -qx '\. /usr/lib/boot2deb/kernel-hook.sh' "$file"
    check "  ...and it alone" [ -z "$(grep -E '^[^#]*(linux-version|\. /etc/boot2deb)' "$file")" ]
done
# <hook>:<a parameter it needs>
for case in mk_extlinux:DTB_NAME mk_extlinux:KERNEL_CMDLINE esp_dtb:DTB_PATH \
    esp_dtb:ESP_DTB_PATH z50-rpi-firmware:FIRMWARE_CONFIG z50-rpi-firmware:DTB_PATH \
    dtb_cp:DTB_PATH kernel_chmod:DTB_NAME dtb_rm:DTB_NAME; do
    for drop in all "${case#*:}"; do
        for when in postinst postrm; do
            run "${case%:*}" DROP="$drop" DPKG_MAINTSCRIPT_NAME=$when
            if [ "$when:$drop" = postrm:all ]; then
                check "$when: ${case%:*} without a board.conf does not block dpkg" ok
            else
                check "$when: ${case%:*} without board.conf's $drop is an error" failed
            fi
            check "  ...and changes nothing" untouched
        done
    done
done
for hook in esp_dtb z50-rpi-firmware dtb_cp kernel_chmod dtb_rm depmod; do
    run "$hook" RELEASE=
    check "$hook without a kernel release is an error" failed
    check "  ...and changes nothing" untouched
done
for hook in esp_dtb z50-rpi-firmware; do
    printf '#!/bin/sh\nexit 1\n' > "$stubs/mountpoint"
    run "$hook"
    check "$hook without its volume mounted is an error" failed
    check "  ...and changes nothing" untouched
    printf '#!/bin/sh\nexit 0\n' > "$stubs/mountpoint"
done

echo "-- the small hooks"
run dtb_cp
check "dtb_cp installs the new kernel's DTB" grep -qx "dtb 7.4" "$root/boot/board.dtb-7.4"
run kernel_chmod RELEASE=7.3
check "kernel_chmod makes the DTB readable" mode -rw-r--r-- boot/board.dtb-7.3
check "  ...and the kernel root's alone" mode -rw------- boot/vmlinuz-7.3
run dtb_rm RELEASE=7.3 DPKG_MAINTSCRIPT_NAME=postrm
check "dtb_rm removes the DTB of the removed kernel" [ ! -e "$root/boot/board.dtb-7.3" ]
run depmod
check "depmod indexes the new kernel's modules" synced "depmod -a 7.4"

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
    run "$hook" STUB_KERNELS=''
    check "no kernels outside a removal is an error" failed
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

echo "-- z50-rpi-firmware's device-tree overlays"
placed="$root/boot/firmware/board-7.4.dtb"
run z50-rpi-firmware
check "a board with no overlays boots the kernel's device tree" grep -qx "dtb 7.4" "$placed"
check "  ...and nothing else" [ "$(wc -l < "$placed")" -eq 1 ]
run z50-rpi-firmware OVERLAYS="20-second 10-first"
check "each overlay is applied to the kernel's tree, in the order of their names" \
    [ "$(tr '\n' ',' < "$placed")" = "dtb 7.4,overlay 10-first,overlay 20-second," ]
check "  ...and the hook succeeds" ok
for case in "OVERLAYS=BROKEN:an overlay that does not compile" \
    "OVERLAYS=MISFIT:an overlay that does not apply" \
    "STUB_ABSENT=dtc:an overlay without dtc" "STUB_ABSENT=fdtoverlay:an overlay without fdtoverlay"; do
    run z50-rpi-firmware OVERLAYS=10-first "${case%%:*}"
    check "${case#*:} is an error" failed
    check "  ...and changes nothing" untouched
    check "  ...and places no tree" [ ! -e "$placed" ]
done

echo "-- the image build's staging directory"
for hook in esp_dtb z50-rpi-firmware; do
    run "$hook" BOOT2DEB_BOOT_VOLUME_STAGED=1
    check "$hook does not sync the build host's filesystem" synced ''
    check "  ...and still writes the volume" says 7.4
done

finish
