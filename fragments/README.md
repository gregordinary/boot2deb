# fragments/ — kernel `.config` fragments

Kernel configuration is a base in-tree defconfig plus merged fragments, not a
full checked-in `.config`. Each kernel definition names
the version-coupled fragments it merges (`config_fragments`), and the device
layer appends its board fragment (`device_config_fragments`). The engine merges
them onto `make <base_defconfig>` with the tree's own
`scripts/kconfig/merge_config.sh` (last-wins, then `olddefconfig` to
dependency-resolve).

## Layout

| Fragment | Kind | Holds |
|----------|------|-------|
| `base/debian-arm64` | generated | The Debian-generic modular arm64 kernel policy — the bulk delta from `defconfig` to the target RK1 config (filesystems, netfilter, media, USB, sound, …). Not rockchip engineering; not hand-edited. |
| `base/debian-arm64-7.4` | generated | The same Debian-generic arm64 policy, taken against the 7.4 `defconfig`. A 7.4 kernel definition merges it in place of `base/debian-arm64`, which is the 7.3 baseline. |
| `soc/rk3588` | curated | RK3588 platform drivers: clk / pinctrl / phy / pcie / thermal / saradc / crypto / nvmem / regulator / sound-soc / display. Shared by every RK3588 board. |
| `accel/full` | curated | RK3588 media + compute accel: VDPU decode, VEPU encode, RGA multicore (OOT), rocket NPU, Hantro, ISP, VSI IOMMU. These symbols exist only after the `rk3588-accel` patch series is applied. |
| `device/turing-rk1` | curated | Board-only kconfig. Empty for the RK1 — its board delta is in the device tree, not kconfig. |
| `base/debian-armhf` | generated | The Debian-generic modular armhf kernel policy — the delta from `multi_v7_defconfig` to Debian's armmp config, less what the `soc/rk3288` slice turns off. Not hand-edited. |
| `soc/rk3288` | curated | RK3288 platform drivers for the Veyron boards, and the switches that turn off every other SoC family `multi_v7_defconfig` builds in, along with PCI and raw NAND. |

Merge order is base → soc → accel → device (device last so a board can override).

## Why a generated baseline plus curated slices

The target RK1 config differs from `defconfig` in ~6600 symbols, of which only
~60 are rockchip SoC/accel choices; the rest is generic Debian kernel policy.
Splitting that bulk "by concern" adds no value (it is Debian's policy, not boot2deb's),
so it lives in one generated baseline while the small rockchip slices stay
legible and reusable across kernels/SoCs. **The resulting `.config` depends only on
the union of the fragments**, so which slice a symbol goes in is a legibility
choice with no effect on the output.

Toolchain-probed symbols (MTE / RELR / `CC_*` / `AS_*` / `PAHOLE_*`) are **not**
checked into any fragment: they vary with the build host's assembler/compiler, so
each host derives them itself.

## Only prompted symbols belong in a fragment

A kconfig symbol declared without a prompt (`config X` / `tristate` with no quoted
string, `def_bool`, …) takes its value entirely from `select` and `depends on`.
`merge_config.sh` feeds fragment values in as answers to prompts, so a fragment
line for a promptless symbol is a no-op that kconfig discards.

Such a line is worse than useless: it reads as an assertion, and it holds only
while the drivers that select the symbol happen to agree with the value that was
recorded. Add a slice for a different SoC that selects it differently and the line
turns into a gate failure describing nothing — kconfig's answer is the correct one
and no fragment edit can change it.

So a generated baseline contains prompted symbols only. Finding the promptless ones
is mechanical: walk the tree's `Kconfig` files, and for each `config X` block up to
its `help`, look for a quoted string on the type line or a `prompt` directive.
Two traps: Kconfig quotes prompts with either `"` or `'` (`tristate '"ah" match
support'` is prompted), and a symbol may be declared in several blocks — one prompt
anywhere makes it settable. A prompt behind an `if` (`bool "…" if FOO`) also counts
as prompted; the symbol is settable in some configurations, so it stays.

## Checking against a reference config

`boot2deb verify-config <recipe> --kernel-path <patched tree> --reference-config
<config>` regenerates the `.config` from these fragments and asserts it matches the
reference over the normalized `CONFIG_*` set. It compares against
`olddefconfig(<reference>)` — the config that tree + toolchain actually compiles —
so probed symbols cancel and only fragment differences surface.

## Regenerating on a kernel bump

A new kernel version is a re-validation event. The baseline is mechanical:
diff the new kernel's `make defconfig` against the target config, subtract the
curated slices and the toolchain-probed symbols, and take the fixpoint under
`olddefconfig` (so `default y` children disabled upstream get explicit pins), and
drop the promptless symbols. The curated `soc/`, `accel/`, and `device/` slices are
then reviewed by hand against the kernel's config-drift report — that human
curation is the point of the split.

Last, merge the new baseline with its slices and drop every baseline line the final
`.config` does not hold. A slice that turns a whole subsystem off voids the
baseline's requests inside it. `soc/rk3288` turns off the other SoC families, PCI
and raw NAND, so Debian's `=m` for a PCI network card can never take on that kernel.
Kept anyway, each such line is a clean-merge failure no edit could fix. Dropping
them leaves the resulting `.config` unchanged, since the slice already decided those
symbols.
