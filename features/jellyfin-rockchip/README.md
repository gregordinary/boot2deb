# The `jellyfin-rockchip` feature

This feature configures Jellyfin to encode video on the RK3588's hardware. It installs no
packages. It adds one file, `/etc/jellyfin/encoding.xml`.

Select it with the two features it connects:

```toml
# recipes/turing-rk1/jellyfin-forky.toml
features = ["jellyfin", "media-accel-rockchip", "jellyfin-rockchip"]
```

It is a separate feature because `jellyfin` works on other hardware, and
`media-accel-rockchip` works with other programs.

This feature decodes video in software. To decode in hardware too, use
[`jellyfin-v4l2request`](../jellyfin-v4l2request/README.md) in its place.

## Settings

| Setting | Value |
|---|---|
| `EncoderAppPath` | `/opt/ffmpeg-rk/bin/ffmpeg` |
| `HardwareAccelerationType` | `rkmpp` |
| `EnableHardwareEncoding` | `true` |
| `HardwareDecodingCodecs` | Empty |
| `EnableTonemapping`, `EnableVppTonemapping` | `false` |

These are starting values. Jellyfin rewrites the file at every start, and it removes the
comments. Change the settings of a running server in its dashboard. Edit the file here to
change them for the next image.

### `EncoderAppPath`

Use the full path, not the `/usr/bin/ffmpeg-rk` link. Jellyfin finds `ffprobe` by
replacing the last part of this path with `ffprobe`. The full path gives
`/opt/ffmpeg-rk/bin/ffprobe`, which exists. The link would give `/usr/bin/ffprobe`, which
does not.

Jellyfin reads this setting only when its command line has no `--ffmpeg` argument. The
`jellyfin` feature [clears that argument](../jellyfin/README.md#the-ffmpeg-path).

### `HardwareAccelerationType`

`rkmpp` is the only value that uses the `h264_rkmpp` and `hevc_rkmpp` encoders. Those are
the encoders for the RK3588's VEPU580. The other values do not work here:

- `v4l2m2m` needs stateful V4L2 devices, and the RK3588's decoder driver is stateless.
- `vaapi` needs a VA-API driver, and mainline Linux has none for this SoC.

### `HardwareDecodingCodecs`

> [!CAUTION]
> Leave this list empty. If you add a codec, Jellyfin reports hardware decoding, but FFmpeg
> decodes in software without an error message.

`ffmpeg-rk` includes the `rkmpp` decoders, so Jellyfin offers them. They need Rockchip's
own kernel driver for decoding, which a mainline kernel does not have. With the list
empty, Jellyfin asks for no hardware decoder.

The setting has to be in the file, because Jellyfin's default list is `h264` and `vc1`.

FFmpeg can decode in hardware on this board with `-hwaccel v4l2request`. A stock Jellyfin
server cannot use that option.

### Tone mapping

`ffmpeg-rk` is built without OpenCL, so it has no hardware tone mapping for Jellyfin to
use. Turning either setting on would add work for the CPU.

## File ownership

The file is in `overlay-pre/`, so it is copied before the packages are installed. It then
gets the right owner.

Jellyfin runs as the user `jellyfin` and must be able to write the file, or it fails to
start. When `jellyfin-server` is installed, its install script gives `/etc/jellyfin` and
the files in it to that user. A file copied after that would still belong to root.
