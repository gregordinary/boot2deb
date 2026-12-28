# Kernel configuration fragments

A fragment is a small file of kernel options. boot2deb builds a kernel's `.config` from
one of the kernel's own default configurations plus a list of fragments. No complete
`.config` is stored in this repository.

The fragments come from three places, and are merged in this order:

1. The kernel definition's `config_fragments`.
2. The device's `device_config_fragments`.
3. The `config_fragments` of each selected feature.

boot2deb runs `make <base_defconfig>`, then merges the fragments with the kernel's
`scripts/kconfig/merge_config.sh`, then runs `make olddefconfig` to resolve dependencies.
When two fragments set the same option, the later one wins.

## Files

A fragment's name is its path without `.config`, such as `soc/rk3588`.

| Fragment | Kind | Contents |
|---|---|---|
| `base/debian-arm64-7.4` | Generated | General arm64 options for a 7.4 kernel, as the difference from `defconfig`. Every compiled arm64 kernel uses it. Its header says where it differs from Debian's configuration. |
| `base/hardening-arm64` | Curated | The kernel hardening options, with Debian's values. Every compiled arm64 kernel uses it. |
| `base/debian-armhf` | Generated | Debian's general armhf options, as the difference from `multi_v7_defconfig`, without the options `soc/rk3288` makes unusable. |
| `base/debian-rpi` | Generated | Debian's general ARMv6 options, as the difference from `bcm2835_defconfig`. |
| `soc/bcm2835` | Curated | The drivers a BCM2835 board needs to boot, connect and restart. |
| `soc/rk3288` | Curated | RK3288 drivers. It also turns off the other SoC families in `multi_v7_defconfig`, PCI and raw NAND. |
| `soc/rk3328` | Curated | RK3328 and RK3228H drivers. |
| `soc/rk3566` | Curated | RK3566 drivers. |
| `soc/rk3576` | Curated | RK3576 drivers. |
| `soc/rk3588` | Curated | RK3588 drivers for clocks, PHYs, PCIe, thermal, crypto, sound and display. |
| `accel/full` | Curated | RK3588 video decode and encode, RGA, NPU and camera drivers. The `rk3588-accel` patch series adds some of the options. |
| `accel/rk3576-npu` | Curated | The RK3576 NPU driver. |
| `accel/rk3576-rga` | Curated | The RK3576 RGA driver, which the `rk3576-rga` patch series adds. |
| `device/h96-max-m9` | Curated | The H96 MAX M9's Wi-Fi regulatory setting and infrared receiver. |
| `device/nanopi-r6s` | Curated | The HDMI sound driver of the NanoPi R6S and R6C. |
| `device/turing-rk1` | Curated | Empty. The Turing RK1 needs no options of its own. |

## Generated and curated fragments

A generated fragment has thousands of lines of general options. Do not make a choice for
the hardware in one. A curated fragment has fewer than a hundred options. Those are choices made
for the hardware, so edit and review them by hand.

The split is for readers. The same options in different files produce the same `.config`,
as long as no two files disagree.

Leave out options that kconfig sets by probing the compiler, such as `CC_*`, `AS_*`,
`PAHOLE_*`, MTE and RELR. They differ between build hosts, and each host sets its own.

## Options with no prompt

Only add an option that has a kconfig prompt. An option without one gets its value from
other options, through `select` and `depends on`. `merge_config.sh` cannot set it, so the
line has no effect. If another fragment changes the options it depends on, the line then
disagrees with the result, and the configuration check fails.

To find out whether an option has a prompt, look at its `config` block in the kernel's
`Kconfig` files. It has one if there is a quoted string on the type line, or a `prompt`
line. Note these cases:

- Kconfig accepts `"` and `'` as quotes.
- An option can have several `config` blocks. One prompt in any of them is enough.
- A prompt with a condition (`bool "..." if FOO`) counts.

## Checking a configuration

`boot2deb verify-config <recipe>` builds the `.config` and checks that every fragment line
took effect. To compare the result with a configuration you already have, run:

```sh
boot2deb verify-config <recipe> --kernel-path <patched tree> --reference-config <config>
```

It runs `olddefconfig` on the reference first, with the same kernel tree and compiler. The
probed options are then the same on both sides, so only real differences are reported.

## Updating for a new kernel

To regenerate a base fragment:

1. Take the difference between the new kernel's default configuration and Debian's.
   Use Debian's standard kernel, not the `-rt` one.
2. Remove the options in the curated fragments, the probed options and the options with
   no prompt.
3. Run `olddefconfig` and add any option whose value changed. Repeat until nothing
   changes.
4. Merge the result with its curated fragments. Remove each base line that the final
   `.config` does not contain. For example, `soc/rk3288` turns off PCI, so a PCI network
   card's driver can never be built there.

Then review the curated fragments by hand against the list of changed options.
