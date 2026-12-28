# The `jellyfin-v4l2request` feature

This feature gives Jellyfin hardware decoding as well as hardware encoding on the RK3588.
It builds a patched Jellyfin server from source and adds the settings for it.

```sh
boot2deb update turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode
boot2deb build  turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode --image-size 3G
```

Use it in place of [`jellyfin-rockchip`](../jellyfin-rockchip/README.md). A recipe cannot
select both, because each adds its own `/etc/jellyfin/encoding.xml`.

## The server patches

A stock Jellyfin server has one setting for both decoding and encoding,
`HardwareAccelerationType`. On an RK3588 with a mainline kernel, the two use different
drivers. Decoding uses `rkvdec`, through the V4L2 request API. Encoding uses the VEPU580,
through Rockchip's MPP library.

The patches add:

- `HardwareDecodingType` and `HardwareEncodingType`, which set each half separately.
- `v4l2request`, a new type for decoding only.

The server can then run FFmpeg with `-hwaccel v4l2request` and the `hevc_rkmpp` or
`h264_rkmpp` encoder. The patches are in the `patches` repository, and
`jellyfin/README.md` there has the measurements.

## Settings

| Setting | Value |
| --- | --- |
| `EncoderAppPath` | `/opt/ffmpeg-rk/bin/ffmpeg` |
| `HardwareAccelerationType` | `rkmpp` |
| `HardwareDecodingType` | `v4l2request` |
| `HardwareEncodingType` | `rkmpp` |
| `EnableHardwareEncoding` | `true` |
| `HardwareDecodingCodecs` | `h264`, `hevc`, `vp9` |
| `EnableTonemapping`, `EnableVppTonemapping` | `false` |

`rkvdec` decodes H.264, HEVC and VP9, at 8 and 10 bits. The CPU converts each 10-bit frame
from the decoder's `NV15` format. Jellyfin's own switches for 10-bit HEVC and VP9 still
apply.

AV1 is not in the list. A different decoder handles it, and some streams do not decode
correctly. Add `av1` only after you have tested it with your own files.

The file is in `overlay-pre/` so that it gets the right owner. See
[File ownership](../jellyfin-rockchip/README.md#file-ownership).

## Building the server

The feature declares the server as an app (`[[apps]]`), and the `app:jellyfin` step builds
it:

1. Check out Jellyfin's packaging repository (`jellyfin-packaging`) at the tag for this
   release, and patch it.
2. Check out the server inside it, in `jellyfin-server/`, and patch it.
3. Download the .NET SDK and the NuGet packages, and check them against their pins.
4. Build the `jellyfin-server` package with `dpkg-buildpackage -B`, with no network.

`update` pins everything the build uses. The NuGet packages are listed in a file beside the
lock. The [config model](../../docs/src/reference/config-model.md) page describes apps.

## Upgrades

`apt upgrade` does not replace the patched server with a stock one:

- Its version has an epoch (`1:12.4+g...`), so apt considers it newer than any version in
  Jellyfin's repository.
- It depends on the `jellyfin-web` of the same release, so apt keeps that version too.

Other packages from the repository still upgrade.

To move to a new Jellyfin release, change the app's `ref` and the packaging `ref` in
`features/jellyfin-v4l2request.toml`. Then run `update` and `build`.
