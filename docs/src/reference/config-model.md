# Config model

A build is described by small TOML files called *layers*. Each layer states one kind of fact,
such as what a SoC needs or which kernels a board supports. A recipe picks from them, and
boot2deb resolves the result into one complete build.

This page explains what each layer is for and how they combine. For step-by-step guides, see
[Authoring a recipe](../tutorials/authoring-a-recipe.md) and
[Adding a board](../contributing/adding-a-board.md).

## The choices in a build

A recipe is for one device. It can also set any of these *axes*, and each one that it leaves out
takes a default:

| Axis | What it decides | Default from |
| --- | --- | --- |
| `kernel` | The [kernel](#kernels), with its config fragments and patch series | Device |
| `suite` | The release that the packages come from, such as `forky` or `resolute`. It also decides the [distribution](#suites-and-distributions) | Device, or `base.toml` |
| `uboot_series` | The patches applied to [u-boot](#the-bootloader) | Device |
| `bl31` | Where the [BL31](#the-bl31) firmware comes from: `rkbin` or `tfa` | Device |
| `loader` | What starts the kernel: [`extlinux` or `efi`](#the-loader) | Boot method |
| `layout` | One whole-disk image (`combined`), or separate bootloader and rootfs images (`split`) | Device, or `base.toml` |
| `features` | A list of [additions](#features) to the base image | None |
| `image_size` | The [size of the disk image](#image-size) | Device, or `base.toml` |

`base.toml` has a default suite, layout and image size for every board: `default_suite`,
`default_layout` and `image_size`. A device sets the same key only if its board needs another
value. In the same way, a recipe states an axis only if it differs from the default.

A device states which values it supports for most of these. `resolve` refuses any other value
and lists the valid ones:

```sh
boot2deb resolve h96-max-m9/forky --suite trixie
```

```text
error: device 'h96-max-m9' does not support suite 'trixie' (supported: forky)
```

A recipe can also set the account, locale, timezone, keyboard and time servers. The user guide
covers those in [The account, sudo, and SSH keys](../access.md),
[Locale, timezone, and keyboard](../localization.md) and
[The clock and time sync](../clock.md).

### Trying a choice

`resolve` and `doctor` take a flag for each axis, such as `--kernel`, `--suite` or `--loader`.
They show the result and change nothing.

`build` takes only `--feature`, `--layout` and `--image-size`. `--feature` selects a
[lock](#feature-selections), and the other two affect only how the image is packaged. Every
other choice comes from the recipe and its lock.

## The layers

The layers are the top-level directories of the config tree:

| Directory | What a layer describes |
| --- | --- |
| `base.toml` | Settings for every image: base packages, account, locale, time, the `patches` repository, and the default suite, layout and size |
| `distros/` | A distribution: its archive, keyring and default account |
| `arches/` | A CPU architecture: kernel image path and cross compiler |
| `socs/` | A SoC: firmware, bootloader blobs, media sources |
| `boot-methods/` | How a family of boards starts up |
| `loaders/` | What starts the kernel from the image |
| `devices/` | A board |
| `kernels/` | A kernel definition |
| `kmods/` | An out-of-tree kernel module |
| `features/` | An addition that a recipe can select |
| `recipes/` | A build, with its lock beside it |

Three more directories contain files that layers refer to: kernel config `fragments/`, `blobs/`
for the archive keyrings, and `debs/`. Patch series are in a separate
[`patches` repository](#patch-series).

The four hardware layers merge into one description of the board. A later layer overrides an
earlier one:

```
arches ← socs ← boot-methods ← devices
```

A value belongs in the lowest layer that fully decides it. For example, the RAM setup blob
depends on the memory a board has, so a board with different memory sets it in the device
layer.

A layer can come with an `overlay/` directory of files to copy into the image. Your own layers
can live in a directory outside the tree. See [Overlays](overlays.md).

### Repeated values

Some values appear twice on purpose. `default_kernel` also has to be in `supported_kernels`,
and `kernel_dtb` repeats the SoC's device tree directory. Each file can then be read by itself
and found with `grep`. Resolution checks that the copies agree, and `boot2deb new-device`
writes them for a new board.

Leave out any other value that a lower layer already sets. The file then shows what is special
about the board, and a change to the lower layer applies to it.

## Suites and distributions

A recipe gives a suite and never a distribution. Resolution finds the one `distros/` layer that
lists the suite and the board's architecture:

| Layer | Suites | Architectures |
| --- | --- | --- |
| `distros/debian.toml` | `bookworm`, `trixie`, `forky`, `sid`, and Debian's names such as `stable` | `arm64`, `armv7`, `riscv64` |
| `distros/raspbian.toml` | `trixie`, `forky` | `armv6` |
| `distros/ubuntu.toml` | `resolute` | `arm64` |

`forky` on an ARMv6 board is therefore Raspbian's forky, and Debian's on any other board.

A device lists the suites it supports in `supported_suites`. The kernel, firmware and Wi-Fi
driver a board needs do not exist in every suite. A device that works with any suite declares
`supported_suites = ["*"]`, with no other entry.

The distribution layer decides these things:

| Setting | Debian | Raspbian | Ubuntu |
| --- | --- | --- | --- |
| Default account | `debian` | `debian` | `ubuntu` |
| Initramfs generator | initramfs-tools | initramfs-tools | dracut |
| Time client | `systemd-timesyncd` | `systemd-timesyncd` | `chrony` |
| Network setup on a wired board | `dhcpcd` | `dhcpcd` | netplan and systemd-networkd |
| Extra apt pockets | `-updates`, `-security` | None | `-updates`, `-backports`, `-security` |
| `boot2deb try` | Supported | Not supported | Supported |

`sid` has no extra pockets.

A recipe can set `initramfs_generator` to the other generator. Boards that use the `depthcharge`
or `rpi-firmware` boot method support only initramfs-tools.

The build compiles in a root of the same distribution and suite as the image. Raspbian
publishes only the board's architecture, so its layer sets `host_distro = "debian"`, and its
kernels compile in a Debian root.

### Packages that differ by distribution or suite

A package entry can name the distributions it applies to:

```toml
packages = [
    { name = "firmware-misc-nonfree", distros = ["debian"] },
    { name = "linux-firmware-misc", distros = ["ubuntu"] },
]
```

An entry can name suites instead, for a package that a release adds, drops or renames:

```toml
packages = [
    "network-manager",
    { name = "network-manager-tui", suites = ["forky", "sid"] },
]
```

An entry that does not apply has no effect. This works in every `packages` and
`nonfree_firmware_packages` list. `exclude` takes plain names only, because excluding a package
that does not exist does nothing.

There is no way to write "from forky on". The list has to be updated when a suite is added, and
[`verify-packages`](cli.md#verification) checks every entry against the archive. A misspelled
suite is not an error by itself, because the entry then never applies. `verify-packages`
reports a suite that no recipe builds:

```text
note     : <package> in <layer> names suite '<suite>', which no recipe in this tree builds — check the spelling
```

An empty `suites` list is an error.

## Kernels

A kernel definition, `kernels/<id>.toml`, is one of two kinds:

| `flavor` | What the build does | What the definition contains |
| --- | --- | --- |
| `mainline` or `vendor` | Compiles the kernel from source | The source, a base config, config fragments and [patch series](#patch-series) |
| `distro-package` | Installs the distribution's kernel package | The package name, such as `linux-image-armmp` |

For a board that Debian's kernel supports, such as the Veyron Chromebooks, `distro-package` is
usually the better choice. There is nothing to compile, and the running board gets Debian's
security updates through `apt`.

One `distro-package` definition covers every suite, because the suite decides the version. A
recipe that uses one has no `[kernel]` table in its lock.

A device that uses such a kernel cannot set `device_dts` or `device_config_fragments`, because
they have no effect without a compile. Resolution refuses them.

A compiled kernel's definition has a `track`, such as `7.4.y`, and the lock pins the exact
version. See [Moving a board to a newer kernel](../tutorials/newer-kernel.md).

### A variant of another kernel

A compiled kernel can extend another definition and state only the difference:

```toml
# kernels/rk3288-libre.toml
extends = "rk3288-mainline"
source  = { git = "git://linux-libre.fsfla.org/releases.git", ref = "sources/v7.4-gnu" }
libre   = true
expect  = []
```

Every key in the variant replaces the parent's, including a whole list. Here, `expect = []`
drops the parent's checks for nonfree firmware.

### Deblobbed kernels

`libre = true` marks a compiled kernel whose source is
[GNU Linux-libre](https://www.fsfla.org/ikiwiki/selibre/linux-libre/), which cannot load
nonfree firmware. `kernels/rk3288-libre.toml` is the one that ships.

Selecting such a kernel also removes nonfree software from the rest of the image:

| What | Where it's declared | On a libre kernel |
|---|---|---|
| Nonfree firmware packages | `nonfree_firmware_packages` in the SoC and device layers | Left out |
| Vendored firmware files | An `overlay-nonfree/` directory beside a SoC or device layer | Left out |
| Apt components | The distribution's `free_components` | Only these are used. On Debian, that is `main` |

A build with any other kernel is not affected. The compiler's own root keeps all of the
components, because it is not part of the image.

A nonfree package that another package depends on can still be installed, because the packages
are left out and not forbidden. In a distribution without `free_components`, such as Ubuntu, a
libre kernel is an error.

## Patch series

A **patch series** is an ordered list of patches that a build applies to its sources before it
compiles them. Series are in the separate `patches` repository. To add to one, see
[Adding a patch](../contributing/adding-a-patch.md).

Several layers can name series:

| Set in | Field | Patches |
| --- | --- | --- |
| Kernel definition | `patch_series` | The kernel, FFmpeg and the media libraries |
| Device | `device_patch_series` | The same |
| Feature | `patch_series` | The same |
| Device or recipe | `supported_uboot_series`, `uboot_series` | [u-boot](#the-bootloader) |
| Feature | `patch_series` in `[[apps]]` | The feature's [application](#applications) |

`base.toml` has the address of the repository, `patches_url`. A kernel, the boot method and an
application can each set their own `patches_url` and `patches_ref`, for a series that is kept
somewhere else.

There is no flag to choose a kernel's series, because a series is written for a particular
kernel version. The kernel's own series apply first, then the device's, then each feature's.
A series that more than one of them lists applies once, in the first of those places.

A kernel that needs no patches sets `patch_series = []`. Its build does not read the
`patches` repository, and its lock has no `[patches]` table.

### Version ranges

A series states the versions it covers. An entry in it can state a narrower range:

```toml
applies_to_kernel = ">=7.4, <7.6"

kernel = [
  "example/010-always.patch",
  { path = "example/020-old.patch", kernels = "<7.5" },
  { path = "example/020-new.patch", kernels = ">=7.5" },
]
```

| Field | Matched against | Scopes it covers |
| --- | --- | --- |
| `applies_to_kernel` | The kernel version | `kernel`, `ffmpeg`, `userspace` |
| `applies_to_uboot` | The u-boot version. `>=2026.01` works, with the zero | `uboot` |
| `applies_to_app` | The application's `ref` | `app`, `app_packaging` |

A build refuses a series whose range does not include its version. A series that leaves the
range out covers every version. Every u-boot series does this.

If a new kernel needs a different version of one patch, add a second entry for the new range. If
upstream has merged a patch, give its entry an upper bound. The same series then still builds the
older kernel.

An entry whose range is outside the series' own can never apply. `verify-patches` warns about it,
so that you can remove it.

### What the lock records

The lock pins the `patches` repository once, for the whole build:

```toml
[patches]
source = "https://github.com/gregordinary/patches.git"
ref = "main"
commit = "22821f8eeb92c23798fa80bddc872f8601fa0846"
```

`update` takes the commit from a local checkout of the `patches` repository. All the layers of a
build have to name the same repository and `ref`.

Each patched source then records its own series, and a digest of the patches in them:

```toml
[kernel.patches]
series = ["rk3588-accel"]
sha256 = "5020c618f4cfda0bbecb07dc50bb5bbf3c61e46bba7665b27b3016fc8de60824"
```

The digest covers the name and contents of each patch that applies to the source at its version,
in order. It decides what gets rebuilt. If the commit moves but a source's digest does not,
nothing about that source changes. Its revision stays the same, and its cached build is used
again. `build` checks that the patches it fetched match the digest before it applies them.

> [!CAUTION]
> A commit that exists only in your checkout works for you and for nobody else. Push it before
> you share the lock. [`verify-sources`](cli.md#verification) finds pins that cannot be fetched.

## Boot methods

`boot-methods/<method>.toml` describes how a family of boards starts up. Each method has its own
fields, and a field from another method is an error.

| Method | Boards | Who provides the bootloader |
| --- | --- | --- |
| `rockchip-rkbin` | Rockchip boards that boot through u-boot | boot2deb compiles it |
| `depthcharge` | ChromeOS devices | The board's own firmware |
| `rpi-firmware` | Raspberry Pi | Raspberry Pi's GPU firmware, on the disk image |

A device only sets the fields that its boot method uses. It sets `boot_method`, and adds
`supported_boot_methods` only if the board can start in more than one way.

Each file lists the SoCs that can start that way in `supported_socs`. A device whose SoC is not
in the list is an error, and `new-device` offers only the boot methods that list the SoC.

### rockchip-rkbin

The layer contains the u-boot source and version, the offsets of the bootloader files, and the
[loaders](#the-loader) that u-boot can start. The bootloader goes in the space before the first
partition. The device sets `uboot_defconfig`.

Most boards also need files from Rockchip: the DDR blob that sets up the RAM
([some boards](#the-ddr-init) don't use it), and the [BL31](#the-bl31) if the board uses
Rockchip's. The boot method sets the repository they come from, and the SoC layer lists the
files and their directory:

```toml
# boot-methods/rockchip-rkbin.toml
[rkbin.upstream]
git = "https://github.com/rockchip-linux/rkbin.git"
ref = "master"

# socs/rk3588.toml
[rkbin]
atf = "rk3588_bl31_v1.56.elf"
tpl = "rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.24.bin"

[rkbin.upstream]
dir = "bin/rk35"
```

A device can set any of these keys too. The device's value is used first, then the SoC's, then
the boot method's.

The lock pins a commit of that repository and the SHA-256 of each file. The build fetches only
those files, and refuses one whose hash is different. For an offline build,
`build --blobs-dir <dir>` reads them from a local directory and checks the same hashes.

`update` keeps the locked commit while it contains every file that the layers name. Rockchip
deletes old versions, so following the branch would break a recipe that still uses one. To find
newer versions, use [`outdated`](cli.md#what-has-moved-upstream).

### depthcharge

The firmware on a ChromeOS device loads a signed kernel straight from a partition. The layer
describes those partitions and the kernel command line, which is part of what is signed. The
device sets a [board profile](#board-profiles).

`kpart_slots = 2` gives the image two kernel partitions. The first contains the kernel, and the
second is empty. A kernel upgrade writes to the one that is not in use. If the new kernel does not
boot, the firmware goes back to the old one. See
[Upgrading the kernel](../kernel-upgrades.md#chromeos-boards).

### rpi-firmware

A Raspberry Pi loads its GPU firmware from a FAT partition on the disk. The firmware reads
`config.txt`, then starts the kernel that it specifies, with the command line in `cmdline.txt`.

The layer sets the size of that partition. Its `[gpu_firmware]` table says where the firmware
files come from, and lists the file and the `config.txt` lines that every Raspberry Pi takes:

```toml
[gpu_firmware]
files      = ["LICENCE.broadcom"]
config_txt = ["enable_uart=1", "upstream_kernel=1"]

[gpu_firmware.upstream]
git = "https://github.com/raspberrypi/firmware.git"
ref = "1.20260915"
dir = "boot"
```

The SoC layer has a `[gpu_firmware]` table too, with the files and the lines for that SoC:

```toml
[gpu_firmware]
files      = ["start4.elf", "fixup4.dat"]
config_txt = ["arm_64bit=1"]
```

A build gets the SoC's files and lines, followed by the boot method's. The files are pinned and
checked the same way as the Rockchip ones.

`resolve` reports an error if two lines set the same key. It also refuses a key that the
kernel hook writes: `kernel`, `initramfs`, `device_tree`, `cmdline` or `os_prefix`.

The partition is mounted at `/boot/firmware` on the running board. A kernel hook copies each new
kernel there and updates both text files. This method supports only the `combined` layout.

The hook also applies device-tree overlays to the kernel's device tree. A device puts an
overlay's source in its `overlay/etc/boot2deb/dt-overlays/`, in a file that ends in `.dts`. The
device then needs the `device-tree-compiler` package. See
[Device-tree overlays](../boards/raspberrypi-4b.md#device-tree-overlays).

### Board profiles

A `depthcharge` board has a profile, which is the name that `depthcharge-tools` uses for a kind
of firmware. It decides the largest kernel image that the firmware loads and how the initramfs is
packed.

The profile describes the firmware a unit runs, not the model. An ASUS C201 has one profile with
its original firmware and another with libreboot. The device sets a default and the profiles it
supports, and a recipe selects one with `board`. An image for the original firmware also boots
on libreboot, but not the other way around, so the original is the default. Only
libreboot has been tested. Setting `board` on a device with another boot method is an error.

A profile with a higher limit needs larger kernel partitions. A device sets both together, as in
`devices/asus-c201-libreboot.toml`:

```toml
extends = "asus-c201"

[depthcharge]
board            = "speedy-libreboot"
supported_boards = ["speedy-libreboot"]
kpart_size       = "32MiB"
```

The size of the kernel partitions decides where the root filesystem starts. It also decides how
the initramfs is compressed. `xz` makes the smallest one, and `zstd` is used if there is room for
it, because it unpacks faster. `resolve` shows the choice in its `initramfs` line.

### Partitions

The root filesystem is always last, so that it can grow to fill the disk. The seed partition
contains the [settings for one unit](../press.md#personalizing-each-unit).

| Boot method and loader | Partition table | Partitions, in order |
| --- | --- | --- |
| `rockchip-rkbin`, `extlinux` | GPT | Seed, root |
| `rockchip-rkbin`, `efi` | GPT | Seed, EFI system partition, root |
| `depthcharge` | GPT | Seed, the two kernel partitions, root |
| `rpi-firmware` | MBR | Boot volume, seed, root |

u-boot looks for a partition with the "legacy BIOS bootable" attribute. The build sets it on the
root partition with `extlinux`, and on the EFI system partition with `efi`. If you change the partition
table of an `extlinux` image, keep the attribute. Without it, u-boot looks only at the seed.

## The bootloader

A device's u-boot can come in several versions, such as one that ships in an image and another
for recovery. They differ only in the patch series applied to the same u-boot source:

```toml
# devices/<board>.toml
supported_uboot_series = ["rk3576-display", "h96-max-m9-util"]
default_uboot_series   = "rk3576-display"
```

A recipe selects one with `uboot_series`. The series comes from the `patches` repository that
the boot method specifies, and the lock records it in `[uboot.patches]`.

A device with no `supported_uboot_series`, such as the Radxa ZERO 3E, uses u-boot without
patches. On a device that has some, `uboot_series = "none"` does the same. A device that lists
series but no default is an error, unless the recipe selects one. So is `uboot_series` on a board
whose boot method does not compile u-boot.

### Bootloader-only recipes

A recipe can build a bootloader and nothing else:

```toml
# recipes/rk3576-generic/util.toml
device       = "rk3576-generic"
deliverable  = "uboot"
uboot_series = "rk3576-util"
```

It has no kernel, suite, features or root filesystem, and setting one is an error. Its boot
method has to compile a bootloader, so a `depthcharge` device cannot have such a recipe.

`rk3576-generic` is not a board. It is a device for u-boot images that work on every RK3576
board. See [RK3576 u-boot images](rk3576-uboot-images.md).

## The BL31

The BL31 is firmware that keeps running beneath Linux on a Rockchip board. It starts the CPU
cores, handles power-off and restart, and controls some of the clocks. It comes from one of two
places:

| `bl31` | Source | Where it's set |
| --- | --- | --- |
| `rkbin` | Rockchip's prebuilt file | `atf` in the SoC layer's `[rkbin]` table |
| `tfa` | Trusted Firmware-A, compiled from source | The `[tfa]` tables of the boot method and the SoC |

```toml
# boot-methods/rockchip-rkbin.toml
[tfa]
git        = "https://git.trustedfirmware.org/TF-A/trusted-firmware-a.git"
ref        = "v2.16.0"
submodules = ["contrib/dtc"]   # the only one a BL31 build needs

# socs/rk3588.toml
[tfa]
plat = "rk3588"                # TF-A's PLAT=
```

One line in the boot method therefore moves every board to a new release. A SoC layer can set
the other keys for itself. A SoC that has no `[tfa]` table cannot use `tfa`.

A device lists the ones it supports, because the BL31 has to be tested on each board:

```toml
# devices/<board>.toml
supported_bl31 = ["rkbin", "tfa"]
default_bl31   = "rkbin"
```

A recipe selects one with `bl31 = "tfa"`. These rules apply:

- A device that has no `supported_bl31` supports only `rkbin`.
- It doesn't change the [DDR init](#the-ddr-init), which the device sets separately.
- A board whose boot method does not compile u-boot cannot set `bl31`.
- After you change it in a recipe, run `update`. `build` refuses the old lock.

The version of the u-boot package includes its BL31, as in `2026.10+rkbin1.56-1` or
`2026.10+tfa2.16.0-1`. The number at the end is its
[revision](reproducibility.md#the-u-boot-packages-revision-and-configuration).

## The DDR init

The DDR init is the first code a Rockchip board runs. It sets up the RAM and the speed the RAM
runs at. A device sets where it comes from:

| `ddr_init` | Source | What the device needs |
| --- | --- | --- |
| `rkbin` (the default) | Rockchip's prebuilt file | `tpl` in the `[rkbin]` table of the SoC or the device |
| `u-boot` | u-boot, compiled from source | A `uboot_defconfig` that builds u-boot's own DDR init |

```toml
# devices/<board>.toml
ddr_init = "u-boot"
```

u-boot has its own DDR init for older SoCs, such as the RK3328. It has none for the RK3566, the
RK3576 or the RK3588.

A recipe can't change `ddr_init`, because the right one depends on the board's memory. With
`u-boot`, a `tpl` in the device file is an error. The build also stops if the u-boot
configuration doesn't match `ddr_init`.

## The loader

The loader finds the kernel on the image and starts it. The boot method lists the ones that its
firmware supports, and a default. A recipe selects one with `loader`:

| `loader` | How the board starts | What's updated after a kernel upgrade |
| --- | --- | --- |
| `extlinux` | u-boot reads `/boot/extlinux/extlinux.conf` | That file, and the device tree in `/boot` |
| `efi` | u-boot's UEFI support starts GRUB, which reads `/boot/grub/grub.cfg` | That file, and the device tree on the EFI system partition |

Only `rockchip-rkbin` has loaders to choose from. With the other boot methods, or in a
bootloader-only recipe, setting `loader` is an error.

Each loader is a layer, `loaders/<loader>.toml`, whose overlay contains the kernel hooks.

### The EFI system partition

With `efi`, the image has an EFI system partition, which is mounted at `/boot/efi`. It is 128 MiB
and contains three files:

- GRUB at `\EFI\BOOT\BOOTAA64.EFI`, the path that firmware tries when it has no boot entry.
- GRUB again under `\EFI\debian\`, where Debian's package keeps it.
- The board's device tree under `\dtb\`, so that the board boots with the one its kernel was
  built with.

GRUB looks for `/boot/grub` on the disk it was started from. A board with several disks therefore
boots the system on that disk.

On the running board, Debian's own tools update GRUB and its menu. If `/boot/efi` is not
mounted, a kernel upgrade stops with an error, because the firmware would never see the new
device tree. The board still boots without that mount.

The build does not run `grub-install`, which needs a real disk. It does the same steps itself,
and fails if GRUB or the device tree is missing from the partition.

## Out-of-tree modules

Some hardware needs a driver that is not in the kernel source, such as a Wi-Fi chip whose
maker publishes its own. `kmods/<name>.toml` describes such a module:

```toml
description = "AICSemi AIC8800 SDIO Wi-Fi (radxa-pkg tracking fork)"

git    = "https://github.com/radxa-pkg/aic8800.git"
ref    = "main"
subdir = "src/SDIO/driver_fw/driver/aic8800"

repo_patches  = ["fix-sdio-firmware-path.patch"]   # from the fetched repository
local_patches = ["0001-quiet-log-level.patch"]     # from kmods/aic8800/patches/
make_args     = ["CONFIG_FDRV_NO_REG_SDIO=y"]
modules       = ["aic8800_bsp", "aic8800_fdrv"]
```

A device asks for it by name:

```toml
device_kmods = ["aic8800"]
```

The build fetches the source at the locked commit, applies the patches, and compiles the module
against the board's kernel. It ships as `<name>-modules-<kernel version>`. Any firmware goes in a
separate `<name>-firmware` package, so that two installed kernels can share it.

`boot2deb list-kmods` lists the modules. A device cannot change one. If a board needs different
settings, copy the file to a new name. An [overlay](overlays.md) can change a shipped module for
every board.

The patches are in the config tree and not in the `patches` repository, because they depend on
the driver's version and not on the kernel's.

## Devices

`devices/<device>.toml` describes one board. [Adding a board](../contributing/adding-a-board.md)
lists the fields that every device needs. This section covers the ones that need more
explanation.

### Device trees

`kernel_dtb` is the path of the board's device tree in the kernel source. If the kernel does not have one
yet, the device can supply it with `device_dts`:

```toml
kernel_dtb = "rockchip/rk3576-h96-max-m9.dtb"
device_dts = ["devices/h96-max-m9/dts/rk3576-h96-max-m9.dts"]
```

The build copies these files into the kernel source and builds them with the kernel. They can
include the kernel's own files, such as the SoC's `.dtsi`.

`device_dts` only adds files. To change a device tree that the kernel already has, use a patch.
While you work on one, `build <recipe> --stage dtb` rebuilds only the device tree, in seconds.

### Kernel arguments

`kernel_cmdline` adds arguments to the kernel command line:

```toml
kernel_cmdline = "cpuidle.off=1"
```

They apply on every boot method, and stay in place after a kernel upgrade. `root=` is always
generated and cannot be set here.

Every image also gets `loglevel=4`, so the console shows only errors and worse. A driver that
prints a lot would otherwise make the console unusable. All messages are still in `dmesg` and
`journalctl -k`. To see more on a board's console, set your own value. The last one wins:

```toml
kernel_cmdline = "loglevel=7"
```

### Initramfs modules

A SoC or device layer lists the modules that its hardware needs before the root filesystem is
mounted:

```toml
[initramfs]
modules = [
    # The SD slot is powered through the RK808, which nothing loads automatically.
    "i2c-rk3x",
    "rk808-regulator",
    "dw_mmc-rockchip",
    "ext4",
]
```

The image uses the SoC's list and then the device's. `resolve` shows the result. The list also
applies whenever the running board rebuilds its initramfs.

The build checks the finished initramfs, and fails if a listed module is neither in it nor built
into the kernel:

```text
error: the initramfs built for kernel 7.2.8-1-armv7 lacks 1 listed module(s), each
neither in the initrd nor built into the kernel: rk808-regulator. Build each one for this
kernel, as a module or built in, or remove it from its layer's `[initramfs] modules`
```

Each module is also a check in the [on-image self-test](self-test.md).

A board with no list gets the generator's usual choice of modules. A `depthcharge` board is the
exception. Its initramfs contains only what is listed, because space is limited.

### Firmware for built-in drivers

A driver that is built into the kernel can ask for its firmware before the root filesystem is
mounted. The build therefore checks that the initramfs contains the firmware that built-in
drivers declare, and fails if a file is missing:

```text
error: the initramfs built for kernel 7.3.3-1-arm64 lacks firmware that built-in drivers
declare and the image contains: panthor (arm/mali/arch10.8/mali_csffw.bin). The generator
did not install it, so each driver's probe from the initrd fails
```

Only firmware that is in the image counts. A driver declares files for every chip it supports,
and most boards need just one of them.

### Variant boards

A device that differs only slightly from another can extend it:

```toml
extends = "h96-max-m9"

description = "H96 MAX M9 (RK3576) TV box -- 16 GB fitting"
hostname    = "h96-max-m9-16g"
kernel_dtb  = "rockchip/rk3576-h96-max-m9-16g.dtb"
device_dts  = [
    "devices/h96-max-m9/dts/rk3576-h96-max-m9.dts",
    "devices/h96-max-m9-16g/dts/rk3576-h96-max-m9-16g.dts",
]
```

Tables merge key by key. Any other value in the variant replaces the parent's, including a whole
list. The example lists the parent's `device_dts` file again for that reason.

Eight lists add to the parent's and do not replace it: `caveats`, `expect`, `features`,
`packages`, `exclude`, `nonfree_firmware_packages`, `groups` and `initramfs.modules`. They describe the
hardware or what it needs, and the variant has the same hardware.

The variant also gets the parent's `overlay/` files, and can replace any of them with a file at
the same path. A parent can extend another device.

Use a variant only for a real difference in hardware or firmware. For extra packages, kernel
options or patches, write a [feature](#features) instead. Features can be combined, and variants
cannot.

### Image size

`image_size` is the size of the whole disk image, such as `"2G"`. The root filesystem grows to
fill the disk on the first boot, so it does not limit the installed system. `base.toml` sets the
default.

The build can also work out the size:

```toml
image_size = "fit+20%"    # as small as possible, with a fifth of the filesystem free
image_size = "fit+512M"   # the same, with 512 MiB free
```

`fit` needs an amount, because a filesystem with nothing free boots into a full disk. The limits
are 90% and 64 GiB. `resolve` checks them.

## Features

A feature adds something to an image: packages, files, kernel changes or an application.
`boot2deb list-features` shows them all, with what each one needs. A recipe lists the ones it
wants:

```toml
features = ["media-accel-rockchip", "jellyfin", "jellyfin-rockchip"]
```

The order matters. Features apply after every other layer, in the order listed, and a later one
wins if two set the same kernel option.

### Features of a board

A SoC or device layer can list features too. Every image for its boards then has them:

```toml
# socs/rk3576.toml
features = ["wifi"]
```

They apply before the recipe's, the SoC's first. They are not part of the build's name, so they
do not appear in the name of a lock. `resolve` lists them with the others.

A recipe can't leave one out. A recipe or `--feature` that lists one again is an error, because
the same build would then have two names.

### Kernel changes

Some hardware needs a driver that the kernel does not have. A feature can add both the driver's
patches and the options that turn it on:

```toml
patch_series     = ["rk3576-rga", "rk3576-media"]
config_fragments = ["accel/rk3576-rga"]
```

Only a compiled kernel can take these. Selecting such a feature with a `distro-package` kernel is
an error.

### Capabilities and conflicts

A feature can need something that several others provide. It asks for the *capability* and not the
feature:

```toml
# features/media-accel-rockchip.toml
provides  = ["ffmpeg"]
conflicts = ["media-accel-v4l2"]

# features/jellyfin.toml
requires_capability = ["ffmpeg"]
```

`jellyfin` then works with either media feature, and with any later one that provides `ffmpeg`.
A selection that lacks a capability is refused:

```sh
boot2deb resolve turing-rk1/forky+jellyfin
```

```text
error: feature 'jellyfin' requires capability 'ffmpeg', which no selected feature provides — add one of 'media-accel-rockchip', 'media-accel-v4l2'
```

boot2deb does not add the missing feature for you. `conflicts` works in both directions, so only
one of the two features has to declare it.

### Media sources

The media features compile FFmpeg and its libraries from source. The *SoC* layer lists those
sources, because they depend on the hardware. A build uses them only if a selected feature has
`requires_media_accel = true`, and that feature is an error on a SoC without them.

| Source | RK3588 | RK3576 |
|---|---|---|
| `mpp` | Yes | No. It needs a driver that mainline does not have |
| `librga` | Yes | Yes |
| `libmali` | Optional | No. The mainline GPU driver is used |
| `[ffmpeg.base]` | Yes | Yes |
| `[ffmpeg.rockchip]`, for the `rkmpp` and `rkrga` code | Yes | No |

Each library is a `[[userspace]]` entry:

```toml
[[userspace]]
name            = "librga"
git             = "https://github.com/tsukumijima/librga-rockchip.git"
ref             = "master"
debs            = ["librga2", "librga-dev"]   # the packages it builds
links           = ["librga2", "librga-dev"]   # the packages FFmpeg builds against
ffmpeg_flag     = "--enable-rkrga"            # the FFmpeg option it turns on
ffmpeg_requires = ["mpp"]                     # only if this is there too
```

An entry can also have these keys:

| Key | Meaning |
| --- | --- |
| `patched = true` | The patch series' `userspace` patches apply to this source |
| `optional = true` | Build it only with `--userspace <name>` |
| `build_deps` | Extra packages needed to compile it |
| `targets_filter` | Which of its variants to build |

FFmpeg's options follow from these entries. The RK3576 has no `mpp`, so its FFmpeg is built
without `--enable-rkrga`. `librga2` is still in the image, for programs that use it directly.

### FFmpeg libraries

Some FFmpeg options need a library that Debian does not package. The `avs-decode` feature adds
two of them as ready-made `.deb` files, pinned by their SHA-256:

```toml
[[extra_debs]]
path    = "debs/libdavs2-16_....deb"
sha256  = "18c079694fd0..."
targets = ["image", "ffmpeg"]      # the default is ["image"]

[[ffmpeg_libs]]
flag  = "--enable-libdavs2"
links = ["libdavs2-16", "libdavs2-dev"]
```

`targets` says where a package is available: to the image, to the FFmpeg build, or to both. The
runtime library needs both, and its `-dev` package needs only `ffmpeg`.

`links` lists the runtime library first and then its `-dev` package. The build fails if the
finished FFmpeg package does not depend on the first one.

An `extra_debs` package is available to `apt` during the build, but it is not installed by
itself. Here, FFmpeg's own dependency installs the library.

### The FFmpeg license

By default, FFmpeg is built with `--enable-gpl --enable-version3` and nothing nonfree. You can
share the package and any image that contains it.

The `ffmpeg-nonfree` feature turns on `--enable-nonfree`, which allows the FDK-AAC encoder:

```sh
boot2deb build turing-rk1/forky+media-accel-rockchip+ffmpeg-nonfree
```

> [!CAUTION]
> You can't legally redistribute an FFmpeg that is built this way, or an image that contains it.

The two kinds never share a cache, and the image's provenance manifest lists the feature. A
recipe that has a support claim cannot select it.

No video hardware needs this option. FDK-AAC is better than FFmpeg's own AAC encoder at low
bitrates, below about 96 kbps. A media server usually uses 128 kbps or more.

## Applications

A feature can compile an application from source, for one that needs patches.
`jellyfin-v4l2request` does this for the Jellyfin server:

```toml
# features/jellyfin-v4l2request.toml
[[apps]]
name         = "jellyfin"
git          = "https://github.com/jellyfin/jellyfin.git"
ref          = "v12.4"
deb          = "jellyfin-server"
patch_series = ["jellyfin"]

[apps.build]
kind       = "dotnet-deb"
packaging  = { git = "https://github.com/jellyfin/jellyfin-packaging.git", ref = "v12.4-202610261649" }
source_dir = "jellyfin-server"
project    = "Jellyfin.Server"

[apps.build.sdk]
version = "10.0.401"

[apps.build.sdk.sha512]
amd64 = "51c8b999…"
arm64 = "58ace73c…"
```

`deb` is the package that the build produces and installs. It replaces the archive's package of
the same name, and `apt upgrade` does not replace it later, because its version has an epoch.

`dotnet-deb` is the only kind. It compiles a .NET application with its own Debian
packaging. `sdk` pins Microsoft's .NET SDK, with a hash for each architecture you can build on.

### Application patches

An application has its own patch series and its own pin, so changing its patches does not rebuild
the kernel. In the series, `app` lists patches for the application and `app_packaging` lists
patches for its packaging:

```toml
# series/jellyfin.toml, in the patches repository
applies_to_app = ">=12.4, <12.5"
app            = ["jellyfin/0001-….patch", "jellyfin/0002-….patch"]
app_packaging  = ["jellyfin/packaging/0001-….patch"]
```

### NuGet packages

`update` finds every NuGet package that the application needs, and records its hash in
`<leaf>.<app>.nuget.lock` beside the recipe's lock. The build downloads those packages, checks
them, and then compiles with no network access. If the application needs a package that is not in
the list, the build fails.

To make the list, `update` runs the application's own restore step with network access. It is the
only command from a source tree that boot2deb runs that way.

## Value checks

`resolve` checks the form of each value before anything is built. A value that is not valid is an
error. boot2deb never changes one to make it valid, because the result might not be what you meant.

| Value | What it has to be |
|---|---|
| Device file name, `hostname` | A valid hostname: letters, digits and `-`, in parts separated by `.`. At most 63 characters in a part and 64 in total |
| `kernel_cmdline` | No `root=`, and none of the characters `"`, `\`, `$` and `` ` `` |
| `apt_sources.name`, `signed_by` | A plain file name: letters, digits, `.`, `_` and `-` |
| `apt_sources.uri`, `suite`, `components` | Not empty, with no spaces or square brackets. The URI is `http` or `https` |
| `depthcharge.board` | A plain name |
| `kernel_dtb`, `uboot_fdtfile` | A relative path that ends in `.dtb`, with no `..`. It can use letters, digits and `/ . - _ + ,` |
| `rkbin.atf`, `rkbin.tpl`, `rkbin.bl32` | A plain file name |
| `userspace.name` | Lowercase letters, digits, `-` and `_`. Each one in a SoC layer is different |
| `data_volumes.mount` | An absolute path outside the system's directories. See [Choosing the mount point](../data-volumes.md#choosing-the-mount-point) |
| `caveats` | One line of text per entry |
| `initramfs.modules` | Module names, with no path and no `.ko` |
| `groups` | Group names that Debian accepts, up to 32 characters |
| `ssh_authorized_keys` | One valid public key per entry. See [Accepted keys](../access.md#accepted-keys) |
| `ntp_servers` | One hostname or IP address per entry. See [Accepted entries](../clock.md#accepted-entries) |
| `locale`, `timezone`, `keymap` | See [Locale, timezone, and keyboard](../localization.md) |
| `first_boot_password_length` | 8 to 64. See [Choosing a length](../access.md#choosing-a-length) |

A device's file name is also its default hostname, which is why it follows the same rule. Set
`hostname` to use a different one.

If two features add an apt source with the same name, the settings have to be identical. So do the
`links` of two `[[ffmpeg_libs]]` entries with the same `flag`.

## Recipes and locks

A **recipe**, `recipes/<device>/<name>.toml`, contains a device and the choices for one build. You
refer to it without the extension, as in `turing-rk1/media-accel-forky`.

The files a build writes use that name with a `-` in place of the `/`. Two recipes that would
give the same file name, such as `my-board/lite-forky` and `my-board-lite/forky`, are an error.

Its **lock**, `recipes/<device>/<name>.lock`, records the exact version of everything that the
build compiles or packs. Two commands use it:

- **`update`** looks up the current versions and writes the lock.
- **`build`** reads the lock and never looks for newer versions. If the config does not match
  the lock, it stops and tells you to run `update`.

### What a lock contains

A lock has a table for each thing that the build uses, and no others:

| Table | Present if the build |
| --- | --- |
| `[kernel]` | Compiles a kernel |
| `[patches]` | Applies a patch series to anything. The sources it applies to have a [`patches` table](#what-the-lock-records) each |
| `[uboot]`, `[blobs]` | Compiles u-boot |
| `[tfa]` | Compiles Trusted Firmware-A |
| `[gpu_firmware]` | Uses Raspberry Pi's firmware |
| `[[userspace]]`, `[ffmpeg]` | Compiles the media stack |
| `[[kmods]]` | Compiles an out-of-tree module |
| `[[apps]]` | Compiles an application |
| `[[extra_debs]]` | Uses ready-made `.deb` files |
| `[rootfs]` | Makes an image |

A board that uses Debian's kernel and its own firmware has only the last one:

```toml
[rootfs]
distro = "debian"
suite = "forky"
source_date_epoch = 1784935734
```

`source_date_epoch` is the time that the build uses for every timestamp in the image. See
[Time and paths](reproducibility.md#time-and-paths).

The lock does not pin Debian's packages. Each build writes a list of the ones it installed beside
the image, and [Reproducibility](reproducibility.md) explains how to use it again. With
`build --save-manifest`, the list is also saved beside the lock as `<name>.pkgs.lock`, and the
lock records its digest in `manifest_sha256`.

### Moving a pin

A layer sets a version to follow, such as `uboot_ref = "v2026.10"`, and the lock pins the commit
it stands for. If you change the layer, the next `update` moves every recipe that uses it, and
says so:

```sh
# after changing uboot_ref in boot-methods/rockchip-rkbin.toml
boot2deb update turing-rk1/forky
#   bumped   u-boot v2026.07 -> v2026.10 (config constraint)
```

Two pins work differently:

- **A pin that is a bare commit** stays where it is. You set one with a flag such as
  `--userspace-ref`, and only a flag moves it again.
- **The kernel** stays at its current version until you pass `--kernel-ref`. A new recipe's first
  `update` needs that flag.

### Support claims

A recipe can state how far it has been tested:

```toml
[support]
status = "validated"
date   = "2026-07-16"
commit = "7d1c6f5ec59975b96090c2e2e42ecc8625ff3608"
```

| Status | Meaning |
| --- | --- |
| `validated` | An image built from this recipe has booted on the board |
| `expected` | Close to a validated recipe, but not booted itself |
| `experimental` | Still being worked on. It might not build |

`date` is when the claim was last confirmed. A `validated` claim also needs `commit`, which is
the `config_commit` in the provenance manifest of the image that booted.

The claim is optional, and every recipe that ships with boot2deb has one. The
[support matrix](support-matrix.md) shows them all, beside the versions in each lock.

A claim is only true of the versions that were tested. `update` warns you when it moves the pins
of a `validated` recipe. [`affected --claims`](cli.md#what-a-change-affects) finds the ones whose
config has changed since.

### Caveats

A `validated` image can still have things that do not work. Those go in a `caveats` list, in the
layer that they are true of:

| Layer | Example |
| --- | --- |
| SoC | "There is no mainline hardware video encoder for this SoC." |
| Device | "There is no SD-card slot: it is depopulated on this box." |
| Kernel | "The internal BCM4354 Wi-Fi and Bluetooth do not work." |
| Feature | "AVS2 and AVS3 decode on the CPU." |
| Recipe, in `[support]` | "Untested on the original ChromeOS firmware." |

Write each caveat as one line of text. One with a line break in it is an error.

A build shows all of the ones that apply to it, and so do `resolve` and the
[support matrix](support-matrix.md). Each says which layer it came from. That tells a reader
whether another board, another kernel, or leaving out a feature, would avoid the problem.

If a program can check for the problem, add an `[[expect]]` entry instead. The
[on-image self-test](self-test.md) then reports it.

### Feature selections

You can build a recipe with different features without writing a new one. Add them to its name
with `+`:

```text
h96-max-m9/forky                        the recipe as written
h96-max-m9/forky+media-accel-v4l2       the same recipe, with this feature
turing-rk1/forky+media-accel-rockchip+jellyfin
```

The list replaces the recipe's own features and does not add to them. The
[features of the board](#features-of-a-board) stay. Everything else comes from
the recipe. `--feature` does the same thing, so these two name the same build:

```sh
boot2deb update h96-max-m9/forky --feature media-accel-v4l2
boot2deb build  h96-max-m9/forky+media-accel-v4l2
```

A selection has its own lock, work directory and image name. Run `update` for it before the
first `build`. The new lock starts from the versions in the recipe's own lock.

The order of the features is part of the name, because it can change the kernel config. A
selection has no support claim, and does not appear in `list-recipes` or the support matrix.

Write a recipe if you mean to test and support a combination. Otherwise, a selection is enough.

## Crates

boot2deb is a Rust workspace of four crates:

| Crate | What it does |
| --- | --- |
| `crates/core` | The config model, resolution and file formats. It does no I/O beyond reading config, and its tests run on any system |
| `crates/cros-kpart` | The ChromeOS kernel partition format: slot attributes, and signing a kernel under a new command line. It does no I/O and does not depend on the other crates |
| `crates/engine` | Everything that needs Linux: fetching, patching, compiling, and assembling images |
| `crates/cli` | The `boot2deb` command |
