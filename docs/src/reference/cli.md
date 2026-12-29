# CLI

This page explains what each command is for, what it prints, and when it fails.
[Every flag](cli-flags.md) lists the flags of every command, as does
`boot2deb <command> --help`.

The commands fall into these groups:

| Task | Commands |
| --- | --- |
| See what is available | `list-devices`, `list-recipes`, `list-kernels`, `list-features`, `list-kmods`, `support-matrix` |
| Plan a build | `resolve`, `doctor`, `why-rebuild` |
| Pin versions | `update`, `outdated`, `verify-sources` |
| Check before a build | `verify-patches`, `verify-config`, `verify-packages` |
| Build | `build`, `shell`, `reproduce` |
| Check and flash an image | `verify-image`, `try`, `press`, `seed` |
| Study a build | `diff`, `size`, `sbom`, `affected` |
| Add a board or a patch | `new-device`, `patch import` |
| Free disk space | `clean` |
| Generate documentation | `cli-reference`, `completions`, `man` |

[Getting started](../getting-started.md) covers installing the `boot2deb` program. To run
it from a checkout instead, prefix each command with `cargo run -p boot2deb-cli --`.

## The config root

`--root <dir>` is the directory that contains the config tree. The default is the current
directory, so run boot2deb from inside `boot2deb/` or pass the flag. These paths follow the
config root:

- The work directory of each recipe, `<root>/build/<recipe>`.
- The shared caches, in `<root>/cache`.
- The default `patches` checkout, `<root>/../patches`.

A path that you pass in another flag, such as `--work-dir`, is relative to the current
directory.

`--overlay <dir>` adds a config tree of your own. You can repeat it. See
[Overlays](overlays.md).

## Output

By default, a command prints each step, the decisions it makes and the files it writes. Two
flags change that:

| Flag | Output |
| --- | --- |
| `--quiet` | Only errors and the paths of the files that were written |
| *(none)* | Steps, progress, decisions, files and errors |
| `--verbose` | All of that, and every line from `make`, `git` and `dpkg-buildpackage` |

