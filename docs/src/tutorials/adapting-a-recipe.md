# Adapting a shipped recipe

Every shipped recipe is a *point* on a set of axes, such as the device, kernel, suite,
features and layout. To change what a recipe builds, you name a different point. You can
often do that without writing a file, and the rest takes a few lines of TOML in a directory
of your own.

This tutorial goes through four levels of change, starting with the smallest. It assumes
you've already built a shipped recipe once, as in [Getting started](../getting-started.md).

| What you want to change | How | What it writes |
| --- | --- | --- |
| The image's layout or size, or where it's written (`--layout`, `--image-size`, `--out-dir`) | Flags on `build` | Nothing. The lock stays the same |
| Which features are in the image | `update <recipe> --feature ...`, then build the variant | A variant lock beside the recipe |
| An app or capability of your own | Your own `features/<name>.toml` | Your feature, which you can select straight away |
| Suite, kernel, u-boot series, board profile, locale, timezone, keymap | Your own recipe file | Your recipe and its lock |
| Who can log in: SSH keys, the sudo policy, the first-boot password | Your own recipe file, or a `base.toml` in your overlay for every image | Your recipe and its lock |
| A hardware fact about the board | A device file, which usually `extends` another | Your device and a recipe |

## Where your files go

Put anything you write in a directory of your own, and pass it with `--overlay`:

```sh
mkdir -p ~/my-boards/recipes/asus-c201
boot2deb --overlay ~/my-boards resolve asus-c201/forky
```

An overlay has the same directories as the shipped tree, such as `devices/`, `features/`
and `recipes/`. If both contain a file with the same name, the two are merged and your
values win. `update` writes the locks for your recipes there too. There's no fork to keep up
to date when the shipped tree changes. See [Overlays](../reference/overlays.md).

The rest of this page uses `--overlay ~/my-boards` whenever it writes a file. Leave it out
if you're adding the files to boot2deb itself.

## Level 1: change the image, not the build

`build` takes every pinned input from the lock. The image's layout and size aren't pinned,
so you can change them with flags:

```sh
# A bootloader-only image and a separate rootfs image, for installing to two disks.
boot2deb build turing-rk1/forky --layout split

# A bigger image file.
boot2deb build turing-rk1/forky --image-size 4G

# Keep the raw image beside the .xz, and write the output somewhere else.
boot2deb build turing-rk1/forky --keep-raw --out-dir /mnt/scratch
```

`--image-size` only sets the size of the file you flash. The rootfs grows to fill the disk on
first boot, whatever size you choose.

Output files are named after the device and the recipe together. For example,
`turing-rk1/forky` produces `turing-rk1-forky.img.xz`, `turing-rk1-forky-rootfs.tar` and
`turing-rk1-forky-idbloader.img`. Several recipes can share one `--out-dir` without mixing up
their files.

None of these flags changes the recipe. The lock, the pins and the support claim still
describe the recipe itself.

