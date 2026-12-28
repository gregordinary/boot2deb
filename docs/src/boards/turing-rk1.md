# Turing RK1

The [Turing RK1](https://turingpi.com/product/turing-rk1/) is a compute module with a
Rockchip **RK3588**. It plugs into a Turing Pi 2 cluster board. boot2deb builds mainline
Debian and Ubuntu images for it, with kernel `v7.4` and u-boot `v2026.10`. The kernel has
drivers for the video hardware, the 2D engine and the NPU.

## Recipes

Start with `turing-rk1/forky` if you want a plain server. If you want hardware video, choose
a `media-accel` recipe, or a `jellyfin` one for a media server that's ready to use.

| Recipe | Suite | What it adds | Status |
| --- | --- | --- | --- |
| `turing-rk1/forky` | forky | nothing | expected |
| `turing-rk1/trixie` | trixie | nothing | expected |
| `turing-rk1/resolute` | resolute (Ubuntu 26.04) | nothing | expected |
| `turing-rk1/media-accel-forky` | forky | hardware video and Vulkan | expected |
| `turing-rk1/media-accel-trixie` | trixie | hardware video and Vulkan | expected |
| `turing-rk1/jellyfin-forky` | forky | hardware video and Jellyfin | expected |
| `turing-rk1/jellyfin-trixie` | trixie | hardware video and Jellyfin | experimental |
| `turing-rk1/util` | none | a u-boot for recovery, with no operating system | expected |

```sh
boot2deb build turing-rk1/forky
```

The image is `build/turing-rk1/forky/artifacts/turing-rk1-forky.img.xz`. It includes the
bootloader. The rest of this page uses `turing-rk1/forky`, so replace it with the recipe you
built.

### Recipe contents

- **All of them** have the same kernel and drivers. The plain images just don't have
  programs that use the video hardware. You can install those packages later.
- **`media-accel`** adds `ffmpeg-rk`, `librockchip-mpp1`, `librga2` and Mesa's
  [Vulkan](#vulkan) drivers.
- **`jellyfin`** adds the Jellyfin server, already set up to use `ffmpeg-rk`. It encodes in
  hardware and decodes on the CPU. [Accelerated Jellyfin](../jellyfin.md) covers it, and
  shows how to [decode in hardware too](../jellyfin.md#hardware-decode-as-well).
- **`resolute`** is a minimal Ubuntu server, without snapd or cloud-init. Netplan and
  systemd-networkd run the network, and chrony keeps the time. `sudo` is sudo-rs, and dracut
  builds the initramfs. There's no `media-accel` version, because those packages are built
  for Debian.

The FFmpeg in these images is safe to redistribute. See
[The FFmpeg a build ships is redistributable](../reference/config-model.md#the-ffmpeg-a-build-ships-is-redistributable)
for the nonfree option, which no hardware feature needs.

### Jellyfin with everything

Two longer selections combine Jellyfin with Vulkan and the [AVS decoders](#avs2-and-avs3).
They only differ in the Jellyfin server:

| Selection | Jellyfin server |
| --- | --- |
| `turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-rockchip+vulkan+avs-decode` | The standard one. Decodes on the CPU |
| `turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode` | Patched and built from source. Decodes in hardware |

Add `--image-size 3G` when you build either one, because a selection like this starts from
the board's default of 2G.

## Flash the eMMC

Press the image first. You can give each module its own hostname and add your SSH key:

```sh
boot2deb press turing-rk1/forky rk1-03.img \
    --hostname rk1-03 --ssh-key "$(cat ~/.ssh/id_ed25519.pub)"
```

Then write it through the Turing Pi's management controller, the BMC. Set `-n` to the node's
number, from 1 to 4:

```sh
tpi flash -n 2 -l -i rk1-03.img
```

> [!CAUTION]
> This replaces everything on that node's eMMC. Check the node number before you run it.

You can also upload the same file in the BMC's web page. Both need the `.img` that `press`
made, not the `.img.xz`. Turing Pi's
[flashing guide](https://docs.turingpi.com/docs/turing-rk1-flashing-os) has the current
details of both, and [Producing images](../press.md) covers the other options.

The BMC can only write the eMMC. To put the system on an M.2 disk, see
[Use an NVMe disk](#use-an-nvme-disk).

### USB and other disks

The image also boots from USB and NVMe disks. If you can connect the disk to your computer,
write it there:

```sh
lsblk
sudo dd if=rk1-03.img of=/dev/sdX bs=4M status=progress conv=fsync
```

> [!CAUTION]
> `dd` overwrites the whole device. Check the name in `lsblk` before you run it.

### Flash without storing the image on the BMC

`tpi flash` copies the whole image to the BMC before it writes. To stream it instead, make
the node's eMMC show up as a USB disk on the BMC:

```sh
tpi advanced msd --node 2
```

The node restarts. After about ten seconds, find the disk by its vendor name:

```sh
ssh root@<bmc> 'grep -l Rockchip /sys/block/*/device/vendor'
# /sys/block/sda/device/vendor   -> the node's eMMC is /dev/sda
```

Then stream the image to it. `-C` compresses it on the way:

```sh
ssh -C root@<bmc> 'dd of=/dev/sda bs=4M conv=fsync' < rk1-03.img
```

> [!CAUTION]
> Use the disk name that the `grep` command printed. `dd` overwrites the whole device.

You can speed this up with `conv=sparse,fsync`, which skips the empty parts of the image.
The skipped parts keep their old contents, though. If the eMMC had another system on it, an
old partition table or filesystem can still be found there. Leave `sparse` out if you want a
clean disk.

In the same mode, you can change files on a node without flashing it again, by mounting its
root filesystem on the BMC. That only works if the BMC's firmware supports ext4. To find
out, run:

```sh
ssh root@<bmc> 'grep -w ext4 /proc/filesystems && command -v mount'
```

## First boot

Power the node on. The first boot creates new SSH host keys and grows the root filesystem to
fill the disk, without a restart.

Log in as `debian`, or as `ubuntu` on `turing-rk1/resolute`. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
`sudo` asks for the new one. The hostname is `turing-rk1`, unless you set another when you
pressed the image.

To check that the hardware came up, run:

```sh
sudo boot2deb-selftest
```

### Serial console

To watch the node start, open its console from your computer:

```sh
tpi uart --node 2 get
```

Or connect from the BMC itself, at 115200 baud:

```sh
picocom /dev/ttyS2 -b 115200
```

On BMC firmware **2.1.0 and newer**, the number in `ttyS` is the node's number. On **2.0.5
and older** it isn't: node 1 is `ttyS2`, and node 2 is `ttyS1`. See Turing Pi's
[UART guide](https://docs.turingpi.com/docs/tpi-uart).

### Boot once from another disk

If a node has a system on both its eMMC and its NVMe disk, u-boot starts the first one in its
`boot_targets` list. To start the other one just once, open the console and power the node
on:

```sh
tpi power on --node 2
```

Press any key at `Hit any key to stop autoboot:`, then choose the disk:

```
=> printenv boot_targets
=> setenv boot_targets mmc0
=> boot
```

Use `mmc0` for the eMMC, `nvme0` for the NVMe disk, or `"mmc0 nvme0"` to try both in order.
The change is gone after the next restart, as long as you don't run `saveenv`.

## Use an NVMe disk

There are three ways to use an M.2 disk with the RK1. The first is the simplest, and often
the best:

| What you want | What to do |
| --- | --- |
| The system on the eMMC, your data on NVMe | [Keep data on the NVMe](#keep-data-on-the-nvme) |
| The system on NVMe, on a node that boots | [Install from the running node](#install-from-the-running-node) |
| The system on NVMe, on a node that doesn't boot | [Write the disk from u-boot](#write-the-disk-from-u-boot) |

### Keep data on the NVMe

Flash the whole system to the eMMC, as above, and use the NVMe disk only for data. When you
flash the node again, the new image finds the data by its label and leaves it alone. The
RK1's 29 GB eMMC has plenty of room for any of these images.

None of the recipes set this up for you, so add it to your own recipe. See
[Data volumes](../data-volumes.md).

### Install from the running node

Press an image that has a copy of itself inside, and flash that to the eMMC:

```sh
boot2deb press turing-rk1/forky rk1-03.img --embed-image \
    --hostname rk1-03 --ssh-key "$(cat ~/.ssh/id_ed25519.pub)"
tpi flash -n 2 -l -i rk1-03.img
```

Power the node on and let the first boot finish. Then log in and run:

```sh
sudo boot2deb-install-to /dev/nvme0n1
```

> [!CAUTION]
> This replaces everything on the NVMe disk.

The command checks the image and the disk, and asks you to type the disk's name before it
writes. It then reads the disk back to make sure the image is intact. If it's interrupted,
run it again. See [Installing to internal storage](../press.md#installing-to-internal-storage)
for the full list of checks.

Power off, and the node starts from the NVMe disk next time. The eMMC still has a working
copy of the system, which is useful if the NVMe disk ever needs replacing.

### Write the disk from u-boot

Use this if the node has no working system. The BMC can't see the NVMe disk, but the RK1's
own u-boot can. You need the serial console.

Build the recovery u-boot and flash it to the eMMC:

```sh
boot2deb build turing-rk1/util --stage uboot
tpi flash -n 2 -l -i build/turing-rk1/util/artifacts/turing-rk1-util-boot.img
```

Then open the console, power the node on, and press a key to stop the countdown. From here,
you can write the disk through the BMC or over the network.

**Through the BMC.** Put the node's USB in device mode, then show the disk to the BMC:

```
=> nvme scan
=> ums 0 nvme 0
```

Find the disk's name on the BMC, then stream the root filesystem image to it from your
computer:

```sh
xzcat turing-rk1-forky-rootfs.img.xz | ssh root@<bmc> 'dd of=/dev/sdX bs=4M'
```

**Over the network.** u-boot can't unpack `.xz` files, so build a gzip image and put it on a
TFTP server:

```sh
boot2deb build turing-rk1/forky --layout split --compress gz
```

```
=> dhcp
=> tftp ${loadaddr} turing-rk1-forky-rootfs.img.gz
=> gzwrite nvme 0 ${loadaddr} ${filesize}
```

TFTP doesn't check for errors, so compare the image's `md5sum` first if you don't trust the
network. An image of 4 GiB or more also needs `gzwrite`'s `outsize` argument. The recipes on
this page are all smaller.

> [!CAUTION]
> Both methods replace everything on the NVMe disk.

Afterwards, flash the normal u-boot to the eMMC, as the next section describes. It has `ums`
too, so you can reach the disks again without the recovery version.

### Separate images for u-boot and the system

The `split` layout makes one image for the eMMC and another for the NVMe or USB disk:

```sh
boot2deb build turing-rk1/forky --layout split
```

| File | Contents | Where it goes |
| --- | --- | --- |
| `turing-rk1-forky-boot.img` | u-boot only | the eMMC |
| `turing-rk1-forky-rootfs.img` | the partition table and root filesystem | the NVMe or USB disk |

To press both, give each one a name. Settings such as the hostname go into the second:

```sh
boot2deb press turing-rk1/forky --layout split \
    --boot-out emmc.img --rootfs-out nvme.img --hostname rk1-03
```

If you only need the u-boot image, build just that part:

```sh
boot2deb build turing-rk1/forky --stage uboot
```

It writes the same `turing-rk1-forky-boot.img`, which is 16 MiB, along with the two files
inside it: `turing-rk1-forky-idbloader.img` and `turing-rk1-forky-u-boot.itb`.

## Hardware video

The `media-accel` and `jellyfin` images have an FFmpeg that uses the RK3588's video
hardware. It's called **`ffmpeg-rk`**, with `ffprobe-rk` beside it, and it's installed in
`/opt/ffmpeg-rk`. The names are different so that Debian's own `ffmpeg` can be installed at
the same time.

This transcodes a video to 720p without the frames ever leaving the hardware:

```sh
ffmpeg-rk -init_hw_device rkmpp=rk -filter_hw_device rk \
          -hwaccel v4l2request -hwaccel_output_format drm_prime -i in.mkv \
          -vf "scale_rkrga=w=1280:h=720:format=nv12" \
          -c:v hevc_rkmpp out.mp4
```

Each part does one job:

- **`-hwaccel v4l2request`** decodes in hardware. FFmpeg also lists `*_rkmpp` *decoders*,
  but those never work on a mainline kernel.
- **`scale_rkrga`** scales on the 2D engine. The other RGA filters are `vpp_rkrga` and
  `overlay_rkrga`.
- **`-init_hw_device rkmpp=rk -filter_hw_device rk`** gives those filters a device to use.
  Without it, they fail with `No RKMPP hardware context provided`.
- **`hevc_rkmpp`** encodes in hardware. For H.264, use `h264_rkmpp`.

### Decoding

| Codec | Block and device | 8-bit | 10-bit | Limits |
| --- | --- | --- | --- | --- |
| HEVC | `rkvdec` VDPU381, `/dev/video0` | `NV12` | `NV15` | 4:2:0 only |
| H.264 | `rkvdec` VDPU381, `/dev/video0` | `NV12`, `NV16` | `NV15`, `NV20` | 4:2:0 and 4:2:2 |
| VP9 | `rkvdec` VDPU381, `/dev/video0` | `NV12` | `NV15` | profiles 0 and 2. The hardware can't do 1 and 3 |
| AV1 | Hantro VPU981, `/dev/video3` | `NV12` | `NV15` | up to 8192x4352 |
| VP8 | Hantro VDPU2, `/dev/video1` | `NV12` | none | up to 3840x2160 |
| MPEG-2 | Hantro VDPU2, `/dev/video1` | `NV12` | none | up to 1080p. See [Accuracy](#accuracy) |

H.264, HEVC and VP9 decode at 7680x4320 too, bit-exact in both 8-bit and 10-bit. Six 8K
streams have run at once.

`rkvdec` has two cores behind one device. Together they decode about 18 streams of 1080p
H.264 in real time. The Hantro decoder also supports H.264, but it manages about 3, so
`ffmpeg-rk` only uses it for a stream that `rkvdec` turns down.

### Encoding

| Codec | Block | Depth | Encoder name |
| --- | --- | --- | --- |
| H.264 | VEPU580 | 8-bit | `h264_rkmpp` |
| HEVC | VEPU580 | 8-bit | `hevc_rkmpp` |
| JPEG | VEPU121 | 8-bit | `mjpeg_v4l2m2m` |

Those are all the encoders this chip has. It can't encode VP8, VP9 or AV1. It can't encode
10-bit video either, even with Rockchip's own software, so HDR has to be
[converted to SDR](#hdr-to-sdr) first.

### Filters

RGA scales, converts colors and blends, using three cores. It's the only filter hardware
that can read the decoder's 10-bit frames directly. For example, `overlay_rkrga` can burn
subtitles into 10-bit video at 63.7 fps in 1080p, and at 19.1 fps in 4K.

For 8-bit video, `scale_vulkan` is faster. See [Vulkan](#vulkan).

There's no hardware deinterlacer in this kernel. Use `bwdif`, which runs on the CPU:

| Source | Filter | CPU per real-time stream |
| --- | --- | --- |
| 1080i, 60 frames per second out | `bwdif` | about 1.1 cores |
| 1080i, 30 frames per second out | `bwdif=mode=send_frame` | 0.66 cores |
| 576i, 50 frames per second out | `bwdif` | about 0.2 cores |

Don't use `bwdif_vulkan`. It costs the same CPU and runs at about a seventh of the speed.

### 10-bit video

The decoders write 10-bit frames as `NV15`, a packed format that few programs can read. You
have two ways to use it:

- **RGA** converts it in hardware, which costs the least.
- **`hwdownload,format=nv15,format=yuv420p10le`** copies the frame to ordinary memory and
  unpacks it on the CPU. You need both `format` steps, because the first copy can only
  produce `NV15`.

Vulkan can't read `NV15`. If you upload 10-bit frames to a Vulkan filter, use `yuv420p10le`.
With `p010le`, you get a black picture and no error.

### HDR to SDR

Scale on RGA first, then tone map with `libplacebo`. This needs [Vulkan](#vulkan), so it
works on the `media-accel` images:

```sh
ffmpeg-rk -init_hw_device rkmpp=rk -filter_hw_device rk \
          -hwaccel v4l2request -hwaccel_output_format drm_prime -i hdr.mkv \
          -vf "scale_rkrga=w=1280:h=720,hwdownload,format=nv15,format=yuv420p10le,\
libplacebo=tonemapping=bt.2390:format=nv12:w=1280:h=720" \
          -c:v hevc_rkmpp out.mp4
```

The order matters. Unpacking runs on the CPU, so it's much cheaper on a frame that's already
been scaled down. Don't add `hwupload` either. ffmpeg only takes one filter device, and RGA
needs it. `libplacebo` finds the GPU by itself.

A 1080p HDR10 clip of 900 frames, converted to 720p SDR, measured as follows:

| Method | CPU-seconds | Speed |
| --- | ---: | ---: |
| The command above | 18.8 | 26.5 fps |
| The same, but unpacking at 1080p with `hwupload` | 32.8 | 21.9 fps |
| Software decode, then `libplacebo` | 50.4 | 24.6 fps |
| Hardware decode and scale, without tone mapping | 1.8 | 335.2 fps |

The first and third methods give identical pictures. From 4K to 1080p, a 300-frame clip
takes 12.5 CPU-seconds at 12.1 fps, against 56.9 at 9.9 fps in software. Neither is fast
enough to watch live. Almost all the time goes on tone mapping, not decoding.

### JPEG

```sh
ffmpeg-rk -i input.mkv -frames:v 1 -c:v mjpeg_v4l2m2m -quality 80 -update 1 out.jpg
```

Set the quality from 5 to 100 with `-quality` or `-q:v`, where higher is better. That's the
**opposite** of ffmpeg's own `mjpeg` encoder. The default is 50, which makes a 1080p frame
about 116 KB, at 40.6 dB.

Use it to save CPU, not time. For 300 frames of 1080p, it takes 4.9 CPU-seconds, against 8.1
for a single software thread. Software can use all eight cores, though, so this
encoder takes about 2.4x as long to finish a batch. At the same quality, its files are also
7-30% larger than software's.

It takes `yuv420p`, `nv12`, `yuyv422` or `uyvy422` frames from ordinary memory, not
`drm_prime`. Widths are rounded up to a multiple of 4, so 854 becomes 856. Jellyfin's
trickplay can't use this encoder, because Jellyfin only knows a fixed list of names. It uses
software instead.

The kernel logs `missing multi-core support, ignoring this instance` three times at boot.
That's normal. The chip has four of these encoders, and the driver only uses one.

> [!CAUTION]
> Keep the width and height at 8176 or less. With a larger frame, ffmpeg finishes without an
> error, but the picture is garbage. The only sign is a message such as
> `encoder coded size is 8176x..., not 8192x...`. Treat it as an error if the first size is
> smaller than you asked for.

### AVS2 and AVS3

These two codecs always decode on the CPU, and only if you add the `avs-decode` feature:

```sh
boot2deb build turing-rk1/forky+media-accel-rockchip+avs-decode
```

Without it, ffmpeg opens the file and then reports that there's no decoder. The `avs` and
`cavs` decoders it lists are for other formats.

| Stream | Speed | CPU at real time |
| --- | --- | --- |
| AVS2, 1080p | 49.2 fps | 2.9 cores |
| AVS2, 2160p | 15.6 fps | 10.4 cores, so it doesn't play |
| AVS3, 1080p | 113.3 fps | 1.3 cores |

Both decode bit-exact. Nothing in the image can encode either one.

### Accuracy

These scores are from the standard conformance suites, run on the board and compared with
software decoding:

| Suite | Score | What fails |
| --- | --- | --- |
| HEVC (JCT-VC-HEVC_V1) | 146/147 | One stream with different luma and chroma depths, which software fails too. Through ffmpeg, both hardware and software score 141 |
| H.264 (JVT-AVC_V1) | 129/135 | Flexible macroblock ordering, SP slices, and one stream with a left and top crop |
| H.264 (JVT-FR-EXT) | 65/69 | Monochrome, and interlaced (MBAFF) 4:2:2 |
| VP9 (VP9-TEST-VECTORS) | 224/305 | Frames under 64x64, size changes mid-stream, and unsupported chroma formats. Leaves out 36 streams that software fails too, for a raw score of 188 |
| VP8 (VP8-TEST-VECTORS) | 59/61 | The same two that software fails |
| MPEG-2 (MPEG2_VIDEO-MAIN) | 20/43 | See below |

MPEG-2 is rarely bit-exact. A pass here means that every sample is within 2 of software's
value. Most of the failures go slightly over that, which the standard allows. Six are a real
bug, in interlaced video stored as separate fields with the bottom field first. MPEG-1 video
always decodes in software.

### Vulkan

The `media-accel` images include Mesa's Vulkan driver for the GPU. `scale_vulkan` is the
fastest scaler on this board. Compared with ffmpeg's CPU scaler, it runs at 2.8x the speed
and is 18x as efficient, and the results match to 53.8 dB.

It adds about 305 MiB to the image. Two thirds of that is LLVM, which comes with Mesa's
software renderer.

The `jellyfin` images leave Vulkan out, because Jellyfin can't use those filters. If you want
it for the command line, build one of the [longer selections](#jellyfin-with-everything).

### Hardware without a driver

The RK3588 has a few more video blocks, but this kernel can't use them:

- **AVS2, MPEG-4 ASP and H.263 decoding.** Linux has no interface for these codecs yet, so a
  driver by itself wouldn't be enough. Only Rockchip's own software can use them.
- **A JPEG decoder.** A mainline driver has been posted but not merged.
- **A deinterlacer (IEP).** There's no mainline driver. `bwdif` on the CPU does the job.

## The RGA driver

You don't need this section to use the RGA filters. It explains which of two drivers the
kernel uses for the 2D engine, and how to switch.

These images use Rockchip's driver, built from outside the kernel tree. Mainline has had its
own driver for the RK3588's RGA3 cores since 7.2, but it doesn't suit ffmpeg yet:

| | Rockchip's driver | Mainline's driver |
| --- | --- | --- |
| Kernel option | `ROCKCHIP_MULTI_RGA` | `VIDEO_ROCKCHIP_RGA` |
| Interface | `/dev/rga`, which `librga` and the ffmpeg filters use | V4L2, which no ffmpeg filter uses |
| Cores | all three | one |
| 10-bit video | yes | not yet |

If you'd rather have a kernel without that driver, and can do without the ffmpeg filters,
switch to mainline's:

1. Unset `CONFIG_ROCKCHIP_MULTI_RGA` and set `CONFIG_VIDEO_ROCKCHIP_RGA` in an overlay
   fragment.
2. Remove `media-accel/kernel/072` from the patch series, so that the device tree matches
   mainline's driver.

## Firmware

The bootloader uses Rockchip's prebuilt BL31 and DDR init. You can build the BL31 from
Trusted Firmware-A's source instead, by setting `bl31 = "tfa"` in your own recipe. The DDR
init is Rockchip's either way. See
[The BL31 is its own axis](../reference/config-model.md#the-bl31-is-its-own-axis).

u-boot has one fix for the RK3588 itself. It sets the clock called SPLL, which drives the
connection between the memory and the rest of the chip. Without the fix, u-boot `v2026.10`
only sets it when it boots from microSD. The RK1 boots from eMMC, so that connection would
run slower than Linux reports. With the fix, the NPU reads memory in about half the time.
The fix is in u-boot from v2027.01.

## Status

Every recipe here is `expected` except `turing-rk1/jellyfin-trixie`, which is
`experimental`. The images build, but none has booted on the board with kernel `v7.4` yet.
The measurements on this page are from earlier kernels. The
[support matrix](../reference/support-matrix.md) lists the exact versions of each recipe,
and [its caveats](../reference/support-matrix.md#caveats) list the known limits.
