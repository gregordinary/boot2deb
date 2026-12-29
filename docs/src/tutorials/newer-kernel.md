# Moving a board to a newer kernel

If a board compiles its own kernel, its lock pins one exact version. This tutorial moves the
Turing RK1 to a newer one, in either of two ways:

- **A point release**, such as `v7.4` to `v7.4.1`. The patch series already covers it, so you
  re-pin and rebuild.
- **A new kernel version**, such as 7.4 to 7.5. The patch series doesn't cover 7.5 yet, so you
  test the patches against it first.

> [!NOTE]
> This page is about building an image with a newer kernel. To upgrade the kernel on a board
> that's already running, see [Upgrading the kernel](../kernel-upgrades.md).

## What changes

| What | Where | When it changes |
| --- | --- | --- |
| The pinned version | The recipe's `.lock` | Every time |
| The kernel definition | `kernels/<name>.toml` | For a new kernel version |
| The versions the patch series covers | The `patches` repository | For a new kernel version, once you've tested it |
| The device's `supported_kernels` | `devices/<device>.toml` | For a new kernel version |
| The `[support]` claim | The recipe | Once you've booted the new image |

## Move to a point release

`kernels/rk3588-mainline.toml` tracks `7.4.y`, and the `rk3588-accel` series declares
`applies_to_kernel = ">=7.4, <7.5"`. Any later 7.4 release fits both, so usually only the
lock changes.

Keep a copy of the old lock, so you can compare it afterwards:

```sh
cp recipes/turing-rk1/forky.lock /tmp/old.lock
```

