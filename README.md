# boot2deb

> A build system for Debian device images, for your laptop, SBC, tablet, or TV box.

You describe a device in **layered TOML config**, and boot2deb builds a bootable Debian
image for it. It bootstraps the root filesystem and assembles the disk image. If the board
needs its own kernel or bootloader, it compiles those too.

A build is one choice on each axis: device × kernel × u-boot × suite × features × layout.
A *recipe* gives that combination a name, and its *lock* records the exact versions to
build from.

boot2deb is written in Rust, and it checks the whole config before a build starts. It
ships recipes for twelve boards. They build usable images, and they're also examples to copy
from when you add a board of your own.

## Status

boot2deb is under active development, and any commit can include breaking changes. Most
builds run on an x86_64 Pop!_OS laptop. A few run on a Turing RK1 that is itself running a
boot2deb image.

To see which recipes have booted on real hardware, ask the tool:

```sh
boot2deb support-matrix
```

Each recipe has a status, and the date it was last assessed:

- `validated`: an image with these exact versions booted on the hardware.
- `expected`: based on a validated recipe, but not booted itself. The difference isn't
  expected to matter.
- `experimental`: still being brought up.

A `validated` status only covers the versions that were tested, so updating a recipe means
testing it again. No board has had every peripheral tested. If something isn't listed,
that only means nobody has tested it. The same table is online as the
[support matrix](https://gregordinary.github.io/boot2deb/reference/support-matrix.html).

## AI disclosure

boot2deb was developed by AI, primarily Claude Code. Human involvement was mostly limited to
setting project goals and validating images on hardware. This is a side project to support a
hobby, and it comes with no guarantee of quality, accuracy, or update frequency.

## Rootless builds

Builds don't need `sudo` or loop devices, even when an x86_64 host builds an arm64 image.
Packages are compiled and Debian is bootstrapped inside a sandbox that uses unprivileged
user namespaces. Pure Rust code writes the partition table, the ext4 filesystem and the
`.xz` compression. To build for another architecture, you also need `qemu-user`.

## Reproducible builds

The lock pins source code by commit and firmware by hash. Each image also comes with a
record of what went into it, including the exact version of every Debian package. The record
also has the boot2deb commit that built the image and the sha256 of every output. A list of
every file in the image ships beside it.

`boot2deb reproduce` rebuilds an image and compares each output with that record. Packages
in a rolling suite change often, so you can also pin a build to a date on
`snapshot.debian.org`. See
[Reproducibility](https://gregordinary.github.io/boot2deb/reference/reproducibility.html).

## Shipped boards

The twelve boards are different from each other on purpose. If yours isn't here, start from the
one that's closest to it.

| Board | SoC / arch | What this example shows |
| --- | --- | --- |
| [Turing RK1](https://gregordinary.github.io/boot2deb/boards/turing-rk1.html) | RK3588 / arm64 | The full pipeline: a patched mainline kernel, u-boot written to the raw space before the first partition, and optional Rockchip media packages (MPP, RGA and ffmpeg-rk) |
| [NanoPi R6S · R6C](https://gregordinary.github.io/boot2deb/boards/nanopi-r6s.html) | RK3588S / arm64 | Reusing the RK1's SoC layer and kernel. The R6S adds a device file and one kconfig line, and the R6C `extends` the R6S. Trusted Firmware-A is built from source instead of using Rockchip's binary |
| [H96 MAX M9](https://gregordinary.github.io/boot2deb/boards/h96-max-m9.html) | RK3576 / arm64 | A TV box that mainline Linux doesn't support. The config includes its device tree, and its Wi-Fi driver is built as an out-of-tree module. One recipe builds only a recovery bootloader, which you load over USB |
| [ASUS Chromebook C201](https://gregordinary.github.io/boot2deb/boards/asus-c201.html) | RK3288 / armhf | A 32-bit Chromebook that boots through its own firmware, so there's no bootloader to build. Tested on a C201 with libreboot, but not yet with the original firmware. The default recipe uses Debian's kernel and compiles nothing. The kernel is signed and has two slots, so if an upgrade doesn't boot, the firmware goes back to the old one |
| [ASUS C100P](https://gregordinary.github.io/boot2deb/boards/asus-c100p.html) · [Chromebit CS10](https://gregordinary.github.io/boot2deb/boards/asus-chromebit-cs10.html) | RK3288 / armhf | Adding a board from a family that's already supported. Each one is a single device file, and everything else comes from the SoC layer |
| [RK3576 EVB1 v10](https://gregordinary.github.io/boot2deb/boards/rk3576-evb1-v10.html) | RK3576 / arm64 | Rockchip's reference board, whose device tree is already in mainline. It shares its SoC layer and kernel with the H96 |
| [Radxa ZERO 3E](https://gregordinary.github.io/boot2deb/boards/radxa-zero-3e.html) | RK3566 / arm64 | Adding a new SoC with config only: an SoC layer, an unpatched mainline kernel, and a device file |
| [EAIDK-310](https://gregordinary.github.io/boot2deb/boards/eaidk-310.html) | RK3328 / arm64 | A board that neither Linux nor u-boot supports by name. The config includes its device tree, and a patch adds its u-boot build, which sets up the memory itself |
| [Raspberry Pi 4 Model B](https://gregordinary.github.io/boot2deb/boards/raspberrypi-4b.html) | BCM2711 / arm64 | A board that Debian's own kernel runs, so nothing is compiled. One image boots from an SD card or a USB disk. A second recipe is for a board with a LoRa HAT, which a device-tree overlay describes |
| [Raspberry Pi Zero W](https://gregordinary.github.io/boot2deb/boards/raspberrypi-zero-w.html) | BCM2835 / armv6 | A different distribution and a different way to boot. It runs Raspbian, which is Debian rebuilt for ARMv6. The GPU firmware loads the kernel from a FAT partition |

### Hardware video

On the Turing RK1, video encoding and decoding both run in hardware. The `h264_rkmpp` and
`hevc_rkmpp` encoders produce correct streams on a boot2deb-built image. Decoding with
`-hwaccel v4l2request` uses 53x less CPU time than software decoding at 1080p, and up to
143x less at 4K.

The Jellyfin recipes encode in hardware and decode in software, because the stock Jellyfin
server can't use `v4l2request`. If you want both in hardware, the `jellyfin-v4l2request`
feature builds a patched server. See
[Accelerated Jellyfin](https://gregordinary.github.io/boot2deb/jellyfin.html).

On the RK3576, decoding runs in hardware, but mainline Linux has no driver for the encoder.
See
[H96 MAX M9](https://gregordinary.github.io/boot2deb/boards/h96-max-m9.html).

## Quick start

These steps build the base Turing RK1 image.

### Requirements

- An x86_64 or arm64 Linux host. Debian and Ubuntu are the main targets, and Fedora and
  Arch work too.
- Rust 1.91 or newer, from [rustup.rs](https://rustup.rs).
- A C compiler, which Cargo uses to link the `boot2deb` binary. On Debian or Ubuntu:

  ```sh
  sudo apt install build-essential
  ```

### Build an image

1. Clone the repository and install the tool:

   ```sh
   git clone https://github.com/gregordinary/boot2deb.git
   cd boot2deb
   cargo install --locked --path crates/cli    # puts `boot2deb` on your PATH
   ```

   `--locked` uses the dependency versions that CI tests. Run the commands below from this
   directory, because that's where boot2deb looks for its config. If you'd rather not
   install it, put `cargo run -p boot2deb-cli --` in place of `boot2deb`.

2. Check the host for missing tools:

   ```sh
   boot2deb doctor turing-rk1/forky
   ```

   For anything missing, `doctor` prints the install command for your distribution. Run
   those commands, then run `doctor` again until every check passes.

3. Build the image:

   ```sh
   boot2deb build turing-rk1/forky
   ```

   The first build takes tens of minutes, and later ones reuse what's cached. The last few
   lines show where the image is, under `build/turing-rk1/forky/artifacts/`. They also show
   which file has the first-boot password for the `debian` user. Each image gets its own.
   If you add your SSH key to the config first, you log in without it, and only `sudo` asks
   for it.

   For hardware video, build `turing-rk1/media-accel-forky` instead.

4. Flash the image. Each board does this differently. For the RK1, use the Turing Pi's
   `tpi` command or its web UI, as
   [Turing RK1](https://gregordinary.github.io/boot2deb/boards/turing-rk1.html) explains.

[Getting started](https://gregordinary.github.io/boot2deb/getting-started.html) covers the
same steps in more detail.

## Customizing an image

You can change most things without writing a new file. To see what's already there, run
`boot2deb list-recipes`.

### Adding features

To choose the features yourself, pass them to `update`, then build the result:

```sh
boot2deb update turing-rk1/forky --feature media-accel-rockchip --feature jellyfin
boot2deb build  turing-rk1/forky+media-accel-rockchip+jellyfin
```

`update` needs [a clone of the patches repository](https://gregordinary.github.io/boot2deb/reference/cli.html#the-patches-checkout)
beside this one.

Your list replaces any features the recipe already has. Each combination gets its own lock,
so the original recipe doesn't change.

### Keeping your changes separate

Put your own devices, kernels and recipes in an *overlay*, a directory outside this
repository, and pass it to any command with `--overlay <dir>`. If a file there has the same
name as a shipped one, the overlay's settings win. The locks for its recipes go there too,
so there's no fork to maintain.

An overlay is also the place for your SSH keys. Add them to its `base.toml`, and every
image you build will accept them. See
[The account, sudo, and SSH keys](https://gregordinary.github.io/boot2deb/access.html).

### Tutorials

Start with the first one, and stop when you have what you need:

- [Adapting a shipped recipe](https://gregordinary.github.io/boot2deb/tutorials/adapting-a-recipe.html):
  change the suite, the features or the language.
- [Moving a board to a newer kernel](https://gregordinary.github.io/boot2deb/tutorials/newer-kernel.html):
  test whether the patches still apply to a newer kernel, then switch to it.
- [Authoring a recipe](https://gregordinary.github.io/boot2deb/tutorials/authoring-a-recipe.html):
  write a recipe of your own, and record how far it's been tested.
- [Adding a board](https://gregordinary.github.io/boot2deb/contributing/adding-a-board.html):
  support new hardware, starting from `boot2deb new-device`.

## Configuration model

### Layer resolution

The hardware config is built up in layers, from the most general to the most specific:
`arches ← socs ← boot-methods ← devices`. The kernel, the u-boot patches, out-of-tree
modules (`kmods/`) and features are separate choices. See
[Config model](https://gregordinary.github.io/boot2deb/reference/config-model.html).

### Recipes and locks

`update` looks up the current upstream versions and writes them to a `.lock` file beside
the recipe. `build` takes its versions from that lock, so they only change when you run
`update` again.

### Kernel patches

Patches, and the kconfig that depends on a kernel version, belong to a kernel definition
instead of a board. Each patch series lists
the kernel versions it supports, and boot2deb checks that it applies. To try a series on
another version, use `verify-patches --kernel`. See
[Adding a patch](https://gregordinary.github.io/boot2deb/contributing/adding-a-patch.html).

## Documentation

The full documentation is a book at
**[gregordinary.github.io/boot2deb](https://gregordinary.github.io/boot2deb/)**. Its source
is in [`docs/`](docs/), and `mdbook serve docs` builds it locally. Good places to start:

| Section | Start here |
| --- | --- |
| Introduction | [What boot2deb is](https://gregordinary.github.io/boot2deb/introduction.html) |
| User guide | [Getting started](https://gregordinary.github.io/boot2deb/getting-started.html) |
| Tutorials | [Adapting a shipped recipe](https://gregordinary.github.io/boot2deb/tutorials/adapting-a-recipe.html) |
| Boards | [Turing RK1](https://gregordinary.github.io/boot2deb/boards/turing-rk1.html) |
| Reference | [Config model](https://gregordinary.github.io/boot2deb/reference/config-model.html) |
| Contributing | [Adding a board](https://gregordinary.github.io/boot2deb/contributing/adding-a-board.html) |

## Repository layout

```
crates/core     the config model, layer resolution, and the lock and patch-series
                formats (no side effects, unit-tested)
crates/cros-kpart
                the ChromeOS kernel partition: slot attributes and signed kernels (no
                side effects, no dependency on the other crates)
crates/engine   the work on the host: fetching, patching, compiling, the rootfs, the
                disk image, and the checks behind `doctor`
crates/cli      the boot2deb binary

arches/ socs/ boot-methods/ devices/            hardware config layers (TOML)
kernels/ kmods/ features/ distros/ loaders/     the other config layers (TOML)
recipes/                                        recipes and their locks
base/ blobs/ fragments/ debs/                   base files, apt keyrings, kconfig,
                                                prebuilt packages
docs/                                           the book
```

## License

boot2deb is licensed under the GNU General Public License v3.0 or later. See
[`LICENSE`](LICENSE). Third-party components, such as Rockchip's `rkbin` firmware and the
Debian archive keyring, keep their own licenses. They're listed in
[`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md).
