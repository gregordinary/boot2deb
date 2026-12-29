# Getting started

This page takes you from a clone of the repository to a built image. It uses the
`turing-rk1/forky` recipe as the example. Other boards build the same way, with their own
recipe name. The [glossary](reference/glossary.md) explains terms such as *recipe* and
*lock*.

> [!NOTE]
> This page is for a recipe that already ships with boot2deb. To change what one builds,
> read [Adapting a shipped recipe](tutorials/adapting-a-recipe.md) next. To support new
> hardware, see [Adding a board](contributing/adding-a-board.md).

## What you need

- **A Linux host, x86_64 or arm64.** Debian and Ubuntu are the main targets, and Fedora and
  Arch work too. On macOS, you can run the read-only commands but not a build.
- **Rust 1.91 or newer**, from [rustup](https://rustup.rs). The version your distribution
  packages can be too old.
- **A C compiler.** Cargo uses it to link the `boot2deb` binary, and nothing else needs it.
  On Debian or Ubuntu:

  ```sh
  sudo apt install build-essential
  ```

- **Disk space and time.** Allow a few GB and tens of minutes for the first build. Later
  ones reuse what's cached. A board that compiles nothing, such as the C201, is much
  quicker.

You only need root to install host packages and, on some hosts, to turn on user namespaces.
The build itself runs without it.

## Install boot2deb

Clone the repository and install the tool:

```sh
git clone https://github.com/gregordinary/boot2deb.git
cd boot2deb
cargo install --locked --path crates/cli    # puts `boot2deb` on your PATH
```

`--locked` uses the dependency versions that CI tests. Without it, Cargo picks the newest
compatible version of each one.

Run the commands on this page from the `boot2deb` directory, because that's where the tool
looks for its config. From anywhere else, add `--root <dir>`. If you're working on boot2deb
itself and don't want to install it, use `cargo run -p boot2deb-cli --` in place of
`boot2deb`.

## Check your host

Run `doctor` with the name of the recipe:

```sh
boot2deb doctor turing-rk1/forky
```

It checks for everything that recipe's build needs from the host. For anything missing, it
prints the fix, using your distribution's package names:

```
host arch : x86_64
...
target    : turing-rk1/forky (arch arm64)
toolchain : cross — the build root contains a toolchain emitting arm64
execution : emulated — needs qemu-user binfmt for arm64 maintainer scripts and sandbox compiles

  ok      git                          /usr/bin/git
  ok      seccomp filter               a launch's network filter installs
  MISSING aarch64 binfmt handler       run target maintainer scripts/compiles under qemu — not registered — install qemu-user-static and register binfmt (needs root, one-time)
  ...

error: 1 required host tool(s) missing — install them before building
```

Fix each `MISSING` line, then run `doctor` again until it ends with
`all required host tools present`. A line marked `absent` is optional.

### What doctor checks

The list depends on the recipe, so you only see what that build uses. For example,
`asus-c201/forky` compiles nothing and doesn't need `git`. If you run `boot2deb doctor`
without a recipe, it checks only what every build needs.

| Check | What it's for | When it's needed |
| --- | --- | --- |
| User namespaces, with a subuid and subgid range | Running the sandbox without root | Always |
| seccomp filter | Blocking network access from the sandbox. A container's default profile can forbid it | Always |
| `git` | Fetching sources and applying patches | The recipe compiles something |
| Unprivileged overlay | Adding each compile step's build dependencies | The recipe compiles something |
| `tar` | Unpacking the .NET SDK | The recipe builds a .NET app |
| A binfmt handler that runs `qemu-<arch>` | Running the image's own programs during the build | The recipe builds an image that your host can't run directly |
| `e2fsck` | A second check of the finished filesystem | Optional |
| `qemu-system-aarch64` or `qemu-system-arm` | Booting the image with [`boot2deb try`](reference/try.md) | Optional |

There's no compiler or Debian packaging tool in the list, because a build
[brings its own](#where-the-build-runs).

An arm64 host can usually run armhf programs directly, so it doesn't need `qemu` to build an
armhf image. A build that only makes a bootloader never needs it.

### User namespace problems

Some distributions turn unprivileged user namespaces off, or leave out part of what they
need. `doctor` tests them by creating some, and says which of these fixes applies.

**Ubuntu 24.04 and later** restrict them with AppArmor:

```sh
echo 'kernel.apparmor_restrict_unprivileged_userns=0' | sudo tee /etc/sysctl.d/60-userns.conf
sudo sysctl --system
```

**Debian**, if they've been turned off:

```sh
echo 'kernel.unprivileged_userns_clone=1' | sudo tee /etc/sysctl.d/60-userns.conf
sudo sysctl --system
```

**`newuidmap was not found on PATH`** means a package is missing. On Debian or Ubuntu:

```sh
sudo apt install uidmap
```

**No subuid or subgid range.** Most distributions give each user one. If yours didn't:

```sh
sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER
```

**The limit is too low.** Each sandbox uses two namespaces, one inside the other, so
`user.max_user_namespaces` must be at least 2. Set it the same way as the settings above.

### Overlay problems

Unprivileged overlays need Linux 5.11 or later. They also depend on the filesystem that
your work directory is on. ext4, xfs and btrfs all work, but tmpfs needs Linux 6.6.

`doctor` tests the directory that the build will use. If you plan to build with
`--work-dir`, pass the same path to `doctor`.

### Binfmt problems

The handler for `qemu-<arch>` must be registered, enabled, and have the `F` flag. Installing
`qemu-user-static` normally sets that up. On Debian and Ubuntu, `binfmt-support` or systemd
does the registering.

## Build the image

When every check passes, start the build:

```sh
boot2deb build turing-rk1/forky
```

For this recipe, that compiles the kernel and u-boot, bootstraps Debian, and assembles the
disk image. Other recipes do more or less. `turing-rk1/media-accel-forky` also compiles the
hardware video packages, and `asus-c201/forky` doesn't compile anything.

The build takes its source versions from the recipe's lock and never looks for newer ones.
If the recipe uses patches, the build fetches them too, at the commit in the lock. If
there's a `../patches` checkout beside the repository, it uses that instead. You only need
[that checkout](reference/cli.md#the-patches-checkout) to run `boot2deb update`.

Two options are useful when you build again:

- `--refresh-rootfs` bootstraps Debian from scratch. Normally, a build reuses the last root
  filesystem if its packages haven't changed.
- `--stage` runs one part of the build, such as `kernel` or `image`. The
  [CLI reference](reference/cli.md) lists them all.

### What you get

The files are in `build/turing-rk1/forky/artifacts/`:

| File | What it is |
| --- | --- |
| `turing-rk1-forky.img.xz` | The compressed image, ready to flash |
| `turing-rk1-forky.credentials.toml` | The first-boot password. Don't publish it with the image |
| `turing-rk1-forky.provenance.toml` | What went into the image: the source versions, the package archives, and who can log in. It contains no secrets |
| `turing-rk1-forky.plan` | The exact Debian packages, so that `boot2deb reproduce` can install the same ones again |
| `turing-rk1-forky.rootfs.uapi16` | Every file in the image, with its owner, mode and sha256. `boot2deb diff` and `boot2deb verify-image` use it |
| `turing-rk1-forky.artifacts.toml` | The files that belong to this build. `press`, `try` and `verify-image` read it, so they never pick up an older build's files |

The names include both the device and the recipe, so you can still tell images apart after
copying them somewhere else. [Reproducibility](reference/reproducibility.md) explains the
records in more detail.

The build ends by printing where the main files are:

```
compressed        : .../build/turing-rk1/forky/artifacts/turing-rk1-forky.img.xz
first-boot pw     : .../build/turing-rk1/forky/artifacts/turing-rk1-forky.credentials.toml (user debian, readable by you only; the password is expired — change it at first login)
cross-manifest    : .../build/turing-rk1/forky/artifacts/turing-rk1-forky.cross.pkgs
packaging-manifest: .../build/turing-rk1/forky/artifacts/turing-rk1-forky.packaging.pkgs
provenance        : .../build/turing-rk1/forky/artifacts/turing-rk1-forky.provenance.toml
```

### The first-boot password

Each image gets its own password, and the credentials file is the only place it's written
down. To read it:

```sh
cat build/turing-rk1/forky/artifacts/turing-rk1-forky.credentials.toml
```

You have to choose a new password the first time you log in, unless the image has your SSH
key.

To log in without the password, add your SSH key to the config before you build. `ssh
debian@<board>` then works on the first boot, and the password doesn't expire. `sudo` still
asks for it. See [The account, sudo, and SSH keys](access.md#authorizing-an-ssh-key).

## Flash the image

Each board does this differently. For the RK1, see [Turing RK1](boards/turing-rk1.md). The
other boards have their own pages in this book.

## Where the build runs

You don't need this section to build an image. It explains where the compilers come from,
and what's taking up space in the cache.

A build sets up as many as four Debian roots, one for each kind of work:

| Root | Architecture | What runs in it |
| --- | --- | --- |
| `cross-<arch>-<suite>-<digests>/` | Your host's | The kernel, u-boot, out-of-tree modules and the patched Jellyfin server, built with a cross toolchain (about 800 MB) |
| `build-<arch>-<suite>-<digests>/` | The image's | The hardware video packages, such as `ffmpeg-rk` and `librga2` |
| `package-<arch>-<suite>-<digests>/` | Your host's | `dpkg-deb`, which packs the u-boot and module `.deb`s (about 130 MB) |
| The root filesystem | The image's | The image's own packages |

The first three are in `cache/sandbox/`, and all your builds share them. The first and third
use your host's architecture because that's much faster than emulation. The hardware video
packages can't be built that way. Debian works out their dependencies from the libraries
installed beside them, so those have to be the image's own.

An Ubuntu image uses Ubuntu roots in the same way. A Raspbian image uses Debian for the two
roots with your host's architecture, because Raspbian only publishes `armhf`.

Next to the image, the build lists every package in each root, with its version and sha256.
You can therefore check exactly which compiler was used. To delete the roots that no recipe
uses any more, run `boot2deb clean --sandbox`.
