# The maskrom loader

A **maskrom loader** is a single file that runs u-boot on a Rockchip board from RAM. A
host computer sends it over USB, and nothing is written to storage.

Use it when the board's own bootloader is missing or broken. A Rockchip SoC with no
working bootloader still enters the BootROM's download mode, which is also called maskrom
mode. In that mode the BootROM accepts a bootloader over USB and runs it. This works on a
board that cannot boot at all.

## Which builds produce it

A build produces the loader when the board's u-boot configuration enables
`CONFIG_ROCKCHIP_MASKROM_IMAGE`. The RK3576 u-boot series all enable it. To build only
the bootloader, run:

```sh
boot2deb build <recipe> --stage uboot
```

The build then writes three more files beside `<point>-idbloader.img` and
`<point>-u-boot.itb`. `<point>` is the build point with each `/` replaced by `-`, so
`rk3576-generic/util` becomes `rk3576-generic-util`.

| Artifact | Contents |
|---|---|
| `<point>-u-boot-rockchip-usb471.bin` | CODE471: the DDR init code (TPL). The BootROM runs it first, to bring up RAM. |
| `<point>-u-boot-rockchip-usb472.bin` | CODE472: SPL and the u-boot FIT. It runs from that RAM. |
| `<point>-u-boot-rockchip-maskrom.bin` | Both of the above, packed into one RKBOOT container. |

Host tools differ in which files they take. `rkdeveloptool db` takes the packed
container. A tool that speaks the download protocol directly takes the other two files,
`usb471` first. No conversion is needed for either kind.

## Using it

1. Put the board in maskrom mode. The method differs per board. For the H96 MAX M9, see
   [its page](../boards/h96-max-m9.md).
2. Check that the host sees the board. `2207` is Rockchip's USB vendor ID.

   ```sh
   lsusb | grep 2207
   rkdeveloptool ld
   ```

3. Send the loader:

   ```sh
   rkdeveloptool db rk3576-generic-util-u-boot-rockchip-maskrom.bin
   ```

The board now runs that u-boot from RAM. Its storage is unchanged, so a power cycle
returns the board to its earlier state. The loader is therefore safe to try on a board
with an unknown fault.

## The container format

boot2deb writes the RKBOOT container itself, in Rust. It needs no vendor tool, and the
same inputs always give the same bytes. The artifact cache can therefore store the loader
like any other build output.

The container has only the two download sections, CODE471 and CODE472. A full vendor
loader also has a `LOADER` section, with the files a host writes to storage.
`rkdeveloptool db` never downloads that section, so boot2deb leaves it out. It is also
the only section with a signed or encrypted header, so the container needs no signing key.
