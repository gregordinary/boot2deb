# Raspberry Pi Zero W

The Raspberry Pi Zero W is the original Pi Zero with Wi-Fi and Bluetooth. It has a Broadcom
**BCM2835**, with one ARM1176JZF-S core at 1 GHz and a VideoCore IV GPU, and 512 MB of
memory. boot2deb builds it an image with an unpatched mainline `v7.4` kernel and
[Raspbian](#the-raspbian-userland)'s forky packages.

| | |
| --- | --- |
| Storage | microSD only |
| Ethernet | none |
| USB | one micro-USB 2.0 OTG port for data, one micro-USB port for power only |
| Video out | mini HDMI |
| Wireless | CYW43438: 2.4 GHz 802.11n Wi-Fi and Bluetooth 4.1 |
| Serial console | mini UART on GPIO 14 and 15: pin 8 TX, pin 10 RX, 115200 baud |

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `raspberrypi-zero-w/forky` | Whole-disk Raspbian forky image | expected |

```sh
boot2deb build raspberrypi-zero-w/forky
```

On top of the standard packages, the image has NetworkManager for Wi-Fi and BlueZ for
Bluetooth. It also has the firmware that this board's radio needs, from Raspbian's
`firmware-brcm80211` and `bluez-firmware`.

## Flash the card

If you'll use the board without a screen, give it your Wi-Fi network when you press the
image. It has no Ethernet port, so that's the only way to reach it over the network.
Put the Wi-Fi password in a file, here `wifi.txt`:

```sh
boot2deb press raspberrypi-zero-w/forky card.img \
    --wifi-ssid lab --wifi-psk-file wifi.txt
```

If you'll use a screen and keyboard, leave the two `--wifi` options out and join a network
later.

Check which device your card is, then write the image to it:

```sh
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

The Wi-Fi settings go in `seed.txt`, on a small FAT volume labeled `B2D-SEED`. You can edit
that file from any computer before the first boot. [Producing images](../press.md) covers
the other settings it accepts.

## First boot

Put the card in and connect power. The first boot grows the root filesystem to fill the
card. You get a login prompt on the HDMI screen and on the serial console.

Log in as `debian`. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.

If you didn't set up Wi-Fi when you pressed the image, join a network now:

```sh
sudo nmtui
```

## Hardware support

| Block | Driver | Notes |
| --- | --- | --- |
| microSD | sdhost (`bcm2835`) | built in, so the root needs no module |
| Wi-Fi | brcmfmac on the iProc SDHCI | firmware from `firmware-brcm80211` |
| Bluetooth | `hci_uart` on the PL011 | patch RAM from `bluez-firmware` |
| Serial console | 8250 `bcm2835aux` | `ttyS1`, set on the kernel command line |
| USB | dwc2 | the OTG port |
| Display | vc4 (KMS) | HDMI |
| CPU frequency | `raspberrypi-cpufreq` | through the firmware mailbox |
| Video decode and encode | none | no mainline driver for the VideoCore IV codec |

Video runs in software, and one ARMv6 core is slow at it.

### Limitations

- You can't build a kernel module on the board. The kernel's headers package contains build
  tools compiled for ARMv7, and this core can't run them.
- [`boot2deb try`](../reference/try.md) can't boot this image, because QEMU's `virt` machine
  doesn't support ARMv6. You can only test it on the board.

## The Raspbian userland

Debian forky has no port that this processor can run. The core is ARMv6 with VFPv2, but
Debian's `armhf` port is built for ARMv7. The older `armel` port ends at trixie.

Raspbian rebuilds Debian for ARMv6, with hardware floating point. It uses the same release
names, and it also calls the architecture `armhf`. When you build a forky image for this
board, you therefore get Raspbian's forky. See
[Suites and distributions](../reference/config-model.md#suites-and-distributions).

The kernel and the image's own `.deb`s are still built with Debian's tools on your build
host. Raspbian only publishes `armhf`, so it has no compiler that runs there natively.

## The boot volume

The board's boot ROM reads the first partition of the card and loads the GPU firmware from
it. In this image, that's a 256 MiB FAT32 volume, mounted at `/boot/firmware`. After it
come the seed volume and the root filesystem. The boot volume contains:

- The GPU firmware: `bootcode.bin`, `start.elf` and `fixup.dat`. They come from Raspberry
  Pi's firmware release `1.20260915`, with their license in `LICENCE.broadcom`.
- The kernel, initramfs and device tree of every installed kernel, with the version in each
  file's name.
- `config.txt`, which tells the firmware which kernel to load.
- `cmdline.txt`, the kernel's command line.

### Kernel upgrades

When you install a new kernel, a hook copies it to the boot volume and updates
`config.txt` and `cmdline.txt`. It writes `config.txt` last, so if the power goes out
partway through, the board still boots the old kernel.

> [!NOTE]
> The hook has only run while building the image. Nobody has upgraded a kernel on the board
> itself yet.

### Boot settings

`config.txt` starts with two settings. `enable_uart=1` turns on the serial console and
fixes the clock that sets its baud rate. `upstream_kernel=1` tells the firmware that the
kernel and device tree are mainline's.

`cmdline.txt` sends the kernel's messages to both the serial port and the HDMI screen.
The screen is last in the list, so boot messages and any rescue shell appear there, beside
your keyboard.

It also sets `fsck.repair=yes`. The board has no power switch, so sooner or later it loses
power in the middle of a write. With this setting, the check at the next boot repairs what
it finds instead of stopping to ask you.

## Status

An image from this recipe boots the board at kernel `v7.3.8`. These parts work:

- The login prompt, on both the HDMI screen and the serial console
- Growing the root filesystem to fill the card
- Joining Wi-Fi with `nmtui`
- Bluetooth
- A USB keyboard and mouse

The recipe now uses `v7.4`, which hasn't been on the board yet. It's `expected` in the
[support matrix](../reference/support-matrix.md) until an image with that kernel boots.
