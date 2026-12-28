# H96 MAX M9 Wi-Fi firmware

The H96 MAX M9 has an AIC8800D80 Wi-Fi and Bluetooth chip. Its firmware is not stored in
this repository. A build downloads it from the same commit of `radxa-pkg/aic8800` as the
driver, so the two always match. The recipe's lock records the commit.

> [!CAUTION]
> The firmware has no stated license. AICSemi, the chip's maker, publishes none, and Radxa
> redistributes the files without one. Review the terms before you publish an image that
> contains this firmware.

## Source and installation

| | |
|---|---|
| Source | `src/SDIO/driver_fw/fw/aic8800D80/` in `radxa-pkg/aic8800` |
| Installed in | `/usr/lib/firmware/aic8800_fw/SDIO/aic8800D80/` |
| Package | `aic8800-firmware`, for all architectures |

Radxa's files differ from the ones on the box's original eMMC. They are the set that goes
with Radxa's driver, which boot2deb builds.

Two patches in the driver set the directory. `fix-sdio-firmware-path.patch` sets
`aic8800_fw/SDIO`, and `fix-sdio-per-chip-firmware-path.patch` adds `aic8800D80`.

The firmware has its own package, separate from the driver's `aic8800-modules-<kver>`. Two
installed kernels can then share one copy of the files.

## Files the driver loads

The driver requests these files:

- `fw_patch_table`
- `fw_adid`
- `fw_patch`
- `fw_patch_ext0`
- `fmacfw_8800d80_u02`
- `lmacfw_rf`
- `aic_userconfig`

The package contains the whole `aic8800D80/` directory.

## Bluetooth

Bluetooth uses the same package. The Wi-Fi driver loads the Bluetooth patch when it starts
the chip, and `aic8800-bluetooth.service` then connects to it over UART4. The driver can
also run Bluetooth over SDIO, with the `fmacfwbt_*` files, but boot2deb does not use that.
