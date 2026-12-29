# Reproducibility

An image can be rebuilt later, from the same inputs, and compared with the original. How well
that works depends on what was pinned when the image was built. This page explains how to
reproduce an image, how to publish one that others can reproduce, and what boot2deb records.

A recipe's `.toml` file states what the build can use. Its `.lock` file records the exact
result: every source commit and blob hash. `build` reads its source versions only from the
lock. The lock can be used in two ways:

- **Rolling.** `update` moves the lock to the newest versions, and `build` makes an image from
  them. This suits everyday use.
- **Frozen.** The lock stays as it is, so the image can be built again later. This suits a
  published image.

## Reproducible parts

| Part of the image | What pins it | Limits |
| --- | --- | --- |
| Compiled sources and patches | The commits in the lock | The commit must still be available upstream |
| Bootloader blobs and GPU firmware | A commit and a sha256 in the lock | The same |
| Debian packages | The `.plan` file beside the image | The packages must still be available, from the mirror or a [snapshot](#snapshots) |
| Compilers in the build roots | A pinned [snapshot](#snapshots) | Without one, they come from today's mirror |
| boot2deb | Recorded, not enforced | A much newer version can give a different result |
| A generated first-boot password | Nothing | Each build generates a new one |

## Reproducing a frozen image

Check out the lock that the image was built from, and run:

```sh
boot2deb reproduce <recipe> --from <directory with the published files>
```

The directory must contain the image's `.plan`. To compare the results, it must also contain
the `.provenance.toml` and the `.rootfs.uapi16` file. Without `--from`, the command uses the
recipe's own output directory, where a build on the same machine leaves them.

`reproduce` runs an ordinary build with one change. The root filesystem gets the exact packages
in the plan, so nothing is resolved again. The command takes every `build` flag.
These points apply to every run:

- **Output.** The rebuild goes to `artifacts/reproduce/` in the work directory, or to
  `--out-dir`. The original files are left alone.
- **Caches.** Both caches are off, because a cached file comes from an earlier build and proves
  nothing. `--with-caches` turns them on.
- **Host.** Use a build host with the original's architecture. A cross build and a native build
  use different compilers, so their packages can differ.

A press is not reproduced. The [identity file](image-identity.md) of a pressed image can name
the build it came from, and that build is what `reproduce` works on.

### Verdicts

Each output in the original's provenance manifest gets a verdict:

| Verdict | Meaning |
| --- | --- |
| `identical` | The rebuild wrote the same bytes |
| `differs` | The rebuild wrote other bytes. The message gives the digests, or the paths that changed |
| `missing` | The rebuild did not write this file |
| `not comparable` | The two records are not enough to decide. The message gives the reason |

The command succeeds only if every output is `identical`. It exits with an error, and says why,
in each of these cases:

- An output `differs`, is `missing` or is `not comparable`.
- The original's provenance manifest lists no outputs.
- The directory has no `.provenance.toml` file. The command still rebuilds the image, but there is
  nothing to compare it with.

With `--stage`, only the outputs of that stage are compared. With `--json`, the command prints
the verdicts as one `reproduction` record after the build's events. The record's `reproduced`
value is `true` or `false`.

### Images and passwords

The image, its compressed copies and its file manifest all contain the first-boot password.
`reproduce` compares them by their contents instead of byte for byte:

- **The disk.** The partition tables, the filesystem records and the disk sizes must match.
- **The files.** The two [file manifests](#the-rootfs-file-manifest) must agree on every path.
- **The password.** Both builds must have the same password source and expiry. With a
  [supplied password](../access.md#supplying-your-own-password), the hash must match too.

If the password was generated, the content of `/etc/shadow` is not compared. Its mode and owner
still are. With a supplied password, `/etc/shadow` is compared like any other file.

### A different boot2deb version

The provenance manifest records which boot2deb built the image. `reproduce` reports how the
running one compares, and continues either way.

Start with a current checkout. A newer version usually gives the same image. If the result
differs, check out the commit in `[built_with]`, run `cargo build`, and try again.

### Recipes that compile packages

The plan contains the sha256 of every package, including those that the build compiles, such as
the kernel. A rebuilt package must match its digest, or the rebuild stops and says which package.

The compilers come from the [build roots](#build-roots), which the plan does not cover. If the
original was built with `--snapshot pin`, pass it to `reproduce` too, and the rebuild gets the same
compilers. A recipe that installs Debian's kernel and compiles nothing does not depend on this.

## The release ritual

To publish an image that others can reproduce later:

1. **Make the sources durable.** If you maintain the patches repository, tag the pinned commit
   there and push the tag. Then check that no pin is `ORPHANED`:

   ```sh
   boot2deb verify-sources <recipe>
   ```

2. **Capture a snapshot.** Build once with `--save-snapshot`, which writes the current time to
   the lock:

   ```sh
   boot2deb build <recipe> --save-snapshot
   ```

   Then commit the lock.
3. **Build the release from a clean checkout.** Run `cargo build` first, so that the image
   records the right commit:

   ```sh
   cargo build
   boot2deb build <recipe> --snapshot pin --no-artifact-cache --refresh-rootfs \
       --save-outputs --sbom spdx --sbom cyclonedx
   ```

   With `--snapshot pin`, every package comes from the snapshot, and so do the compilers.

   In the provenance manifest, `[built_with]` must say `dirty = false` and
   `config_dirty = false`. A dirty build cannot be traced to a commit.
4. **Publish these files together:**

   | File | Purpose |
   | --- | --- |
   | The image | The release |
   | `<stem>.provenance.toml` | What the image was built from, and the digest of each output |
   | `<stem>.plan` | The packages to install again |
   | `<stem>.rootfs.uapi16` | The files to compare a rebuild with |
   | The [bills of materials](cli.md#bill-of-materials) | The same facts, for tools that read SPDX or CycloneDX |

5. **Commit the outputs record.** `--save-outputs` writes it to `recipes/<recipe>.outputs`.
   Commit it once the image has passed on hardware.

> [!CAUTION]
> Do not publish the image's `.credentials.toml` file with these. It contains the first-boot
> password.

A bill of materials contains the time it was made. For one that is the same every time, set
`SOURCE_DATE_EPOCH`.

`update` removes the snapshot from the lock, and says so. After a re-pin, capture a new one.

### The outputs record

`recipes/<recipe>.outputs` lists the sha256 of each output, grouped by the architecture of the
build host. `boot2deb verify-image` compares every later build of the recipe with it, and fails
if an output differs. On a host with another architecture, it says that there is nothing to
compare.

The record leaves out the disk images and the file manifest, because they contain the password.
The root filesystem's tar file and the bootloader files stand in for them.

A record is only useful with a pinned snapshot. Without one, the packages change with the
mirror, and so do the outputs.

## Source pins

The lock records an exact commit for every source that a build compiles. That includes the
kernel, u-boot, [Trusted Firmware-A](config-model.md#the-bl31), the
[patches](config-model.md#patch-series), the
[kernel modules](config-model.md#out-of-tree-modules) and the media stack.

The patches have a digest as well as a commit, for
[each source they apply to](config-model.md#what-the-lock-records). The commit says where to fetch
them, and the digest decides what is accepted.

Rockchip's boot blobs come from its `rkbin` repository, and a Raspberry Pi's GPU firmware from
its own. Each has a commit, which says where to fetch the files, and a sha256 for each file,
which decides what is accepted.

### Durability

A pinned commit can only be fetched while its repository still offers it. `boot2deb
verify-sources <recipe>` asks each repository and reports one of these:

| Result | Meaning |
| --- | --- |
| `durable` | A release tag points at the commit |
| `ephemeral` | The commit is on a branch, or can only be fetched directly. A rewritten branch can remove it |
| `ORPHANED` | No branch or tag has the commit, so a later build might not be able to fetch it |
| `skipped` | The source was not checked |

The command fails if any pin is orphaned, so CI can use it. boot2deb never replaces an orphaned
commit with another one.

The kernel, u-boot, Trusted Firmware-A and FFmpeg pins in the shipped recipes are tags. The
`patches` and `rkbin` pins are on branches, so they are ephemeral.

### The kernel's revision and configuration

A compiled kernel's release is `<version>-<revision>-<arch>`, such as `7.4.0-1-arm64`. The
lock records the revision, and a digest of the kernel's configuration:

```toml
[kernel]
id = "rk3588-mainline-7.4"
source = "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux-stable.git"
ref = "v7.4"
commit = "87b69755cfd30f028f8f8822a7f1ea88036f7d88"
revision = 1
config_sha256 = "7351350728ab06ffc3ac36673f41cbf833c599902ead0e69b4c031c0882b6980"
```

`update` sets the revision:

| What changed | Revision |
| --- | --- |
| Nothing that affects the kernel | Unchanged |
| The commit, the kernel's patches or the configuration, under the same `ref` | Goes up by one |
| The `ref` or the kernel definition | Starts again at 1 |

A changed kernel therefore always has a new release name. It installs beside the old kernel
instead of overwriting it.

The version of the kernel's packages ends in the revision too, as in `7.4.0-2`. On the board,
`uname -v` starts with it, as in `#2 SMP PREEMPT`.

The digest covers the base defconfig, the config fragments and the board's device tree sources.
If those files do not match the lock, `build` stops and says to run `update`.
`boot2deb resolve <recipe>` prints the current digest.

### The u-boot package's revision and configuration

The `u-boot-<device>` package has a version such as `2026.10+rkbin1.56-1`. It contains the
u-boot version, the BL31 version and a revision. With Trusted Firmware-A, the middle part is
`tfa2.16.0`. A release candidate such as `v2026.10-rc1` becomes `2026.10~rc1`, which sorts
before the release.

The lock's `[uboot]` table has the `revision` and a `config_sha256`. A new u-boot or BL31
version starts the revision again at 1. Otherwise, `update` raises it by one when any of these
changes:

- The u-boot commit, or its patches
- The DDR, BL31 or BL32 blob
- The Trusted Firmware-A commit
- The configuration digest

The digest covers these settings:

- The board's defconfig and the offsets of the bootloader on the disk
- The device's name, description, SoC, boot method and architecture
- The Trusted Firmware-A platform and submodules, if the build uses it

`build` checks this digest too, and `resolve` prints it on the `u-boot config` line.

### The revisions of the other compiled packages

The media stack, the kernel modules and the [applications](config-model.md#applications) have a
revision too:

| Package | Example version | Before the revision |
| --- | --- | --- |
| `ffmpeg-rk` | `9.1-2` | The FFmpeg release |
| `<name>-modules-<release>`, `<name>-firmware` | `0-2+gd0b8883ce132` | The release, or `0` if the `ref` is a branch or a commit |
| An application, such as `jellyfin-server` | `1:12.4-2` | An epoch, which makes apt prefer it to the archive's package, and the release |
| `librga2` and the other `[[userspace]]` packages | `2.2.0-1+b2d2` | The version in the source's own changelog, and `+b2d` |

If the `ref` is a branch or a commit, the version ends in the commit it was built from. A module
and its firmware share one revision.

In the lock, each of these sources has the `revision` and an `inputs_sha256`:

```toml
[[kmods]]
name = "aic8800"
source = "https://github.com/radxa-pkg/aic8800.git"
ref = "main"
commit = "d0b8883ce132d1d80b81ba1677a62ddf1f1d2cd9"
revision = 1
inputs_sha256 = "0f8795dd6c6c0e602c7cfbaf7df919675459db88e69346350528b436a1b9abb9"
```

The digest covers everything the packages are built from:

- The commit, and the patches
- The settings in the config tree, such as FFmpeg's configure flags or a module's make arguments
- The suite, and the packages installed for the build, except for a module
- The other libraries that FFmpeg links

If the digest changes, `update` raises the revision by one. apt therefore installs every rebuild
as an upgrade. A new release starts the revision again at 1, except for a `[[userspace]]` source.
Its version does not come from the `ref`, so its revision only goes up. Each lock counts its own
revisions, so two recipes can give one version to different packages.

`build` checks these digests too. If you change a setting, run `update` before you build.

A build with `--patches-path` or `--userspace` keeps the version from the lock, although its
packages can differ. To install one over a package with the same version, use
`sudo apt install --reinstall`.

## Package pins

Debian's mirrors change daily, and a version that has been replaced disappears from them. The
lock does not fix the package versions by default. Four things can:

| Record | What it does | When it exists |
| --- | --- | --- |
| The plan, `<stem>.plan` | `reproduce` installs exactly these packages | Every build writes one |
| The package manifest, `<stem>.pkgs.lock` | Lists each package with its version and sha256 | Every build writes one |
| The committed manifest | A build fails if it resolves to different packages | After `build --save-manifest` |
| The snapshot | Fetches packages as the archive was at one moment | After `build --save-snapshot` |

`update` clears the last two, because they describe a build of the old lock.

If the lock's pins change while a build runs, its `--save-*` flags save nothing and the build
fails. Build again to save from the new pins.

### The plan

The plan lists the packages and the state of each archive they came from. The provenance
manifest repeats the archive details in `[[archives]]`.

An ordinary build checks each package against the archive's signature. `reproduce` checks it
against the sha256 in the plan instead. A changed package is still refused.

> [!CAUTION]
> Only use a plan from a source you trust. `reproduce` cannot tell whether the archive ever
> offered the packages that it lists.

Each plan states its format version. boot2deb reads only the current one, and refuses any other
with a message like this:

```
error: read the pinned plan published/turing-rk1-forky.plan: the document is in format
"ferroday-cage-plan 2", and this library reads "ferroday-cage-plan 3"; resolve the plan
again with this library to write one it reads
```

To reproduce that image, use the boot2deb version that built it. To get a plan in the current
format, build the image again from its lock.

### Snapshots

A snapshot is a copy of the distribution's archive as it was at one moment. Debian and Ubuntu
both provide them. Raspbian does not, so a build that asks for one fails.

| Mode | Where packages come from |
| --- | --- |
| `off` | The live mirror. This is the default |
| `fallback` | The live mirror first, and the snapshot for any package that the mirror no longer has |
| `pin` | Only the snapshot |

`--save-snapshot` captures the time in the lock and leaves the mode at `off`. To use the
snapshot, pass `--snapshot fallback` or `--snapshot pin` to `build` or `reproduce`. Without a
captured snapshot, both are an error.

The mode applies to the image and to the [build roots](#build-roots) that contain the
compilers.

### Mirror checks

The download cache records the date and codename of the newest release that each mirror has
served. If a mirror later offers an older release, or a different series, the build refuses it.
The error for a different series lists the files to delete to accept the change. Snapshots are
exempt from the date check.

## The builder

A different boot2deb version can turn the same lock into a different image, or fail to read an
old lock. The provenance manifest records what was used, in `[built_with]`:

| Field | Meaning |
| --- | --- |
| `commit`, `dirty` | The source of the `boot2deb` program, recorded when it was compiled |
| `config_commit`, `config_dirty` | The config tree, recorded when the build started |
| `ferroday_cage` | The version of the library that runs the sandbox and installs packages |

The program and the config tree can be in one checkout or in two. An installed `boot2deb` often
builds from a config tree at another commit.

The record shows which version worked. It does not say which later versions still do.

### Dirty builds

A dirty build is one that its commit does not fully describe.

| Field | It is `true` if |
| --- | --- |
| `dirty` | A file under `crates/`, `Cargo.toml` or `Cargo.lock` was changed, or a file there is unknown to git |
| `config_dirty` | A tracked file was changed, or a directory that builds read has an untracked file |

If git cannot tell, the value is also `true`.

### Outdated programs

A build stops if the running program does not match the checkout it was compiled from:

```
error: this boot2deb was compiled from 7e6e2f02674c, but the checkout is at
90ab9c660bc1. An image built now records 7e6e2f02674c as its builder — a commit
that is not what is on disk, and that nobody else can resolve if it was amended
away. Run `cargo build` (seconds) to re-stamp it.
```

It also stops if the sources under `crates/` have changed since the program was compiled.
Edits to recipes, device files and other config do not count. `--allow-stale-builder` builds
anyway. `doctor` and `why-rebuild` show the same check without building.

A program that was compiled from a dirty tree still builds. It records `dirty = true`.

## The build host

A build does not depend on how the host is set up. Settings that could change the image are
either kept out of the build or recorded in the provenance manifest.

### Ignored host settings

| Setting | What the build uses instead |
| --- | --- |
| Compilers and `make` | The ones in the [build roots](#build-roots) |
| `dpkg` | The one in a build root, with a fixed compression level |
| Git configuration | Git's defaults. System and user settings, hooks and URL rewrites are ignored |
| umask | Fixed modes: `0755` for directories, and `0644` or `0755` for files |
| Timezone and language | `TZ=UTC` and `LC_ALL=C.UTF-8` |
| `KCFLAGS`, `MAKEFLAGS` and similar variables | Cleared, or set by the build |
| `TMPDIR` | The work directory, for the root filesystem |
| `openssl` | Built-in code, to hash the first-boot password |

A proxy in your git configuration is ignored too. Set `http_proxy` and `https_proxy` in the
environment instead.

### Build roots

A build runs compilers and package tools in small Debian systems of its own, called build roots:

| Root | Architecture | What it does | Section in the provenance manifest |
| --- | --- | --- | --- |
| Cross root | The host's | Compiles the kernel, u-boot, Trusted Firmware-A and kernel modules | `[cross_sandbox]` |
| Build sandbox | The board's | Compiles the media packages | `[build_sandbox]` |
| Packaging root | The host's | Packs the u-boot and kernel module `.deb` files | `[packaging_root]` |

Roots are kept in `<root>/cache/sandbox`, and every recipe shares them. Two builds can use the
same root at the same time. Before using a root, a build checks whether the archive has newer
versions of its packages. If it does, the build says so and makes another root:

```
the archive has moved past the base root at
cache/sandbox/build-arm64-forky-1d64cce0ea48-7be1f0c2a964: 1 package(s) resolve
differently now, so another one is being set up:
  libc6:arm64 2.42-17 -> 2.43-3
```

A build that is still using the old root keeps it. Otherwise the new one replaces it.

Each stage adds its own packages in a layer over the root. The layer is checked before anything
compiles in it. If its packages do not fit the root, the archive changed during the build. The
build then stops and shows the conflict. Run it again, and it makes a new root.

The packages in each root are part of the cache keys. A package that was built with one
compiler is never reused in a build with another.

For Raspbian, the two host roots are Debian systems, installed from Debian's live mirror.

## The provenance manifest

Every image has a `<stem>.provenance.toml` file beside it. These sections describe the build:

| Section | What it records |
| --- | --- |
| `[image]` | The device, suite, features, layout and other settings. `image_bytes` is the final disk size, which `image_size = "fit"` does not say |
| `[kernel]` | The kernel definition, and the package when the kernel is the distribution's own |
| `[[sources]]` | Every source in the lock, [one entry each](#sources) |
| `[[blobs]]` | The boot files and their digests |
| `[rootfs]` | The package manifest and the plan, with their digests |
| `[[archives]]` | [The archives](#archives) that the packages came from |
| `[cross_sandbox]`, `[build_sandbox]`, `[packaging_root]` | The [build roots](#build-roots) that this build used |
| `[toolchain]` | The host and target architectures, and the number of parallel jobs |
| `[toolchain.qemu]` | [The emulator](#the-emulator), if the host needed one |
| `[built_with]` | [The builder](#the-builder) |
| `[filesystem]` | [The filesystem contract](#the-filesystem-contract) |
| `[verification]` | [The filesystem checks](#filesystem-checks) that ran |
| `[credentials]` | The [access settings](../access.md#what-gets-recorded), without the password |
| `[[restored_nodes]]` | [Steps restored from the cache](#cached-steps) |
| `[[outputs]]` | [Every file the build wrote](#outputs) |
| `[sandbox]`, `[sandbox_env]`, `[[sandbox_mounts]]` | [The sandbox](#the-sandbox) |

A section is left out if it does not apply. For example, an image with Debian's own kernel can
have no `[cross_sandbox]`.

### Sources

There is one `[[sources]]` entry for each source in the lock. `axis` is the name that `diff`,
`outdated` and `update` print for it, such as `u-boot` or `kmod:aic8800`. The entry has the same
values as the lock:

- `source`, `ref` and `commit` say what was fetched.
- `patches` lists the patch series applied to it, with the digest of those patches.
- `revision` and `digest` identify the packages built from it.
- `form` is `named-ref`, or `bare-commit` if the ref is only a commit.

### Archives

There is one `[[archives]]` entry for each package archive. It records the mirror, suite and
components. An archive that a feature adds also has `apt_source`, its name in the feature. The
entry has these facts about the release file:

- Its sha256, and its `Date` and `Valid-Until` fields.
- `signed_by`, the certificate that verified it. `blobs/keyrings/*.fingerprints` lists the same
  fingerprints.
- `signing_key`, the key that made the signature, usually a subkey of the certificate.

The build's own package pool is an entry with `local = true`. It is not signed, so both key
fields are empty.

### Build root manifests

Each build root section gives the name and digest of a package list beside the image:

- `<stem>.cross.pkgs`
- `<stem>.sandbox.pkgs`
- `<stem>.packaging.pkgs`

These lists identify the compilers. The lock does not pin them, and no later build is compared
with them.

### The emulator

A host that cannot run the board's programs uses `qemu-user`. It runs the compilers in the build
sandbox and the install scripts of every package, so it can affect the image.

| Field | Meaning |
| --- | --- |
| `interpreter` | The path that is registered with the host's kernel |
| `resolved` | The same path with symlinks followed |
| `sha256` | The digest of the program. The caches use this too |
| `version` | The version it reports, if it reports one |

The registered path can differ from the `qemu` that a shell finds on `PATH`.

### Filesystem checks

Every root filesystem is checked by boot2deb's own scan, and any finding fails the build. If the
host has `e2fsck` 1.43 or later, that checks it as well. `[verification]` lists the checks that
ran, as `ferrosys-scan` and `e2fsck`.

### Cached steps

If a step's outputs came from the artifact cache, the build did not compile them:

```toml
[[restored_nodes]]
step = "userspace"
outcome = "partly restored"
```

`restored` means all of the step's outputs came from the cache. `partly restored` means some
did.

The build root sections describe only what this build compiled. A restored package can come from
an earlier version of the roots. To compile everything again, use `--no-artifact-cache`.

### Outputs

Each file that the build wrote has an entry:

```toml
[[outputs]]
step = "kmod"
role = "deb"
file = "aic8800-modules-7.4.0-2-arm64_0-1+gd0b8883ce132_arm64.deb"
size = 183724
sha256 = "e670438510daffc7fa257fa13a57b12bd89a6c1e43e49ae2946a09add7a0822b"
per_image = false
```

`per_image = true` marks a file that contains the first-boot password. The provenance manifest
and the bills of materials have no entry of their own. A run of one stage, such as
`--stage image`, records only that run's files.

### The sandbox

Every build command runs in a sandbox. The manifest records what the command could see, in case
two images from one lock differ:

| Section | What it records |
| --- | --- |
| `[sandbox]` | The user and hostname inside, the network access, the resource limits and the kernel restrictions in force |
| `[sandbox.streams]` | Where the command's input and output go |
| `[[sandbox.network_filter]]` | The system calls that are refused |
| `[sandbox_env]` | Every environment variable |
| `[[sandbox_mounts]]` | Every mount, in order |

Commands have no network access, no input, and the hostname `boot2deb`. Paths that differ from
one build to the next, such as the work directory, are not recorded.

### The filesystem contract

The lock does not cover how the filesystem is laid out, because that is part of boot2deb. The
manifest records it in three parts, and each changes for its own reason.

#### `policy_pin`

The settings that every image is formatted with. They include the ext4 features, the block and
inode sizes, the reserved space, the journal and the behavior on errors. They are the same for
every image from one version of boot2deb. A difference between two images means that these
settings changed.

#### `reference_geometry_pin`

The layout that those settings give on a 4 GiB disk. It shows a change in how the layout is
calculated, even if the settings are the same. It does not depend on the image.

#### `[filesystem.geometry]`

The layout of this image, such as its block and inode counts. It depends on the image's size.
`max_grow_blocks` is the largest size that the filesystem can grow to on the board.

## Time and paths

Builds do not record the current time. Each part uses a date that the lock fixes:

| Part | Date |
| --- | --- |
| Compiled sources, such as the kernel, u-boot and FFmpeg | The date of the pinned commit |
| The root filesystem | `source_date_epoch` in the lock's `[rootfs]` table |

`update` sets `source_date_epoch` to the current time when it moves a pin. An `update` that
changes nothing keeps the old value.

The root filesystem's date is used for these:

- No file has a later modification time.
- The initramfs, the signed kernel image on a ChromeOS board and the user account are dated with
  it.
- The build's own package pool is dated with it.

Most programs read the date from the standard `SOURCE_DATE_EPOCH` variable. The kernel and
Trusted Firmware-A need more:

- **Kernel.** The build also sets `KBUILD_BUILD_TIMESTAMP`, which dates the version string, and
  corrects the date in the package's changelog.
- **Trusted Firmware-A.** The build sets the version string, `<ref>-g<commit>`, and the build
  time. The BL31 message on the serial console is therefore the same in every build of a lock.

The files in the root filesystem's archive are sorted by name, so the same files always give the
same archive.

Compilers can also record the path of the source tree. For the kernel and its modules, the build
replaces that path with `.`, so that the work directory makes no difference.

## The rootfs file manifest

Every image has a `<stem>.rootfs.uapi16` file beside it, which lists the files in its root
filesystem. The build reads the list from the finished filesystem, so it includes `/etc/shadow`
and `/lost+found`. For each file, it contains:

- The name, type, mode, owner, group and modification time
- The size and sha256 of a regular file
- The target of a symlink, or the device numbers of a device node
- An `inodeToken`, which is the same for all names of a hard-linked file
- The extended attributes, such as file capabilities, in `xBoot2debXattrs`

Three commands use it:

| Command | Use |
| --- | --- |
| `reproduce` | Compares the rebuilt image with the original |
| `diff` | [Lists the files](cli.md#comparing-two-build-points) that differ between two images |
| `verify-image` | Checks that the image matches its list |

A press that adds files writes a new list for the image it makes. A plain press copies the
build's.

The format is UAPI.16, the UAPI group's File Manifest. It is a draft, so its final version can
differ. boot2deb writes version 0.1 at revision `8c732b1` of pull request
`uapi-group/specifications#213`. The file is a JSON text sequence (RFC 7464).

## Exceptions

A few things are different on purpose, or are removed:

- **A generated first-boot password** is new in every build. The image, its compressed copies
  and its file manifest are therefore never byte-identical between two builds.
- **Install logs and caches** contain the time of the build, so they are removed from the image.
  These are `/var/log/dpkg.log`, `/var/log/alternatives.log` and `/var/cache/ldconfig/aux-cache`.
