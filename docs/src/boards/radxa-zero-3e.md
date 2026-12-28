# Radxa ZERO 3E

The Radxa ZERO 3E is a credit-card-sized board with a Rockchip **RK3566**. It has four
Cortex-A55 cores, a Mali-G52 2EE GPU, and the same video blocks as the RK3568. boot2deb
builds a mainline Debian image for it, with an unpatched `v7.4` kernel and u-boot
`v2026.10`.

> [!NOTE]
> Nobody has booted this image on the board yet. See [Status](#status) for what to check if
> you're the first.

| | |
| --- | --- |
| Storage | microSD only |
| Ethernet | 1x 1 GbE (SoC GMAC1, RTL8211F PHY) |
| USB | Type-C USB 2.0 OTG (also the power input), Type-C USB 3.0 host |
| Video out | micro HDMI |
| Wireless | none (the ZERO 3W is the sibling with Wi-Fi) |
| Serial console | UART2 on the 40-pin header: pin 8 TX, pin 10 RX, 1500000 baud |

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `radxa-zero-3e/forky` | Whole-disk Debian forky image | experimental |

It's a minimal image: Debian's standard userland, with no features added.

```sh
boot2deb build radxa-zero-3e/forky
```

## Flash the card

The image is for a microSD card. Press it, check which device your card is, then write it:

```sh
boot2deb press radxa-zero-3e/forky card.img
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

`press` can also set a hostname or add your SSH key. See [Producing images](../press.md).

The board has no eMMC, so it always boots the card. If the card has no bootloader, the
board goes into USB maskrom mode instead, on the Type-C port that powers it.

## First boot

Connect a network cable, put the card in, and power the board. The first boot grows the
root filesystem to fill the card.

Log in as `debian`, over SSH or on the serial console. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
The hostname is `radxa-zero-3e`.

## Hardware support

| Block | Driver | Notes |
| --- | --- | --- |
| Video decode | hantro | H.264 and MPEG-2 up to 1920x1088, VP8 up to 4K |
| Video encode | hantro | JPEG only |
| 2D | RGA2 (`rockchip-rga`) | V4L2 mem-to-mem |
| GPU | panfrost | Mesa from the Debian mirror, with no firmware blob |
| NPU | none | no mainline driver |

HEVC and VP9 decode in software. The SoC's main video decoder, VDPU346, handles those, but
Linux 7.4 has no driver for it. H.264 and HEVC encode in software too.

Mainline's device tree describes the board as an RK3566T, which limits the CPU to
1.416 GHz and the GPU to 700 MHz. Radxa specifies a plain RK3566 at up to 1.6 GHz.

## The bootloader

You don't need this section to use the board. It explains what's in the bootloader.

Linux and u-boot both support the board already, so boot2deb adds no device tree and no
u-boot patches. u-boot builds from `radxa-zero-3-rk3566_defconfig`, which covers both the
3W and the 3E. Its `u-boot.itb` contains a device tree for each.

At boot, u-boot reads a resistor divider on SARADC channel 1 to tell the two boards apart.
If the reading matches neither, it uses the 3W's tree. This only affects u-boot itself,
because the image always gives Linux the 3E's tree.

The DDR init and the BL31 come from rkbin. They are `rk3566_ddr_1056MHz_v1.26.bin` and
`rk3568_bl31_v1.46.elf`, which rkbin uses for both the RK3566 and the RK3568. The board
also supports Trusted Firmware-A as its BL31 (`PLAT=rk3568`). See
[The BL31 is its own axis](../reference/config-model.md#the-bl31-is-its-own-axis).

## Status

The image builds, but nobody has booted it on the board yet. It's `experimental` in the
[support matrix](../reference/support-matrix.md).

On a first boot, check that u-boot reports the board's full memory and that Ethernet comes
up. If you have this board, please report what you see. That's what can change its status.
