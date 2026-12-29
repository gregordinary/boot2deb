# Authoring a recipe

A recipe gives a name to something you can build. It says which device to use, and anything you
want to be different from that device's defaults. Everything else, such as the hardware
facts, the kernel and the boot chain, comes from the layers under it.

This page is about the recipe file. To support a new board, see
[Adding a board](../contributing/adding-a-board.md). To change what a shipped recipe builds,
start with [Adapting a shipped recipe](adapting-a-recipe.md).

## When to write one

Two kinds of change don't need a recipe:

- **Different features.** `update <recipe> --feature a --feature b` pins them as a variant
  with its own lock, and `build <recipe>+a+b` builds it.
- **A different image size or layout.** Use `--image-size` or `--layout` on `build`.

Write a recipe for a build that deserves a name. That might be one you've booted, one you
plan to support, or one you want to give to someone else.

## The recipe file

Save the file as `recipes/<device>/<leaf>.toml`, so that all of a board's recipes are in one
folder. To build it, use that path without `recipes/` and the extension. For example,
`recipes/turing-rk1/media-accel-forky.toml` builds as `turing-rk1/media-accel-forky`.

Only `device` is required. State an axis only if you want something other than the board's
default. The recipe then shows what is special about it, and follows the default if that changes
later. If you're adding a recipe to boot2deb itself, a test checks this. These are the axes most recipes use:

```toml
device       = "<device>"        # required
kernel       = "<kernel-id>"     # default: the device's default_kernel
uboot_series = "<series>"        # default: the device's default_uboot_series
suite        = "forky"           # default: the device's default_suite, or base.toml's
features     = []                # default: no features
layout       = "combined"        # default: the device's default_layout, or base.toml's
image_size   = "2G"              # default: the device's image_size, or base.toml's
```

These set the language, the clock and who can log in:

```toml
locale           = "de_DE.UTF-8"      # default: the base locale
locales_generate = ["de_DE.UTF-8"]    # replaces the base list
timezone         = "Europe/Berlin"    # default: the base timezone
ntp_servers      = ["ntp.example.com"] # replaces the base list
keymap           = "de"               # default: the device's keymap
sudo             = "password"         # "password" or "nopasswd"
first_boot_password_length = 12       # 8 to 64
ssh_authorized_keys = []              # replaces the base list; with a key, the password does not expire
groups           = ["video", "render"] # replaces the groups the layers add
```

A few boards and images need one of these as well:

