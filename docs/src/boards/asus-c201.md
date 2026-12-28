# ASUS Chromebook C201

The ASUS Chromebook C201 (also sold as the C201PA) is an 11.6" laptop with a Rockchip
**RK3288**. ChromeOS calls it `google,veyron-speedy`. boot2deb builds Debian images for it,
whether it has its original firmware or libreboot. They've only been tested on libreboot.

## Recipes

If you're not sure which one to use, build `asus-c201/forky`. It's made for either firmware,
and it's the one that's been tested on a real C201, with libreboot.

| Recipe | Kernel | Status |
| --- | --- | --- |
| `asus-c201/forky` | Debian's `armmp` package | validated |
| `asus-c201/trixie` | the same, on Debian's stable suite | expected |
| `asus-c201/mainline-forky` | [compiled from mainline](#a-compiled-kernel) `v7.4` | expected |
| `asus-c201/libre-forky` | [GNU Linux-libre](#an-image-without-blobs) `v7.4`, with no nonfree firmware | expected |
| `asus-c201-libreboot/forky` | Debian's `armmp` package | expected |
| `asus-c201-libreboot/mainline-forky` | compiled from mainline `v7.4` | expected |
| `asus-c201-libreboot/libre-forky` | GNU Linux-libre `v7.4`, with no nonfree firmware | expected |

The three `asus-c201-libreboot` recipes only boot on libreboot. See
[Images for libreboot](#images-for-libreboot) for what you get in return.

```sh
boot2deb build asus-c201/forky
```

This one is quick to build, because it doesn't compile a kernel or a bootloader. The image
is `build/asus-c201/forky/artifacts/asus-c201-forky.img.xz`.

## Prepare the laptop

If your C201 runs libreboot, skip this section. Ctrl+U works without any setup.

On the original firmware, turn on developer mode first.

> [!CAUTION]
> Turning on developer mode erases everything stored on the laptop.

To turn it on:

1. Power off.
2. Hold **Esc + Refresh** and briefly press **Power**.
3. Keep Esc+Refresh held until the recovery screen appears.
4. Press **Ctrl+D**, then **Enter** to confirm.

Allow 15 to 20 minutes for it to finish. Then open a ChromeOS shell (Ctrl+Alt+T, then
`shell`) and allow it to boot your own image from USB or a card:

```sh
sudo crossystem dev_boot_usb=1 dev_boot_signed_only=0
```

You only have to do this once.

## Flash and boot

Press the image, check which device your card or USB stick is, then write it:

```sh
boot2deb press asus-c201/forky card.img --embed-image --hostname c201-01
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

`--embed-image` puts a copy of the image inside itself, ready to
[install to the eMMC](#install-to-the-emmc) later. Leave it out if you'll only run from the
card. [Producing images](../press.md) covers the other options, such as adding your SSH key
or Wi-Fi network.

To boot it, power the laptop off completely, plug the card or stick in, and power on. Press
**Ctrl+U** at the developer-mode screen. That covers both USB and the SD card.

Use the laptop's own keyboard for this. The firmware doesn't read USB keyboards.

### A second copy of the same recipe

If the eMMC already has an install of the same recipe, give the card its own identifiers.
Otherwise, the card's kernel can use the eMMC's root filesystem instead of its own.
`--embed-image` does this for you. Without it, add `--fresh-identity`:

```sh
boot2deb press asus-c201-libreboot/mainline-forky stick.img --fresh-identity
```

See
[Giving a medium its own identifiers](../press.md#giving-a-medium-its-own-identifiers).

### The white screen

Expect a white screen for a few seconds after Ctrl+U. It's about 5 seconds from the eMMC and
about 8 from USB. The image keeps the display driver out of the initramfs to save space, so
the screen only updates once the root filesystem is mounted.

### Boot problems

The laptop has no serial console, but how it fails tells you something:

- **It restarts by itself.** The kernel panicked, or the initramfs gave up looking for the
  root filesystem. The restart comes about 30 seconds after the failure.
- **It never restarts.** The kernel failed or hung before it reached the initramfs.

If it restarts, check the card on another computer. If the initramfs gave up, it leaves
a report in `BOOT2DEB-PANIC.txt` on each ext4 partition of the disk you booted from. The
report has the kernel log and the stack of every stalled task. The four reports before it are
kept as `BOOT2DEB-PANIC.1.txt` to `.4.txt`, and older ones are deleted.

If there's no report, the initramfs couldn't find that disk, or couldn't write to it.

## First boot

The first boot grows the root filesystem to fill the card. Log in as `debian`. The password
is in the build's [credentials file](../access.md#the-password), or in the one `press`
wrote beside `card.img`. You have to change it when you log in.

The C201 has no Ethernet port, so join a Wi-Fi network next:

```sh
sudo nmtui
```

Pick **Activate a connection**, choose your network, and enter its password. The laptop
remembers it. If you'd rather use the command line, `nmcli device wifi list` and
`nmcli device wifi connect <ssid> --ask` do the same.

You might notice a different MAC address each time you scan. NetworkManager randomizes it on
purpose.

## Install to the eMMC

Boot from a card that you pressed with `--embed-image`, then run:

```sh
sudo boot2deb-install-to /dev/mmcblk0
sudo reboot
```

> [!CAUTION]
> This replaces everything on the eMMC, including ChromeOS.

The command checks the image and the disk, and asks you to type the disk's name before it
writes. It then reads the eMMC back to make sure the image is intact. See
[Installing to internal storage](../press.md#installing-to-internal-storage) for the full
list of checks.

After the reboot, press **Ctrl+D** to boot the eMMC, or **Ctrl+U** to boot the card.

If your card doesn't have the image inside it, you can write the eMMC by hand. Copy the
`.img.xz` to the laptop, then run:

```sh
xzcat asus-c201-forky.img.xz | sudo dd of=/dev/mmcblk0 bs=4M conv=fsync
```

If you do it that way, take the card out before you boot the eMMC. Both disks can have the
same identifiers, as [described above](#a-second-copy-of-the-same-recipe).

### Patched kernels for the eMMC

Other guides say you need a patched kernel to boot from this eMMC. With a boot2deb image,
you don't. ChromeOS deliberately breaks the eMMC's primary partition table, marks it
`IGNOREME`, and uses the secondary copy. A standard kernel can't read that. The image
replaces the whole table with a normal one, so the problem goes away.

## Hardware support

This table is for `asus-c201/forky` on a C201 with libreboot:

| Hardware | State |
| --- | --- |
| Boot from USB, login, Wi-Fi | works |
| Speakers and volume | works |
| Bluetooth | the radio starts and loads its firmware. Not yet tried with a device |

### Audio

The speakers work from the first boot. To change the volume and keep the change:

```sh
alsamixer
sudo alsactl store
```

The max98090 codec starts muted, and its internal routing is switched off too. Unmuting
**Speaker** on its own therefore isn't enough. A script fixes both on the first boot
(`first-boot.d/20-audio`), and the system restores those settings on every boot after that.

### Bluetooth

BlueZ is installed, and the kernel loads the radio's firmware from the image. For Bluetooth
**audio**, install one more package when you install a desktop:

```sh
sudo apt install libspa-0.2-bluetooth
```

Desktops don't install it for you, because PipeWire only suggests it. Without it, a headset
pairs and connects, but there's nothing to play sound to.

The image blocks the `btsdio` driver. If that driver takes the radio's second Bluetooth
interface, Wi-Fi stops working after the laptop sleeps.

### Display

The laptop's panel and its HDMI port both work with the mainline `rockchip-drm` driver.

HDMI goes up to **4K30** (3840x2160 at a 297 MHz pixel clock). 4K60 isn't possible on this
chip. The RK3288 limits TMDS to 340 MHz, and its HDMI PHY has no scrambling above that. It
can't output YUV420 either, which is how some hardware fits 4K60 into a lower rate.

If a 4K display only shows part of the picture, check which display controller it's using:

```sh
sudo dmesg | grep -i vop
```

The RK3288 has two. The smaller one, VOPL, stops at 2560x1600 but reports the same maximum
as the larger one. The kernel chooses between them while it's running, so you can't set it.

### Keyboard layout

The console uses the US layout, which is what the C201PA ships with. To change it on the
laptop, without a network connection:

```sh
sudo dpkg-reconfigure keyboard-configuration
sudo setupcon
```

To build an image with another layout, set `keymap` in
[your own recipe](../tutorials/adapting-a-recipe.md). To see what a layout resolves to
first, run:

```sh
boot2deb resolve asus-c201/forky --keymap gb
```

See [Locale, timezone, and keyboard](../localization.md) for more.

## A compiled kernel

Build `asus-c201/mainline-forky` if you want to change the kernel, or don't want to wait for
Debian to package a newer one:

```sh
boot2deb build asus-c201/mainline-forky
```

It's the same image with a kernel that boot2deb compiles from mainline `v7.4`. The kernel
configuration follows Debian's, without the drivers for other companies' chips. That keeps
it small enough for the firmware.

The kernel has one patch, from the `rk3288-fixes` series. Without it, the RK3288's hardware
SHA-1, SHA-256 and MD5 fail their self-tests at every boot, so the kernel doesn't use them.

The catch is that you look after the kernel yourself. A new 7.4 release takes a
`boot2deb update --kernel-ref` and a rebuild, instead of an `apt upgrade`. The first build
also takes much longer. If you don't need to change the kernel, stay on `asus-c201/forky`.

## An image without blobs

`asus-c201/libre-forky` has no nonfree firmware at all. It's the same as
`asus-c201/mainline-forky`, except that the kernel comes from
[GNU Linux-libre](https://www.fsfla.org/ikiwiki/selibre/linux-libre/):

```sh
boot2deb build asus-c201/libre-forky              # either firmware
boot2deb build asus-c201-libreboot/libre-forky    # libreboot only
```

> [!NOTE]
> The internal Wi-Fi and Bluetooth don't work on these images. You need a USB adapter to
> get online.

The libre kernel changes the rest of the image too:

- Debian's `firmware-brcm80211` package is left out, and so are the two Broadcom files that
  boot2deb adds to the other images.
- `/etc/apt/sources.list.d/debian.sources` only lists `main`, so you can't install nonfree firmware by
  accident.

To check that it's in effect, run `boot2deb resolve asus-c201/libre-forky` and look for the
`libre` line.

### What works without blobs

The radio is the only part of this laptop that needs the kernel to load firmware. With
libreboot, the boot firmware is free as well.

| Hardware | On linux-libre | Why |
| --- | --- | --- |
| Wi-Fi (BCM4354, SDIO) | **does not work** | `brcmfmac` needs `brcmfmac4354-sdio.bin` and the board's NVRAM file |
| Bluetooth (BCM4354, uart0) | **does not work** | `btbcm` needs the `BCM4354.hcd` patchram |
| Wi-Fi through an AR9271 USB adapter | supported | `ath9k_htc`, with free firmware from Debian `main` |
| Display: eDP panel and HDMI | supported | `rockchip-drm` and `analogix_dp`, no firmware |
| GPU (Mali-T764) | supported | `panfrost`, no firmware |
| Video decode | supported | `hantro_vpu` and `rockchip_vdec`, no firmware |
| Audio (max98090) | supported | no firmware |
| eMMC, microSD, USB | supported | `dw_mmc`, `dwc2`, EHCI and OHCI, no firmware |
| Keyboard, trackpad, EC | supported | `cros_ec` over SPI, no firmware |
| Crypto engine | supported | part of the SoC, with the `rk3288-fixes` patch |

The two radio drivers still load, then log that the firmware isn't free, and stop.

### Wi-Fi without blobs

Plug in a USB adapter that uses the **AR9271** chip. Its firmware is free, and it's already
in every C201 image as `firmware-ath9k-htc`. The adapter shows up in `nmtui` like any other.

There's no equivalent for Bluetooth. A few USB adapters need no firmware, such as some
CSR-based ones, and those work with the installed BlueZ. Most newer ones need a blob.

### A newer Linux-libre release

The Linux-libre project names its tags differently, so the version you pass is
`sources/v7.4-gnu` instead of `v7.4`:

```sh
boot2deb update asus-c201/libre-forky --kernel-ref sources/v7.4-gnu
```

## Images for libreboot

If your C201 runs libreboot, the `asus-c201-libreboot` recipes give you a boot you can see.
The screen comes on in the initramfs instead of after it. If the initramfs fails, you can
read why on the screen.

```sh
boot2deb build asus-c201-libreboot/forky
```

> [!CAUTION]
> These images don't boot on the original firmware. If you're not sure what your C201 has,
> use the `asus-c201` recipes, which boot on both.

The difference comes from how large a kernel the firmware can load. The kernel and the
initramfs have to fit in that space together:

| | `asus-c201` | `asus-c201-libreboot` |
| --- | --- | --- |
| Board profile | `speedy` | `speedy-libreboot` |
| Kernel slot | 16 MiB | 32 MiB |
| Initramfs | xz, without the display driver | zstd, with the display driver |
| Root filesystem starts at | 44 MiB | 76 MiB |
| Made for | original firmware (untested) and libreboot | libreboot only |

xz makes the smallest initramfs but is slow to unpack. With twice the space, the libreboot
images can use zstd, which is much faster.

The settings are in `devices/asus-c201-libreboot.toml`. It extends the C201's own file, so
everything else is the same. A board profile describes the firmware a laptop has, not its
model. That's why one laptop has two.

## Kernel slots and upgrades

You don't need this section to use the laptop. It explains why the image looks different
from other boards' images.

The C201 has no u-boot or GRUB. Its firmware is coreboot and depthcharge, in a chip on the
board. The firmware looks through a disk's partition table for ChromeOS kernel partitions,
then loads a signed kernel from the best one. The image has four partitions:

| # | Partition | Contents |
| --- | --- | --- |
| 1 | Seed, 1 MiB at 11 MiB | the [settings for this unit](../press.md#personalizing-each-unit) |
| 2 | `KERN-A`, 16 MiB at 12 MiB | the signed kernel |
| 3 | `KERN-B`, 16 MiB at 28 MiB | empty, with priority 0, for the first kernel upgrade |
| 4 | Root filesystem, ext4 at 44 MiB | everything else. It grows on the first boot |

The empty slot makes upgrades safe. `apt` writes a new kernel to the slot you're *not*
running from. If the new kernel doesn't boot, the firmware goes back to the old one by
itself. See [Upgrading the kernel](../kernel-upgrades.md).

Debian's `depthchargectl` signs the kernel, both during the build and when you upgrade on
the laptop. The signed kernel includes the root filesystem's PARTUUID. The first boot grows
that partition but doesn't change its PARTUUID, so the signature stays valid.

### The recipe's lock

`asus-c201/forky` compiles nothing, so its lock has no source versions in it. Apart from
the comments, the whole file is:

```toml
[rootfs]
distro = "debian"
suite = "forky"
manifest = "forky.pkgs.lock"
source_date_epoch = 1784935734
```

Debian's kernel is just another package here, so a rebuild picks up the version that Debian
has that day. The build lists the exact packages it used in `asus-c201-forky.pkgs.lock`,
beside the image. To install the same ones again, use
[`boot2deb reproduce`](../reference/cli.md#reproduce).

### Radio firmware

The BCM4354 needs two files that Debian doesn't ship. One is the board's NVRAM file, for
Wi-Fi. The other is the Bluetooth patchram. boot2deb adds both from the RK3288 layer, so
every Broadcom board in the family gets them. `socs/rk3288/README.md` says where they come
from, and why the copies in Debian and ChromiumOS are for different hardware.

## Status

The [support matrix](../reference/support-matrix.md) has the current status and exact
versions of each recipe. These images have been tried on a real C201, which runs libreboot:

| Image | What happened |
| --- | --- |
| `asus-c201/forky` | Boots from USB, runs the first boot, takes a login and joins Wi-Fi |
| `asus-c201/mainline-forky` | Boots at kernel `v7.1.3` with no self-test failures. Also installs to the eMMC |
| `asus-c201-libreboot/mainline-forky` | Boots from the eMMC at kernel `v7.2.8` |

The compiled recipes now use `v7.4`, which hasn't been on the laptop yet. That's why they're
`expected`. None of the linux-libre images has booted yet. They build, and the patch and
kernel configuration apply cleanly.

> [!NOTE]
> Nobody has booted these images on the **original firmware** yet. The `speedy` profile is
> `depthcharge-tools`' own profile for it, and postmarketOS and Arch Linux ARM use the same
> one. It should work, but it isn't proven.

## The Veyron family

The C201 is one of ten RK3288 boards that ChromeOS calls Veyron. All ten are supported in
mainline Linux. boot2deb has recipes for two others, the
[Chromebook Flip C100P](asus-c100p.md) and the [Chromebit CS10](asus-chromebit-cs10.md).
Each of those needed only a device file, because the boot method and the RK3288 layer do the
rest. A recipe for one of the other seven would work the same way. See
[Adding a board](../contributing/adding-a-board.md).
