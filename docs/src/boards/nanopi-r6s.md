# NanoPi R6S and R6C

The FriendlyElec NanoPi R6S and R6C are small routers with a Rockchip **RK3588S**. That's
the RK3588 in a smaller package. It has the same CPU, GPU, NPU and video blocks, with fewer
I/O lanes. boot2deb builds a mainline Debian image for each board, with kernel `v7.4` and
u-boot `v2026.10`.

> [!NOTE]
> Nobody has booted these images on either board yet. See [Status](#status) for what to
> check if you're the first.

| | R6S | R6C |
| --- | --- | --- |
| Ethernet | 2x 2.5 GbE (RTL8125B, PCIe) + 1x 1 GbE (SoC GMAC, RTL8211F PHY) | 1x 2.5 GbE (RTL8125B, PCIe) + 1x 1 GbE (SoC GMAC, RTL8211F PHY) |
| M.2 | none | M-key, NVMe (PCIe 2.0 x1) |
| Storage | eMMC, microSD | eMMC (on most fittings), microSD, the M.2 slot |
| Other | HDMI out, USB 3.0 + USB 2.0 Type-A, MASK and user buttons | the same |

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `nanopi-r6s/forky` | Whole-disk Debian forky image | experimental |
| `nanopi-r6s/efi-forky` | The same, but [booted through UEFI](#uefi-boot) | experimental |
| `nanopi-r6c/forky` | The same as `nanopi-r6s/forky`, for the R6C | experimental |

```sh
boot2deb build nanopi-r6s/forky
```

Each one is a minimal image: Debian's [base system](../reference/base-image.md), with no
features added. The kernel has the video, RGA and NPU drivers, but Rockchip's media userspace
isn't installed.

The commands on this page are for the R6S. On an R6C, use `nanopi-r6c/forky` instead.

## Flash a microSD card

Press the image, check which device your card is, then write it:

```sh
boot2deb press nanopi-r6s/forky card.img
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

If you want to install Debian on the eMMC, add `--embed-image` to the `press` command. See
[Install to the eMMC](#install-to-the-emmc).

### Clear the eMMC's bootloader

The board looks for a bootloader on the eMMC before it looks at the card. If the eMMC has
one, the board never reads your card. The factory FriendlyWrt system is an example.

To clear it, log in to the system on the eMMC. Find the eMMC, which is the `/dev/mmcblkN`
that has `mmcblkNboot0` and `mmcblkNboot1` beside it. Then zero its first 16 MiB:

```sh
lsblk
sudo dd if=/dev/zero of=/dev/mmcblkN bs=1M count=16 conv=fsync
```

> [!CAUTION]
> This also erases the eMMC's partition table, so the system on it won't boot again. Copy
> off anything you want to keep first.

The next time you power the board on, it boots the card.

## First boot

Connect a network cable to any port, since they all use DHCP. Then power the board on. The
first boot creates new SSH host keys and grows the root filesystem to fill the card.

Log in as `debian`, over SSH or on the serial console. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
`sudo` asks for the new one. The hostname is `nanopi-r6s`, or `nanopi-r6c` on the R6C.

To check that the hardware came up, run:

```sh
sudo boot2deb-selftest
```

It checks that the GPU is bound to panthor and has its firmware, and that the kernel log
has no bus fault. It also looks for these device nodes:

| Device node | What it is |
| --- | --- |
| `/dev/video0` | Video decoder |
| `/dev/rga` | 2D engine |
| `/dev/mpp_service` | Rockchip's media driver |
| `/dev/accel/accel0` | NPU |

### Serial console

The console is UART2 at **1500000 baud**, 8N1. If you use 115200, you'll see garbage or
nothing. u-boot, the BL31 and the kernel all print there.

### MAC addresses and firmware

The 1 GbE port has the same MAC address on every boot, because u-boot works it out from the
CPU's ID. The 2.5 GbE ports load their firmware from Debian's `firmware-realtek` package,
which is already in the image.

## Install to the eMMC

Press the card with `--embed-image`, which puts the recipe's own compressed image inside
it. You can add your SSH key at the same time:

```sh
boot2deb press nanopi-r6s/forky card.img --embed-image \
    --ssh-key "$(cat ~/.ssh/id_ed25519.pub)"
```

Boot the card and let the first boot finish. Then run this on the board, with the eMMC's
device name:

```sh
sudo boot2deb-install-to /dev/mmcblkN
```

It checks the image and the disk, and asks you to type the device's name before it writes
anything. Afterwards, it reads the disk back to make sure the image is intact. See
[Installing to internal storage](../press.md#installing-to-internal-storage) for the full
list of checks.

Power off, take the card out, and power on again. The board boots from the eMMC and grows
the root filesystem to fill it.

### Recovery

If the eMMC's bootloader doesn't start, use the MASK button to put the board in maskrom
mode. A USB flasher with a Rockchip loader can then write the eMMC directly.

## UEFI boot

`nanopi-r6s/efi-forky` boots through GRUB instead of having u-boot load the kernel itself.
Everything else is the same as in the forky recipe. The boot goes like this:

1. u-boot scans the image's EFI system partition and starts `/EFI/BOOT/BOOTAA64.EFI`, which
   is GRUB.
2. GRUB shows its menu for five seconds, then boots the newest kernel from the root
   filesystem.
3. The kernel gets its device tree from the same EFI partition, at
   `\dtb\rockchip\rk3588s-nanopi-r6s.dtb`.

> [!NOTE]
> Don't expect `poweroff` to cut the power on this image. On a UEFI boot, the kernel uses the
> firmware's power-off call before the power chip's own driver, and that call doesn't switch
> the chip off. When the system has stopped, unplug the board.

`boot2deb-selftest` checks the loader and the device tree too, as long as `/boot/efi` is
mounted. See
[The loader](../reference/config-model.md#the-loader).

## Firmware and patches

You don't need this section to use the board. It explains what the image is built from.

Linux and u-boot both support these boards already, so boot2deb adds no device tree or
board patches. The kernel is the same one the [Turing RK1](turing-rk1.md) uses, with the
same `rk3588-accel` patches. In the config tree, the R6C is a variant of the R6S
(`extends = "nanopi-r6s"`). Their device trees share one board file and differ only in an
LED label.

u-boot has one fix added, from the `rk3588-uboot-fixes` series. It sets SPLL, the clock for
the SoC's center interconnect, on every boot device. Without it, u-boot `v2026.10` only
sets that clock when it boots from microSD. The fix is in u-boot from v2027.01.

### The BL31

These recipes build the BL31 from Trusted Firmware-A's source, at `v2.16.0`. The DDR init
is rkbin's `v1.24`. rkbin pairs that DDR init with its own BL31 v1.53 or later, and nobody
has tested it with Trusted Firmware-A on these boards.

If the two don't work together, the board could come up with half its memory, or not start
at all. If that happens, build with rkbin's BL31 v1.56 instead. To do that, make
[your own recipe](../tutorials/adapting-a-recipe.md#level-3-author-your-own-recipe) with
`bl31 = "rkbin"`. See
[The BL31](../reference/config-model.md#the-bl31).

## Status

The images build, but nobody has booted one on the board yet. Every recipe here is
`experimental` in the [support matrix](../reference/support-matrix.md).

If you're the first to try one, check two things:

- **Memory.** Compare what u-boot reports, and `/proc/meminfo` once Linux is running, with
  the memory your board has.
- **Hardware.** Run `sudo boot2deb-selftest`.

Please report what you see. That's what can change the status.
