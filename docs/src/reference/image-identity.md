# Image identity

Every image boot2deb builds contains **`/etc/boot2deb/image.toml`** — a small TOML
document in which the image says what it is.

It exists for readers that are not the running system. A tool repairing a board that will
not boot is looking at the disk from somewhere else. That might be a USB stick, or a
laptop with the eMMC dumped to a file, quite possibly without mounting the filesystem
at all.

Such a reader can work out a great deal from the disk itself. It can read the partition
table, the boot scheme, and the kernel in the signed slot. This file is for the part it
cannot.

## What it looks like

A depthcharge board:

```toml
version = 1

[image]
device = "asus-c201"
description = "ASUS Chromebook C201 (RK3288, google,veyron-speedy)"
arch = "armv7"
soc = "rk3288"
boot_method = "depthcharge"
board = "speedy"
suite = "forky"
features = []
layout = "combined"
hostname = "asus-c201"

[kernel]
id = "debian-armmp"
flavor = "distro-package"
package = "linux-image-armmp"
```

A `rockchip-rkbin` board with a compiled kernel — no `board`, and the kernel is a git pin
rather than a package:

```toml
[image]
device = "turing-rk1"
boot_method = "rockchip-rkbin"
bl31 = "rkbin"
...

[kernel]
id = "rk3588-mainline-7.3"
flavor = "mainline"
reference = "v7.3"
commit = "c03c1a14507dfaf8b856c2608f9ac216021fc222"
patch_series = ["rk3588-accel"]
```

## `board` is the reason the file exists

Everything else here is a **cross-check**. A reader can already infer the device, the
boot method, and the architecture from the disk. Comparing what it inferred against what
the image claims is worth doing, because a disagreement is itself a finding.

`board` is different. It is the depthcharge board profile the kernel partition was signed
for, and it is **not recoverable from the image**. `depthchargectl` normally works it out
by reading the *running* board's hardware ID and device-tree compatibles. That is exactly
what a tool running somewhere else cannot do. Re-signing a C201's kernel from a laptop
means passing `--board speedy`, and this file is how that laptop knows to.

It also distinguishes firmware, not just hardware. A stock C201 and a libreboot'd one are
the same board and take different profiles. That is why they are separate build points
(`asus-c201/forky` and `asus-c201-libreboot/forky`) rather than one image with a flag.

The field is absent under a boot method that has no board profile, rather than being an
empty string a reader would have to special-case.

## `bl31` names the firmware under the kernel

On a board whose bootloader boot2deb builds, `bl31` says which BL31 that bootloader packs:
`rkbin`, Rockchip's prebuilt one, or `tfa`, Trusted Firmware-A built from source. Both
answer the same calls from the kernel. A reader holding only the rootfs cannot tell them
apart, and on a `split` image the bootloader is on another medium entirely. The field is
absent where the firmware is the board's own.

## `kernel.flavor` decides how a kernel upgrade arrives

`distro-package` means the kernel comes from the Debian mirror and an upgrade is
`apt upgrade`. `mainline` or `vendor` means boot2deb compiled it, and nothing will ever
offer it to the board. A new one is a `.deb` somebody has to hand it. A tool that intends
to put a kernel on this system needs to know which.

## `layout` matters on a split image

Under `layout = "split"` the boot payload and the root filesystem live on **different
media** — u-boot on the eMMC, the OS on NVMe. A reader that finds this rootfs with no
bootloader beside it is looking at an expected state, not a fault.

## `loader` says where the boot configuration lives

`loader` is `extlinux` or `efi`, and absent on a depthcharge board, whose firmware
loads the kernel itself. Under `extlinux` the boot configuration is
`/boot/extlinux/extlinux.conf` on this rootfs. Under `efi` it is
`/boot/grub/grub.cfg`. The loader and the board DTB are then on the EFI system
partition beside the rootfs, which the board mounts at `/boot/efi`. A reader looking
at the rootfs alone finds `/boot/efi` empty, which is the expected state.

## `pressed` marks a derived image

An image `press` re-assembled contains one extra table. Adding files, or drawing
a fresh identity, makes a press re-assemble:

```toml
[pressed]
source = "turing-rk1-forky"
fresh_identity = true
copies = ["/etc/myapp/site.conf"]
debs = ["myapp_1.2_arm64.deb"]
embedded_image = "turing-rk1-forky.img.xz"
```

Its **absence is the claim**: no `[pressed]` table means this filesystem is the
recipe's canonical artifact, byte for byte. Where it is present, `source` names
the artifact stem the file derives from.

`fresh_identity = true` says the press drew the disk's identifiers for this one
medium (see [Producing images](../press.md#giving-a-medium-its-own-identifiers)).
None of them match the ones the recipe derives, and this key is how a reader
knows why. An image with the recipe's identifiers has no such key.

The other keys list what was added, by kind and destination, never by content.
`reproduce` reproduces builds, not pressings.

The seed partition is deliberately not summarized here. It is self-describing, and
`boot2deb seed` can rewrite it later without touching the filesystem, so a copy of it in
this file would go stale. See [Producing images](../press.md).

## It contains no secrets

boot2deb also emits a **provenance manifest** (a `.provenance.toml`) beside the
image. It records every source pin, the toolchain, the solved package manifest's
digest, and who can reach the image's account. That document stays with the build.

It never ships inside an image. `image.toml` is a deliberately chosen subset of it, with
the account's access record left out, along with everything else an image has no
business containing.

Two values that are in the manifest cannot be in `image.toml` even in principle. The
solved-manifest digest and the package count are *produced by* the rootfs bootstrap.
They are not yet known at the moment the file is written into the rootfs they would
describe.

## Compatibility

`version` is the schema version, and this is a wire format. It is parsed by programs
versioned independently of boot2deb. A reader must check it, and must tolerate fields it
does not recognize. Adding an optional field does not bump the version. Changing what a
field means, or removing one, does.

The file is written as part of the generated config, alongside `/etc/boot2deb/board.conf`.
It therefore folds into the rootfs cache key like every other generated file. A cached
rootfs can never be reused under an identity that disagrees with it.