To run a single stage, use `--stage`. For example, `--stage image` puts the image together
again without compiling a kernel. See the [CLI reference](../reference/cli.md#build).

## Level 2: choose features

You can select features without writing a file. `update` pins your selection as a *variant*
of the recipe, and you build the variant by name:

```sh
boot2deb list-features
boot2deb update turing-rk1/forky --feature media-accel-rockchip --feature jellyfin
boot2deb build  turing-rk1/forky+media-accel-rockchip+jellyfin
```

If a recipe or feature has patches, `update` needs
[a clone of the patches repository](../reference/cli.md#the-patches-checkout).

A variant has its own lock, package manifest, work directory and image name, so it never
overwrites the recipe's files. Before you use one, note that:

- **Your selection replaces the recipe's `features` list.** Name every feature you want,
  including the ones the recipe already has.
- **Order matters.** Kernel config fragments and patch series apply in the order you select
  the features. `a+b` and `b+a` are two different builds with two different names.
- **A variant has no support claim.** The claim belongs to the recipe, and a different set of
  features is a different build. Variants don't appear in `list-recipes` or the support
  matrix.

For the full rules, see
[Feature selections](../reference/config-model.md#feature-selections).

### Write your own feature

A feature is only configuration. Put a `features/<name>.toml` in your overlay, and it shows
up in `list-features` straight away. You don't have to register it or change any code.

```toml
# ~/my-boards/features/navidrome.toml
description = "Navidrome music server"
packages    = ["navidrome"]

[[apt_sources]]
name       = "navidrome"
uri        = "https://apt.example.com/debian"
suite      = "trixie"
components = ["main"]
signed_by  = "navidrome.gpg"
```

This one installs from its own apt repository, so it also needs that repository's signing
key. Put two files in `blobs/keyrings/` in your overlay: the key as `navidrome.gpg`, and its
fingerprints as `navidrome.fingerprints`. `resolve` stops if the key is missing, and `doctor`
and `build` stop if its fingerprints don't match the list. The
[keyring README](https://github.com/gregordinary/boot2deb/blob/main/blobs/keyrings/README.md)
shows how to make both.

Then pin the variant and build it:

```sh
boot2deb --overlay ~/my-boards update turing-rk1/forky --feature navidrome
boot2deb --overlay ~/my-boards build  turing-rk1/forky+navidrome
```

Put the feature's config files in `features/<name>/overlay/`. They're copied in after every
package is installed, so they replace whatever the packages shipped. If a package's install
script has to see a file while it runs, put that file in `features/<name>/overlay-pre/`
instead. See [The three rootfs trees](../reference/overlays.md#the-three-rootfs-trees).

A feature can declare more than packages:

- **`[[apt_sources]]`** adds a repository for an app that isn't in Debian. It stays
  configured on the device, so `apt upgrade` picks up the vendor's new releases.
- **`requires_soc` and `requires_arch`** limit the feature to hardware it works on. Leave them
  out if it works anywhere.
- **`conflicts`** lists features that can't be selected with this one. You only need to
  declare it on one side.
- **`caveats`** says what the feature doesn't do. The text prints at the end of every build
  that selects the feature.

A feature can't add a new block to the recipe format, because that needs a code change. For
example, the `[[data_volumes]]` list only works with the `data-volume` feature, and the code
pairs the two.

## Level 3: author your own recipe

To change any axis other than the features, write a recipe of your own. Examples are the
suite, the kernel, the locale and the keymap. A recipe states only what's different from the
device's defaults, so it's usually short.

`resolve` can show you what to write. Try a choice with its flag, and it prints the recipe
for it:

```sh
boot2deb resolve asus-c201/forky --suite trixie --keymap de
```

This example builds the ASUS C201 on `trixie`, set up for Germany. Save it as
`~/my-boards/recipes/asus-c201/trixie-de.toml`:

```toml
device   = "asus-c201"
suite    = "trixie"
locale   = "de_DE.UTF-8"
timezone = "Europe/Berlin"
keymap   = "de"
```

That's the whole file. Everything else comes from `devices/asus-c201.toml` and the layers
under it, including the kernel, which is Debian's own `linux-image-armmp`. To see the full
result, resolve it:

```sh
boot2deb --overlay ~/my-boards resolve asus-c201/trixie-de
```

```
device       : asus-c201 — ASUS Chromebook C201 (RK3288, google,veyron-speedy)
arch / soc   : armv7 / rk3288 — Rockchip RK3288 (4x Cortex-A17, Mali-T764)
boot method  : depthcharge — ChromeOS depthcharge: a vboot-signed kernel FIT in a ChromeOS kernel partition
kernel       : debian-armmp (distro-package)
  package    : linux-image-armmp (version pinned in the package manifest)
suite        : trixie (debian)
...
locale       : de_DE.UTF-8 (generated: de_DE.UTF-8, en_US.UTF-8, en_GB.UTF-8, fr_FR.UTF-8, ...)
timezone     : Europe/Berlin
...
keymap       : de [pc105]
...
board profile: speedy
...
```

`resolve` also checks that the parts fit together: the image size, the fragments, the
features and the apt keyrings. If it succeeds, pin the recipe and build it:

```sh
boot2deb --overlay ~/my-boards update asus-c201/trixie-de
boot2deb --overlay ~/my-boards build  asus-c201/trixie-de
```

`update` writes `trixie-de.lock` beside your recipe.

This board installs Debian's kernel, so there's no kernel source to pin and `update` needs no
`--kernel-ref`. The build records the exact package versions in a manifest beside the image.
To pin them for later builds, add `--save-manifest` to `build`.

If your board compiles its kernel, add `--kernel-ref <tag>` to the first `update`. Later ones
keep the same tag unless you give a new one.

For what each locale setting does, and which layer sets it, see [Locale, timezone, and
keyboard](../localization.md).

## Level 4: change the board

If you need to change a hardware fact, write a device file instead of a recipe. Examples are
a different device tree or different memory. If your board is a shipped one with a single
difference, start from that one with `extends`:

```toml
# ~/my-boards/devices/my-rk1-variant.toml
extends     = "turing-rk1"
description = "Turing RK1 with different DRAM"
hostname    = "rk1-variant"

[rkbin]
tpl = "<the rkbin DDR file for your memory>"
```

Your device gets the other one's keys and its `overlay/` files, including its driver settings
and systemd units. To replace one of those files, put your own copy at the same path.

Most lists replace the inherited one, so include the entries you want to keep. Eight lists
add to it instead: `caveats`, `expect`, `features`, `nonfree_firmware_packages`, `packages`,
`exclude`, `groups` and `initramfs.modules`. See
[Variant boards](../reference/config-model.md#variant-boards).

Only write a device when the difference is in the hardware. If you only need packages, kernel
options or patches, write a feature instead, because you can combine a feature with others.

For a new board, a new SoC, or a device tree that isn't upstream, see
[Adding a board](../contributing/adding-a-board.md). It starts with `boot2deb new-device`,
which writes the first version of the files for you.

## Record what you tested

A recipe can contain a `[support]` claim, which says whether an image built from it has
booted. If you've booted yours and want to record that, see
[Authoring a recipe](authoring-a-recipe.md#the-support-claim).