`update` pins the patches from
[your clone of the patches repository](../reference/cli.md#the-patches-checkout), so make one if
you don't have it yet. Then re-pin, check and build:

```sh
# 1. Write the new version to the lock.
boot2deb update turing-rk1/forky --kernel-ref v7.4.1

# 2. Check that the patches still apply. If you have a kernel checkout, --kernel-src
#    saves a large download.
boot2deb verify-patches turing-rk1/forky --kernel-src ../linux

# 3. Check that the kernel config still generates.
boot2deb verify-config turing-rk1/forky

# 4. See what the build will compile again.
boot2deb why-rebuild turing-rk1/forky

# 5. Build.
boot2deb build turing-rk1/forky
```

If step 2 or 3 fails, the point release has changed something that a patch or a config
fragment depends on. Fix it as in [Fix the patches](#3-fix-the-patches).

### Read what update prints

If the recipe's support claim is `validated`, `update` warns you that the claim is out of
date:

```
  warning: recipe 'turing-rk1/forky' claims support = "validated" as of 2026-07-16, but
  this update moved its pins:
    kernel v7.4 (87b69755cfd3) -> v7.4.1 (…)
  that claim now describes a combination nothing has booted — re-validate on hardware and
  update the date, or set status = "expected" until you do
  note: this re-pin changes the generated support matrix — regenerate it:
    boot2deb support-matrix --markdown > docs/src/reference/support-matrix.md
```

The lock is written either way. You deal with both messages at the end, in
[Finish the move](#finish-the-move).

To see exactly what moved, compare the two locks:

```sh
boot2deb diff /tmp/old.lock turing-rk1/forky
```

> [!NOTE]
> `update` looks up every pin that follows a branch, not only the kernel. It also pins the
> commit your `patches` checkout is on. The comparison shows any of those that moved too, and
> which kernel options and patches changed. See
> [Comparing two build points](../reference/cli.md#comparing-two-build-points).

### Test before you re-pin

To find out whether the patches apply without changing the lock, name the version and point at
a checkout of it:

```sh
boot2deb verify-patches turing-rk1/forky --kernel v7.4.1 --kernel-path ../linux
```

## Move to a new kernel version

### 1. Check out the new kernel

The lock doesn't pin the new version, so you need a checkout of it:

```sh
git -C ../linux fetch --tags origin
git -C ../linux checkout v7.5
```

You can also use a release candidate, such as `v7.5-rc5`, to find out early.

### 2. Test the patches

```sh
boot2deb verify-patches turing-rk1/forky \
    --kernel v7.5 --kernel-path ../linux --keep-going
```

This doesn't change the lock or the series. It works a little differently from a normal check:

- **It tests a version that the series doesn't cover.** The run tells you that 7.5 is outside
  the declared range, and then tries the patches anyway.
- **It treats a release candidate as the final release.** `v7.5-rc3` counts as 7.5. A build
  doesn't do this.
- **`--keep-going` reports every failure in one run.** Without it, the run stops at the first.
  Each failing patch is skipped, so a later patch can fail only because an earlier one is
  missing.

If an entry in the series has its own `kernels` range that leaves out 7.5, that patch is
skipped and doesn't count as a failure.

### 3. Fix the patches

Work through the failures in the `patches` repository. Each one has one of three causes.

#### A patch the kernel already includes

If every kernel the series covers has the change, remove the entry. If an older one still needs
the patch, limit the entry to the older versions:

```toml
kernel = [
  { path = "media-accel/kernel/050-av1-iommu-v14-curated.patch", kernels = "<7.2" },
]
```

Read what the kernel took before you delete anything. A patch that applies isn't always still
right, and one that fails isn't always still needed. These four cases came up in this series:

- **The kernel took only part of the patch.** 7.2 merged the Verisilicon IOMMU driver that
  AV1 decoding needs, but not the line that turns on `CONFIG_VSI_IOMMU`. Once the patch was
  gone, a kernel config fragment had to set the option.
- **The kernel fixed something in the same function.** 7.2.5 added a check that returns
  nothing, inside a function that patch 083 changes to return a number. Every patch applied,
  and then the compile failed.
- **The kernel added the same fix in another place.** 7.2.7 checks the HEVC and AV1 tile
  counts in shared code, and patches 073 and 074 checked them in the drivers. Everything
  applied and built with each check done twice. Only reading the kernel's changes shows this
  one.
- **The kernel took the patch and changed the code around it.** 7.3 includes the Rockchip
  IOMMU clock patch word for word. The lines next to it changed too, so the patch wouldn't
  apply, and it wouldn't apply in reverse either. Reading the function in the new kernel
  showed that the change was there.

#### A patch to rebase

If the patch is still needed but doesn't apply, rebase it onto the new kernel and write it out
with `git format-patch`. Don't edit the diff by hand, because `git am --3way` needs the index
lines that Git writes.

If the series still covers the older kernel, keep both versions and give each a range:

```toml
kernel = [
  { path = "media-accel/kernel/072-rk3588-rga-dts-7.1.patch", kernels = "<7.2" },
  { path = "media-accel/kernel/072-rk3588-rga-dts-7.2.patch", kernels = ">=7.2" },
]
```

If every kernel the series covers has the new code, replace the old patch instead.

#### An obsolete patch

If nothing needs the patch any more, delete the entry and the file. Old locks still build,
because each one pins a commit of the `patches` repository that has both.

### 4. Extend the series

Run step 2 again after each round of fixes. When nothing fails, apply the series once more
with plain `git am` in your kernel checkout.

> [!NOTE]
> `verify-patches` and `build` both use `git am --3way`. In a full checkout, that can merge a
> patch using an older version of a file from the history. A build fetches only the one commit,
> so the same patch can fail there. Plain `git am` shows you the difference.

Then extend the range in the series manifest:

```toml
applies_to_kernel = ">=7.4, <7.6"
```

Commit the change and push it:

```sh
git -C ../patches add -A && git -C ../patches commit -m "rk3588-accel: extend to 7.5"
git -C ../patches push
```

If you don't push, the lock you write next will pin a commit that only your checkout has.

### 5. Write a kernel definition to test

Every RK3588 board builds the version in `kernels/rk3588-mainline.toml`. Leave it alone
until 7.5 has booted, and describe only what differs in `kernels/rk3588-mainline-next.toml`:

```toml
extends          = "rk3588-mainline"
track            = "7.5.y"
config_fragments = ["base/debian-arm64-next", "base/hardening-arm64", "soc/rk3588", "accel/full"]
```

[`extends`](../reference/config-model.md#a-variant-of-another-kernel) takes everything else from
`rk3588-mainline`, including the patch series and the checks that the
[self-test](../reference/self-test.md) runs on the board.

The `base/debian-arm64` fragment contains Debian's kernel options, which change with each kernel
version. Generate one for 7.5 as described in `fragments/README.md`, and save it as
`fragments/base/debian-arm64-next.config`.

Next, let the board use the new kernel, in `devices/turing-rk1.toml`:

```toml
supported_kernels = ["rk3588-mainline", "rk3588-mainline-next"]
default_kernel    = "rk3588-mainline"        # the one that has booted
```

Check that it resolves:

```sh
boot2deb resolve turing-rk1/forky --kernel rk3588-mainline-next
```

### 6. Write a recipe for it

Write a new recipe instead of editing `forky.toml`. The board then keeps a working recipe while
you test the new one. Save this as `recipes/turing-rk1/forky-next.toml`:

```toml
device = "turing-rk1"
kernel = "rk3588-mainline-next"

[support]
status = "experimental"     # nothing has booted this yet
date   = "<today>"          # YYYY-MM-DD
```

Then pin it, check it and build it:

```sh
boot2deb update         turing-rk1/forky-next --kernel-ref v7.5
boot2deb verify-patches turing-rk1/forky-next --kernel-src ../linux
boot2deb verify-config  turing-rk1/forky-next
boot2deb build          turing-rk1/forky-next
```

If you pin 7.5 before you extend the series, `update` prints a note and still writes the lock.
`build` then stops before it downloads anything, and prints the `verify-patches` command to
run.

### 7. Compare the kernel config

Kernel options get renamed, split and removed between versions. If a fragment sets an option
that the new kernel doesn't have, nothing happens. `verify-config` reports the options you
asked for and didn't get. To see everything else that changed, compare the result with the old kernel's
config:

```sh
boot2deb verify-config turing-rk1/forky-next \
    --reference-config build/turing-rk1/forky/linux/.config
```

The command fails if anything differs, which is normal between two kernel versions. Read the
list for options that you turned off and that are on again.

The normal check can't find those if the option was renamed, because an option that doesn't
exist looks the same as one that's off. For example, 7.4 gave the Google firmware
drivers new `COREBOOT_*` names, and its default arm64 config turns them on. A fragment that
turns them off by their old names does nothing, and the check still passes.

### 8. Boot it

Flash the image, boot the board, and test the hardware you need. For the RK1, see
[Turing RK1](../boards/turing-rk1.md).

## Finish the move

Once the new image has booted:

1. **Update the claim.** Set `status = "validated"`, and set `date` to the day it booted. Set
   `commit` to the `config_commit` in the image's provenance manifest. Until an image from
   these pins has booted, use `expected`.
2. **Regenerate the support matrix**, because it lists the pins:

   ```sh
   boot2deb support-matrix --markdown > docs/src/reference/support-matrix.md
   ```

3. **Check that other people can fetch the pins.** A release tag is safe, but a
   branch can move. If a commit isn't on any branch or tag, it might disappear:

   ```sh
   boot2deb verify-sources turing-rk1/forky-next
   ```

4. **Make it the board's kernel.** Move the new track into `kernels/rk3588-mainline.toml` and
   the new options into `fragments/base/debian-arm64.config`. Then delete the `-next` files, take
   `rk3588-mainline-next` out of `supported_kernels`, and run `update` with the new
   `--kernel-ref` for every recipe that uses the kernel. The other boards share the fragment, so
   check each one with `verify-config`.
