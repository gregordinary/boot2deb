# Introduction

boot2deb turns a laptop, SBC, tablet, or other device into a Debian device. It is a
Rust-native, typed, testable builder that resolves a build from layered TOML config: an
`arch ← soc ← boot-method ← device` hardware stack, plus an orthogonal kernel axis.

From that one committed lock it drives the whole pipeline:

- The kernel and u-boot.
- The media-accel userspace and ffmpeg.
- The Debian rootfs.
- A bootable disk image.

The image assembly is pure Rust: GPT partitioning, ext4 formatting, and `.xz` or `.gz`
compression with no C dependencies and no `sudo`. The Debian bootstrap, every compile,
and every `.deb` archiving run in rootless, in-process user-namespace roots. An
x86_64 host therefore builds an arm64 image without root and without `fakeroot` at all.

**Your host supplies no compiler and no packaging tool.** Both are packages of a
provisioned Debian root, resolved from the build's own mirror list and sha256-pinned in
that root's manifest. What compiled and archived an image is therefore stated by its
lock, rather than by whichever `gcc` and `dpkg` your distribution happens to ship.

What is left on the host is `git`, unprivileged user namespaces and seccomp. A build that
compiles also wants an unprivileged overlay, and one that assembles a
foreign-architecture image wants `qemu-user`. boot2deb does not need to run on a
Debian-family machine.

**Not every board needs every stage.** A build compiles a kernel only if the board needs
one of its own. It builds a bootloader only if boot2deb provides the board's firmware.

The Turing RK1 does both: a patched mainline kernel, and u-boot written into the disk's
raw gap. The ASUS C201 Chromebook does neither. Debian's own kernel runs it, and its
firmware lives in an SPI chip. What boot2deb produces for it is a *signed kernel* in
a ChromeOS partition. Its lock, correspondingly, pins nothing from git. The model states
what is true of each board rather than making them look alike.

## Where to start

- **[Getting started](getting-started.md)**: install the prerequisites and build
  your first image.
- **[Adapting a shipped recipe](tutorials/adapting-a-recipe.md)**: change the suite,
  the features, or the localization of an image that already builds.
- **[Moving a board to a newer kernel](tutorials/newer-kernel.md)**: measure whether a
  patch series survives a kernel you have not adopted, then adopt it.
- **[Authoring a recipe](tutorials/authoring-a-recipe.md)**: name a build point of your
  own, and say what it has been taken through.
- **[Turing RK1](boards/turing-rk1.md)**: the shipped RK3588 configuration, and how
  to flash it.
- **[ASUS Chromebook C201](boards/asus-c201.md)**: the shipped RK3288 Chromebook: a
  ChromeOS-firmware board, and a kernel that comes from Debian. Its two siblings, the
  [C100P](boards/asus-c100p.md) and the [Chromebit CS10](boards/asus-chromebit-cs10.md),
  are each a device file and nothing else.
- **[Config model](reference/config-model.md)**: how a build is described across its
  axes, and how the layers resolve.
- **[Glossary](reference/glossary.md)**: the terms boot2deb coins, each with its nearest
  standard term.
- **[CLI](reference/cli.md)**: the command reference.
- **[Overlays](reference/overlays.md)**: keep your own boards and retunings out-of-tree.
- **[Adding a board](contributing/adding-a-board.md)**: bring up a new device.
- **[Adding a patch](contributing/adding-a-patch.md)**: get a patch into a build.