| Key | What it sets |
| --- | --- |
| `bl31` | The Arm firmware to use on a Rockchip board: `rkbin` or `tfa` |
| `loader` | What u-boot starts: `extlinux` or `efi` |
| `board` | The board profile on a Chromebook |
| `initramfs_generator` | The tool that builds the initramfs |
| `first_boot_password`, `first_boot_password_hash` and `first_boot_password_expire` | [A password you supply](../access.md#supplying-your-own-password) in place of a generated one, and whether it has to be changed at first login |
| `[[data_volumes]]` | [Extra disks](../data-volumes.md) to mount, with the `data-volume` feature |
| `selftest_on_boot` | Whether the [self-test](../reference/self-test.md) runs at boot |

> [!CAUTION]
> Anyone who can read a recipe can read the password hash in it. Keep
> `first_boot_password_hash` in a private overlay, never in a recipe you publish.

A real recipe is much shorter than these lists. `recipes/turing-rk1/forky.toml` states six
axes, and the German C201 recipe in
[Adapting a shipped recipe](adapting-a-recipe.md#level-3-author-your-own-recipe) states five.

A recipe can only choose from what its board supports. `kernel` must be in the device's
`supported_kernels`, for example, and `suite` in its `supported_suites`. To see the kernels
and features there are, run `list-kernels` and `list-features`.

### Recipes that build only a bootloader

`deliverable = "uboot"` builds a bootloader and no disk image. For
example, this recipe makes a recovery tool that works on any RK3576 board:

```toml
device       = "rk3576-generic"
deliverable  = "uboot"
uboot_series = "rk3576-util"
```

Leave out the suite, kernel, layout and image size, because this kind of recipe doesn't use
them. See
[The bootloader](../reference/config-model.md#the-bootloader)
and [RK3576 u-boot images](../reference/rk3576-uboot-images.md).

## Naming the recipe

The folder already gives the device, so name the file after what makes this recipe different.
The shipped recipes use four kinds of name:

| Name | Used for | Example |
| --- | --- | --- |
| The suite | A plain image on that release | `turing-rk1/forky`, `asus-c201/trixie` |
| A capability, with the suite if the board ships more than one | What the image can do | `turing-rk1/media-accel-forky`, `h96-max-m9/media-accel` |
| The bootloader's purpose | A `deliverable = "uboot"` recipe | `rk3576-generic/loader`, `h96-max-m9/util` |
| The product | An image built around one application | `turing-rk1/jellyfin-forky` |

Don't put a version number in the name if the lock already pins it, because the name is wrong
after the next update. It's fine to name a *kind* of kernel when a board supports more than
one. For example, `asus-c201/mainline-forky` compiles a mainline kernel, and
`asus-c201/forky` installs Debian's.

## The support claim

A lock can't record whether anyone has booted the image. The recipe says that in its
`[support]` block:

```toml
[support]
status = "validated"     # validated | expected | experimental
date   = "2026-07-16"
commit = "7d1c6f5ec599"  # validated only: the commit the booted image was built from
```

| Status | What it says |
| --- | --- |
| `validated` | An image built from this recipe booted on the hardware. |
| `expected` | It should work, because it's close to a validated recipe. It hasn't been built, or it's been built and not booted. |
| `experimental` | Work on it is still going on, and it might not build. |

A claim is narrower than "this board works":

- **It covers one recipe, not the whole device.** Another recipe for the same board can use a
  kernel, suite or feature that nobody has tried.
- **It covers one set of pins.** The [support matrix](../reference/support-matrix.md) lists
  each claim's date beside the exact pins in the lock. If you move the pins under a
  `validated` claim, `update` warns you. To claim it again, boot an image built from the new
  pins. Don't just change the date.
- **It covers one version of the config.** `commit` is the `config_commit` in the booted
  image's provenance manifest. If you later edit a file the build reads, the claim is out of
  date. `boot2deb affected --claims` lists every claim that this has
  happened to.

If a recipe has no `[support]` block, it makes no claim. That's fine for a recipe of your own,
and `support-matrix` lists those separately. Every recipe that boot2deb ships needs one, and a
test checks for it.

## Bring the recipe up

The steps are the same for a recipe in your overlay and one in boot2deb itself. The first
five catch most mistakes before anything compiles:

```sh
# 1. Check that the parts fit together: image size, fragments, features and keyrings.
boot2deb resolve <recipe>

# 2. Check that your host can build it. For anything missing, this prints the fix.
boot2deb doctor <recipe>

# 3. Look up the upstream versions and write them to the lock. A recipe that compiles
#    its kernel needs --kernel-ref the first time.
boot2deb update <recipe> --kernel-ref <tag>

# 4. Check that the patches apply.
boot2deb verify-patches <recipe>

# 5. Check that the kernel config generates.
boot2deb verify-config <recipe>

# 6. Build.
boot2deb build <recipe>
```

If the recipe has patches, step 3 needs
[a clone of the patches repository](../reference/cli.md#the-patches-checkout). If it installs
Debian's kernel, skip steps 4 and 5.

`update` writes `<leaf>.lock` beside the recipe. **Commit the lock.** `build` takes its pins
from that file and doesn't look anything up, so anyone with the lock builds from the same
sources.

A new board uses the same six steps, after you've
[written its device file](../contributing/adding-a-board.md#bring-it-up).

## Contribute the recipe

To add a recipe to boot2deb itself, do these as well:

1. **Add a `[support]` claim.** A test fails without one.
2. **Regenerate the support matrix.** It's built from the recipes and their locks, and a test
   compares it:

   ```sh
   boot2deb support-matrix --markdown > docs/src/reference/support-matrix.md
   ```

3. **Check that other people can fetch the pins.** If a lock pins a commit that you haven't
   pushed, it only builds for you:

   ```sh
   boot2deb verify-sources <recipe>
   ```

If it's the board's first recipe, also give the board a page under Boards, as in
[Document your board](../contributing/adding-a-board.md#document-your-board). Every
board is flashed differently, so the page has to explain how.
