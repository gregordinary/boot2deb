# RK3288 firmware files

The RK3288 layer includes two Broadcom firmware files for the Wi-Fi and Bluetooth module in
the Veyron Chromebooks. Debian does not package either one. An image installs them in
`/usr/lib/firmware/brcm/`.

| File | Bytes | sha256 | Use |
|---|---|---|---|
| `brcmfmac4354-sdio.txt` | 2907 | `1ed835efb2aa2f295aef30f00c01a044579e5b1d1fbf65f04e95add6a146f666` | Wi-Fi board settings (NVRAM) |
| `BCM4354.hcd` | 81417 | `22cd1a7ba3b7872cb368eab61cc4640b6638c3c3e0b25277a3cc2803a3a1de45` | Bluetooth firmware patch |

They are in the layer's `overlay-nonfree/` directory, which a
[libre](../../kernels/rk3288-libre-7.4.toml) build leaves out. A GNU Linux-libre kernel
cannot load either file.

## Boards

The same radio module is on every Broadcom Veyron board, so one copy is on the SoC layer
for all of them:

- C201 (`speedy`)
- Chromebook Flip C100P (`minnie`)
- Chromebit CS10 (`mickey`)
- `brain`

The Veyron boards with a Marvell radio (`jerry`, `jaq`, `mighty`, `fievel`, `tiger`) need
Debian's `firmware-libertas` instead. boot2deb supports none of them today. To add one,
move these files from the SoC layer to the Broadcom devices.

## What Debian provides

Debian's `firmware-brcm80211` package has the main Wi-Fi firmware,
`brcmfmac4354-sdio.bin`, and its `clm_blob`. `socs/rk3288.toml` installs that package. It
does not have these two files:

- **NVRAM.** Debian's only BCM4354 file is for an NVIDIA Jetson TX1
  (`brcmfmac4354-sdio.nvidia,p2371-2180.txt`). The NVRAM identifies the module, with
  values such as `boardtype`, `boardrev` and `devid`. The driver does not start the radio
  without the right ones.
- **Bluetooth patch.** Debian has no `.hcd` file for the BCM4354. Its other `.hcd` files
  are found by USB ID, and the Veyron's Bluetooth is on a UART (`brcm,bcm43540-bt`).

## Source

The files come from
[`jenneron/firmware-google-veyron-brcm`](https://github.com/jenneron/firmware-google-veyron-brcm),
which postmarketOS also uses for these boards. Their hashes match the files that run on a
C201.

The module is a BCM94354Z NGFF/M.2 card, with `boardtype=0x0707`, `boardrev=0x1224` and
`devid=0x43a3`.

> [!CAUTION]
> Do not use the `brcmfmac4354-sdio.txt` from ChromiumOS's `linux-firmware`. It describes a
> different module, a BCM94354 WLBGA sample with `boardtype=0x0703` and `devid=0x43df`. Its
> calibration is wrong for this board.

## File names and location

The Wi-Fi and Bluetooth drivers first look for a file with the board's name in it, such as
`brcmfmac4354-sdio.google,veyron-speedy-rev9.txt`. If there is none, they use the generic
name. These files have the generic names, so one copy works on every board and revision.

The drivers look only in the kernel's firmware directories. A copy in another directory,
with no `firmware_class.path` set, fails to load with error `-2`.

## License

Redistributable Broadcom firmware, of the same kind as Debian's `firmware-brcm80211` in
`non-free-firmware`. This repository's own license does not cover it. See
[`THIRD-PARTY-NOTICES.md`](../../THIRD-PARTY-NOTICES.md).
