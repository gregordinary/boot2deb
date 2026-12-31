# Raspberry Pi 4 Model B

The Raspberry Pi 4 Model B has a Broadcom **BCM2711**, with four Cortex-A72 cores and a
VideoCore VI GPU. It has 1 to 8 GB of memory. boot2deb builds it a Debian forky image with
Debian's own arm64 kernel. The same image boots from a microSD card or from a USB disk.

| | |
| --- | --- |
| Storage | microSD, or a disk on any USB port |
| Ethernet | 1 Gbit/s |
| USB | two USB 3.0 ports and two USB 2.0 ports |
| Video out | two micro HDMI ports |
| Wireless | CYW43455: 2.4 and 5 GHz 802.11ac Wi-Fi and Bluetooth 5.0 |
| Serial console | mini UART on GPIO 14 and 15: pin 8 TX, pin 10 RX, 115200 baud |

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `raspberrypi-4b/forky` | Whole-disk Debian forky image | expected |
| `raspberrypi-4b-pimesh-1w/forky` | The same image for a board with a [PiMesh-1W LoRa HAT](#the-pimesh-1w-hat) | expected |

```sh
boot2deb build raspberrypi-4b/forky
```

On top of the standard packages, the image has NetworkManager for both network links and
BlueZ for Bluetooth. It also has the firmware that this board's radio needs, from Debian's
`firmware-brcm80211` and `bluez-firmware`.

Nothing is compiled. The kernel is Debian's `linux-image-arm64`, so `apt` keeps it up to date
on the running board.

## Write the image

The image is the same for a card and for a USB disk. To give the board a Wi-Fi network for
its first boot, add it when you press the image. Put the Wi-Fi password in a file, here
`wifi.txt`:

```sh
boot2deb press raspberrypi-4b/forky disk.img \
    --wifi-ssid lab --wifi-psk-file wifi.txt
```

If the board is on Ethernet, leave the two `--wifi` options out. The wired port gets its
address by DHCP.

Check which device your card or disk is, then write the image to it:

```sh
lsblk
sudo dd if=disk.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

[Producing images](../press.md) covers the other settings you can give a unit.

## Boot from USB

The board starts from a program in its own EEPROM, called the bootloader. It tries the SD
card slot first and then the USB ports. To boot from a USB disk, take the SD card out.

A bootloader older than the release of 2020-09-03 can't start a USB disk at all, and early
boards have one. If your board doesn't start from a USB disk, update its bootloader. Use
Raspberry Pi Imager on another computer:

1. Choose **Raspberry Pi 4**, then **Misc utility images**, then **Bootloader**.
2. Choose **SD Card Boot** to keep the order above, or **USB Boot** to try USB first.
3. Write it to a spare SD card, and start the board from that card.
4. Wait for the green LED to blink steadily. A screen turns green. Then remove the card.

> [!NOTE]
> Some USB-to-SATA adapters start the board and then stop working when Linux takes over. The
> bootloader uses the plain mass-storage protocol and Linux uses the faster UAS protocol, which
> those adapters get wrong. Use another adapter, or boot from a card.

## First boot

Connect power. The first boot grows the root filesystem to fill the card or disk. You get a
login prompt on the HDMI screen and on the serial console.

Log in as `debian`. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.

To join a Wi-Fi network later:

```sh
sudo nmtui
```

## Hardware support

| Block | Driver | Notes |
| --- | --- | --- |
| microSD | `sdhci-iproc` | in the initramfs |
| USB | `xhci-pci`, behind the SoC's PCIe port | in the initramfs, with `usb-storage` and `uas` |
| Ethernet | `bcmgenet` | |
| Wi-Fi | brcmfmac, over SDIO | firmware from `firmware-brcm80211` |
| Bluetooth | `hci_uart` on the PL011 | patch RAM from `bluez-firmware` |
| Serial console | 8250 `bcm2835aux` | `ttyS1`, set on the kernel command line |
| Display | vc4 (KMS) | both HDMI ports |
| GPU | v3d | OpenGL ES and Vulkan through Mesa, which the image doesn't install |
| SPI, I2C, GPIO | `spi-bcm2835`, `i2c-bcm2835`, `pinctrl-bcm2835` | off until a [device-tree overlay](#device-tree-overlays) turns them on |
| H.264 decode and encode | none | no mainline driver for the VideoCore codec |

## The boot volume

The bootloader reads the first partition of the card or disk and loads the GPU firmware from
it. In this image, that's a 512 MiB FAT32 volume, mounted at `/boot/firmware`. After it come
the seed volume and the root filesystem. The boot volume contains:

- The GPU firmware: `start4.elf` and `fixup4.dat`. They come from Raspberry Pi's firmware
  release `1.20260915`, with their license in `LICENCE.broadcom`.
- The kernel, initramfs and device tree of every installed kernel, with the version in each
  file's name.
- `config.txt`, which tells the firmware which kernel to load.
- `cmdline.txt`, the kernel's command line.

The root filesystem is found by its partition's ID, not by a device name. That's why one
image boots from both a card and a USB disk.

### Kernel upgrades

When `apt` installs a new kernel, a hook copies it to the boot volume and updates
`config.txt` and `cmdline.txt`. It writes `config.txt` last, so if the power goes out
partway through, the board still boots the old kernel.

### Boot settings

`config.txt` starts with three settings. `arm_64bit=1` starts the kernel in 64-bit mode.
`enable_uart=1` turns on the serial port and fixes the clock that sets its baud rate.
`upstream_kernel=1` tells the firmware that the kernel and device tree are mainline's.

`cmdline.txt` sends the kernel's messages to both the serial port and the HDMI screen. It
also sets `fsck.repair=yes`. The board has no power switch, so sooner or later it loses power
in the middle of a write. With this setting, the check at the next boot repairs what it finds
instead of stopping to ask you.

### Device-tree overlays

The kernel's device tree describes the board alone. It leaves the header's SPI and I2C
controllers off, because it can't know what you connect to them. A device-tree overlay
describes what's connected.

Put the overlay's source in `/etc/boot2deb/dt-overlays/`, in a file that ends in `.dts`. The
kernel hook compiles every file there and applies them to the kernel's device tree, in the
order of their names. It needs the `device-tree-compiler` package. Run the hook after you
add or change a file, then reboot:

```sh
sudo update-initramfs -u
```

If an overlay doesn't compile or doesn't apply, the hook stops and the board keeps the device
tree it had.

The firmware's own `dtoverlay=` and `dtparam=` settings aren't used. Raspberry Pi's overlays
are written for Raspberry Pi's kernel and don't apply to mainline's device tree.

### Firmware updates

The GPU firmware on the boot volume is the release the image was built with. `apt` doesn't
update it. To get a newer release, build and write a newer image.

The bootloader in the EEPROM isn't part of the image. Update it with Raspberry Pi Imager, as
in [Boot from USB](#boot-from-usb). Debian has no package for it.

## The PiMesh-1W HAT

The MeshSmith PiMesh-1W is a LoRa radio HAT: a 1 W SX1262 module on the header's SPI port,
with an optional GPS receiver. The `raspberrypi-4b-pimesh-1w/forky` recipe builds the image
for a board that has one:

```sh
boot2deb build raspberrypi-4b-pimesh-1w/forky
```

Linux has no driver for the radio. Mesh software drives it itself, and this image gives that
software what it needs:

- **The radio** is `/dev/spidev0.0`. A device-tree overlay,
  `/etc/boot2deb/dt-overlays/pimesh-1w.dts`, turns the SPI port on.
- **The radio's other pins** are GPIO lines on the chip that `gpiodetect` reports as
  `pinctrl-bcm2711`. Software asks for them by GPIO number.
- **The `spi` and `gpio` groups** can use those devices. They have the names that
  Raspberry Pi OS uses, so an installer written for that system finds them.
- **The GPS**, if your HAT has one, is `/dev/ttyS1` at pins 8 and 10. This image has no
  serial console, because the console uses the same pins.
- **The GPS's pulse per second** is `/dev/pps0`. A second device-tree overlay,
  `pimesh-1w-pps.dts`, declares it on GPIO 23. To see the pulses, run `sudo ppstest /dev/pps0`.

The image contains no mesh software. For MeshCore, install
[openHop Repeater](https://github.com/openhop-dev/openhop_repeater) on the board. It has a
setting for each revision of the HAT, `pimesh-1w-v1` and `pimesh-1w-v2`. The two revisions
connect the radio to different pins, so choose the one that matches your board.

To use the radio from your own account, add it to the two groups and log in again:

```sh
sudo usermod -aG spi,gpio debian
```

## Status

No image from these recipes has booted a board yet. Both are `expected` in the
[support matrix](../reference/support-matrix.md).

Building the image checks these parts:

- Every kernel module that the board needs to find its root filesystem is in the initramfs.
- The radio firmware files are in the image.
- The PiMesh-1W's device-tree overlays apply to the kernel's device tree.
