# Third-party notices

boot2deb includes a few third-party components, and a build fetches others. Each is
listed here with its origin and license. boot2deb's own
sources are under the project license stated in the repository root; the
components below retain the license of their upstream and keep their original
copyright notices.

## Bootloader firmware blobs — fetched from Rockchip's `rkbin`

This repository contains none of these files. A Rockchip build fetches them at build
time from Rockchip's `rkbin` repository, <https://github.com/rockchip-linux/rkbin>
(`bin/rk35` and `bin/rk33`), at the commit its lock pins, and checks each one against the sha256 the
lock records:

- `rk3588_bl31_v1.56.elf` — Rockchip's prebuilt BL31 for RK3588 (passed to the
  u-boot build as `BL31=` when the `rkbin` BL31 provider is selected).
- `rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.24.bin` — DDR init TPL for RK3588
  (passed as `ROCKCHIP_TPL=`).
- `rk3568_bl31_v1.46.elf` — Rockchip's prebuilt BL31 for RK3566 and RK3568, passed
  the same way.
- `rk3566_ddr_1056MHz_v1.26.bin` — DDR init TPL for RK3566 (passed as
  `ROCKCHIP_TPL=`).
- `rk322xh_bl31_v1.49.elf` — Rockchip's prebuilt BL31 for RK3328 and RK3228H, passed
  the same way.
- `rk322xh_ddr_333MHz_v1.22.bin` — DDR init TPL for RK3228H (passed as
  `ROCKCHIP_TPL=`).
- `rk3576_bl31_v1.25.elf` — Rockchip's prebuilt BL31 for RK3576 (passed to the
  u-boot build as `BL31=` when the `rkbin` BL31 provider is selected).
- `rk3576_ddr_lp4_2112MHz_lp5_2736MHz_v1.13.bin` — DDR init TPL for RK3576
  (passed as `ROCKCHIP_TPL=`).

The bootloader images a build produces (`idbloader.img`, `u-boot.itb`, the u-boot
`.deb`, and every disk image that contains them) contain these binaries. Rockchip's
license grants a non-exclusive right to use, copy, and distribute the binaries and to
distribute modifications, on the condition that copyright, patent, and trademark
notices are preserved; the binaries are provided as-is with no warranty. Distributing
a built image is redistribution under those terms.

## Raspberry Pi GPU firmware — fetched from `raspberrypi/firmware`

This repository contains none of these files. A Raspberry Pi build fetches
`bootcode.bin`, `start.elf`, `fixup.dat` and `LICENCE.broadcom` from
<https://github.com/raspberrypi/firmware> at the commit its lock pins, and checks each
against the sha256 the lock records. Copyright (c) 2006 Broadcom Corporation and (c) 2015
Raspberry Pi (Trading) Ltd. The license permits redistribution of the unmodified binaries
with its notice, for use with a Raspberry Pi device. The image keeps `LICENCE.broadcom`
beside the firmware it covers.

## AIC8800 Wi-Fi and Bluetooth firmware — fetched from `radxa-pkg/aic8800`

This repository contains none of these files. An H96 MAX M9 build fetches them, with the
driver, from <https://github.com/radxa-pkg/aic8800> at the commit its lock pins. The
vendor states no license for the firmware, so review its terms before publishing an image
that contains it. See `devices/h96-max-m9/FIRMWARE-PROVENANCE.md`.

## AIC8800 driver patches — `kmods/aic8800/patches/`

boot2deb's changes to the vendor's AIC8800 Wi-Fi driver, which a build fetches from
<https://github.com/radxa-pkg/aic8800>. `0001-quiet-log-level.patch` is two hunks of a
patch by Feng Zhang <feng@radxa.com>. The driver's modules declare the license `GPL`, and
the patches are under the same license as the code they change.

## H96 MAX M9 device trees — `devices/h96-max-m9/dts/`

- `rk3576-h96-max-m9.dts`
- `rk3576-h96-max-m9-npu.dts`

Copyright (c) 2024 Rockchip Electronics Co., Ltd., as the first file's header states. Both
are licensed `GPL-2.0+ OR MIT`, as their `SPDX-License-Identifier` lines say.

## Boot and kernel-hook scripts — `loaders/extlinux/overlay/`

