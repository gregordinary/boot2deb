# Adding a board

To support a new board, you mostly write config files. A build puts together several small
TOML files, called *layers*, and a new board adds only the ones that aren't there yet. If the
board's SoC is already supported, that can be a single file. You only need to change Rust code
for a new SoC, CPU architecture or boot method.

> [!NOTE]
> This page is for hardware that boot2deb doesn't support yet. For anything else, see:
>
> - [Getting started](../getting-started.md), to build a shipped recipe.
> - [Authoring a recipe](../tutorials/authoring-a-recipe.md), to add a recipe for a supported
>   board.
> - [Adding a patch](adding-a-patch.md), to add a kernel or u-boot patch.

## Generate the first version

Run `new-device` to write the device file and a recipe:

```sh
boot2deb --overlay ~/my-boards new-device my-board
```

It asks for the SoC, boot method, kernel and features, and offers only the valid ones. To skip
the questions, pass `--soc <soc> --non-interactive`. The values it can't work out are marked
`# TODO:`, and you'll need to [look those up](#values-to-look-up). See
[Scaffolding](../reference/cli.md#scaffolding).

The rest of this page explains what goes in those files, and what to add if the board needs
more.

## Where your files go

- **For a board of your own,** use an overlay: a directory you pass with `--overlay <dir>`.
  There's nothing to fork, and the board's lock is written there too. See
  [Overlays](../reference/overlays.md).
- **To add the board to boot2deb,** put the files in the boot2deb tree and open a pull request.

The files are the same either way.

## Code changes

Three lists are fixed in the code, in `crates/core/src/model.rs`:

| List | Values |
| --- | --- |
| `Arch` | `arm64`, `armv7`, `armv6`, `riscv64` |
| `Soc` | `rk3588`, `rk3576`, `rk3566`, `rk3328`, `rk3288`, `bcm2835` |
| `BootMethod` | `rockchip-rkbin`, `depthcharge`, `rpi-firmware` |

If your board uses values from these lists, you don't need any code.

To add one, add the variant to the enum and to its `kebab_enum!` line, then rebuild. The
compiler points out each place that has to handle the new value. A new boot method also needs
code in the engine to write its bootloader to the image.

## The layers to write

Start with the hardware and work up. For a board on a supported SoC, you can usually go
straight to [the device layer](#the-device-layer). The [C100P](../boards/asus-c100p.md) and
the [Chromebit CS10](../boards/asus-chromebit-cs10.md) are each a single device file.

Put anything that's true of every board with the same SoC in the SoC layer. For example,
`socs/rk3288.toml` and `socs/rk3288/` contain the initramfs modules, radio firmware and network
packages that all the RK3288 Chromebooks share. If you're about to copy a file from one board
to another, move it to the SoC layer instead.

### The arch layer

`arches/<arch>.toml` contains the kernel's `ARCH=` value, the kernel image path and the cross
compiler prefix. You only need one for a CPU architecture that isn't there yet.

### The SoC layer

`socs/<soc>.toml` contains what every board with that SoC shares:

- The architecture and the device tree directory
- Packages and firmware the SoC needs
- The modules its boards need in the initramfs
- The default bootloader files, if it's a Rockchip SoC

Files to copy into the image go in `socs/<soc>/overlay/`.

If one of its boards will use a `media-accel-*` feature, also add the sources that the feature
compiles. Those are the `[[userspace]]` entries and `[ffmpeg.base]`, plus `[ffmpeg.rockchip]` if
the SoC uses Rockchip's FFmpeg code. Start from the ones in `socs/rk3588.toml` or
`socs/rk3576.toml`. Leave them out otherwise. If a recipe selects such a feature on a SoC
without them, `resolve` reports an error.

### The boot method layer

`boot-methods/<method>.toml` describes how a family of boards starts up. What's in the file
depends on the method:

- **`rockchip-rkbin`** compiles u-boot and writes it to the space before the first partition.
  The file contains the u-boot source and version, where each part goes, and the loaders that
  u-boot can start.
- **`depthcharge`** compiles no bootloader, because a Chromebook's own firmware loads a signed
  kernel. The file describes the ChromeOS kernel partition and the command line to sign.
- **`rpi-firmware`** compiles no bootloader either. The Raspberry Pi's firmware reads the
  kernel from a FAT volume, and the file contains that volume's size and the `config.txt`
  lines.

Every method also has `supported_socs`, the list of SoCs that can start that way. A new SoC has
to be added to the list of each method its boards use. Otherwise `resolve` refuses the board,
and `new-device` doesn't offer the method.

If you use a field from another method, the file doesn't parse.

A method's own boot files go in `boot-methods/<method>/overlay/`. The hooks that keep each
loader's files up to date after a kernel upgrade are in `loaders/<loader>/overlay/`.

### The device layer

`devices/<device>.toml` is the board itself. Every device states these:

| Field | What it is |
| --- | --- |
| `description` | One line that says which board it is |
| `soc`, `boot_method`, `supported_boot_methods` | The layers it builds on |
| `kernel_dtb` | The board's device tree |
| `supported_kernels`, `default_kernel` | The kernels it can use |
| `device_config_fragments` | Extra kernel options, or `[]` |
| `supported_suites`, `default_suite` | The releases it can use |
| `default_layout`, `image_size` | The shape of the image |
| `hostname` | The image's host name |

#### The file name

Name the file with letters, digits and dashes, up to 63 characters. The name has to work as a
host name, so use `my-board` and not `my_board`. `new-device` accepts only lowercase. See
[Value checks](../reference/config-model.md#value-checks).

#### Bootloader fields

With `rockchip-rkbin`, add `uboot_defconfig`. The board gets its bootloader files from the SoC
layer. If your board has different memory from the SoC's default, name the right memory setup
file from the rkbin repository:

```toml
[rkbin]
tpl = "<the rkbin DDR file for your memory>"
```

If u-boot can set up your board's memory itself, set `ddr_init = "u-boot"` instead. See
[The DDR init](../reference/config-model.md#the-ddr-init).

With `depthcharge`, add a `[depthcharge]` block that sets the board profile and the profiles
the board supports. Don't set `uboot_defconfig`.

#### Kernel options

If only this board needs some kernel options, write them in `fragments/device/my-board.config`
and name the fragment:

```toml
device_config_fragments = ["device/my-board"]
```

`resolve` fails if the file doesn't exist. If the board needs none, use `[]`.

#### A variant of another board

If your board is a supported one with a small difference, use `extends` and state only what
changes:

```toml
extends     = "turing-rk1"
description = "Turing RK1 with different DRAM"
hostname    = "rk1-variant"
```

Your board gets the other one's keys and its `overlay/` files. To replace one of those files,
put your own copy at the same path. Most lists replace the inherited one, and a few add to it.
See [Variant boards](../reference/config-model.md#variant-boards).

### The kmod layer

A kmod builds a driver that isn't in any kernel tree. To see the ones there are, run
`boot2deb list-kmods`. If your chip is listed, add one line to the device:

```toml
device_kmods = ["aic8800"]
```

If it isn't, write `kmods/<name>.toml`. It gives the driver's repository and `ref`, the
directory to build in, and the modules to install. Your own patches for it go in
`kmods/<name>/patches/`.

Keep board details out of that file, because a device can't override it. If a board needs
different build options, write a second kmod. See
[Out-of-tree modules](../reference/config-model.md#out-of-tree-modules).

### The kernel layer

**Use Debian's own kernel if it runs your board.** `apt` then keeps the kernel up to date, and
you don't have to build one. Write `kernels/<kernel>.toml` with `flavor = "distro-package"` and
the package name, such as `linux-image-armmp`. A single definition works for every suite.

Otherwise, write a `mainline` or `vendor` definition. It contains the kernel's source, its
config fragments and its patch series. Each kernel version gets its own file. If you have no
patches, set `patch_series = "none"`.

These device fields only work with a kernel that boot2deb compiles, and `resolve` rejects them
with Debian's: `device_dts`, `device_config_fragments`, `device_patch_series` and
`device_kmods`.

## Files to copy into the image

Any layer can include directories of files for the image:

| Directory | When it's copied in |
| --- | --- |
| `overlay/` | After every package is installed, so your file replaces the package's |
| `overlay-pre/` | Before any package is installed, so an install script can see the file |
| `overlay-nonfree/` | With `overlay/`, but not in a [libre](../reference/config-model.md#deblobbed-kernels) build. SoC and device layers only |

Use `overlay/` unless a package's install script needs the file. Jellyfin's
`/etc/jellyfin/encoding.xml` is one that does. Jellyfin has to be able to write to that file,
and the install script gives everything already in the directory to Jellyfin's user. A file
that's copied in later would still belong to root.

Don't write these files yourself, because boot2deb generates them from the config:

- The `depthcharge-tools` settings
- The initramfs settings and module list. Put the modules in a layer's `[initramfs]` table

## Other files

- **Signing keys** go in `blobs/keyrings/`, with a list of their fingerprints. You only need one
  if you add an apt repository.
- **Kernel config fragments** go in `fragments/<name>.config`. A kernel or device lists them.
- **Kernel patches** go in the separate `patches` repository. See
  [Adding a patch](adding-a-patch.md).
- **A device tree** of your own goes beside the device, if the board's
  [isn't upstream](#a-new-device-tree).

You also need a recipe, in `recipes/<device>/<leaf>.toml`. See
[Authoring a recipe](../tutorials/authoring-a-recipe.md).

## Values to look up

`resolve` catches most mistakes, such as a missing fragment or an image size that doesn't fit.
It can't check these two, so a typo only shows up when the build gets to them:

| Field | What it is | Fails in |
| --- | --- | --- |
| `kernel_dtb` | The board's device tree, under `arch/<arch>/boot/dts/` in the kernel source | The kernel build |
| `uboot_defconfig` | The board's config, under `configs/` in the u-boot source | The u-boot build |

Check that both exist in the kernel and u-boot versions you're pinning. On a Rockchip board, also
check that the SoC's default memory setup file is right for your board's memory.

### A new device tree

The kernel sometimes has all the drivers for a board but no device tree for it. In that case,
copy the device tree of the closest board and edit it. Put it beside your device file and list
it in `device_dts`:

```toml
kernel_dtb = "rockchip/rk3576-my-box.dtb"
device_dts = ["devices/my-box/dts/rk3576-my-box.dts"]
```

The kernel build then compiles it like any other board's. `resolve` also checks that one of
the listed files produces `kernel_dtb`. While you're editing it, use
`build <recipe> --stage dtb` to rebuild only the device tree.

Use `device_dts` for a new file only. To change a device tree that's already in the kernel,
write a patch. The build stops if a file in `device_dts` would replace one of the kernel's.

## Bring it up

Run these in order. The first five find most mistakes before anything compiles:

```sh
# 1. Check that the parts fit together.
boot2deb resolve <recipe>

# 2. Check that your host can build it.
boot2deb doctor <recipe>

# 3. Look up the upstream versions and write them to the lock.
boot2deb update <recipe> --kernel-ref <tag>

# 4. Check that the patches apply. If you have a kernel checkout, --kernel-src ../linux
#    saves a large download.
boot2deb verify-patches <recipe>

# 5. Check that the kernel config generates.
boot2deb verify-config <recipe>

# 6. Build.
boot2deb build <recipe>
```

If the board installs Debian's kernel, leave out `--kernel-ref` and skip steps 4 and 5. Otherwise
those two steps download the sources they need, so a kernel checkout is optional. See
[Verification](../reference/cli.md#verification).

## Example: a second RK3588 board

This board uses a supported SoC, so it needs only a device file and a recipe.

`devices/my-board.toml`:

```toml
description             = "My RK3588 board"
soc                     = "rk3588"
boot_method             = "rockchip-rkbin"
supported_boot_methods  = ["rockchip-rkbin"]
uboot_defconfig         = "my-board-rk3588_defconfig"    # look this up in u-boot
kernel_dtb              = "rockchip/rk3588-my-board.dtb" # look this up in the kernel
device_config_fragments = []
supported_kernels       = ["rk3588-mainline-7.4"]
default_kernel          = "rk3588-mainline-7.4"
supported_suites        = ["forky"]
default_suite           = "forky"
default_layout          = "combined"
hostname                = "my-board"
image_size              = "2G"
supported_bl31          = ["rkbin", "tfa"]
default_bl31            = "rkbin"
```

The last two lines choose the BL31, which is the Arm firmware that runs before the kernel. It's
either Rockchip's prebuilt file or Trusted Firmware-A built from source. Keep the default on
`rkbin` until the board has booted with `tfa`. See
[The BL31](../reference/config-model.md#the-bl31).

`recipes/my-board/forky.toml`:

```toml
device   = "my-board"
kernel   = "rk3588-mainline-7.4"
suite    = "forky"
features = ["media-accel-rockchip"]   # or [] for a plain image
layout   = "combined"
```

Then [bring it up](#bring-it-up) as `my-board/forky`.

## Document your board

If you're adding the board to boot2deb, write a page for it like the one for the
[Turing RK1](../boards/turing-rk1.md). Explain how to flash it, because that's
different for every board. You can start from this outline:

```markdown
# <Board name>

The `<recipe>` recipe builds a bootable Debian <suite> image for the <board> (<SoC>).

Build it as in [Getting started](../getting-started.md):

    boot2deb build <recipe>

## Flash
<How to get the image onto the board: card reader, BMC, USB or something else>

## Serial console
<UART pins, adapter and baud rate>

## First boot
<How to log in, and anything to expect the first time>
```