Use `--verbose` if a stage fails or hangs. To investigate further, open a [shell](#shell) in
the environment that the stage ran in.

Errors go to stderr. Every command exits with a non-zero status if it fails.

### JSON

`--json` prints a machine-readable result on stdout. `--quiet` and `--verbose` have no effect
with it, and errors are still plain text on stderr.

| Command | Result |
| --- | --- |
| `list-*` | An array. An entry that cannot be read appears as `{"name", "error"}` |
| `resolve` | The complete build. Everything that only an image has is under `image`, which a bootloader-only recipe does not have |
| `doctor` | The host, each check with its fix, the archive keys with their expiry dates, and a `result` |
| `verify-patches` | For each source tree, how many patches applied and which failed. It has the first failure even without `--keep-going` |
| `verify-config` | The verdict, and each `CONFIG_*` symbol that differs |
| `verify-packages` | The packages found, provided and missing, and the result of the dependency check |
| `verify-image` | For each build, every check with its verdict |
| `verify-sources` | For each recipe, the durability of each pin |
| `diff` | Every section. Changed patch files are under `patch_files` |
| `outdated` | Each pin with its status |
| `affected` | The changed paths, and the builds or claims that they affect |
| `why-rebuild` | For each step, whether its source tree and its cached output can be used |
| `size` | Every row and the totals, whatever `--top` says |
| `build` | One JSON object per line, as events happen |
| `reproduce` | The same events as `build`, then one `reproduction` record |

Each `build` event has an `event` field: `step_started`, `progress`, `log`, `artifact`,
`step_finished` or `error`. A `step_finished` event has a `duration_ms` and an `outcome`, which
is `built`, `restored` or `mixed`.

The other commands refuse `--json`. If the same information is available another way, the error
says how.

## Inspection

```sh
boot2deb list-devices
boot2deb list-recipes
boot2deb resolve turing-rk1/forky
boot2deb resolve turing-rk1 --suite trixie --layout split
boot2deb doctor turing-rk1/forky
```

### Lists

| Command | What it lists |
| --- | --- |
| `list-devices` | The boards |
| `list-recipes` | The recipes, with their [support claims](config-model.md#support-claims). A recipe with no lock is marked, and needs an `update` before it can be built |
| `list-kernels` | The kernel definitions, with the SoCs and patch series of each |
| `list-features` | The features, with what each one needs, provides and conflicts with |
| `list-kmods` | The [out-of-tree modules](config-model.md#out-of-tree-modules) that a device can use |
| `support-matrix` | Each recipe's support claim, beside the versions in its lock |

`support-matrix --markdown` prints the [Support matrix](support-matrix.md) page. A test fails
if the committed page is out of date, so generate it again after you change a claim or a lock.
`support-matrix` checks that each lock belongs to its recipe, as `build` does. If one does not,
the command leaves the recipe out, says what differs, and exits with an error.

### resolve

`resolve` prints a complete build without building anything. Give it a recipe, or a device to
see that device's defaults. It also checks that the parts fit together: the image size, the
kernel config fragments, the features and the archive keyrings.

It accepts a flag for every choice in the [config model](config-model.md), so you can try one
before you write it down. `build` accepts only some of them. If it does not accept yours,
`resolve` prints the recipe to write:

```
note: --suite is resolve-only — `build` reads that axis from the config its lock was
resolved against, not from a flag. To build this point, write it down:
recipes/turing-rk1/<leaf>.toml with
    device = "turing-rk1"
    suite  = "trixie"
then `boot2deb update turing-rk1/<leaf>` to pin it.
```

A recipe cannot set the boot method, so the note for `--boot-method` describes a device file
instead. See [Adapting a shipped recipe](../tutorials/adapting-a-recipe.md).

### doctor

`doctor` checks that the host can build. For anything missing, it prints the command that
installs it on your distribution. The checks depend on what you name:

- With a recipe, it checks everything that the recipe's build uses.
- With no recipe, it checks only what every build needs: user namespaces, a seccomp filter and
  the archive keyrings.

It exits with an error if a requirement is missing.

`doctor` also lists the archive signing keys and their expiry dates. It warns about a key that
has expired, or that expires within 180 days. The warning does not change the exit status.

### Generated documentation

`cli-reference --markdown` prints the [Every flag](cli-flags.md) page. A test fails if the
committed page is out of date.

`completions` and `man` print a shell completion script and a man page:

```sh
boot2deb completions bash > ~/.local/share/bash-completion/completions/boot2deb
boot2deb man > ~/.local/share/man/man1/boot2deb.1
```

## Scaffolding

`new-device` writes the first version of a device file and a recipe for it:

```sh
# Choose from menus.
boot2deb new-device my-board

# Take everything from flags. --soc is required.
boot2deb new-device my-board --soc rk3588 --non-interactive

# Write into your own config tree.
boot2deb --overlay ~/my-boards new-device my-board --soc rk3588
```

It offers only choices that work together, such as the kernels that support the SoC. It writes
to the last `--overlay` you give, or to the config root if there is none. An existing file is
left alone unless you pass `--force`.

The generated files resolve immediately, but some values are guesses. `new-device` lists them,
and marks them `# TODO:` in the device file. A wrong one fails only during the build. See
[Adding a board](../contributing/adding-a-board.md) for how to look them up.

## update

```sh
boot2deb update turing-rk1/forky --kernel-ref v7.4.1
```

`update` finds the current upstream commits and writes them to the recipe's lock,
`recipes/<device>/<leaf>.lock`. It also pins the sha256 of each firmware file. `build` reads its
versions only from the lock.

Each pin moves by its own rule:

| Pin | What `update` does |
| --- | --- |
| Kernel | Keeps the version in the lock unless you pass `--kernel-ref`. A new recipe's first `update` needs the flag |
| Other sources | Reads the version from the config again, and pins the commit it stands for now |
| A bare commit | Keeps it. Only a flag moves it |
| Patches | Pins the current commit of your `patches` checkout |

### The patches checkout

For a recipe with patches, `update` needs your own clone of the `patches` repository, because it
pins the commit that the clone is on. It looks beside the `boot2deb` directory, so make the
clone there:

```sh
git clone https://github.com/gregordinary/patches.git ../patches
```

To get newer patches later, run `git -C ../patches pull` before `update`. If your clone is
somewhere else, pass `--patches-path`.

`build` and the `verify-` commands don't need a clone. Without one, they download the patches at
the pinned commit.

### Other versions and features

Flags such as `--uboot-ref` pin another version of one source. `--feature` pins a
[feature selection](config-model.md#feature-selections), which has a lock of its own:

```sh
boot2deb update turing-rk1/forky --feature media-accel-rockchip --feature jellyfin
# wrote recipes/turing-rk1/forky+media-accel-rockchip+jellyfin.lock
```

A selection's first `update` starts from the recipe's lock, so it does not need `--kernel-ref`.

If a feature compiles a .NET [application](config-model.md#applications), `update` also records
its NuGet packages in `<leaf>.<app>.nuget.lock`. The first time, it has to set up a build
environment to do this.

`update` writes the lock even if it prints a note or a warning. It tells you about these:

- A kernel, u-boot or application version that a patch series does not cover. A build refuses it.
- A `validated` support claim whose pins moved. The kernel config and the list of patch series
  count as pins too. A new `patches` commit counts only if it changes a patch that the build
  applies.
- A support matrix page that needs generating again.
- A captured snapshot or package list in the old lock. The new lock does not keep it.

[Moving a board to a newer kernel](../tutorials/newer-kernel.md) shows how to deal with each
one. To see what an `update` changed, [compare the two locks](#comparing-two-build-points).

### A lock that is out of date

A lock is out of date if the config has changed since `update` wrote it. For example, you
edited a kernel config fragment, or the recipe has a new suite. What a command does then depends
on how it uses the lock:

| Commands | An out-of-date lock |
| --- | --- |
| `build`, `reproduce`, `why-rebuild`, `shell`, `press`, `try`, `verify-image`, `verify-packages`, `verify-sources`, `support-matrix`, `clean --artifacts` | Is an error that says what changed. Run `update` |
| `verify-config`, `verify-patches` | Is a warning, so you can check a change before you pin it |
| `update`, `outdated`, `diff`, `clean --sandbox`, `clean --sources` | Is accepted |

`build --stage dtb` accepts a change to the kernel's config or device tree. See
[Single stages](#single-stages).

## build

```sh
boot2deb build turing-rk1/forky
```

`build` compiles everything in the recipe's lock, installs the root filesystem and writes the
disk image. The files go to `build/<recipe>/artifacts/`, or to `--out-dir`.

The exact set depends on the recipe. For `turing-rk1/forky`, the main files are:

| File | Contents |
| --- | --- |
| `turing-rk1-forky.img.xz` | The image |
| `turing-rk1-forky.credentials.toml` | The first-boot password |
| `turing-rk1-forky.provenance.toml` | What the image was built from |
| `turing-rk1-forky.plan` | The exact packages, for [`reproduce`](#reproduce) |
| `turing-rk1-forky.pkgs.lock` | The installed packages and versions |
| `turing-rk1-forky.rootfs.uapi16` | Every file in the root filesystem |
| `turing-rk1-forky.build.toml` | How the build ended |
| `turing-rk1-forky.artifacts.toml` | The files that each stage wrote |

A build that wrote an image ends with a timing summary and the command to flash it:

```
timing:
kernel     12m04s  built
uboot      3.0s    restored
userspace  1m00s   partly restored
rootfs     4m31s   built
image      1m12s   built
total      18m02s

next: write the image to /dev/sdX — confirm the device with `lsblk` first, since dd
      overwrites it whole
      xzcat build/turing-rk1/forky/artifacts/turing-rk1-forky.img.xz | sudo dd \
        of=/dev/sdX bs=4M status=progress conv=fsync
```

A `restored` step came from the [cache](#caches) and compiled nothing. `partly restored` means
that some of the step's packages came from the cache.

> [!CAUTION]
> `dd` erases the disk that you name. `/dev/sdX` is a placeholder. Replace it with your own
> device, and check the name with `lsblk` first.

Some boards are flashed another way. Check your [board's page](../boards/turing-rk1.md).

### Choices at build time

`build` reads most choices from the recipe and its lock. These flags change the image without
changing the lock:

- `--layout split` writes a bootloader image and a root filesystem image, for installing to two
  disks. `--layout combined` writes one image. The board has to support the layout.
- `--image-size` sets the size of the image. `--image-size fit+20%` makes the smallest image
  that leaves a fifth of the filesystem free. See
  [Image size](config-model.md#image-size).
- `--compress` chooses `xz`, `gz` or `none`.
- `--credentials-group` lets a group read the password file. See
  [Handing the password to a group](../access.md#handing-the-password-to-a-group).

`--feature` selects a lock that `update --feature` wrote. Naming the selection does the same
thing:

```sh
boot2deb build turing-rk1/forky+media-accel-rockchip+jellyfin
```

### Local sources

`--kernel-src ../linux` fetches the kernel from a local checkout, which saves a large download.
The build still uses the commit in the lock, so the checkout must have it. `--uboot-src`,
`--tfa-src` and `--ffmpeg-base-src` do the same for the other sources.

A recipe can have several userspace trees and modules, so those flags take a name:

```sh
boot2deb build h96-max-m9/forky --kmod-src aic8800=../aic8800
```

A flag for a source that the recipe does not have is an error, and so is an unknown name.

### Several builds

`build` accepts several recipes and builds them in turn:

```sh
boot2deb build --keep-going asus-c201/forky h96-max-m9/forky turing-rk1/forky
```

It stops at the first failure unless you pass `--keep-going`. At the end, a table shows how each
build went. The command exits with an error if any of them failed.

Flags that apply to one build, such as `--work-dir`, `--kernel-src` and `--json`, are refused
here.

### Two commands on one recipe

A build uses the same files in the recipe's work directory every time, so only one command can
write there. A second `build` of the recipe waits for the first. While it waits, it says so on
stderr, or as a `log` event with `--json`.

| Command | What it waits for |
| --- | --- |
| `build`, `reproduce`, and `update` on a recipe with an [application](config-model.md#applications) | Every other command in this table except `shell` |
| `press`, `verify-image`, `sbom` | `build`, `reproduce` and `clean` |
| `try` | `build`, `reproduce`, `clean` and another `try` |
| `shell` | `clean`, and another `shell` with the same `--stage` if the build root has added packages |
| `clean` | Every other command in this table |

`build` also waits for an open `shell` when it has to replace the build root that the `shell` is
in. That happens when the archive has newer packages for the root.

Commands on different recipes do not wait for each other here. `why-rebuild`, `size` and `diff`
never wait. A lock ends with its command, even one that was killed, so there is nothing to
clean up.

### Single stages

`--stage` runs one part of a build:

| Stage | What it produces |
| --- | --- |
| `kernel` | The kernel packages |
| `dtb` | The board's device tree |
| `kmod` | The [out-of-tree module](config-model.md#out-of-tree-modules) packages |
| `uboot` | The bootloader files |
| `userspace` | The media library packages |
| `ffmpeg` | The FFmpeg package |
| `app` | The [application](config-model.md#applications) packages |
| `rootfs` | The root filesystem |
| `image` | The disk image |

A stage uses the files that earlier stages wrote. If one of those is missing, changed or built
from another version of the lock, the error says which stage to run. A stage that the recipe
does not have is also an error.

`--stage dtb` takes seconds, which suits work on a device tree. It takes longer if the work
directory has no kernel source yet. The file it writes is identical to the one in the kernel
package. You can edit the device tree and run it again without `update`. The other stages need
`update` after such an edit, because the kernel package then gets a new version.

On a Rockchip board, `--stage uboot` also writes `<build>-boot.img`. You can flash this image to
eMMC or SPI on its own. A build's file names replace the `/` in its name with `-`, as in
`turing-rk1-forky-boot.img`. See [Turing RK1](../boards/turing-rk1.md) for a setup that uses it.

### Caches

A build saves time with five caches:

| Cache | What it saves | When it is used |
| --- | --- | --- |
| Artifact cache, `<root>/cache/artifacts` | Compiled packages | Every input is the same: sources, patches, config and build environment |
| [Build roots](reproducibility.md#build-roots), `<root>/cache/sandbox` | Installed compilers | The archive still has the same versions of their packages |
| Package cache, `<root>/cache/provisioner-debs` | Downloaded `.deb` files | The archive still offers the same file |
| Source cache, `<root>/cache/sources` | Downloaded sources | The lock pins the same commit |
| Root filesystem cache, in the work directory | The installed packages | The package versions and account settings are the same |

Every recipe shares the first four, and `clean <recipe>` leaves them in place. The build
checks the sha256 of each file that it takes from the artifact cache. If a file is damaged or missing,
the build compiles the package again and replaces the stored copy.

The root filesystem cache never contains the first-boot password.

The build downloads the sources that it needs to compile before the first step, all at the same
time. The timing summary shows this as `fetch`.

[`why-rebuild`](#rebuild-planning-and-cleanup) shows what the artifact cache can supply. To
build without the caches, pass `--no-artifact-cache` or `--refresh-rootfs`.

### Package checks

The build checks every package that it compiles or restores from the cache. If a package breaks
a rule, the build stops and lists every problem:

| Rule | What it refuses |
| --- | --- |
| `control-field` | A missing `Package`, `Version`, `Architecture`, `Maintainer` or `Description` |
| `architecture` | An architecture other than the image's own or `all` |
| `foreign-elf` | A program or library for another architecture |
| `elf-in-arch-all` | A program or library in an `Architecture: all` package |
| `owner` | A file that root does not own |
| `setuid` | A setuid or setgid file |
| `world-writable` | A file that every user can write to |
| `usr-local` | A file in `/usr/local` |
| `member-path` | A path that does not start with `./`, or that contains `..` |
| `empty` | A package with no files |

The `foreign-elf` and `elf-in-arch-all` rules do not apply to firmware, in `/lib/firmware` or
`/usr/lib/firmware`.

## try

```sh
boot2deb try turing-rk1/forky
```

`try` boots a built image twice in QEMU and checks its userland. It does not test the board's
own kernel or hardware. See [Trying an image before flashing](try.md).

## press

```sh
boot2deb press turing-rk1/forky card.img --hostname rk1-03
```

`press` writes an image file for one unit, with its own settings, files and packages. It writes
to files only, never to a disk. `--dry-run` shows what it would do. See
[Producing images](../press.md).

## seed

```sh
boot2deb seed rk1-03.img --hostname rk1-04 --wifi-ssid lab --wifi-psk-file wifi.txt
```

`seed` replaces the settings in an image file that `press` wrote. It needs no recipe.

> [!CAUTION]
> `seed` replaces every setting in the file. With no settings, it resets them all.

For a card that is already written, edit `seed.txt` on its `B2D-SEED` volume. See
[Changing the settings later](../press.md#changing-the-settings-later).

## shell

```sh
# A prompt in the environment that the kernel compiles in.
boot2deb shell turing-rk1/forky --stage kernel

# One command in it.
boot2deb shell turing-rk1/forky --stage kernel -- make olddefconfig
```

`shell` opens a *build root*, the isolated system that a stage compiles in. It has the same
packages, mounts and environment variables as the build. You start in the stage's source tree,
as `root`, with `ARCH` and `CROSS_COMPILE` set for the kernel stages.

`--stage` is required:

| Stage | Build root |
| --- | --- |
| `kernel` | The cross compiler and the kernel's build packages |
| `uboot` | The cross compiler and the u-boot build packages |
| `tfa` | The cross compiler |
| `kmod` | The same as `kernel` |
| `userspace` | A system of the image's architecture, with the media libraries' build packages |
| `ffmpeg` | The same system, with the codec libraries and this build's own media packages. Run `build --stage userspace` first |
| `packaging` | The system that builds packages and images |

Some of your changes stay, and some do not:

- Changes in the work directory, the kernel config fragments and the board's device trees are
  changes to the real files on the host.
- Changes anywhere else, such as `/usr`, are lost when you exit.
- The build root is a new one, made in the same way as the build's. Anything that a failed build
  wrote outside the work directory is not in it.

There is no network in a build root. You can open a shell during a build of the same recipe
without affecting it. If the archive has newer packages while the build is using the root,
`shell` uses the root as it is and says so. The first `shell` for a recipe can take several
minutes, because it might have to create the build root.

`shell` needs a terminal, even to run one command. It exits with the status of that command or
session.

## reproduce

```sh
boot2deb reproduce turing-rk1/forky --from ./published
```

`reproduce` rebuilds an image from the files that an earlier build published, and compares the
two. It installs the exact packages in the `.plan` file, and otherwise works like `build`. The
default for `--from` is the recipe's own output directory.

The new files go to `artifacts/reproduce/` in the work directory, or to `--out-dir`. The caches
are off, unless you pass `--with-caches`.

Each output is `identical`, `differs`, `missing` or `not comparable`. The command succeeds only
if every output is identical. [Reproducibility](reproducibility.md) explains the
comparison, and what to pin so that an image can be rebuilt later.

## Verification

Five commands check a recipe or an image. Each one exits with an error if it finds a problem,
so you can use them in CI.

| Question | Command | What it needs |
| --- | --- | --- |
| Do the patches apply to the pinned sources? | `verify-patches` | The source trees |
| Does the kernel config generate correctly? | `verify-config` | The kernel source |
| Does the suite have every package, and can they be installed together? | `verify-packages` | The archive's package lists |
| Can the pinned commits still be fetched? | `verify-sources` | The network |
| Is a finished image complete and consistent? | `verify-image` | A finished build |

`verify-patches` and `verify-config` download any source tree they need and keep it in
`<root>/cache/sources`, where builds use it too. The kernel is large, so pass `--kernel-src`
if you have a checkout of it.

### verify-patches

```sh
boot2deb verify-patches turing-rk1/forky
```

`verify-patches` applies each patch series to its source, in a temporary checkout. It covers
the kernel, u-boot, FFmpeg, the media libraries and any application the recipe compiles:

```
verify-patches turing-rk1/forky: kernel series applies (34 patches) against rk3588-mainline-7.4 @ v7.4
```

It stops at the first patch that fails. With `--keep-going`, it skips that patch and tries the
rest. A patch can fail only because an earlier one was skipped, so run it again after each fix.

It reads the series from your `patches` checkout, including changes that you have not committed.
If the checkout is not at the commit in the lock, it prints a warning.

#### Another kernel version

`--kernel` tests the patches against a kernel that the lock does not name. The lock does not
change:

```sh
boot2deb verify-patches turing-rk1/forky \
    --kernel v7.5-rc3 --kernel-path ../linux --keep-going
```

`--kernel-path` is required, and must be a checkout of that version. A recipe with no kernel
patches refuses `--kernel`.

A series states the versions it covers, in `applies_to_kernel`. The command prints a note if the
version is outside that range, and tests the patches anyway. A release candidate counts as the
release it leads to, so a patch limited to `<7.5` is skipped for `v7.5-rc3`.

`update` and `build` compare the same range with the pinned version, for the kernel and for
u-boot. `update` prints a note and continues. `build` stops:

```
note: kernel v7.5 is outside series 'rk3588-accel' (declared >=7.4, <7.5) — a build
will refuse it. Verify it first, which needs no re-pin:
  boot2deb verify-patches turing-rk1/forky --kernel v7.5 --kernel-path <checkout> --keep-going
then widen applies_to_kernel in the series if it comes back clean, or retire the patches
it names.
```

[Moving a board to a newer kernel](../tutorials/newer-kernel.md) covers the whole process.

### verify-config

```sh
boot2deb verify-config turing-rk1/forky

# Also compare the result with another config.
boot2deb verify-config turing-rk1/forky --reference-config /path/to/.config
```

`verify-config` applies the patches, then generates the kernel's `.config` from its defconfig
and config fragments. It uses the same build root as a build. It fails if a symbol from a
fragment is missing from the result, or has another value.

With `--reference-config`, it fails if any `CONFIG_*` symbol differs from that file. A missing
fragment symbol is then only a warning.

A recipe that installs Debian's kernel has no config to check, so the command refuses it.

### verify-packages

```sh
boot2deb verify-packages turing-rk1/forky
```

`verify-packages` checks the recipe's packages against the archives that a build would use. It
downloads only their package lists. It checks two things:

1. Every package that the recipe lists is in an archive.
2. Every dependency can be satisfied, with no conflict between packages.

The second check runs only if the first one passes.

| Output | Meaning | Fails |
| --- | --- | --- |
| `MISSING` | No archive has the package | Yes |
| `UNSATISFIED` | No archive has a dependency | Yes |
| `CONFLICT` | Two of the packages cannot be installed together | Yes |
| `provided` | Another package can take this one's place | No |
| `built` | This build compiles the package | No |
| `local` | This build supplies the dependency | No |
| `note` | A layer has packages for a suite that no recipe builds. It might be a typing error | No |

For example:

```text
UNSATISFIED: jellyfin-server requires libicu76, and no configured archive offers it
             and no base layer supplies it
CONFLICT : exim4-daemon-light 4.98-1 states Conflicts: mail-transport-agent, which names postfix 3.9.1-1
```

For a conflict, remove one of the two packages, or the package that depends on it.

A `local` dependency is matched by name only, so its version is not checked. For a package in
`[[extra_debs]]`, the name comes from the file name, `<package>_<version>_<arch>.deb`. A file
with another form of name is not recognized, and the dependency is reported as `UNSATISFIED`.

### verify-image

```sh
boot2deb verify-image turing-rk1/forky

# Several builds, with one exit status.
boot2deb verify-image asus-c201/forky h96-max-m9/forky turing-rk1/forky
```

`verify-image` checks a finished image without a board. Run it before you flash. It does not
need root and does not change the image. An `.xz` or `.gz` image is decompressed to a temporary
file beside it, so the disk needs room for that.

It first checks that the newest build of the recipe succeeded and was a full build. If not, it
reports that and stops. It then checks these things:

| Part | Check |
| --- | --- |
| Records | The image, the disk inside it and the `.plan` file have the digests that the build recorded, and the archive records are complete |
| Partition table | It is valid, and the disk has the recorded size. On a GPT disk, both copies agree |
| Root filesystem | It fills its partition exactly. The partition has the right type and identifier, the filesystem has the right UUID, and `/etc/fstab` refers to the disk's own partitions |
| Boot partition | The partition that the bootloader looks for is marked. An EFI or Raspberry Pi boot partition is valid and has the files it needs |
| Seed partition | It has the name or type that the board looks for, and a valid FAT volume with `seed.txt` |
| Kernel partition | On a `depthcharge` board, the first one has a signed kernel that starts this image. The spare one is empty |
| Bootloader | On a Rockchip board, the bootloader files are in place and unchanged |
| Free space | An image with a `fit` size has the free space that was asked for |
| Files | The root filesystem has exactly the files in its [file manifest](reproducibility.md#the-rootfs-file-manifest) |
| Packages | Each package that the build compiled passes the [package checks](#package-checks) |
| Published outputs | Files listed in `recipes/<recipe>.outputs` are identical, if the recipe has [that record](reproducibility.md#the-release-ritual) |

### verify-sources

```sh
boot2deb verify-sources turing-rk1/forky
```

`verify-sources` asks each upstream whether it still has the commit in the lock. You can give
it several recipes. A pin that they share is checked once:

```
turing-rk1/forky
  kernel       durable   v7.4 @ 87b69755cfd3
               tag v7.4
  patches      ephemeral main @ 22821f8eeb92
               tip of branch main (pin a tag for durability)
```

| Result | Meaning |
| --- | --- |
| `durable` | A tag points to the commit |
| `ephemeral` | The commit is on a branch, which can be rewritten |
| `ORPHANED` | No branch or tag has the commit, so a later build might not be able to fetch it |
| `skipped` | The check could not finish, for example because the network failed |

Only `ORPHANED` is an error. Run this from time to time on a lock that you intend to keep. To
find out if there is a newer version, use [`outdated`](#what-has-moved-upstream).

### patch import

```sh
boot2deb patch import https://patchwork.kernel.org/project/linux-rockchip/patch/NNNN/mbox/ \
  --series rk3588-accel --scope kernel
```

`patch import` downloads a patch, cleans it up and adds it to a series in your `patches`
checkout. See [Adding a patch](../contributing/adding-a-patch.md).

## Comparing two build points

`diff` shows what changed between two builds. Each side is a recipe, a `.lock` file or a
`.provenance.toml` file:

```sh
# Two recipes.
boot2deb diff turing-rk1/forky turing-rk1/media-accel-forky

# A recipe and an older version of its lock.
git show HEAD~5:recipes/turing-rk1/forky.lock > /tmp/old.lock
boot2deb diff /tmp/old.lock turing-rk1/forky

# Two images.
boot2deb diff a/turing-rk1-forky.provenance.toml b/turing-rk1-forky.provenance.toml
```

`diff` works offline. Its report has ten sections, and `--section` limits it to the ones you
name:

| Section | What it compares |
| --- | --- |
| `packages` | Installed packages. A *rebuilt* package has the same version and different contents |
| `kernel` | The kernel version, and its config symbol by symbol |
| `patches` | The patch series, and the patch files that changed |
| `sources` | Every other source, such as u-boot and FFmpeg |
| `blobs` | The Rockchip firmware files |
| `gpu-firmware` | The Raspberry Pi firmware files |
| `extra-debs` | Packages from outside the distribution |
| `rootfs` | The release, the timestamp of the files, and the checksum of the package list |
| `builder` | The boot2deb version, the host, and the state of the archives |
| `files` | Every file in the two root filesystems |

If a file does not contain what a section needs, the report says `not compared` and why. It
does not mean that nothing changed. The same line appears under a section when one side does
not record some of its values. For example, a `.lock` file does not record the kernel's flavor. `--json` lists those values as `unstated`, and `--section` limits the JSON too.

These sections need particular inputs:

- **Kernel config.** Both sides must be recipes. The report also says which fragment set each
  symbol. A recipe that installs Debian's kernel has no fragments to compare.
- **Patch files.** `diff` needs a `patches` checkout that has both commits.
- **Builder and files.** Both sides must be `.provenance.toml` files.
- **Packages.** Each side must be a `.provenance.toml` file, or have a package list that
  `build --save-manifest` wrote beside its lock.

In the list of patch files, `+` is added, `-` is removed and `~` is changed:

```
patches:
  patches:
    commit  39729e50f85e -> 22821f8eeb92
    rk3588-accel:
      +  media-accel/kernel/087-rkvdec-hevc-cache-every-short-term-rps-set.patch
      -  rocket/084-rocket-drv-fix-bo-mm-uaf.patch
      ~  media-accel/kernel/044-rkvdec-split-core-and-master.patch
  applied to kernel:
    patches digest  4e7b005ad353 -> 5020c618f4cf
```

The first part compares the `patches` repository. The second lists each source whose own patches
changed. A source that is not in it gets the same patches as before.

The `files` section uses the same signs:

```
files:
  + /usr/lib/aarch64-linux-gnu/libdav1d.so.7
  ~ /etc/shadow (size, sha256)
  ~ /usr/bin/ffmpeg (size, sha256)
```

`/etc/shadow` contains the password, so it differs between any two builds that generate one.

## Bill of materials

`sbom` lists what a finished image was made from, in SPDX 2.3 or CycloneDX 1.6 format:

```sh
# From a recipe's own build.
boot2deb sbom turing-rk1/forky --format spdx --out turing-rk1-forky.spdx.json

# From the provenance file that came with an image.
boot2deb sbom ./turing-rk1-forky.provenance.toml --format cyclonedx

# As part of a build, in both formats.
boot2deb build turing-rk1/forky --sbom spdx --sbom cyclonedx
```

| Component | How it is identified |
| --- | --- |
| Installed package | Name, version, sha256 and package URL |
| Source tree or patch series | Version and commit |
| Firmware file | sha256, and the commit it was fetched at |
| Package from outside the distribution | URL and sha256 |
| NuGet package in a .NET application | Name, version, sha512 and package URL |

A package URL says who built the package, because scanners use it to find security advisories:

| Package | Package URL |
| --- | --- |
| From the distribution | `pkg:deb/debian/...`, `pkg:deb/ubuntu/...` or `pkg:deb/raspbian/...` |
| Compiled by boot2deb, such as the kernel | `pkg:deb/boot2deb/...` |
| From a repository that a feature adds | The name of the repository, as in `pkg:deb/jellyfin/...` |

SPDX marks a source tree as `GENERATED_FROM`, because the image was built from it. It marks a
package that was only used to compile FFmpeg the same way. Everything else is `CONTAINS`.
CycloneDX says the same in each component's type and description, and gives such a package the
scope `excluded`.

`sbom` needs the image's `.provenance.toml` and `.pkgs.lock` files, side by side. An image with
a .NET application also needs the `.nuget.lock` file. All the files must be from one build:
`sbom` compares their checksums with the ones in the `.provenance.toml` file and stops if they
differ.

`sbom` prints a warning if the `.plan` file is missing or is from another build. The output then
leaves out which source package each package came from. It also lists the packages of an added
repository as the distribution's.

boot2deb does not record licenses, so every license is `NOASSERTION`.

The output is the same each time, except for its creation time. Set `SOURCE_DATE_EPOCH` to fix
that too.

## Where the size went

`size` shows which packages take up the most space:

```sh
# The largest packages.
boot2deb size turing-rk1/forky

# Every row, with the packages of each source package added together.
boot2deb size turing-rk1/forky --by source --top 0

# From the plan that came with an image.
boot2deb size ./turing-rk1-forky.plan
```

With `--by source --top 3`, the report looks like this:

```
size build/asus-c201/mainline-forky/artifacts/asus-c201-mainline-forky.plan — by source package

  1. linux-upstream    46.6 MiB   11.0%     1 pkg
  2. glibc             45.1 MiB   10.7%     5 pkg
  3. systemd           31.4 MiB    7.4%     8 pkg

total 422.8 MiB across 288 packages in 185 source packages
showing the top 3 of 185 rows (29.1% of the total) — pass --top 0 for all
```

| `--by` | One row for each |
| --- | --- |
| `package` (default) | Installed package |
| `source` | Source package |
| `archive` | Archive, with the packages that this build compiled in a row of their own |

The sizes come from each package's `Installed-Size` field, which is an estimate. The total does
not include the initramfs or the filesystem's own overhead, so the image is larger. Use the
figures to compare packages. If a package does not state a size, a note says how many there are.

`size` and `sbom` read a finished build. They cannot read the files of a build that an older
boot2deb made, if the format has changed since. Build the image again in that case.

## What has moved upstream

`outdated` shows which pins have a newer version. It changes nothing:

```sh
# Every lock, feature variants included.
boot2deb outdated

# Only these.
boot2deb outdated turing-rk1/forky h96-max-m9/forky
```

```
axis            status     detail
kernel          behind     v7.3.3 -> v7.3.11 (8 newer in this line); newest upstream v7.4 (9 newer)
u-boot          current    v2026.10
patches         tip-moved  branch main: tip moved 39729e50f85e -> 22821f8eeb92
rkbin:atf       current    rk3588_bl31_v1.56.elf
```

| Status | Meaning |
| --- | --- |
| `current` | The pin is the newest version, or its branch has not moved |
| `behind` | There is a newer version |
| `tip-moved` | The pin follows a branch, and the branch has moved |
| `unknown` | There was nothing to compare with. The detail gives the reason |

It checks these pins:

| Pin | Where it looks |
| --- | --- |
| Git sources and Raspberry Pi firmware | The repository's tags and branches |
| Rockchip firmware files | The directory of the firmware repository that the SoC layer specifies |
| A package fetched by URL | The directory that the URL is in |
| The .NET SDK | Microsoft's list of releases |

A `behind` pin can have two newer versions. The first is in the same line, such as the next
stable kernel, and usually works with the same patches. The second is the highest upstream
version. Run [`verify-patches`](#another-kernel-version) before you move to that one.

Only versions of the same kind are compared. A release is never compared with a release
candidate, or a Linux-libre kernel with an ordinary one.

`outdated` exits with status 0 even if pins are behind. To move the kernel, use
`update --kernel-ref`. To move a firmware file, a package or an SDK, change the config that
sets it and then run `update`.

## What a change affects

`affected` shows which builds a change to the config tree affects:

```sh
# Compare the working tree with a revision.
boot2deb affected origin/main

# Find the validated claims that are out of date.
boot2deb affected --claims
```

```
point                        changed inputs
turing-rk1/forky             fragments/soc/rk3588.config (+1 more)
turing-rk1/media-accel-forky fragments/soc/rk3588.config (+1 more)

the builder changed in 3 file(s) under crates, Cargo.toml, Cargo.lock: every build runs
different code, and which images that moves is not decidable from the files.
2 of 32 build point(s) reached; 30 unaffected.
```

A build is affected if a file that it reads was added, changed or removed. Files that are not
committed count too. These changes do not count:

- Comments and formatting in a TOML file.
- A recipe's own `[support]` table.

A change to boot2deb's own code can affect every build, so it is reported separately.

`--claims` checks each `validated` [support claim](config-model.md#support-claims). It compares
the config tree with the commit that the tested image was built from:

```
recipe           validated                   status  detail
asus-c201/forky  2026-07-14 at 7d1c6f5ec599  moved   arches/armv7.toml (+35 more); the builder changed in 185 file(s)
```

The status is `holds`, `moved` or `unknown`. If a claim has `moved`, test a new image and record
its commit, or change the claim to `expected`. A claim is `unknown` if the commit is not in your
clone, as in a shallow one. A recipe that cannot be read is skipped, and the output says why.

Both forms exit with status 0. In CI, use `--json` and read the result.

## Rebuild planning and cleanup

`why-rebuild` shows what the next build of a recipe will do. It works offline and builds
nothing:

```sh
boot2deb why-rebuild turing-rk1/forky
```

```
why-rebuild turing-rk1/forky (work build/turing-rk1/forky)
  kernel             rebuild  (kernel.reference: v7.3.3 → v7.4)  [artifact cache hit — compile skipped]
  uboot              reuse
```

Each line says two things:

- `reuse` or `rebuild` says whether the source tree can be used as it is. For `rebuild`, it
  shows the input that changed.
- `artifact cache hit` says that the compiled packages are in the [cache](#caches). The build
  does not compile them, even if the source tree has changed.

It does not predict the root filesystem, which depends on the package versions in the archive.
A `builder  blocks` line means that `build` will refuse to run, because your `boot2deb` program
does not match its source. Compile it again. `builder  warns` means that the source has changes
that you have not committed.

If your build uses `--no-artifact-cache`, `--patches-path`, `--snapshot` or `--userspace`, pass
the same flags to `why-rebuild`.

### Removing build files

```sh
# Show what would be removed, and its size.
boot2deb clean turing-rk1/forky --dry-run

# Remove the recipe's work directory.
boot2deb clean turing-rk1/forky
```

> [!CAUTION]
> With no selector, `clean` removes the whole work directory. That includes `artifacts/`, with
> your images and their password files. Copy anything you want to keep.

A selector removes only part of it:

| Selector | What it removes |
| --- | --- |
| `--cache` | The root filesystem cache |

`clean` waits for any other command that is using the work directory, including an open `shell`.

It only removes a directory that `build` marked as its own. `build` marks a work directory
that is new or empty. If you point `--work-dir` at a directory with files in it, `build` uses it
but does not mark it. `--force` turns that check off.

> [!CAUTION]
> With `--force`, `clean` removes whatever directory `--work-dir` points to. Check the path with
> `--dry-run` first.

### Sweeping the shared caches

All recipes share the caches in `<root>/cache`. These selectors do not take a recipe, and refuse
one:

```sh
boot2deb clean --sources --artifacts --kconfig --dry-run
```

| Selector | What it removes |
| --- | --- |
| `--sources` | Downloaded sources, patches and firmware that no lock uses |
| `--artifacts` | Compiled packages that no lock uses |
| `--sandbox` | [Build roots](reproducibility.md#build-roots) that no lock uses |
| `--packages` | The `.deb` files that were downloaded to make roots and images |
| `--kconfig` | The work files of `verify-config` |
| `--all-caches` | The whole `cache/` directory |

The first three are for routine use, such as after moving to a new kernel. After `--all-caches`,
the next build downloads and compiles everything again.

`clean` reads every lock to find out what is in use. If it cannot read one, it stops and removes
nothing.

Sources, patches, build roots and packages that another command is using stay. `--all-caches`
removes nothing while a command is using them.

> [!CAUTION]
> Pass the same `--overlay` flags that you build with. Without them, `clean` does not see the
> locks in your overlay, and removes the files that they use. The output says how many locks it
> read.
