# Producing images

`boot2deb press` turns a finished build into an image file that's ready to flash. You can press
one build as many times as you like, and give each copy its own hostname, SSH key, Wi-Fi
network or extra files. You don't need to rebuild for any of that.

```sh
boot2deb press turing-rk1/forky card.img
```

The recipe has to be built on this machine first, because `press` works from the files that
[`boot2deb build`](getting-started.md) left behind. To see what a press would do, including how
big a disk or card the image needs, add `--dry-run`.

If the output file already exists, `press` stops. Add `--overwrite` to replace it.

The output is a raw disk image, so give it a name such as `card.img`. `press` refuses a name
that ends like a compressed file, such as `card.img.xz`.

A recipe that only builds a bootloader, such as `turing-rk1/util`, works the same way. You get
its boot image, without the options below that change the system.

## Flashing the image

boot2deb never writes to a disk itself. The pressed file is an ordinary disk image, so any
flashing tool works:

- **`dd`**, on any Linux machine.
- **The board's own tool**, such as `tpi flash -n 2 -l -i card.img` or the web UI on a Turing Pi.
- **Pyrographer**, which checks that the disk is safe to write and also supports Rockchip's
  USB flashing mode.

To flash with `dd`, find the card with `lsblk`, and then write the image to it.

> [!CAUTION]
> `dd` erases whatever is on the disk you name. Check the name before you press Enter.

```sh
lsblk
sudo dd if=card.img of=/dev/sdX bs=4M status=progress conv=fsync
```

Each board's page says which disks and cards it can boot from.

## Personalizing each unit

Give each board its own settings as you press its image:

```sh
boot2deb press turing-rk1/forky rk1-03.img \
    --hostname rk1-03 --ssh-key "$(cat ~/.ssh/id_ed25519.pub)"
```

The board applies them once, on its first boot:

