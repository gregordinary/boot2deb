#!/bin/sh
# Exercise the initrd report against stand-ins for the initramfs and module tools.
#
# The property under test is that each module's firmware is reported under that module,
# from one modinfo run over all of them, and that a kernel list that fails stops the
# report with that cause.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh crates/engine/src/rootfs/customize/test-initrd-report.sh

. base/test-lib.sh

script=crates/engine/src/rootfs/customize/initrd-report.sh
root="$work/root"
mkdir -p "$root/boot" "$root/tmp"
sed -E 's#(^|[" =])/(boot|tmp|usr/lib/modules|lib/modules|lib/firmware)/#\1'"$root"'/\2/#g' \
    "$script" > "$work/script"
grep -q "listing=$root/tmp/" "$work/script" && grep -q "initrd=\"$root/boot/" "$work/script" \
    || { echo "a path of the script moved; update the rewrite above" >&2; exit 2; }

cat > "$stubs/linux-version" <<'S'
#!/bin/sh
[ "$1" != "$STUB_FAIL" ] || { echo "linux-version: cannot $1" >&2; exit 1; }
case "$1" in
    list) printf '7.3\n7.4\n' ;;
    sort) sort -r ;;
esac
S
cat > "$stubs/lsinitramfs" <<'S'
#!/bin/sh
printf 'usr/lib/modules/7.4/kernel/%s\n' a.ko.xz b.ko c.ko.zst modules.dep
printf 'usr/bin/true\n'
S
# modinfo prints every field of each file, reports a file it cannot read, and goes on.
cat > "$stubs/modinfo" <<'S'
#!/bin/sh
echo run >> "$STUB_CALLS"
rc=0
for f; do
    case "$f" in */b.ko) echo "modinfo: ERROR: Module $f not found." >&2; rc=1; continue ;; esac
    printf 'filename:       %s\nfirmware:       vendor/%s.bin\n' "$f" "$(basename "$f")"
    printf 'firmware:       vendor/two words.bin\ndescription:    firmware: none\nalias:          x\n'
done
exit "$rc"
S
chmod +x "$stubs"/*

# run [NAME=value ...]
run() {
    : > "$root/boot/initrd.img-7.4"
    : > "$work/calls"
    rc=0
    (
        export STUB_FAIL='' STUB_CALLS="$work/calls" B2D_INITRAMFS_GENERATOR=initramfs-tools \
            B2D_INITRD_MODULE_FIRMWARE=yes
        for kv; do export "$kv"; done
        PATH="$stubs:$PATH" sh "$work/script" > "$work/out" 2>&1
    ) || rc=$?
}
reports()  { [ "$(grep '^firmware ' "$work/out")" = "$1" ]; }
says()     { grep -qxF -e "$1" "$work/out"; }

run
check "the report succeeds" [ "$rc" -eq 0 ]
check "it is of the newest kernel" says "kernel 7.4"
check "each module's firmware is reported under it" reports \
    "firmware usr/lib/modules/7.4/kernel/a.ko.xz vendor/a.ko.xz.bin
firmware usr/lib/modules/7.4/kernel/a.ko.xz vendor/two words.bin
firmware usr/lib/modules/7.4/kernel/c.ko.zst vendor/c.ko.zst.bin
firmware usr/lib/modules/7.4/kernel/c.ko.zst vendor/two words.bin"
check "  ...from one modinfo run" [ "$(grep -c . "$work/calls")" -eq 1 ]
run B2D_INITRD_MODULE_FIRMWARE=
check "no module is read when the firmware is not asked for" [ ! -s "$work/calls" ]
for fail in list sort; do
    run STUB_FAIL=$fail
    check "a $fail that fails is an error" [ "$rc" -ne 0 ]
    check "  ...with its own cause" says "linux-version: cannot $fail"
done

finish
