# Upgrading the kernel

This page is about the kernel on a board that's already running. To move a recipe to a newer
kernel version, see [Moving a board to a newer kernel](tutorials/newer-kernel.md).

How you upgrade depends on where the image's kernel comes from:

| Kernel | How to upgrade it |
|---|---|
| Debian's own (the `debian-armmp` and `debian-arm64` kernels) | `sudo apt update && sudo apt upgrade`, then reboot |
| Compiled by boot2deb | Build a new `.deb`, copy it to the board, install it with `dpkg -i`, then reboot |

What happens if the new kernel doesn't boot depends on the board's boot method:

| Boards | Boot method | If the new kernel doesn't boot |
|---|---|---|
| [C201](boards/asus-c201.md), [C100P](boards/asus-c100p.md), [Chromebit CS10](boards/asus-chromebit-cs10.md) | `depthcharge` | The firmware goes back to the old kernel by itself |
| The Rockchip boards that boot through U-Boot, such as the [Turing RK1](boards/turing-rk1.md) and [H96 MAX M9](boards/h96-max-m9.md) | `rockchip-rkbin` | You choose or restore the old kernel |
| [Raspberry Pi 4 Model B](boards/raspberrypi-4b.md), [Raspberry Pi Zero W](boards/raspberrypi-zero-w.md) | `rpi-firmware` | You restore the old kernel |

## Upgrading a compiled kernel

No package mirror has a kernel that boot2deb compiled, so `apt upgrade` never offers you a new
one. Build it yourself:

1. Move the recipe to the new kernel and build its packages, as in
   [Moving a board to a newer kernel](tutorials/newer-kernel.md).
2. Copy the `linux-image` `.deb` to the board.
3. Install it and reboot:

   ```sh
   sudo dpkg -i linux-image-*.deb
   sudo reboot
   ```

Always upgrade with the `.deb`. It contains the kernel's modules as well as the kernel, and
Wi-Fi, graphics and sound need them.

If you change the kernel but not its version, boot2deb raises the
[revision](reference/reproducibility.md#the-kernels-revision-and-configuration), for example
from `7.3.3-1-armv7` to `7.3.3-2-armv7`. The new kernel then installs beside the one that's
running and doesn't overwrite it.

## ChromeOS boards

These boards don't read a kernel from `/boot`. Their firmware loads a signed kernel straight
from a partition, so an upgrade has to sign the new kernel and write that partition. The
package's install hook does this for you, with either kind of kernel.

The image has two kernel partitions, `KERN-A` and `KERN-B`. An upgrade writes the one that
you're not running from, so the old kernel is still there if the new one fails.

### What an upgrade does

When a kernel package is installed, Debian's `depthcharge-tools`:

1. Packs the kernel, device tree and initramfs into one image, and signs it.
2. Writes it to the slot that the board didn't boot from.
3. Tells the firmware to try that slot once, on the next boot.

If the system comes up, a service marks the new slot as good, and it becomes the one the board
boots. If it doesn't, the firmware has used its one try. The next boot goes back to the old
slot, so a failed upgrade costs you one reboot.

The firmware decides from three values that each slot has:

| Value | Meaning |
|---|---|
| `priority` | The order to try slots in. `0` means never boot it |
| `tries` | How many attempts are left. The firmware lowers it before each attempt |
| `successful` | The slot is known to work, so its tries no longer run out |

### Checking which slot you're on

```sh
sudo depthchargectl list
```

This lists every ChromeOS kernel partition with its size and its `S`, `P` and `T` values
(successful, priority and tries). After an upgrade has worked, both slots have `S=1` and the
one you're running has the higher priority.

To see the ID of the partition the board booted from:

```sh
grep -o 'kern_guid=[^ ]*' /proc/cmdline
```

### Going back to the old kernel

If a new kernel boots but turns out to have a problem, mark its slot as bad and reboot:

```sh
sudo depthchargectl bless --bad
sudo reboot
```

The firmware boots the other slot. Then hold or downgrade the kernel package, so that the next
`apt upgrade` doesn't install the bad one again.

### "Couldn't build a small enough image"

The signed image has to fit the firmware's limit, which is 16 MiB on stock firmware. If it
can't, the upgrade fails with:

```
Couldn't build a small enough image for this board
```

The board still boots, because `depthchargectl` checks the size before it writes anything. But
no kernel or initramfs change takes effect until the image fits again.

The part that grows is the initramfs, and the usual cause is `plymouth`, the boot splash.
Desktop packages such as `task-gnome-desktop` install it. It then adds several MB to every
initramfs, and there are only about 3.6 MiB to spare on a C201. Nothing depends on it, so
remove it:

```sh
sudo apt purge 'plymouth*'
```

This rebuilds the initramfs and writes the slot again. Check that the `depthchargectl` lines
in the output finish without an error. If the failure stopped an `apt` run partway, finish
that with `sudo dpkg --configure -a`.

If it still doesn't fit, look for whatever else is large:

```sh
lsinitramfs -l /boot/initrd.img-$(uname -r) | sort -k5 -rn | head -20
```

A healthy initramfs on these boards is 7 to 8 MB (`ls -lh /boot/initrd.img-*`).

Some boards have firmware with a higher limit, and [their pages](boards/asus-c201.md) say so.
An image whose `initramfs` line in `boot2deb resolve` says `COMPRESS=zstd` has plenty of room.

> [!NOTE]
> You might see `W: plymouth: not including drm modules since MODULES=list` before you remove
> it. The warning is harmless. It says that plymouth didn't add any display drivers to the
> initramfs.

### Don't copy the signed image

A signed kernel partition doesn't work on another board, for two reasons:

- It doesn't contain the kernel's modules, which are in `/lib/modules` on the root filesystem.
- It only finds the root partition of the image it was made for, because the partition's ID is
  part of what was signed.

Use the `.deb`.

## Boards that boot through U-Boot

The kernel is an ordinary file in `/boot`. When you install a new one, its hook updates the boot
configuration:

| Loader | What's updated | What its boot menu offers |
|---|---|---|
| `extlinux` | `/boot/extlinux/extlinux.conf` | The two newest kernels, for 3 seconds |
| `efi` | `/boot/grub/grub.cfg`, and the device tree on the EFI system partition | Every installed kernel |

These boards don't go back to the old kernel by themselves. If the new one doesn't boot:

1. Connect a serial console, or a screen and keyboard if the bootloader supports them on your
   board.
2. Restart the board, and choose the old kernel from the boot menu.
3. Once it's up, remove the new kernel's package. That updates the menu too.

The new boot menu only replaces the old one when it's complete, so a power cut leaves you with
one or the other. The `efi` loader's device tree is the exception. It's on a FAT partition,
which has no journal, so don't cut the power while a kernel is installing.

If you can't get to the menu, put the disk in another machine and edit the boot configuration
there.

## Raspberry Pi

The Pi's firmware reads the kernel from the FAT volume at `/boot/firmware`. When you install a
new kernel, its hook copies the kernel, initramfs and device tree there under names that
include the version. Once they're all on the volume, it points `config.txt` at them. If the
power fails before that last step, the old kernel still boots.

> [!CAUTION]
> Don't cut the power while a kernel is installing. The boot volume is FAT, which has no
> journal. If the power fails just as `config.txt` is being replaced, the file can be damaged
> and the board might not boot.

If the new kernel doesn't boot, put the card or disk in another machine. Edit `config.txt` on the
FAT volume so that its `kernel=`, `initramfs` and `device_tree=` lines name the old files.
