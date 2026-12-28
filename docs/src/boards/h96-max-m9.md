# H96 MAX M9

The H96 MAX M9 is an Android TV box with a Rockchip **RK3576**. The M9S is the same board.
It has eight CPU cores (4x Cortex-A72 + 4x Cortex-A53), a Mali-G52 MC3 GPU, LPDDR4X memory,
eMMC 5.1 storage, Gigabit Ethernet and HDMI. boot2deb builds a mainline Debian image for it,
with kernel `v7.4` and u-boot `v2026.10`.

It's cheap and easy to find, but a little awkward to install on. There's no SD card slot and
no reset button, and the serial port is inside the case. You flash it over USB from another
computer.

## Recipes

| Recipe | What it builds | Status |
| --- | --- | --- |
| `h96-max-m9/forky` | Whole-disk Debian forky image | experimental |
| `h96-max-m9/media-accel` | The same, with [hardware video decode and the RGA 2D engine](#hardware-video) | experimental |
| `h96-max-m9/util` | A u-boot for flashing and recovery, with Ethernet. No operating system | expected |

```sh
boot2deb build h96-max-m9/forky
```

The image is `build/h96-max-m9/forky/artifacts/h96-max-m9-forky.img.xz`. It includes the
bootloader, so you only have one file to write.

## Flash the eMMC

You need a USB-A to USB-A cable. Plug it into the box's **blue USB 3.0 port**, on the rear
panel beside HDMI. That's the only port that lets another computer see the box.

First, press the image. If you give it your Wi-Fi network, the box joins it on the first
boot. Put the Wi-Fi password in a file, here `wifi.txt`:

```sh
boot2deb press h96-max-m9/forky h96.img --hostname h96-01 \
    --wifi-ssid "your network" --wifi-psk-file wifi.txt
```

[Producing images](../press.md) covers the other options. Then use one of the two methods
below.

> [!CAUTION]
> Both methods replace everything on the eMMC, including Android.

### Flash with u-boot and dd

This method doesn't need Rockchip's tools to write the image. The box runs u-boot from RAM
and shows its eMMC to your computer as a USB disk:

1. Build the recovery u-boot:

   ```sh
   boot2deb build h96-max-m9/util
   ```

2. Put the box in [maskrom mode](#maskrom-mode).
3. Load the recovery u-boot into RAM:

   ```sh
   rkdeveloptool db build/h96-max-m9/util/artifacts/h96-max-m9-util-u-boot-rockchip-maskrom.bin
   ```

4. Type this at the u-boot prompt, on a TV with a USB keyboard or over serial:

   ```
   ums 0 mmc 0
   ```

5. Find the new disk on your computer, then write the image to it:

   ```sh
   lsblk
   sudo dd if=h96.img of=/dev/sdX bs=4M status=progress conv=fsync
   ```

> [!CAUTION]
> The eMMC looks like an ordinary internal disk in `lsblk`. Check the name and size before
> you run `dd`, because it overwrites the whole device.

[The maskrom loader](../reference/maskrom-loader.md) explains how the third step works.

### Flash with rkdeveloptool

`rkdeveloptool` can also write the image, but this route hasn't been tested on the box. Use
the first method unless you have a reason not to. The steps are:

1. Follow steps 1 to 3 of the first method, so the box runs the recovery u-boot.
2. Start the flashing mode at the u-boot prompt:

   ```
   rockusb 0 mmc 0
   ```

3. Write the image from your computer:

   ```sh
   rkdeveloptool wl 0 h96.img
   ```

Use the `.img` file that `press` made, not the `.img.xz`. If `db` fails, the box usually
isn't in maskrom mode, or the cable is in the wrong port.

> [!CAUTION]
> Don't use `rkdeveloptool` to back up the eMMC. Reads can be wrong after the first 32 MiB.
> Use `ums` from the first method, or `dd` on a running system.

### Maskrom mode

Maskrom is the chip's own USB download mode. It works even if nothing on the eMMC does. How
you get there depends on what the box runs now:

- **boot2deb's u-boot.** Unplug the power, hold the recessed button inside the AV jack with
  a toothpick, and plug the power in.
- **Any other firmware.** Open the case and short the two **eMMC test pads** while you
  connect power. They're the clock and ground pads on the solder side, next to the `EMMC`
  label. If the status LED glows *dim* instead of bright, it worked.

With the original firmware, the AV-jack button does different things on different boxes. Some
go to a loader mode, and others start Android recovery. The test pads work on all of them.

## First boot

Power the box on. The first boot creates new SSH host keys and grows the root filesystem to
fill the eMMC.

Log in as `debian`, over SSH or on a TV with a USB keyboard. The password is in the build's
[credentials file](../access.md#the-password), and you have to change it when you log in.
`sudo` asks for the new one. The hostname is `h96-max-m9`, unless you set another when you
pressed the image.

If you didn't set up Wi-Fi earlier, run `sudo nmtui` to join a network.

### Consoles

You don't need a serial cable. The image's u-boot shows its prompt on HDMI and takes input
from a USB keyboard in one of the black ports. You can also boot a rescue stick from there.

If you do want serial, the port is three unpopulated holes next to the AV jack, in the order
TX, GND, RX. It's 3.3 V and runs at **1500000 baud**, 8N1. If you use 115200, you'll see
garbage or nothing.

## Hardware support

These results come from one box, with 8 GB of memory and 128 GB of eMMC. Most of them were
measured on earlier kernels than `v7.4`. See [Status](#status) for what's been checked since.

| Hardware | State |
| --- | --- |
| Boot from eMMC to an HDMI login | works |
| Ethernet (GMAC0) | works |
| eMMC (HS400-ES) | works |
| HDMI video | works at 1080p60, 1440p60 and 4K30. [4K60 is untested](#4k60) |
| HDMI hotplug and EDID | works, including on a desktop |
| GPU (Mali-G52, panfrost) | works, with GL 3.1 and GLES 3.1 |
| Vulkan | [none](#vulkan) |
| HDMI audio | works |
| S/PDIF (optical) | works |
| Analog audio (3.5 mm) | works |
| Wi-Fi, 2.4 and 5 GHz | works on boxes with the AIC8800D80. See [Wi-Fi](#wi-fi) |
| Bluetooth | works, with LE and classic scanning and A2DP audio |
| USB 2.0 | works |
| USB 3.0 | works on the [blue port](#usb-3), at 5 Gbps |
| Bundled remote | works without setup |
| IR receiver | works. NEC codes arrive as input events |
| HDMI-CEC | the box can [control a TV](#hdmi-cec). Turned off until you enable it |
| Sleep (s2idle) | works |
| HEVC decode | works at 1080p and 4K, bit-exact against software |
| H.264 decode | works. The kernel works around a [hardware bug](#the-h264-decoder-bug) |
| 10-bit decode | [works](#10-bit-video) for HEVC Main 10 and H.264 High 10 |
| Video encode | none. There's no mainline driver |
| RGA 2D engine | works on both cores, with [DMA-BUF only](#the-rga-2d-engine) |
| NPU (`rocket`) | works, but there's [no software for it](#the-npu) yet |
| SD card | none. The slot isn't fitted |

### Wi-Fi

The driver is for the AIC8800D80 radio. Boxes made earlier have a Broadcom AP6275P instead,
which hasn't been tested with this image.

The AIC8800D80 has no driver in mainline Linux, so boot2deb builds one as a separate module
and installs it as a `.deb`. The device file asks for it with
`device_kmods = ["aic8800"]`. See
[Out-of-tree modules](../reference/config-model.md#out-of-tree-modules).

### Bluetooth audio

Headsets pair without any setup. To play sound to one, install this package along with your
desktop:

```sh
sudo apt install libspa-0.2-bluetooth
```

Desktops don't install it for you, because PipeWire only suggests it. Without it, a headset
connects but there's nothing to play sound to.

### USB 3

Only the blue port beside HDMI runs at USB 3 speed. It read 92 GB from a drive at 145 to
158 MB/s without a link error, and the drive was the limit.

If a USB 3 drive connects at 480 Mb/s there, it isn't pushed in far enough. The board sits a
little behind the case, so a plug can stop before its USB 3 contacts touch. USB 2 still works
normally, and nothing appears in the log. Push the plug in fully, or move the board closer to
the front panel.

The black ports can't run at USB 3 speed. They're behind an internal USB 2.0 hub, which the
remote's receiver also uses.

### 4K60

The kernel offers 4K50 and 4K60 to displays that support them. Nobody has tried either on
this box. 4K30 is the fastest mode measured. If 4K60 gives you a blank screen, or the
picture drops out, please report it.

Some displays only accept 4K60 as YUV420. The kernel can't send that, so they won't offer
4K60 at all.

### Analog audio

The 3.5 mm jack needs both a device tree setting and a kernel fix. It's wired to the third
output of the SoC's audio block (`sdo2`), which takes
`rockchip,sai-tx-route = <0 1 0>` in the device tree. The mainline driver only writes that
setting once, when it loads, and the value is then lost. Patch 103 in the `rk3576-fixes`
series makes the driver write it again.

### CPU idle

The kernel command line has `cpuidle.off=1`. Without it, a CPU core that goes into deep idle
can fail to wake up. `devices/h96-max-m9.toml` says when it can be removed.

## Hardware video

`h96-max-m9/media-accel` adds `ffmpeg-rk`, which decodes H.264 and HEVC on the video
hardware, and `librga2` for the 2D engine. The base image has neither:

```sh
boot2deb build h96-max-m9/media-accel
```

It speeds up decoding, not whole transcodes. There's no mainline encoder for this chip, so
encoding still runs on the CPU. Players from Debian, such as mpv, Kodi and VLC, can't use
the hardware either. They come with Debian's own FFmpeg, which is built without this kind of
decoding.

### Decode with ffmpeg-rk

Use both of these options:

```sh
ffmpeg-rk -hwaccel v4l2request -hwaccel_output_format drm_prime -i in.mkv -f null -
```

The second one matters as much as the first. It keeps each decoded frame in the hardware's
own memory. Without it, ffmpeg copies every frame back to ordinary memory, and at 1080p that
costs more than decoding on the CPU.

Whatever reads the frames next therefore has to accept DMA-BUF. A display plane, OpenGL and
librga all do. Most of ffmpeg's own filters don't, so they bring the copy back.

These figures are for 300-frame clips, measured on kernel `v7.2.3`:

| Stream | Software | Hardware |
| --- | --- | --- |
| 1080p H.264 | 199 fps, 6.2 cores | 242 fps, 0.23 cores |
| 4K H.264 | 76 fps, 6.4 cores | 84 fps, 0.19 cores |
| 1080p HEVC | 131 fps, 5.4 cores | 500 fps, 0.55 cores |
| 4K HEVC | 53 fps, 6.4 cores | 136 fps, 0.35 cores |
| 4K HEVC Main 10 | 34 fps, 6.5 cores | 134 fps, 0.40 cores |

The main gain is that the CPU is free for other work. On kernel `v7.4`, 4K HEVC decodes at
119 to 129 fps, depending on the clip.

Four 4K30 HEVC streams at once are about the limit. Together they need 120 fps. On `v7.4`
they reached 117 fps with one clip, and 128 fps with another and the CPU at full speed.

> [!NOTE]
> `ffmpeg-rk` can crash on an HEVC file whose settings change partway through, such as clips
> that were joined together. If that happens, add `-threads 1` before `-i`.

### The H.264 decoder bug

The decoder in this chip has a hardware bug. About one time in three, it powers up in a bad
state. Every H.264 video then decodes with visible damage until it powers down again.
boot2deb's kernel works around it by decoding a tiny built-in frame each time the decoder
powers up.

With the workaround, none of 400 power-ups were bad. Without it, 128 of 400 were. A further
200 with the workaround, switching between 1080p and 4K, were also clean. It works after
sleep too.

> [!CAUTION]
> If you use a different kernel on this box, don't rely on hardware H.264 decode. Software
> decoding is correct, and faster than real time at both 1080p and 4K.

If the workaround ever fails, the kernel log says `vdpu383 warm-up job timed out`, or
`... not ready`. Don't trust H.264 output from before the next power-up. HEVC isn't
affected. The [support matrix](../reference/support-matrix.md#caveats) has the measurements
in full.

### 10-bit video

HEVC Main 10 decodes in hardware at 1080p and 4K, and H.264 High 10 at 1080p. The results
are bit-exact against software. The decoder always writes 10-bit frames as `NV15`, a packed
format that few programs can read.

The cost depends on what you do with the frames:

- **Playing them** can be free. The display hardware reads `NV15` directly, so a player that
  hands it the decoder's own frames needs no conversion.
- **Filtering or transcoding them** uses the CPU. `ffmpeg-rk` can unpack `NV15` with
  `hwdownload,format=nv15,format=yuv420p10le`. Tone mapping needs this step first.

No other hardware on this chip can do the conversion. RGA reads `NV15` but can't write any
10-bit format. That takes an RGA3 core, and this chip only has RGA2. The VDPP block can't
read 10-bit pictures at all.

### The RGA 2D engine

The RGA engine scales images and converts their colors. You reach it from your own program,
through `librga2`. ffmpeg can't use it on this board, because its RGA filters depend on a
Rockchip driver that mainline doesn't have. ffmpeg therefore scales on the CPU.

> [!CAUTION]
> Import buffers with `importbuffer_fd`, never with `wrapbuffer_virtualaddr`. With virtual
> addresses, about a third of jobs fail. The job times out after a second, and the output is
> left untouched. The ones that work are about seven times slower.

> [!CAUTION]
> Wrap every CPU access to a dma-heap buffer in `DMA_BUF_IOCTL_SYNC`, because these buffers
> are cached. Use `START` with `WRITE` before you fill a source, and `END` after. Use `START`
> with `READ` before you check a result. Otherwise, RGA and the CPU see old data, and it
> looks like RGA got the answer wrong.

If a program crashes with a segfault as it starts using RGA, check that it can open
`/dev/rga` and `/dev/dma_heap/`. librga crashes instead of reporting the error. The image has
udev rules that allow access, so this only happens if those were removed.

### Vulkan

There's no Vulkan on this box, so ffmpeg's Vulkan filters and `libplacebo` don't work.
OpenGL ES isn't affected.

Mesa's driver, PanVk, turns this GPU down unless you set
`PAN_I_WANT_A_BROKEN_VULKAN_DRIVER`. If you do, every ffmpeg Vulkan filter tested gets the
colors wrong, on Mesa 26.1.6 and 26.2.2. `libplacebo` refuses it anyway, because it needs
Vulkan 1.2 and PanVk only offers 1.0 here.

Debian's `mesa-vulkan-drivers` package doesn't help. All it adds is `lvp`, which runs Vulkan
on the CPU. Scaling 300 frames of 1080p to 720p took 28.6 CPU-seconds that way, against 10.5
with ffmpeg's normal scaler.

## HDMI-CEC

CEC lets devices control each other over the HDMI cable. This box can wake your TV, switch
it to the right input, and put it in standby. All of that is turned off until you enable it:

| Service | What it does | When |
| --- | --- | --- |
| `cec-tv-on` | Wakes the TV and switches it to the box | At boot, and when the box wakes from sleep |
| `cec-tv-standby` | Puts the TV in standby | At shutdown and reboot |
| `cec-passthrough` | Passes the TV remote's keys to the box | All the time |

### Control the TV from the box

Enable the first two services:

```sh
sudo systemctl enable --now cec-tv-on.service
sudo systemctl enable cec-tv-standby.service
```

The first command wakes your TV right away, so you can see whether it works. Don't add
`--now` to the second one. It does its work when the box shuts down.

`cec-tv-on` also makes the TV follow the box to sleep. If you only enable `cec-tv-standby`,
the TV stays on when the box sleeps, and shows "No Signal".

### Control the box from the TV remote

Enable `cec-passthrough` as well as `cec-tv-on`. A TV only sends its remote's keys to the
device it thinks is active, and `cec-tv-on` is what tells it that:

```sh
sudo systemctl enable --now cec-tv-on.service cec-passthrough.service
```

> [!NOTE]
> Control from the box to the TV has been tested with a real TV. This direction hasn't been
> tested from end to end.

### CEC problems

To see what's connected, run:

```sh
cec-ctl -d /dev/cec0 -S
```

A TV with CEC shows up as `0.0.0.0: TV`, with its maker's ID. Two things in the output look
like faults but aren't:

- **A physical address of `1.0.0.0`** doesn't mean the TV supports CEC. The box reads it from
  the display's EDID, so you always see it. If messages end in
  `Tx, Not Acknowledged (4), Max Retries`, the display doesn't have CEC. Most computer
  monitors don't.
- **Some requests get no answer.** Many TVs leave out `GIVE_OSD_NAME`, `GIVE_CEC_VERSION` or
  `REPORT_FEATURES`. As long as messages are acknowledged, the box is working.

Your TV lists the box as `H96 MAX M9`. To change that, or to use another CEC adapter, set
`OSD_NAME` or `CEC_DEV` in the service's environment. CEC allows 14 characters in the name.
The standby message goes only to the TV, so it doesn't turn off a console or receiver on the
same cable.

## Sleep and the POWER key

The POWER key on the bundled remote puts the box to sleep, and the same key wakes it. The
TV stays on unless you've enabled [`cec-tv-on`](#hdmi-cec).

> [!CAUTION]
> If you shut the box down, you have to unplug it and plug it in again to start it. It has
> no power button, and the remote's receiver has no power while the box is off.

That's why the key doesn't shut the box down, which is what Debian normally does. To change
it to `poweroff` or `ignore`, see `/usr/lib/h96/power-profiles/README` on the box.

The image uses the suspend-to-idle state. The chip also has a deeper one, but the box never
wakes from it. `50-h96-s2idle.conf` makes sure that systemd and your desktop don't choose it.

The remote is the only thing that wakes the box, apart from some USB keyboards and mice. To
list the devices that can, run:

```sh
grep . /sys/bus/usb/devices/*/power/wakeup
```

The bundled remote isn't in that list. It wakes the box through a separate power-key wire.
The box has no real-time clock, so you can't set a wake-up time with `rtcwake`.

## The NPU

The chip's neural accelerator works in every image for this box, through mainline's `rocket`
driver. It shows up as `/dev/accel/accel0`. In tests, its results were bit-exact.

There's no software that uses it yet. Nothing in Debian does, and programs written for the
RK3588's NPU don't work, because the two are programmed differently.
The [rocket-userspace](https://github.com/gregordinary/rocket-userspace) project works on
the RK3588, and the RK3576 is its next target.

### NPU settings

You only need these details if you're working on the NPU itself:

- **Cores.** The image enables one of the two cores.
- **Clock.** It runs at 594 MHz. Left alone, it runs at 786 MHz, which falls under the
  800 MHz step in Rockchip's table. That step asks for 800 mV, and this board supplies
  750 mV. The 500 and 600 MHz steps ask for 725 mV, so 594 MHz is within what the board
  gives. It costs about 23% of the speed.
- **Device tree.** `rk3576-h96-max-m9-npu.dts` adds the NPU to the board's main file,
  `rk3576-h96-max-m9.dts`. The image boots the one with the NPU, and the kernel package has
  both.
- **Power.** The NPU's supply, `vdd_npu_s0`, belongs to its power domain as `domain-supply`.
  It's on while the NPU is in use, and off when idle. `rocket` doesn't ask for a supply
  itself. If you attach it to the NPU core instead, the kernel turns it off as unused about
  33 seconds into the boot.
- **Power domains.** Both cores' domains are on the one enabled core, because the memory
  they share is read through the second domain.

## Firmware

The two image recipes build their BL31 from Trusted Firmware-A's source, at `v2.16.0`. The
`util` recipe uses Rockchip's prebuilt BL31, which is the board's default. All three use
Rockchip's DDR init. See
[The BL31](../reference/config-model.md#the-bl31).

[RK3576 u-boot images](../reference/rk3576-uboot-images.md) compares the u-boot in the image
with the one in `util`.

## Status

Both images are `experimental` in the
[support matrix](../reference/support-matrix.md), and `util` is `expected`.

An `h96-max-m9/media-accel` image has booted on the box with these exact versions: kernel
`v7.4`, u-boot `v2026.10` and Trusted Firmware-A `v2.16.0`. These checks have been done:

- `boot2deb-selftest` passes, with 21 checks.
- All 12 test clips decode bit-exact. They're H.264 and HEVC, 8-bit and 10-bit, at 1080p and
  4K.
- The standard HEVC conformance suite scores 141 of 147.
- RGA works on both cores.

The rest of the hardware table hasn't been repeated on this kernel and firmware. That's why
the status is still `experimental`.
