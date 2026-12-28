# ASUS Chromebit CS10

The ASUS Chromebit CS10 is a computer in an HDMI stick, with a Rockchip **RK3288**. ChromeOS
calls it `google,veyron-mickey`. It has the same processor and radio as the
[C201](asus-c201.md) laptop, but no screen, keyboard or card slot.

> [!NOTE]
> Nobody has booted this image on a Chromebit yet. See [Status](#status) for the two
> problems other people have reported with this board.

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `asus-chromebit-cs10/forky` | Whole-disk Debian forky image, with Debian's own kernel | expected |
| `asus-chromebit-cs10/trixie` | The same, on Debian's stable suite | expected |

```sh
boot2deb build asus-chromebit-cs10/forky
```

The image is
`build/asus-chromebit-cs10/forky/artifacts/asus-chromebit-cs10-forky.img.xz`. Nothing is
compiled, so it's a quick build.

## What you need

- **A USB stick**, because the Chromebit has no card slot.
- **A USB keyboard.** A wired one works, and so does a 2.4 GHz one with its own receiver. A
  Bluetooth keyboard doesn't, because the firmware has no Bluetooth.
- **A USB hub with its own power supply.** The Chromebit has one USB 2.0 port, and you need
  the stick and the keyboard at the same time.
- **A paperclip**, to press the recovery button.

> [!CAUTION]
> Don't use a hub that takes its power from the Chromebit. ASUS warns against drawing more
> than 500 mA from this port, and a keyboard with a USB stick can go over that.

## Prepare the Chromebit

Turn on developer mode first. The Chromebit has no power button and starts as soon as you
connect power, so the steps are different from a laptop's.

> [!CAUTION]
> Turning on developer mode erases everything stored on the Chromebit.

To turn it on:

1. Connect HDMI, then the powered hub, then the keyboard. Leave the power unplugged.
2. Hold the **recovery button** down with the paperclip. It's in a pinhole on the underside,
   at the other end from the HDMI connector.
3. Keep holding it, and plug the power in. Release it when the screen changes.
4. Press **Ctrl+D** at the recovery screen. Nothing on the screen tells you to.
5. Press the recovery button again to confirm, then **Ctrl+D** to reboot.

Allow 10 to 15 minutes for it to finish. Then open a ChromeOS shell (Ctrl+Alt+T, then
`shell`) and allow it to boot your own image:

```sh
sudo crossystem dev_boot_usb=1 dev_boot_signed_only=0
```

You only have to do this once.

## Flash and boot

Press the image with your Wi-Fi network in it, so that the Chromebit gets online on its
first boot. Put the Wi-Fi password in a file, here `wifi.txt`. Check which device your stick
is, then write it:

```sh
boot2deb press asus-chromebit-cs10/forky stick.img --embed-image \
    --hostname cs10-01 --wifi-ssid "your network" --wifi-psk-file wifi.txt
lsblk
sudo dd if=stick.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

`--embed-image` puts a copy of the image inside itself, so that you can install to the eMMC
later. [Producing images](../press.md) covers the other options, such as adding your SSH
key.

Plug the stick into the hub, reboot, and press **Ctrl+U** at the "OS verification is OFF"
screen. Expect several seconds of blank screen before anything appears. If the Chromebit
restarts by itself, or stays blank, see the C201's
[Boot problems](asus-c201.md#boot-problems).

## First boot

The first boot grows the root filesystem to fill the stick. Log in as `debian`. The password
is in the build's [credentials file](../access.md#the-password), or in the one `press`
wrote beside `stick.img`. You have to change it when you log in.

If you didn't set up Wi-Fi when you pressed the image, do it now. The Chromebit has no
Ethernet port:

```sh
sudo nmtui
```

## Install to the eMMC

The Chromebit has 16 GB of eMMC. Once Debian is on it, the Chromebit boots without the
stick, the hub or the keyboard. Boot from a stick that you pressed with `--embed-image`, then run:

```sh
sudo boot2deb-install-to /dev/mmcblk0
sudo reboot
```

> [!CAUTION]
> This replaces everything on the eMMC, including ChromeOS.

`/dev/mmcblk0` is the eMMC. You can tell because `mmcblk0boot0` is beside it in `lsblk`. The
command asks you to type the disk's name before it writes, and refuses the disk you're
running from.

After the reboot, press **Ctrl+D** to boot the eMMC, or wait 30 seconds and it boots by
itself. The root filesystem grows again, this time to fill the eMMC.

If your stick doesn't have the image inside it, copy the `.img.xz` to the Chromebit and
write it by hand:

```sh
xzcat asus-chromebit-cs10-forky.img.xz | sudo dd of=/dev/mmcblk0 bs=4M status=progress conv=fsync
```

If you do it that way, unplug the stick before you reboot. Both disks then have the same
identifiers, so with the stick still in, the eMMC's kernel could use the stick's root
filesystem.

You don't need a patched kernel for this, although other guides say so. The C201's page
[explains why](asus-c201.md#patched-kernels-for-the-emmc).

## Hardware support

| | Chromebit | The Veyron laptops |
| --- | --- | --- |
| Removable storage | none | microSD |
| Internal storage | 16 GB eMMC (`mmcblk0`) | 16 GB eMMC |
| Keyboard | USB only | built in |
| USB ports | 1 | 2 |
| Display | HDMI only | built-in panel and HDMI |
| Audio | HDMI only (`VEYRON-HDMI`) | max98090 codec (`VEYRON-I2S`) |
| Battery and lid | none | both |

- **Display.** HDMI goes up to 4K30. 4K60 isn't possible on the RK3288, as the C201's page
  [explains](asus-c201.md#display). The Chromebit only has one display controller in use, so
  it can't show the partial 4K picture described there.
- **Audio.** Sound comes out of HDMI, and there's nothing to unmute. The first-boot audio
  script for the laptops looks for their codec, doesn't find it, and stops.
- **Bluetooth.** BlueZ is installed and the radio's firmware is in the image. Bluetooth
  audio needs the `libspa-0.2-bluetooth` package, as on the
  [C201](asus-c201.md#bluetooth).

### Keyboard layout

The console uses the US layout. It applies to whatever keyboard you plug in. To change it on
the Chromebit:

```sh
sudo dpkg-reconfigure keyboard-configuration
sudo setupcon
```

To build an image with another layout, set `keymap` in
[your own recipe](../tutorials/adapting-a-recipe.md). To see what a layout resolves to
first, run:

```sh
boot2deb resolve asus-chromebit-cs10/forky --keymap gb
```

This doesn't change the firmware's screens, which always use their own layout. See
[Locale, timezone, and keyboard](../localization.md) for more.

## Status

The images build, but nobody has booted one on a Chromebit yet. Both recipes are `expected`
in the [support matrix](../reference/support-matrix.md). The kernel, boot method, initramfs
and packages are the same as in the C201's image, which boots on a C201 with libreboot. What's
untested is the Chromebit's own firmware and its device tree.

Other people have reported two problems with this board, using other images:

- **Booting from USB.** A 2015 review couldn't boot a stick at all. In a forum thread,
  Ctrl+U flashed black with a postmarketOS image. Both look more like a badly made stick
  than a limit of the firmware. boot2deb checks the partition format and its boot flags
  during the build, so expect it to work.
- **Installing to the eMMC.** The one public attempt failed with "Primary GPT header is
  being ignored". That happens when the original partition table is kept, and a boot2deb
  image replaces it. The same steps work on the C201.

If you have a Chromebit, please report how the image boots.

### The firmware

The Chromebit always runs its original firmware, with the `mickey` board profile. There's no
libreboot for it. It's the only Veyron board whose firmware reads USB keyboards, and it
supports them through a hub. On the laptops, a USB keyboard does nothing at the firmware's
screens.