- `boot/mk_extlinux`
- `etc/kernel/postinst.d/dtb_cp`
- `etc/kernel/postinst.d/kernel_chmod`
- `etc/kernel/postrm.d/dtb_rm`

Copyright (C) 2023 John Clark <inindev@gmail.com>. These descend from the
GPLv3-licensed `inindev/debian-nanopi-r6s` project and are licensed under the GNU
General Public License, version 3. Each file keeps its original copyright header.

## Repository keyrings — `blobs/keyrings/`

Each keyring holds the public keys that verify one package repository:

- `debian-archive-keyring.gpg` — from Debian's `debian-archive-keyring` package, which is
  distributed under the GNU General Public License, version 2.
- `ubuntu-archive-keyring.gpg` — archive keys from Ubuntu's `ubuntu-keyring` package. Its
  copyright file states that the keys fall under no copyright, and that the rest of the
  package is under the GNU General Public License, version 2 or later.
- `raspbian-archive-keyring.gpg` — from Raspbian's `raspbian-archive-keyring` package.
- `jellyfin.gpg` — the Jellyfin project's published repository signing key.

The `<name>.README.md` beside each one records its source URL and sha256.

## AVS2 and AVS3 decoders — `debs/`

- `libdavs2-16` and `libdavs2-dev` — the davs2 AVS2 decoder, from
  <https://github.com/pkuvcl/davs2>, under the GNU General Public License, version 2 or
  later.
- `libuavs3d1` and `libuavs3d-dev` — the uavs3d AVS3 decoder, from
  <https://github.com/uavs3/uavs3d>, under the BSD-3-Clause license.

An image contains the runtime libraries only if its recipe selects the `avs-decode`
feature. Each `.deb` contains its full `copyright` file. `debs/README.md` records the
upstream commits and the packaging they were built from.

## Broadcom BCM4354 firmware — `socs/rk3288/overlay-nonfree/usr/lib/firmware/brcm/`

- `brcmfmac4354-sdio.txt` — Wi-Fi board NVRAM / calibration data for the Veyron
  Chromebooks' BCM94354Z NGFF radio module.
- `BCM4354.hcd` — Bluetooth patchram for the same part.

Redistributable Broadcom firmware, the same class as the blobs Debian ships in
`firmware-brcm80211` (its `non-free-firmware` component). Broadcom's license permits
redistribution of the unmodified binary; the files are provided as-is with no warranty.

They are vendored because Debian ships neither: its only BCM4354 NVRAM is an nVidia
Jetson board file, and it contains no BCM4354 `.hcd` at all. Taken from
<https://github.com/jenneron/firmware-google-veyron-brcm>, which is what postmarketOS
installs on these boards. They sit on the SoC layer because they identify the radio
module, which is the same one on every Broadcom board in the family, and in an
`overlay-nonfree/` tree rather than `overlay/` so that a `libre` build lays neither of
them into the image. Provenance, hashes, and why the superficially similar ChromiumOS
copies are the *wrong module* are recorded in `socs/rk3288/README.md`.

## The BL31 a build compiles

Not a vendored component either. A recipe whose BL31 provider is `tfa` builds Trusted
Firmware-A from <https://git.trustedfirmware.org/TF-A/trusted-firmware-a.git> at the
commit its lock pins, and packs the result into `u-boot.itb`. TF-A is under the
BSD-3-Clause license, which requires its copyright notice to accompany a binary
distribution. The u-boot `.deb` therefore reproduces TF-A's `docs/license.rst` in its
`copyright` file, beside the ref and commit it was built from.

## The FFmpeg a build produces

Not a vendored component, but the question this file is usually opened for. The
`ffmpeg-rk` package every recipe here builds is configured `--enable-gpl
--enable-version3` and links only libraries whose terms combine with those, so the
package and any image holding it may be redistributed under the GNU General Public
License, version 3.

One optional feature changes that. Selecting `ffmpeg-nonfree` adds FFmpeg's
`--enable-nonfree`, which admits encoders — today FDK-AAC — whose licence terms cannot
be combined with the GPL, and the resulting binary may be built and used but **not
distributed**. No recipe selects it; it is reached as a variant reference
(`<recipe>+ffmpeg-nonfree`), which has no support claim and appears in no support
matrix. See `docs/src/reference/config-model.md`.