| Flag | Key in `seed.txt` | What it sets |
| --- | --- | --- |
| `--hostname` | `hostname=` | The hostname |
| `--ssh-key` | `authorized_key=` | An SSH key that can log in. You can repeat it |
| `--wifi-ssid` | `wifi_ssid=` | The Wi-Fi network to join |
| `--wifi-psk-file` | `wifi_psk=` | The Wi-Fi password, from the first line of a file. Leave it out for an open network |
| `--static-ip` | `static_ip=` | A fixed IPv4 address. See [Setting a fixed address](#setting-a-fixed-address) |
| `--static-ip-interface` | `static_ip_interface=` | The wired port that gets the fixed address |

For a board on Wi-Fi, put the password in a file that only you can read, and give `press` the
name of the file:

```sh
boot2deb press h96-max-m9/forky h96.img --wifi-ssid lab --wifi-psk-file wifi.txt
```

With `-` as the name, `press` reads the password from standard input. You can also write it on
the command line with `--wifi-psk`. Anyone else who is logged in to your computer can then see
it while the command runs.

With `--ssh-key`, the first login still asks for the image's password. See
[Passwords on pressed images](#passwords-on-pressed-images).

The Wi-Fi settings need NetworkManager, which the image of every board with Wi-Fi has. If an
image can't apply a setting, it skips it and says so in the log.

The settings are plain text on a small FAT partition called `B2D-SEED`. Anyone who has the card
can read them, including the Wi-Fi password. On your computer, only you can read the pressed
image. A plain copy with no settings has the usual file permissions.

### Changing the settings later

You can change them any time before the board's first boot:

- **In an image file**, use `boot2deb seed`:

  ```sh
  boot2deb seed rk1-03.img --hostname rk1-04
  ```

  It replaces all of the settings, not only the ones you name. With no flags, it clears them.
  If you give it a Wi-Fi password, it also makes the file readable by you only.

- **On a card that you've already written**, plug it into any computer. Open `seed.txt` on the
  `B2D-SEED` volume, edit it and eject the card. The file explains each key.

The board checks an edited file by the same rules as `press`. It skips a value that isn't valid
and applies the rest. It also skips a key it doesn't know, such as a misspelled one. To see what
it skipped, run `journalctl -u boot2deb-firstboot`.

### Setting a fixed address

`--static-ip` takes an address with its prefix length. You can add a gateway, and then DNS
servers:

```sh
boot2deb press turing-rk1/forky rk1-03.img --static-ip 192.0.2.23/24,192.0.2.1,192.0.2.1
```

If you leave out the gateway or the DNS servers, the board won't have any.

With `--wifi-ssid`, the address applies to the Wi-Fi network. Otherwise it applies to one wired
port, and any others keep using DHCP:

- If the board has one wired port, it gets the address.
- If it has several, the one with a cable in it gets the address. Connect exactly one for the
  first boot.
- To choose the port yourself, add `--static-ip-interface` with its name, such as `end1`. The
  port has to be there on the first boot. To see the names, run `ip link` on the board.

If the board can't tell which port you mean, it logs that and every port uses DHCP.

It works on images that use NetworkManager, netplan or `dhcpcd`. If netplan or `dhcpcd` can't
apply the address, the board goes back to DHCP and logs it, so you can still reach it.

## Adding files and packages

A recipe describes every board of its kind. For something that only one board or one site
needs, add it as you press:

```sh
boot2deb press turing-rk1/forky site.img \
    --copy site.conf:/etc/myapp/site.conf \
    --deb ~/build/myapp_1.2_arm64.deb
```

| Flag | What it adds |
| --- | --- |
| `--copy SRC:DEST` | One file, at the path you give. It replaces a file that's already there |
| `--copy-tree DIR` | Every file in a directory. See [A directory that mirrors the rootfs](#a-directory-that-mirrors-the-rootfs) |
| `--deb PATH` | A local `.deb`, installed on the first boot |
| `--embed-image` | The image itself, so that the board can install it. See [Installing to internal storage](#installing-to-internal-storage) |

You can repeat the first three. Copied files belong to root. They're executable if the
originals are. If a file that you replace has other names in the image (hard links), those
names keep the original.

`--deb` is best for a package that you built yourself and that needs nothing extra. If one of
its dependencies isn't in the image, the board tries to download it on the first boot. That
only works with a network connection.

The board never removes a package to make yours fit. If yours can't be installed, the log says
why and gives the command to try again. The `.deb` stays in `/var/lib/boot2deb/firstboot-debs`.
A service that your package starts or restarts does so once the first-boot setup is finished.

These flags add files and nothing more. If you need a script to run, or packages from Debian,
put them in a recipe or a feature instead. See
[Adapting a shipped recipe](tutorials/adapting-a-recipe.md).

### A directory that mirrors the rootfs

For more than a few files, make a directory laid out like the board's filesystem:

```
site/
  etc/
    myapp/
      site.conf              ->  /etc/myapp/site.conf
      node.conf.tmpl         ->  /etc/myapp/node.conf   (a template, see below)
    current.conf -> /etc/myapp/site.conf   (stays a symlink)
  usr/local/bin/
    site-hello               ->  /usr/local/bin/site-hello  (stays executable)
```

```sh
boot2deb press turing-rk1/forky rk1-03.img --copy-tree ./site
```

`press` creates any missing directories, owned by root. A symlink is copied as a symlink.

It stops with an error if:

- The directory contains no files.
- Something in it isn't a file, a directory or a symlink.
- A file would replace `/etc/shadow` or `/etc/boot2deb/image.toml`, or go under `/dev`.
- Two files would have the same path, or one would be inside another, such as `/opt/x` and
  `/opt/x/y`.

The last two also apply to `--copy`.

### Templates

Some files need a value that depends on the image, such as its hostname or the ID of its root
partition. End the file's name in `.tmpl`, and write the value as `{{image.<name>}}`:

```
# site/etc/myapp/node.conf.tmpl
node_id  = {{image.hostname}}
root_dev = PARTUUID={{image.rootfs_partuuid}}
built    = {{image.recipe}}
```

`press` fills in the values and drops the `.tmpl` from the name:

```
# /etc/myapp/node.conf
node_id  = rk1-03
root_dev = PARTUUID=16e51e55-5916-...
built    = turing-rk1/forky
```

You can use these names:

| Name | Value |
| --- | --- |
| `{{image.hostname}}` | The hostname from `--hostname`, or the recipe's |
| `{{image.device}}` | The board, such as `turing-rk1` |
| `{{image.description}}` | The board's description |
| `{{image.arch}}` | The architecture, such as `arm64` |
| `{{image.soc}}` | The SoC, such as `rk3588` |
| `{{image.boot_method}}` | The boot method, such as `rockchip-rkbin` |
| `{{image.suite}}` | The suite, such as `forky` |
| `{{image.layout}}` | `combined` or `split` |
| `{{image.kernel}}` | The kernel definition, such as `rk3588-mainline-7.4` |
| `{{image.recipe}}` | The recipe, such as `turing-rk1/forky` |
| `{{image.rootfs_partuuid}}` | The root partition's PARTUUID, for `root=PARTUUID=` or `/etc/fstab` |
| `{{image.rootfs_uuid}}` | The root filesystem's UUID, for `UUID=` |
| `{{image.seed_partuuid}}` | The seed partition's PARTUUID |
| `{{image.disk_guid}}` | The disk's GUID. On a disk with an MBR, its disk signature |

`press` stops if a name isn't in the table. It leaves any other `{{` alone, so templates for
Go, Helm or Jinja pass through unchanged. That also means it can't spot a typo in `image`
itself. To catch one, check the number of values that it reports for each file:

```
template -> /etc/myapp/node.conf (3 reference(s))
```

With `--copy`, a `.tmpl` source is filled in too, and the file gets exactly the name you give.
To ship a file whose name really ends in `.tmpl`, call it `foo.tmpl.tmpl`. A template must be
UTF-8 text of at most 1 MiB.

## Installing to internal storage

Some boards boot from a card but should run from their internal disk, such as a Chromebook with
an eMMC. Press a card that contains the image too:

```sh
boot2deb press asus-c201/forky card.img --embed-image
```

Flash the card and boot the board from it. Then install to the internal disk:

> [!CAUTION]
> This erases the disk you name.

```sh
lsblk
sudo boot2deb-install-to /dev/mmcblk0
```

You confirm by typing the disk's name. The tool then writes the image, reads it back and checks
it. It refuses to start if:

- The copy of the image on the card is damaged.
- The target isn't a whole disk that can be written, or it's too small.
- The running system is on the target.
- Anything on the target is mounted or in use.

The installed system is the recipe's own image. It has the build's first password, not the
card's, and none of the settings or files that you added to the card.

`--embed-image` needs a recipe with the `combined` layout and compression on, which is the
default.

## Giving a medium its own identifiers

Every image of a recipe has the same disk and partition IDs. That's a problem if two of them
are in one machine, such as a USB stick and the eMMC you installed from it. The board looks for
its root partition by ID, so it can boot from one disk and run the system on the other.

If two copies will share a machine, give one of them IDs of its own:

```sh
boot2deb press asus-c201/mainline-forky stick.img --fresh-identity
```

`--embed-image` does this for you.

The new IDs are random and stay with that image for good. The press writes them to the
partition table and the filesystem, and to every file that refers to them:

| File | Boards | What changes |
| --- | --- | --- |
| `/etc/fstab` | All | The root partition, and the boot volume if there is one |
| `/boot/extlinux/extlinux.conf` | The `extlinux` loader | `root=` in every boot entry |
| `/boot/grub/grub.cfg` | The `efi` loader | `root=` in every boot entry, and the filesystem UUID |
| `/boot/firmware/cmdline.txt` | `rpi-firmware` | `root=` |
| `/boot/depthcharge/*.img` | `depthcharge` | The kernel is signed again for the new root partition |

It then looks for the old IDs in every file under `/etc` and `/boot`, and stops if it finds
one. On a `depthcharge` board, it also stops if the kernel was signed with a key other than the
image's own.

## Passwords on pressed images

Whether a pressed image has a new password depends on how it was made:

| What you pressed | The first password |
| --- | --- |
| A plain image, or one with only the settings from [Personalizing each unit](#personalizing-each-unit) | The build's, from the build's credentials file |
| An image with added files, `--embed-image` or `--fresh-identity` | A new one, in a credentials file beside the image. For `card.img`, that's `card.img.credentials.toml` |
| Any image of a recipe with a [supplied password](access.md#supplying-your-own-password) | The one you supplied. There's no credentials file |

All of the boards that you flash from plain copies share one password. Each board asks you to
change it at the first login, unless the config has your SSH key. A new password from `press`
follows the same rule.

`--ssh-key` doesn't change that. The first login with the key asks for the current password and
then for a new one, and `ssh debian@<board> <command>` fails until that's done. To log in with
only the key, put it in the config and rebuild. The password then doesn't expire. See
[Keys and password expiry](access.md#keys-and-password-expiry).

Only you can read the credentials file. To share it, see
[Handing the password to a group](access.md#handing-the-password-to-a-group). If you replace an
image with one that needs no credentials file, `press` removes the old file.

If you've changed a supplied password, the expiry or the config's SSH keys since the build,
`press` can stop and ask you to rebuild.

## A split build

A recipe with the `split` layout makes two images: one to boot from, and one for the disk that
has the system. Name both files:

```sh
boot2deb press turing-rk1/forky --layout split \
    --boot-out emmc-boot.img --rootfs-out nvme.img
```

Write the first to the eMMC or SPI flash that the board boots from, and the second to the
system disk. Settings and added files go into the second one.

## How a press works

There are two kinds of press:

- **A copy.** With no flags, or only settings for the unit, `press` decompresses the build's
  image to the output and then writes the settings.
- **A re-assembly.** With added files or new IDs, it makes a new filesystem from the build's
  files and your additions. If the recipe sets a fixed image size, everything has to fit.
  Otherwise the image grows.

Neither one changes the build. You can press several images of one recipe at the same time.

`--rootfs-label` sets the name of the new filesystem in a re-assembly. A copy keeps the
build's, so `press` refuses the flag there.

### What gets checked

- **The build is current.** `press` only uses files that the build recorded for the recipe's
  present lock, and only if they haven't changed since. If the build is out of date or
  unfinished, the error says which stage to run again.
- **The result is right.** A copied image is read back and compared with the build. A
  re-assembled one goes through the same filesystem checks as a build. Then `press` reads the
  finished image back. The partition table, the filesystem's ID and `/etc/fstab` have to agree,
  and every file has to match the list.
- **The outputs are safe to write.** Each has to be a regular file or not exist yet. It can't be
  a symlink or a device, or one of the files that the press reads.

A file only gets its name once everything has succeeded, so a press that fails or is
interrupted never leaves half an image behind. A re-assembly that is interrupted can leave its
unfinished filesystem in the recipe's work directory. The next re-assembly removes it.

### What a pressed image records

Beside each image that has a root filesystem, `press` writes its
[file manifest](reference/reproducibility.md#the-rootfs-file-manifest). For `card.img`, that's
`card.img.rootfs.uapi16`.

A re-assembled image also records where it came from, in a `[pressed]` table in its
`/etc/boot2deb/image.toml`. It lists the build it was made from and where each added file went,
but not what the files contain. See
[Image identity](reference/image-identity.md#pressed-marks-a-derived-image).

`boot2deb reproduce` works on builds. It doesn't reproduce a pressed image.
