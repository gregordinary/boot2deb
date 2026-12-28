# Accelerated Jellyfin

boot2deb can build a Turing RK1 image that runs the
[Jellyfin](https://jellyfin.org) media server and uses the board's video hardware to
transcode. There are two versions:

| | Video encoding | Video decoding | Jellyfin server |
| --- | --- | --- | --- |
| The `jellyfin-forky` and `jellyfin-trixie` recipes | Hardware | CPU | Jellyfin's own package, updated with `apt` |
| [The `jellyfin-v4l2request` feature](#hardware-decode-as-well) | Hardware | Hardware | Built from source with patches, updated by a new image |

Start with a recipe if you want the simpler setup. Choose the feature if you transcode 4K or
run several streams at once, because decoding takes most of the CPU time.

## Building the image

```sh
boot2deb build turing-rk1/jellyfin-forky
```

Flash it like any other [Turing RK1](boards/turing-rk1.md) image. When the board is up, open
`http://<board>:8096` to set up Jellyfin. Hardware encoding is already on.

> [!CAUTION]
> Set it up right away. The server starts by itself on port 8096 of every network the board is
> on. Until setup is finished, whoever opens that page first becomes the administrator.
> Keep the board off any network you don't trust until you've done it.

> [!NOTE]
> Leave **Playback > Transcoding > Enable hardware decoding for** empty. The stock server
> can't use this board's decoders. If you tick a codec, the video is still decoded on the CPU,
> and nothing tells you so.

You can change anything else on that page.

## What the image sets up

| Setting | Value | Why |
| --- | --- | --- |
| FFmpeg path | `/opt/ffmpeg-rk/bin/ffmpeg` | It's the only FFmpeg here that can use the video hardware |
| Hardware acceleration | `rkmpp` | It's the type that uses the RK3588's encoder |
| Hardware encoding | On | |
| Hardware decoding | No codecs | See the note above |
| Tone mapping | Off | This FFmpeg is built without OpenCL |

Encoding to HEVC is off, as it is in any new Jellyfin server. The hardware supports it, so
turn it on if your players do.

These are starting values, in `/etc/jellyfin/encoding.xml`. After the first boot, change them
in the dashboard. To change them for your next image, edit
`features/jellyfin-rockchip/overlay-pre/etc/jellyfin/encoding.xml` in the config tree.

### The FFmpeg path

The dashboard shows the FFmpeg path but can't change it. Edit the file with the server
stopped:

```sh
sudo systemctl stop jellyfin
sudoedit /etc/jellyfin/encoding.xml       # the <EncoderAppPath> line
sudo systemctl start jellyfin
```

Don't set the path in `/etc/default/jellyfin-encoder`. A path there overrides this file.

If the path is wrong, Jellyfin doesn't start. `journalctl -u jellyfin` then says
`Failed to find valid ffmpeg`. The image doesn't include Jellyfin's own FFmpeg, so there's
nothing to fall back to. If you'd like to have it as a spare, add `jellyfin-ffmpeg8` to the
packages in a copy of the `jellyfin` feature.

## Adding your media

The recipes don't assume where your media is. To keep it on a second disk that survives
reflashing, add a [data volume](data-volumes.md) to your own copy of the recipe. Network
storage and USB disks work as they do on any Debian system.

## Checking that it works

Play something that has to be transcoded, such as a file with burned-in subtitles. Then look
at the last FFmpeg command that Jellyfin ran:

```sh
sudo grep -h "ffmpeg" /var/log/jellyfin/*.log | tail -1
```

It should contain `/opt/ffmpeg-rk/bin/ffmpeg`, and `h264_rkmpp` or `hevc_rkmpp`. If it also
contains `-hwaccel rkmpp`, a codec is ticked in the hardware decoding list.

You'll also see `mpp_platform: client N driver is not ready!` a few times. That's normal. The
library is looking for hardware drivers that a mainline kernel doesn't have, and it doesn't
need them to encode.

## Updating

**Jellyfin** updates with `apt upgrade`, from Jellyfin's own repository.

> [!CAUTION]
> Before you upgrade to a new major version, back up `/var/lib/jellyfin` and `/etc/jellyfin`.
> A major version can change the database so that you can't go back.

**FFmpeg** doesn't update with `apt`, because boot2deb builds it from source. FFmpeg reads
files that other people made, so keep it current. Update the recipe, and then
build and flash a new image:

```sh
boot2deb outdated turing-rk1/jellyfin-forky   # what's new upstream
boot2deb update   turing-rk1/jellyfin-forky
boot2deb build    turing-rk1/jellyfin-forky
```

`update` needs [a clone of the patches repository](reference/cli.md#the-patches-checkout).

To see which version of Jellyfin an image has, look in the `<recipe>.pkgs.lock` file beside
it. Each build installs the newest one.

## Hardware decode as well

The `jellyfin-v4l2request` feature adds hardware decoding. It builds the Jellyfin server from
source, with patches that let it use one kind of hardware to decode and another to encode:

```sh
boot2deb update turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode
boot2deb build  turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode --image-size 3G
```

It replaces the `jellyfin-rockchip` feature, so don't select both. These settings differ from
the [table above](#what-the-image-sets-up):

| Setting | Value |
| --- | --- |
| Hardware decoding type | `v4l2request` |
| Hardware encoding type | `rkmpp` |
| Hardware decoding | H.264, HEVC and VP9, in 8 and 10 bits |

The dashboard doesn't show the first two. They're in `/etc/jellyfin/encoding.xml`, and changing
the acceleration type in the dashboard doesn't affect them.

10-bit video still needs some CPU time, to unpack each frame that the decoder produces. One 4K
HEVC 10-bit stream transcodes to 1080p at 1.6 times real time, and uses a quarter of the CPU
that software decoding would. Two streams at once run just below real time.

`apt upgrade` doesn't update this server or its web client. To move to a newer Jellyfin, change
the `ref` values in `features/jellyfin-v4l2request.toml`, then run `update` and `build`. The
feature's `README.md` explains how the server is built.

## Why the recipes only encode in hardware

On a mainline kernel, the RK3588's encoder and decoders have different kinds of drivers.
Jellyfin's `rkmpp` type can use the encoder, but not the decoders. They need a different FFmpeg
option, `-hwaccel v4l2request`, and the stock server has no setting for it.

Jellyfin still offers the codecs, because FFmpeg lists `rkmpp` as a decoder that it was built
with. When Jellyfin asks for it, FFmpeg finds no driver and quietly decodes on the CPU.

The recipes scale video on the CPU too. The board has a chip for scaling, but moving each
decoded frame to it and back would take longer than scaling on the CPU.

## What has been tested

- **Encoding.** Both `h264_rkmpp` and `hevc_rkmpp` produced correct video on the board. A
  separate FFmpeg on another machine decoded every frame.
- **Decoding.** With `-hwaccel v4l2request`, decoding takes 53 times less CPU at 1080p, and 63
  to 143 times less at 4K. HEVC output is identical to software decoding, bit for bit.
- **Both, from Jellyfin.** On 2026-09-02, a patched server played files on the board and used
  the hardware for every transcode.

The recipes have moved to newer versions since, and neither is marked `validated`. The
[support matrix](reference/support-matrix.md) shows the status of each one.
