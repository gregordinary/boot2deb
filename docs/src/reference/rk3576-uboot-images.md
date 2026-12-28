# RK3576 u-boot images

RK3576 boards can use three u-boot images. All three are built from mainline u-boot, and
they differ in how much they do besides booting:

| Image | Purpose |
|---|---|
| **display** | The bootloader in the H96 MAX M9's disk images. It shows its console on HDMI and takes input from a USB keyboard. |
| **loader** | A minimal u-boot for flashing a board, or copying its storage, from a laptop. It is also the bootloader in the RK3576 EVB1's disk image. |
| **util** | A recovery and diagnostic tool, with a boot menu and extra commands. |

A recipe selects one with `uboot_series`, whatever kernel it uses.

## Recipes

| Image | Recipe | `uboot_series` | Boards |
|---|---|---|---|
| display | `h96-max-m9/forky`, `h96-max-m9/media-accel` | `rk3576-display` | Any RK3576 board |
| loader | `rk3576-generic/loader`, `rk3576-evb1-v10/forky` | `rk3576-loader` | Any RK3576 board |
| util | `rk3576-generic/util` | `rk3576-util` | Any RK3576 board |
| util with Ethernet | `h96-max-m9/util` | `h96-max-m9-util` | H96 MAX M9 only |

The first three series change only u-boot's generic RK3576 configuration and device tree,
so one image works on any RK3576 board. The `rk3576-generic` recipes belong to a device
entry for tools rather than to a board. They build only a bootloader
(`deliverable = "uboot"`), so they set no suite and no kernel.

`h96-max-m9/util` adds the H96 MAX M9's Ethernet port. In a rescue session you can then
download an image with `dhcp` and `tftp`. The port has been tested on the board, where it
got a DHCP lease and replied to `ping`. Its settings are specific to that board:

| Setting | Value |
|---|---|
| Controller | GMAC0 |
| PHY | RTL8211F at MDIO address 1 |
| PHY mode | `rgmii-rxid`, with `tx_delay` `0x1b` |
| PHY reset | GPIO2 PB3 |

## USB ports

The RK3576 has two USB controllers. u-boot cannot change a controller's role while it
runs, so each has a fixed role:

| Controller | Port | Role |
|---|---|---|
| drd0 | The USB 3.0 OTG port | Device. Connect a laptop here for maskrom, rockusb and `ums`. |
| drd1 | The USB 2.0 host port | Host. Connect a keyboard and a USB stick here, through a hub if you need both. |

The display and util images support both ports at the same time. They run `usb start`
before the prompt appears, so a keyboard works at once and no serial cable is needed. The
loader image supports drd0 only.

## Capabilities

| | display | loader | util |
|---|:---:|:---:|:---:|
| Usual delivery | In a disk image | Over maskrom, or in a disk image | Over maskrom |
| Autoboot | After 5 s | After 2 s | Never |
| Serial console | yes | yes | yes |
| HDMI console and USB keyboard | yes | no | yes |
| Boot a USB stick | yes | no | yes |
| Boot from the board's own storage (`bootflow scan`) | yes | yes | yes |
| Show storage to a laptop as a USB disk (`ums`) | yes | yes | yes |
| Flash over USB (`rockusb`) | yes | yes | yes |
| `reboot loader` and `reboot ums` from Linux | yes | yes | yes |
| Download key, to enter maskrom mode | yes | yes | yes |
| Read and write memory (`md`, `mw`) | yes | yes | yes |
| Boot menu (`bootmenu`) | no | no | yes |
| Show the clock tree (`clk`) | no | no | yes |
| Test RAM (`memtest`) | no | no | yes |
| Check a file (`md5sum`, `sha1sum`) | no | no | yes |
| Developer commands (`smc`, `icache`, `dcache`) | no | no | yes |
| Ethernet (`dhcp`, `tftp`, `ping`) | no | no | `h96-max-m9/util` only |

Every image is also built as [maskrom files](maskrom-loader.md), so you can run any of
them from RAM. Press a key during the countdown to stop an autoboot. The display image
waits 5 seconds because a television takes a few seconds to show a new signal.

`reboot loader` restarts the board into `rockusb`, and `reboot ums` restarts it into
`ums`. Both need a `syscon-reboot-mode` node in the board's Linux device tree. The
H96 MAX M9's device tree has that node. The mainline RK3576 device trees, such as the
EVB1's, do not, and there both commands restart the board normally. Neither command has been
tested on a board with these images.

## Building

Build only the bootloader with:

```sh
boot2deb build <recipe> --stage uboot
```

For the loader and util images, use the maskrom files the build writes. See
[The maskrom loader](maskrom-loader.md) for the commands that send them to the board.

A full image build writes the recipe's u-boot into the disk image, ahead of the root
filesystem. To update only the bootloader, build it with `--stage uboot`.

## Choosing an image

- **The system on an H96 MAX M9 does not boot, but u-boot does.** Use the display image
  that is already on the board. Connect a television and a USB keyboard, then boot a rescue stick. With a
  laptop on drd0, run `ums` to copy the eMMC or `rockusb` to flash it.
- **The bootloader is missing or broken.** Send the util image over maskrom. It has the
  same hardware support and more commands. Use `h96-max-m9/util` on an H96 MAX M9 to have
  Ethernet too.
- **You only need to flash or copy the storage.** Send the loader image. It is the
  smallest of the three.
