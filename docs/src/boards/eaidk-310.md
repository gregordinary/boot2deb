# EAIDK-310

The EAIDK-310 is a single-board computer from OPEN AI LAB and ARM China. It has a Rockchip
**RK3228H**, which Linux and u-boot treat as an RK3328: four Cortex-A53 cores and a Mali-450
GPU, with 1 GB of memory. boot2deb builds a mainline Debian image for it, with a `v7.4` kernel
and u-boot `v2026.10`.

> [!NOTE]
> Ethernet, HDMI and USB input devices work on the board. The image as it is now, with its
> current kernel and bootloader, hasn't been started on the board yet. See [Status](#status).

| | |
| --- | --- |
| Storage | 8 GB eMMC, microSD |
| Ethernet | 1x 10/100 (the SoC's internal PHY) |
| USB | 3x USB 2.0, 1x USB 3.0, micro-USB (the power input, and USB maskrom) |
| Video out | HDMI |
| Wireless | AP6255 Wi-Fi and Bluetooth, [not set up](#wi-fi-and-bluetooth) |
| Serial console | UART2 on the 4-pin connector, 1500000 baud, 3.3 V: pin 2 is the board's input, pin 3 its output, pin 4 ground |

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `eaidk-310/forky` | Whole-disk Debian forky image | expected |

It's a minimal image: Debian's [base system](../reference/base-image.md), with no features
added.

```sh
boot2deb build eaidk-310/forky
```

## Flash a card

Press the image, check which device your card is, then write it:

```sh
boot2deb press eaidk-310/forky card.img
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

`press` can also set a hostname or add your SSH key. See [Producing images](../press.md).

## Start from the card

The board tries its eMMC before the card. If the eMMC still has the factory bootloader, the
board starts the factory system, even with this card in the slot.

To start from the card, and leave the eMMC as it is:

1. Connect a serial adapter, and put the card in.
2. Hold the **Maskrom** button. It stops the board from reading the eMMC.
3. Press and release **Reset**.
4. Release **Maskrom** when text appears on the console.

The first lines show which bootloader ran. The card's says `U-Boot SPL 2026.10`. The factory
one says `U-Boot 2017.09`.

You need to do this at every start, including after a reboot, for as long as the eMMC has the
factory bootloader. To stop needing the button, [install to the eMMC](#install-to-the-emmc).

## First boot

Connect a network cable before you power the board. The first boot grows the root filesystem
to fill the card.

Log in as `debian`, over SSH or on the serial console. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
The hostname is `eaidk-310`.

## Install to the eMMC

This replaces the factory system. Press a card that has the image inside it:

```sh
boot2deb press eaidk-310/forky card.img --embed-image
```

Write it to a card as above, [start from the card](#start-from-the-card), and let the first
boot finish. The eMMC is `/dev/mmcblk1`, the one with `mmcblk1boot0` beside it. Check that with
`lsblk`, then install:

> [!CAUTION]
> This erases the eMMC. If you might want the factory system back, copy the whole eMMC to
> another computer first.

```sh
lsblk
sudo boot2deb-install-to /dev/mmcblk1
```

It asks you to type the device's name before it writes anything. See
[Installing to internal storage](../press.md#installing-to-internal-storage) for what it
checks.

Power off, take the card out, and power on again. The board starts from the eMMC without the
button, and grows the root filesystem to fill it.

From then on, a bootable card in the slot starts first, without the button. To start the system on
the eMMC, take the card out.

### Recovery

If the eMMC's bootloader doesn't start, the card still does. Put it in and follow
[Start from the card](#start-from-the-card), then install again.

## Hardware support

| Block | Driver | Notes |
| --- | --- | --- |
| Video decode | rkvdec | HEVC, H.264 and VP9 |
| Video decode | hantro | H.264, MPEG-2 and VP8 |
| Video encode | none | no mainline driver |
| GPU | lima | OpenGL ES 2.0, with Mesa from the Debian mirror and no firmware blob |

The CPU runs at up to 1.296 GHz, and the memory at 798 MHz.

The kernel has one patch, which fixes a bug in the USB 2.0 driver. Without it, some boots log a
kernel warning from `kernel/time/timer.c`.

### Wi-Fi and Bluetooth

The image has no firmware for the AP6255 module, so use Ethernet. The device tree already
describes the module. What's missing is the Broadcom firmware, and a calibration file for this
board, which Debian doesn't package.

### The microSD slot

The slot runs in high-speed mode, at 50 MHz. The board has the wiring for the faster UHS
modes, but they aren't enabled.

## The bootloader

You don't need this section to use the board. It explains what's in the bootloader.

u-boot has no target for this board, so boot2deb adds one with a patch,
`eaidk-310-rk3328_defconfig`. It starts from eMMC or microSD. It has no network and no USB host,
so it can't start from either.

Linux doesn't have a device tree for the board either. boot2deb includes one, written from the
board's schematic, and the image gives it to Linux by name.

The [DDR init](../reference/config-model.md#the-ddr-init) is u-boot's own, and runs the memory at
798 MHz. Rockchip's fastest one for this chip runs it at 400 MHz. Linux can't change the speed
later.

| Memory test | 333 MHz, Rockchip's DDR init | 798 MHz, this image's |
| --- | --- | --- |
| Fill | 2.40 GB/s | 5.68 GB/s |
| Copy | 0.65 GB/s | 1.32 GB/s |
| Read | 1.43 GB/s | 2.79 GB/s |

The BL31 comes from rkbin, and is `rk322xh_bl31_v1.49.elf`. The board also supports Trusted
Firmware-A as its BL31 (`PLAT=rk3328`). See [The BL31](../reference/config-model.md#the-bl31).

## Status

The image is `expected` in the [support matrix](../reference/support-matrix.md), because nobody has
started this exact kernel and bootloader on the board. With an unpatched kernel and Rockchip's DDR
init, the board boots from a microSD card, and from the eMMC with no card and no button. All 15
checks of the [self-test](../reference/self-test.md) pass either way. Ethernet gets an address and
connects to the internet, and the board turns off cleanly. HDMI shows a picture at 3840x2160 and
60 Hz, and USB input devices work in the USB 3.0 port and in a USB 2.0 port.

The memory passed a 17-minute test at 798 MHz with a fan on the board. Without a fan or a heatsink,
the chip reached 80 °C after about nine minutes of the same kind of test, still with no errors.

These haven't been tested yet:

- This image, with its patched kernel and u-boot's own DDR init
- A USB 3.0 device at its full speed
- Sound, over HDMI or the analog output
- `boot2deb-install-to` on this board. The tested eMMC system was written with `dd`, from a
  system running on the card.

If you have this board, please report what you see.
