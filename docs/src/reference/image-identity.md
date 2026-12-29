# Image identity

Every image boot2deb builds contains the file `/etc/boot2deb/image.toml`. It is a small
TOML document that describes the image: the device it is for, how it boots, and the kernel
it runs.

The file is for tools that read the image from outside. A rescue tool might read the disk
from a USB stick, or read a dump of the eMMC on a laptop, without mounting the
filesystem. Such a tool can find the partition table, the boot method and the kernel on
the disk itself. `image.toml` supplies the facts the disk does not show.

## Examples

An image for a depthcharge board:

```toml
version = 1

[image]
device = "asus-c201"
description = "ASUS Chromebook C201 (RK3288, google,veyron-speedy)"
arch = "armv7"
soc = "rk3288"
boot_method = "depthcharge"
board = "speedy"
distro = "debian"
suite = "forky"
features = ["wifi"]
layout = "combined"
hostname = "asus-c201"

[kernel]
id = "debian-armmp"
flavor = "distro-package"
package = "linux-image-armmp"
```

An image for a `rockchip-rkbin` board with a compiled kernel. It has no `board` field,
and its kernel is a git commit rather than a package:

```toml
version = 1

[image]
device = "turing-rk1"
description = "Turing RK1 (RK3588) compute module"
arch = "arm64"
soc = "rk3588"
boot_method = "rockchip-rkbin"
bl31 = "rkbin"
distro = "debian"
suite = "forky"
features = []
layout = "combined"
loader = "extlinux"
hostname = "turing-rk1"

[kernel]
id = "rk3588-mainline-7.4"
flavor = "mainline"
reference = "v7.4"
commit = "87b69755cfd30f028f8f8822a7f1ea88036f7d88"
patch_series = ["rk3588-accel"]
```

A field that does not apply to an image is left out. It is never an empty string.

## `board`: the depthcharge board profile

`board` is the depthcharge board profile the kernel partition was signed for. No other
part of the image records it. `depthchargectl` normally finds the profile from the
running board's hardware ID and device tree, which a tool on another machine cannot read.
To sign a new kernel for a C201 from a laptop, pass the value of this field to
`depthchargectl`, as `--board speedy`.

The profile also depends on the firmware. A C201 with stock firmware and one with
libreboot are the same board, but they take different profiles. They are therefore
separate build points, `asus-c201/forky` and `asus-c201-libreboot/forky`.

A reader can find most of the other `[image]` fields from the disk. Compare the two: a
difference means that the disk or the file is wrong.

## `bl31`: the firmware under the kernel

`bl31` gives the BL31 in the bootloader that was built with the image. `rkbin` is
Rockchip's prebuilt one, and `tfa` is Trusted Firmware-A built from source. The root
filesystem does not show which one a board runs. The field is absent on a board that
boots with its own firmware.

## `layout` and `loader`: boot file locations

`layout` is `combined` or `split`. On a `split` image the bootloader and the root
filesystem are on different media, such as u-boot on eMMC and the system on NVMe. A root
filesystem with no bootloader beside it is therefore normal on a `split` image.

`loader` tells a reader where to find the boot configuration:

| `loader` | Boot configuration | Loader files |
|---|---|---|
| `extlinux` | `/boot/extlinux/extlinux.conf` | None. u-boot reads the menu directly. |
| `efi` | `/boot/grub/grub.cfg` | GRUB and the board DTB, on the EFI system partition |
| absent | None. The board's firmware loads the kernel itself. | None |

The board mounts the EFI system partition at `/boot/efi`. That directory is empty when a
reader opens only the root filesystem.

## `kernel.flavor`: how a kernel upgrade arrives

`flavor` tells a tool how to put a new kernel on the system:

- `distro-package`: the kernel comes from the distribution's archive, and `apt upgrade`
  updates it.
- `mainline` or `vendor`: boot2deb compiled the kernel. No archive offers a newer one, so
  an upgrade is a `.deb` that you install yourself.

## `pressed` marks a derived image

An image that `boot2deb press` changed has one more table. A press changes an image when
it adds files, or when it gives the image fresh identifiers:

```toml
[pressed]
source = "turing-rk1-forky"
fresh_identity = true
copies = ["/etc/myapp/site.conf"]
debs = ["myapp_1.2_arm64.deb"]
embedded_image = "turing-rk1-forky.img.xz"
```

| Key | Meaning |
|---|---|
| `source` | The name of the build artifact the image was made from |
| `fresh_identity` | `true` when the press drew new identifiers for this medium. Absent otherwise. |
| `copies` | The paths of the files that were added |
| `debs` | The packages that were added, for first boot to install |
| `embedded_image` | The image file that was embedded, for a later install to internal storage |

An image with no `[pressed]` table has the root filesystem that the recipe's build
produced, unchanged.

The disk of an image with `fresh_identity = true` does not match the identifiers the
recipe derives. See
[Giving a medium its own identifiers](../press.md#giving-a-medium-its-own-identifiers).

The table lists what was added, but not its contents. It also omits the seed partition,
which `boot2deb seed` can rewrite later without changing the root filesystem.
`boot2deb reproduce` works on builds only, so it does not repeat a press.

## What the file leaves out

`image.toml` contains no secrets, because anyone with the image can read it. The build
also writes a provenance manifest, `<point>.provenance.toml`, beside the image. That
manifest has every source pin, the toolchain, and the record of who can log in to the
image's account. It stays with the build and is never put into an image.

The manifest also has the digest of the solved package list and the package count. Both
are results of building the root filesystem, so they are not known when `image.toml` is
written into it.

## Compatibility

`version` is the version of the file format. Programs that are released separately from
boot2deb read this file, so the format follows these rules:

- A reader must check `version`.
- A reader must ignore fields it does not know.
- A new optional field does not change `version`.
- A removed field, or one with a new meaning, does change it.

The file is part of the root filesystem's cache key. A cached root filesystem is
therefore never reused for an image with a different identity.
