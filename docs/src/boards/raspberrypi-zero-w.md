# Raspberry Pi Zero W

The Raspberry Pi Zero W is the original Pi Zero with a radio. It has a Broadcom
**BCM2835** with one ARM1176JZF-S core at 1 GHz and a VideoCore IV GPU, and 512 MB of
memory. boot2deb turns it into a Debian box with a mainline kernel. The image has
Raspbian's forky userland, kernel `v7.4` with no patch series, and Raspberry Pi's GPU
firmware release `1.20260915`.

| | |
| --- | --- |
| Storage | microSD only |
| Ethernet | none |
| USB | one micro-USB 2.0 OTG port for data, one micro-USB port for power only |
| Video out | mini HDMI |
| Wireless | CYW43438: 2.4 GHz 802.11n Wi-Fi and Bluetooth 4.1 |
| Serial console | mini UART on GPIO 14 and 15: pin 8 TX, pin 10 RX, 115200 baud |

## Why the userland is Raspbian

The ARM1176JZF-S is an ARMv6 core with VFPv2. Debian's `armhf` port is built for ARMv7,
so none of its binaries run here. Debian's `armel` port ends at trixie. Raspbian rebuilds
Debian for ARMv6 with VFPv2 hard-float and publishes it under the same codenames and the
same `armhf` architecture name. A forky image for this board therefore resolves to
Raspbian's forky. See [A suite names its distribution](../reference/config-model.md#a-suite-names-its-distribution).

The kernel and the image's `.deb`s still build in Debian roots on the build host, since
Raspbian publishes only `armhf` and the host compiles natively.

## Recipes

| Recipe | Deliverable | Status |
| --- | --- | --- |
| `raspberrypi-zero-w/forky` | Whole-disk image (Raspbian forky) | expected |

The image adds NetworkManager to the base set, with `nmtui` for joining a network at
the console, and BlueZ. The Wi-Fi and Bluetooth firmware are Raspbian's
`firmware-brcm80211` and `bluez-firmware`, which contain linux-firmware's files for this
radio.

```sh
boot2deb build raspberrypi-zero-w/forky
```

### The boot volume

The board's boot ROM reads the first entry of an MBR partition table and loads the GPU
firmware from it. The image's first partition is a 256 MiB FAT32 volume, mounted at
`/boot/firmware` on the running board. It holds:

- The GPU firmware: `bootcode.bin`, `start.elf` and `fixup.dat`, from Raspberry Pi's
  firmware repository at the release tag the lock pins. `LICENCE.broadcom`, the license
  they are redistributed under, sits beside them.
- The kernel, initramfs and device tree of each installed kernel, under versioned names.
- `config.txt`, which names those three for the newest kernel, and `cmdline.txt`, the
  kernel's command line.

A kernel hook writes the last two groups at image time and again on every kernel
upgrade. It writes `config.txt` last, so an upgrade interrupted by a power cut leaves
the previous kernel booting. `config.txt` starts with two directives. `enable_uart=1`
turns on the serial console and holds the clock its baud rate derives from.
`upstream_kernel=1` tells the firmware the kernel and device tree are mainline's.

`cmdline.txt` names two consoles, the serial port and the HDMI screen. The screen comes
last, so the boot's messages and any rescue shell appear on it, where the keyboard is.
The serial port shows the kernel's messages and has a login of its own.

`cmdline.txt` also sets `fsck.repair=yes`. The board has no power switch, so a card
loses power mid-write sooner or later. With this argument the filesystem check at boot
repairs what it finds, where it would otherwise stop and ask for a manual run.

The seed partition and the rootfs follow the boot volume. The rootfs grows to fill the
card at first boot.

## Flash

Press the image and write it to a microSD card with any raw-image flasher, as in
[Producing images](../press.md):

```sh
boot2deb press raspberrypi-zero-w/forky card.img
lsblk    # confirm the device first; dd overwrites it whole
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

The board has no Ethernet port, so a headless first boot needs the Wi-Fi network in the
seed. `press` writes it there:

```sh
boot2deb press raspberrypi-zero-w/forky card.img \
    --wifi-ssid lab --wifi-psk 'the passphrase'
```

The seed is a small FAT volume labeled `B2D-SEED`, so `seed.txt` can also be edited
from any computer before the first boot. See [Producing images](../press.md). At the
console, `nmtui` joins a network.

The account is `debian`, with the image's first-boot password.

## What the kernel drives

| Block | Driver | Notes |
| --- | --- | --- |
| microSD | sdhost (`bcm2835`) | built in, so the root needs no module |
| Wi-Fi | brcmfmac on the iProc SDHCI | firmware from `firmware-brcm80211` |
| Bluetooth | `hci_uart` on the PL011 | patch RAM from `bluez-firmware` |
| Serial console | 8250 `bcm2835aux` | `ttyS1`, named on the kernel command line |
| USB | dwc2 | the OTG port |
| Display | vc4 (KMS) | HDMI |
| CPU frequency | `raspberrypi-cpufreq` | through the firmware mailbox |
| Video decode and encode | none | no mainline driver for the VideoCore IV codec |

Video decodes and encodes in software, which a single ARMv6 core does slowly.

## Limitations

The kernel's headers package contains module build tools compiled for ARMv7, which
this core cannot run. An out-of-tree module therefore does not build on the board.

[`try`](../reference/try.md) boots images in QEMU's `virt` machine, which has no ARMv6
model, so this image is checked on the board alone.

## Status

A boot2deb-built image boots this board. The image from this recipe at kernel `v7.3.8`
runs as follows. The GPU firmware starts the mainline kernel from the boot volume. The
image comes up to a login prompt on the HDMI screen and on the serial console. First
boot grows the rootfs to fill the card. `nmtui` joins a Wi-Fi network, Bluetooth comes
up, and a USB keyboard and mouse work.

The recipe pins `v7.4`, and it is `expected` in the
[support matrix](../reference/support-matrix.md) until an image from that pin boots.

A kernel upgrade on the board is unconfirmed: the hook rewriting the boot volume for a
newer kernel has run only in the image build.
