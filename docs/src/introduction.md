# Introduction

You describe a laptop, SBC, tablet or TV box in TOML, and boot2deb builds a bootable
Debian image for it. The hardware config comes in [layers](reference/glossary.md),
`arch ← soc ← boot-method ← device`, so boards that share a chip share its config. The
kernel is a separate choice.

You build from a *recipe*, and `boot2deb update` writes a *lock* beside it with the exact
versions to use. From that lock, a build can:

- Compile the kernel and u-boot.
- Compile the hardware video packages, including FFmpeg.
- Bootstrap the Debian root filesystem.
- Assemble a disk image that's ready to flash.

## Host requirements

Builds don't need `sudo`, even when an x86_64 host builds an arm64 image. Everything is
bootstrapped and compiled inside a sandbox that uses unprivileged user namespaces. Pure
Rust code writes the partition table, the ext4 filesystem, and the `.xz` or `.gz`
compression.

The compilers and packaging tools aren't your host's either. They come from a Debian root
that boot2deb sets up for the build, and each build records the exact version of every
package in it. That's why boot2deb also runs on distributions that aren't based on Debian.

The host only provides a few things, such as `git`, `tar` and user namespaces. To build an
image for another architecture, you also need `qemu-user`. `boot2deb doctor` checks for all
of them, and [Getting started](getting-started.md) has the full list.

## What gets built for each board

A build compiles a kernel only if the board needs its own, and a bootloader only if
boot2deb provides the board's firmware. Two boards show the difference:

- **Turing RK1.** boot2deb compiles a patched mainline kernel. It also compiles u-boot and
  writes it to the raw space before the first partition.
- **ASUS C201 Chromebook.** The default recipe compiles nothing. It installs Debian's own
  kernel, signs it, and puts it in a ChromeOS partition where the Chromebook's firmware
  looks for it.

## Where to start

Build something first:

- [Getting started](getting-started.md): set up your host and build your first image.
- [Turing RK1](boards/turing-rk1.md): flash that image to an RK1.
- [ASUS Chromebook C201](boards/asus-c201.md): build and flash a Chromebook instead. The
  [C100P](boards/asus-c100p.md) and [Chromebit CS10](boards/asus-chromebit-cs10.md) work
  almost the same way.

Then make it your own:

- [Adapting a shipped recipe](tutorials/adapting-a-recipe.md): change the suite, the
  features or the language.
- [Moving a board to a newer kernel](tutorials/newer-kernel.md): test whether the patches
  still apply to a newer kernel, then switch to it.
- [Authoring a recipe](tutorials/authoring-a-recipe.md): write a recipe of your own, and
  record how far it's been tested.
- [Overlays](reference/overlays.md): keep your boards and changes outside this repository.
- [Adding a board](contributing/adding-a-board.md): support a new device.
- [Adding a patch](contributing/adding-a-patch.md): get a patch into a build.

Look things up:

- [Config model](reference/config-model.md): how the layers and the other choices fit
  together.
- [CLI](reference/cli.md): every command.
- [Glossary](reference/glossary.md): what boot2deb's own terms mean.
