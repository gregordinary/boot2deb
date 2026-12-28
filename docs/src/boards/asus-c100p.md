# ASUS Chromebook Flip C100P

The ASUS Chromebook Flip C100P (also sold as the C100PA) is a 10.1" convertible with a
Rockchip **RK3288**. ChromeOS calls it `google,veyron-minnie`. It's close to a
[C201](asus-c201.md) in a different case, so this page covers how to install Debian and what
differs. The C201's page has more background.

> [!NOTE]
> Nobody has booted this image on a C100P yet. The touchscreen and the battery gauge
> [don't work](#the-touchscreen-and-battery-gauge) with Debian's kernel.

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `asus-c100p/forky` | Whole-disk Debian forky image, with Debian's own kernel | expected |
| `asus-c100p/trixie` | The same, on Debian's stable suite | expected |

```sh
boot2deb build asus-c100p/forky
```

The image is `build/asus-c100p/forky/artifacts/asus-c100p-forky.img.xz`. Nothing is
compiled, so it's a quick build.

## Prepare the laptop

Turn on developer mode first.

> [!CAUTION]
> Turning on developer mode erases everything stored on the laptop.

To turn it on:

1. Power off.
2. Hold **Esc + Refresh** and briefly press **Power**.
3. Keep Esc+Refresh held until the recovery screen appears.
4. Press **Ctrl+D**, then **Enter** to confirm.

Allow 15 to 20 minutes for it to finish. Use the keys above, not the volume buttons on the
side. Google's volume-button steps are for tablets, and they do nothing here.

Then open a ChromeOS shell (Ctrl+Alt+T, then `shell`) and allow it to boot your own image:

```sh
sudo crossystem dev_boot_usb=1 dev_boot_signed_only=0
```

You only have to do this once.

## Flash and boot

Press the image, check which device your microSD card or USB stick is, then write it:

```sh
boot2deb press asus-c100p/forky card.img --embed-image
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

`--embed-image` puts a copy of the image inside itself, ready to install to the eMMC
later. Leave it out if you'll only run from the card. [Producing images](../press.md) covers
the other options, such as a hostname or your SSH key.

Plug the card or stick in, reboot, and press **Ctrl+U** at the "OS verification is OFF"
screen. That covers both USB and the SD card. Use the laptop's own keyboard, because the
firmware doesn't read USB keyboards.

Expect a white screen for a few seconds before anything appears. If the laptop restarts by
itself, or stays white, see the C201's [Boot problems](asus-c201.md#boot-problems).

## First boot

The first boot grows the root filesystem to fill the card. Log in as `debian`. The password
is in the build's [credentials file](../access.md#the-password), or in the one `press`
wrote beside `card.img`. You have to change it when you log in.

There's no Ethernet port, so join a Wi-Fi network next. Pick **Activate a connection**,
choose your network, and enter its password:

```sh
sudo nmtui
```

## Install to the eMMC

The laptop has 16 GB of eMMC. Boot from a card that you pressed with `--embed-image`, then
run:

```sh
sudo boot2deb-install-to /dev/mmcblk0
sudo reboot
```

> [!CAUTION]
> This replaces everything on the eMMC, including ChromeOS.

`/dev/mmcblk0` is the eMMC. You can tell because `mmcblk0boot0` is beside it in `lsblk`. The
command asks you to type the disk's name before it writes, and refuses the disk you're
running from.

After the reboot, press **Ctrl+D** to boot the eMMC, or **Ctrl+U** to boot the card.

If your card doesn't have the image inside it, copy the `.img.xz` to the laptop and write it
by hand:

```sh
xzcat asus-c100p-forky.img.xz | sudo dd of=/dev/mmcblk0 bs=4M conv=fsync
```

If you do it that way, take the card out before you boot the eMMC. Both disks can have the
same identifiers, so the eMMC's kernel could use the card's root filesystem.

You don't need a patched kernel for this, although other guides say so. The C201's page
[explains why](asus-c201.md#patched-kernels-for-the-emmc).

## Hardware support

The hardware is the C201's, apart from these four parts:

| | C201 | C100P |
| --- | --- | --- |
| Panel | 1366x768 `innolux,n116bge` | 1280x800 `auo,b101ean01` |
| Volume buttons | none | yes |
| Touchscreen | none | Elan `ekth3500` on `i2c3`. Doesn't work |
| Battery gauge | `sbs-battery` | `ti,bq27500`. Doesn't work |

The C201's page covers [audio](asus-c201.md#audio), [Bluetooth](asus-c201.md#bluetooth),
[HDMI](asus-c201.md#display) and [keyboard layouts](asus-c201.md#keyboard-layout), and all
of it applies here. The main points are:

- HDMI goes up to 4K30.
- Bluetooth audio needs the `libspa-0.2-bluetooth` package.
- The console uses the US layout by default. For another one in the image, run
  `boot2deb resolve asus-c100p/forky --keymap gb` to see what to set.

### The touchscreen and battery gauge

Neither works, because Debian's armhf kernel leaves out the two drivers. That's true in both
forky and trixie:

| Part | Driver | Debian's armhf kernel |
| --- | --- | --- |
| Elan `ekth3500` touchscreen | `elants_i2c` | `# CONFIG_TOUCHSCREEN_ELAN is not set` |
| `ti,bq27500` battery gauge | `bq27xxx_battery_i2c` | `# CONFIG_BATTERY_BQ27XXX_I2C is not set` |

You can't fix this with a setting, because the modules aren't in the package. The trackpad
isn't affected. It's also made by Elan, but it uses a different driver (`elan_i2c`) that
Debian does build.

### Panel brightness

If you set the backlight yourself, don't go below 3. The panel needs a PWM duty of at least
1%, so its brightness scale starts at 3 instead of 0.

## Status

The images build, but nobody has booted one on a C100P yet. Both recipes are `expected` in
the [support matrix](../reference/support-matrix.md).

There's good reason to expect them to work. The kernel, boot method, initramfs and packages
are the same as in the C201's image, which boots on a C201 with libreboot. What's untested is
this laptop's device tree, its original ChromeOS firmware and its `minnie` board profile. Unlike the C201, there's no
libreboot version of that profile, so these images are for the original firmware.

Apart from the touchscreen and the battery gauge, the kernel has a driver for all of the
hardware. If you have this laptop, please report how the image boots.
