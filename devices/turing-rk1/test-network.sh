#!/bin/sh
# Exercise the Turing RK1's network first-boot hook against a copy of the .link file it
# edits.
#
# The property under test is that the unit gets one address of its own, that the
# interface keeps the name the image gave it, and that a second run of the hooks does
# not change the address.
#
# Runs anywhere with /bin/sh; touches nothing outside a temp directory. Run from the
# boot2deb root:  sh devices/turing-rk1/test-network.sh

. base/test-lib.sh

overlay=devices/turing-rk1/overlay/etc
shipped=$overlay/systemd/network/10-name-eth0.link
link="$work/eth0.link"
localize $overlay/boot2deb/first-boot.d/20-network hook "link=$link"

# A random source with every bit set: the multicast bit has to come out clear.
printf '#!/bin/sh\necho ffffffffffff\n' > "$stubs/xxd"
chmod +x "$stubs/xxd"

run() {
    rc=0
    PATH="$stubs:$PATH" sh "$work/hook" > "$work/out" 2>&1 || rc=$?
}
diagnose() { sed 's/^/        link: /' "$link"; }

cp "$shipped" "$link"
run
check "the hook succeeds" [ "$rc" -eq 0 ]
check "the address is the last line of [Link], unicast and locally administered" \
    [ "$(tail -n 1 "$link")" = "MACAddress=fe:ff:ff:ff:ff:fc" ]
check "  ...and the rest of the file is as shipped" \
    [ "$(sed '$d' "$link")" = "$(cat "$shipped")" ]
check "the shipped file has no section after [Link]" \
    [ "$(grep '^\[' "$shipped" | tail -n 1)" = "[Link]" ]
check "nothing is left beside it" [ ! -e "$link.new" ]

printf '#!/bin/sh\necho 000000000000\n' > "$stubs/xxd"
cp "$link" "$work/before"
run
check "a second run succeeds" [ "$rc" -eq 0 ]
check "  ...and keeps the address" cmp -s "$work/before" "$link"

finish
