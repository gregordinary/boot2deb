# EAIDK-310

The EAIDK-310 is a single-board computer from OPEN AI LAB and ARM China. It has a Rockchip
**RK3228H**, which Linux and u-boot treat as an RK3328: four Cortex-A53 cores and a Mali-450
GPU, with 1 GB of memory. boot2deb builds a mainline Debian image for it, with an unpatched
`v7.4` kernel and u-boot `v2026.10`.

> [!NOTE]
> This image boots on the board from a microSD card. Ethernet, HDMI and USB input devices work.
> Installing to the eMMC hasn't been tested yet. See [Status](#status).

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
| `eaidk-310/forky` | Whole-disk Debian forky image | validated |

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

You need to do this at every start, including after a reboot, for as long as the eMMC has a
bootloader.

## First boot

Connect a network cable before you power the board. The first boot grows the root filesystem
to fill the card.

Log in as `debian`, over SSH or on the serial console. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
The hostname is `eaidk-310`.

## Hardware support

| Block | Driver | Notes |
| --- | --- | --- |
| Video decode | rkvdec | HEVC, H.264 and VP9 |
| Video decode | hantro | H.264, MPEG-2 and VP8 |
| Video encode | none | no mainline driver |
| GPU | lima | OpenGL ES 2.0, with Mesa from the Debian mirror and no firmware blob |

The CPU runs at up to 1.296 GHz.

### Wi-Fi and Bluetooth

The image has no firmware for the AP6255 module, so use Ethernet. The device tree already
describes the module. What's missing is the Broadcom firmware, and a calibration file for this
board, which Debian doesn't package.

### The microSD slot

The slot runs in high-speed mode, at 50 MHz. The board has the wiring for the faster UHS
modes, but they aren't enabled.

## The bootloader

You don't need this section to use the board. It explains what's in the bootloader.

u-boot has no target for this board, so boot2deb builds its generic one,
`generic-rk3328_defconfig`, with no patches. It starts from eMMC or microSD. It has no network
and no USB host, so it can't start from either.

Linux doesn't have a device tree for the board either. boot2deb includes one, written from the
board's schematic, and the image gives it to Linux by name.

The DDR init and the BL31 come from rkbin. They are `rk322xh_ddr_333MHz_v1.22.bin` and
`rk322xh_bl31_v1.49.elf`. rkbin also has `rk3328_ddr` files, but the factory bootloader uses
the `rk322xh` ones. The board also supports Trusted Firmware-A as its BL31 (`PLAT=rk3328`). See
[The BL31](../reference/config-model.md#the-bl31).

## Status

The image is `validated` in the [support matrix](../reference/support-matrix.md). It boots on
the board from a microSD card, with the card's own bootloader. All 15 checks of the
[self-test](../reference/self-test.md) pass. Ethernet gets an address and connects to the internet,
the eMMC can be read, and the board turns off cleanly. HDMI shows a picture at 3840x2160 and
60 Hz, and USB input devices work in the USB 3.0 port and in a USB 2.0 port.

These haven't been tested yet:

- A USB 3.0 device at its full speed
- Sound, over HDMI or the analog output
- Installing to the eMMC

If you have this board, please report what you see.
