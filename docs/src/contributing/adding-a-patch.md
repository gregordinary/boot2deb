# Adding a patch

boot2deb patches the kernel, u-boot, FFmpeg and other sources before it compiles them. The
patches are in a separate repository, `patches`, and each *series* there lists its patches in
the order they apply. This page takes a new patch from a file or a URL to a finished build.

To make an existing series work with a newer kernel, see
[Moving a board to a newer kernel](../tutorials/newer-kernel.md).

> [!NOTE]
> If your kernel has `patch_series = "none"`, it doesn't use the `patches` repository. Write a
> series for it first. See
> [Patch series](../reference/config-model.md#patch-series).

## The steps

```text
patch import  ->  verify-patches  ->  commit in ../patches  ->  update  ->  build
```

**A build uses the patches from the commit that's pinned in the lock.** Until you commit the
new patch and run `update`, the build doesn't include it.

The examples add a kernel patch to the `rk3588-accel` series and build `turing-rk1/forky`. They
expect a clone of the `patches` repository beside your `boot2deb` directory:

```sh
git clone https://github.com/gregordinary/patches.git ../patches
```

## 1. Import the patch

Give `patch import` a URL, a file, or `-` to read from standard input:

```sh
boot2deb patch import \
  https://patchwork.kernel.org/project/linux-rockchip/patch/NNNN/mbox/ \
  --series rk3588-accel --scope kernel
```

It converts the patch to a format that `git am` accepts, saves it in the `patches` repository,
and adds it to the series. These options control where it goes and whether it's tested:

- **`--scope`** says which source the patch is for, such as `kernel`, `uboot`, `ffmpeg` or
  `userspace`.
- **`--dest-dir`** says which directory of the repository to save it in. The default is
  `media-accel/<scope>`, so use `rocket` for an NPU driver patch, for example.
- **`--position`** puts it at that place in the list, counting from 1. Without it, the
  patch goes last.
- **`--verify-tree <checkout>`** tests the whole series against a checkout. If a patch doesn't
  apply, nothing in the `patches` repository is changed.
- **`--force`** replaces a patch file that already exists. If the series already lists it, the
  patch keeps its place.

The file name gets a number that matches its place in the list. If there's no free number
between its neighbors, it gets a letter as well, such as `070a`.

The output ends with what to do next:

```text
patch import: wrote media-accel/kernel/045-fix-foo.patch (3812 bytes)
patch import: rk3588-accel/kernel now lists the patch at position 5 of 11

!! patch written but NOT verified — it has not been dry-run against a kernel tree.
   verify it now:   boot2deb verify-patches turing-rk1/forky
                    (auto-fetches the locked kernel at its pin — no checkout needed)
   next time:        add --verify-tree <kernel-checkout> to verify during import.

next steps — no build reads the patch until the series is committed and re-pinned:
  1. commit it:      git -C /home/you/dev/patches add -A && git -C /home/you/dev/patches commit
  2. re-pin locks:   boot2deb update turing-rk1/forky
```

Step 2 lists every recipe that uses the series, so you might see several.

## 2. Verify it

Check that the whole series still applies:

```sh
boot2deb verify-patches turing-rk1/forky
```

You can run it before you commit, because it reads the patches from disk. It downloads the
kernel version that the lock pins, which is large the first time. If you have a kernel
checkout, use that instead:

```sh
boot2deb verify-patches turing-rk1/forky --kernel-src ../linux
```

For a u-boot patch, name a recipe that uses the u-boot series:

```sh
boot2deb verify-patches rk3576-generic/loader
```

See [Verification](../reference/cli.md#verification) for the other checks.

## 3. Commit it

Commit the patch and the edited series together:

```sh
git -C ../patches add -A
git -C ../patches commit -m "kernel: fix foo"
```

## 4. Update the lock and build

```sh
boot2deb update turing-rk1/forky
boot2deb build turing-rk1/forky
```

You don't need `--kernel-ref` here, because `update` keeps the kernel version that's already in
the lock. Commit the updated `recipes/turing-rk1/forky.lock` with your other changes.

> [!NOTE]
> `update` also looks up every other source that follows a branch, so more than the patches can
> change. To see what did, compare the old and new locks with
> [`boot2deb diff`](../reference/cli.md#comparing-two-build-points).

## Troubleshooting

### Uncommitted changes in patches

`update` won't run while the `patches` checkout has uncommitted changes, because the lock could
only pin the commit without them. `build` won't apply patches from it either. Commit them, then
run `update` again.

### Different patches from the lock

Your `patches` checkout doesn't have to be at the commit in the lock. `build` only compares the
patches that it applies. It stops if they aren't the ones in the lock, and the message says which
source they are for:

- **Your checkout is ahead.** You committed a change to one of those patches and didn't update the
  lock. Run `update`.
- **Your checkout is behind.** The lock has a newer commit. Check that commit out in `patches`.
- **Your checkout is at the same commit.** The lock was edited by hand or damaged. Run `update`,
  or restore the lock from git.

### A commit that can't be fetched

If there's no `../patches` checkout, `build` downloads the pinned commit from the series'
repository. That only works if you've pushed the commit. Push it before you share the lock.

## Work on a patch without committing

While you're still changing a patch, you can build straight from your checkout:

```sh
boot2deb build turing-rk1/forky --patches-path ../patches
```

With `--patches-path`, patches that differ from the lock's only produce a warning.

> [!CAUTION]
> The lock doesn't describe a build made this way, so nobody can reproduce it from the lock.
> Once the patch is finished, commit it, run `update`, and build without the flag.
