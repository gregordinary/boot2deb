# CLI

This page explains what the commands are *for*. The exhaustive list of every flag on
every command is [Every flag](cli-flags.md), generated from the binary so it cannot
drift. `boot2deb <command> --help` answers the same question per command.

The binary is `boot2deb`, installed with `cargo install --locked --path crates/cli` (see
[Getting started](../getting-started.md)). To work from a checkout without installing,
prefix each command with `cargo run -p boot2deb-cli --`. It defaults `--root .`, so run
it from inside `boot2deb/` (or pass `--root`).

Five global flags apply to every command: `--root <dir>` (the config root),
`--overlay <dir>` (an out-of-tree config overlay, repeatable — see
[Overlays](overlays.md)), `--json` (machine-readable output), and `--quiet`/`--verbose`.

`--root` moves everything, not just where config is read from. A run's durable
state is anchored to the config root:

- The build scratch (`<root>/build/<recipe>`).
- The artifact, patches, extra-deb and verify-tree caches (`<root>/cache/...`).
- The default `patches` checkout (the root's sibling `../patches`).

So `--root
boot2deb why-rebuild turing-rk1/forky` from the parent directory inspects the same
trees a run from inside `boot2deb/` builds into. An explicit `--work-dir` or
`--patches-path` is taken as given, relative to the current directory.

## How much a build prints

A build's event stream contains two very different volumes: what each stage *decided*
(tens of lines) and what its subprocesses *printed* (tens of thousands). The default
shows the first, so a tens-of-minutes kernel compile stays readable:

| level | what you see |
| --- | --- |
| `--quiet` | artifact paths and errors only — what the command produced, nothing about getting there |
| *(default)* | step boundaries, coarse progress, each stage's own decisions, artifacts, errors |
| `--verbose` | the above plus every line `make`, `git`, and `dpkg-buildpackage` emit |

Reach for `--verbose` when a stage fails or hangs: it is the level that shows what the
failing subprocess actually said. When what it said is not enough, [`shell`](#shell)
puts you inside the root it said it in.

At the default level a build ends with where its time went:

```
timing:
kernel     12m04s  built
uboot      3.0s    restored
userspace  1m00s   partly restored
rootfs     4m31s   built
image      1m12s   built
total      18m02s
```

The second column is what makes the first readable. A three-second kernel step is
the artifact cache answering, not a fast compiler.

`restored` means every one of that step's outputs came back from the cache, and nothing
was compiled. `partly restored` is a step whose outputs cache one at a time, where some
were restored and some were built. The userspace stage is that shape: it builds several
`.deb`s, each with its own signature.

`total` is the command's own wall clock, so it exceeds the sum of the rows by
whatever the build does outside any step. The summary is suppressed under `--quiet`
and under `--json`, where the same numbers are part of each `step_finished` event.

A build that wrote an image closes with what to do with it:

```
next: write the image to /dev/sdX — confirm the device with `lsblk` first, since dd
      overwrites it whole
      xzcat build/turing-rk1/forky/artifacts/turing-rk1-forky.img.xz | sudo dd \
        of=/dev/sdX bs=4M status=progress conv=fsync
```

The paths are the files the run actually produced. A `--compress none` build therefore
hints the raw `.img`, and a `split` build hints both halves with the medium each goes to.

The pipe matches the container: `xzcat` for a `.xz` and `zcat` for a `.gz`. Where a
build asked for both (`--compress xz,gz`) the hint names the one asked for first.
`/dev/sdX` is a placeholder in every case, since a build cannot know which disk is
meant. A real device node in a copy-pasteable `dd` line is how the wrong disk gets
overwritten. Boards with a flashing route of their own (the RK1's `tpi`, a Chromebook's
recovery media) document it on their [board page](../boards/turing-rk1.md).

## Machine-readable output

`--json` gives a machine form to the commands a script consumes:

| command | `--json` form |
| --- | --- |
| `list-*` | one JSON array, where an unreadable entry is included as `{"name", "error"}` |
| `resolve` | the fully resolved build as one JSON document. Everything only an *image* has — the kernel, suite, rootfs set, localization, account, out-of-tree modules, media-accel sources — is nested under `image`, which is absent on a `deliverable = "uboot"` recipe |
| `doctor` | host facts, every check with its status and remedy, the trust anchors with each key's `expires` and `warning`, and a `result` |
| `verify-patches` | per axis: how many patches applied, and every one that did not |
| `verify-config` | the merge or parity verdict, with each differing `CONFIG_*` |
| `verify-sources` | per pin: its durability class and the detail behind it |
| `verify-packages` | the present / provided / missing split, plus the names this build produces itself |
| `verify-image` | per point, every checked image invariant with its detail and verdict, plus a `result` per point and for the run |
| `diff` | every section's comparison as one document, with the per-series patch-file deltas under `patch_files` |
| `outdated` | per recipe, every pin with its `kind` and verdict flattened in — `status` plus the newer release or moved tip behind it |
| `affected` | the changed paths, the builder's own changes, and per reached point the inputs that changed. Under `--claims`, per validated claim a `status` of `holds`, `moved` or `unknown` |
| `why-rebuild` | per node, both verdicts, what moved, and the full artifact-store keys its restore reads |
| `size` | the whole rollup: every row with its weight and package count, plus the totals. Untruncated, whatever `--top` says |
| `build` | NDJSON — one object per line, tagged by its `event` field (`step_started`, `progress`, `log`, `artifact`, `step_finished`, `error`), with every produced artifact's path on an `artifact` event and each step's `duration_ms` + `outcome` (`built`/`restored`/`mixed`) on its `step_finished` |

Errors are still plain text on stderr, and the exit code is the result either way.
`--quiet`/`--verbose` do not apply under `--json`: the stream *is* the record of the
build, and a filtered record would be a wrong one.

A command with no machine form **rejects** `--json` rather than ignoring it, naming the
structured route to the same information where one exists. Those commands are `update`
and `clean`, `new-device` and `support-matrix`, and `patch import` and `sbom`. A global flag that silently did nothing would be a trap for exactly the scripted
caller it exists for.

The two commands that split reproducibility from upstream are `update` (the only one
that consults the network) and `build` (reads only the lock). See
[Config model](config-model.md) for that split.

## Inspection

```sh
boot2deb list-devices
boot2deb list-recipes
boot2deb list-kernels
boot2deb list-features
boot2deb list-kmods
boot2deb support-matrix
boot2deb resolve turing-rk1/forky
boot2deb resolve turing-rk1 --suite trixie --layout split
boot2deb doctor turing-rk1/forky
```

- **`list-devices` / `list-recipes`** enumerate the buildable targets. `list-recipes`
  shows each recipe's support claim, and flags any recipe with no committed lock as
  not-yet-buildable (run `update`).
- **`support-matrix`** prints that claim beside the exact pins the recipe's lock
  records: board, suite, kernel, and patch series. "Which patch series worked with
  which kernel, on what board" is therefore answerable without decoding a SHA.

  `--markdown` emits [the docs page](support-matrix.md) verbatim. Regenerate it after
  changing a claim or re-pinning a lock, since a test fails if the committed page is
  stale.
- **`list-kernels` / `list-features`** enumerate the valid values for the `--kernel`
  and `--feature` overrides. That is name, version or compatibility, and (for kernels)
  the patch series, so the override options are discoverable without reading the TOML tree.
- **`list-kmods`** enumerates the out-of-tree kernel-module sets a device's
  `device_kmods` can name, with the driver ref each tracks and the modules it ships.

  Unlike the two above this is not an override. It is what a new board consults to find
  out whether the driver for its Wi-Fi part is already declared. That saves writing a
  second declaration of it.
- **`resolve`** prints the fully merged build point without building, and runs the same
  local `preflight_config` coherence check the build does (geometry, fragment-file
  existence, feature compatibility, apt keyrings). Every selectable axis (`--kernel`,
  `--suite`, `--feature`, `--layout`, `--boot-method`, `--board`, `--bl31`, `--image-size`,
  `--locale`, `--locale-gen`, `--timezone`, `--keymap`) can be overridden, so you can
  see what a choice resolves to before committing it to config.

  It accepts a wider set than any command that can *build* the result, and says so when
  that matters. An override `build` does not take closes the printout with the recipe
  file to write, ready to paste.

  ```
  note: --suite is resolve-only — `build` reads that axis from the config its lock was
  resolved against, not from a flag. To build this point, write it down:
  recipes/turing-rk1/<leaf>.toml with
      device = "turing-rk1"
      suite  = "trixie"
  then `boot2deb update turing-rk1/<leaf>` to pin it.
  ```

  `--boot-method` is the one axis a recipe cannot express, since how a board boots is a
  property of the hardware. Its note therefore names a device file instead. See
  [Adapting a shipped recipe](../tutorials/adapting-a-recipe.md).
- **`doctor`** reports the host's tool-presence preflight and, for anything missing, the
  exact per-distro install command.

  With a target it asks only for what *that build* will invoke. A board that installs
  Debian's kernel and boots its own firmware compiles nothing, so it is not told to
  install a cross compiler. That keeps a genuinely missing tool from getting lost among
  requirements that do not apply. Bare, it runs the
  requirements every board shares (user namespaces, the `.deb` packaging tools, the
  vendored apt trust anchors), so it is useful before a recipe is chosen. Either way a
  missing required tool is a non-zero exit, so it gates CI. See
  [Getting started](../getting-started.md).

  Each trust anchor is listed with the date its keys expire. A signing key that has
  expired, or expires within 180 days, is a warning naming the keyring to refresh. It
  does not change the exit code, since the keyring does not say which of its keys an
  archive signs with.
- **`cli-reference`** prints [Every flag](cli-flags.md) — the whole argument surface,
  generated from the command tree. `--markdown` regenerates the committed page, and a
  test fails when it goes stale.
- **`completions <shell>`** and **`man`** print a shell completion script and the
  `boot2deb(1)` man page on stdout, generated from the same command tree. They install
  nothing: where those files belong is the packager's call.

  ```sh
  boot2deb completions bash > ~/.local/share/bash-completion/completions/boot2deb
  boot2deb man > ~/.local/share/man/man1/boot2deb.1
  ```

## Scaffolding

```sh
# Interactive on a terminal: menus over the valid SoC / boot-method / kernel / feature
# choices, then writes devices/<name>.toml + recipes/<name>/<suite>.toml.
boot2deb new-device my-board

# Scriptable: take every value from flags (required: --soc), no prompts.
boot2deb new-device my-board --soc rk3588 \
  --feature media-accel-rockchip --non-interactive

# Scaffold into your own overlay tree instead of the shipped root:
boot2deb --overlay ~/my-boards new-device my-board --soc rk3588
```

**`new-device`** generates a device (and, unless `--no-recipe`, a matching recipe) from
the typed model. It offers only valid choices:

- The closed `Soc`/`BootMethod`/`Layout` enums.
- The kernels whose `supported_socs` include the chosen SoC.
- The features compatible with the SoC and arch.

It fills every derivable value, and leaves the four values it cannot validate as
best-effort suggestions marked `# TODO:`. Those are `uboot_defconfig`, `kernel_dtb`, and
the `[rkbin]` `atf`/`tpl` blobs. On a SoC whose layer declares a `[tfa]` source, it
also lists both BL31 providers in `supported_bl31`, with `rkbin` as the default.

It writes into the highest-precedence `--overlay` when one is given (the third-party
path), else the primary root. It then resolve-checks the result and prints exactly which
values you still have to research. It refuses to overwrite an existing file without
`--force`.

The generated files resolve immediately, which proves the layer composition. The
`# TODO:` values are the ones that fail *late*, at the u-boot or kernel build, if left
wrong. Verify them before `update`/`build`. See
[Adding a board](../contributing/adding-a-board.md).

## update

```sh
boot2deb update turing-rk1/forky --kernel-ref v7.1.1
```

Resolves upstream refs to commits and pins the firmware blobs, writing
`recipes/<device>/<leaf>.lock`. This is the **only** command that consults upstream.
`build` reads only the lock, so a build is reproducible from its committed pins.

A Rockchip board's firmware blobs are the rkbin blobs, and a Raspberry Pi's are its GPU
firmware. Either pin is a commit of the firmware repository plus each file's sha256.

The lock also records the rootfs's `source_date_epoch`, the time every rootfs timestamp
takes. An `update` that moves a pin sets it to the current time. One that moves nothing
keeps the previous value, so it rewrites the lock byte for byte.

For an [application a feature compiles](config-model.md#applications-a-feature-compiles)
from .NET, `update` also runs one NuGet restore with the network. It writes the packages
that restore needed to a sidecar beside the lock, `<leaf>.<app>.nuget.lock`, which the
build then restores from offline. It stands up the cross root to do that, so the first
such `update` on a host bootstraps one.

One flag is worth calling out:

- **`--feature <name>`**, repeatable, pins a [feature
  selection](config-model.md#a-feature-selection-is-a-build-point-not-a-new-recipe)
  as a *variant* of the recipe. Everything but the features comes from the recipe,
  and the lock is written beside it as `<leaf>+<feature>...lock`. A variant's first
  `update` inherits the recipe's pins, so it needs no `--kernel-ref`.

Each fetched tree with a declared ref has a flag that pins another one, and a lock
pinned to a bare commit keeps it. The bootloader's are `--uboot-ref` and, for a recipe
whose BL31 provider is `tfa`, `--tfa-ref`.

An example:

```sh
boot2deb update turing-rk1/forky --feature media-accel-rockchip --feature jellyfin
# wrote recipes/turing-rk1/forky+media-accel-rockchip+jellyfin.lock
```

## build

```sh
boot2deb build turing-rk1/forky
```

Builds the recipe from its lock. It compiles the kernel, u-boot, userspace, ffmpeg and
any application a feature declares. It then bootstraps the rootfs and writes the
bootable disk image.

Several points build one after another with the same flags:

```sh
boot2deb build --keep-going asus-c201/forky h96-max-m9/forky turing-rk1/forky
```

A failure stops the run unless `--keep-going`, and a closing table says what happened to
every point. A flag that names one point's own paths or sources is refused with several
points: `--work-dir`, `--out-dir`, `--kernel-src` and the rest. So is `--json`, whose
stream says nothing about which point an event belongs to.

Every build records how it ended beside its artifacts, in `<point>.build.toml`. The
record is written as soon as the point's lock has been read, marked `running`. When the
build ends it changes to `succeeded`, or to `failed` with the error it ended on. A build refused after that, by a
stale builder say, is recorded as failed too. `verify-image` reads it first, so it never
vouches for an image the newest build did not write.

Every stage but `dtb` also records its files in the point's artifact inventory,
`<point>.artifacts.toml`, since later stages and commands read them by name. Each entry
lists every file with its digest, and the lock it was built under. The rootfs's entry
adds the packages it installed from, and the image's entry its layout and the files it
was assembled from. A stage drops its entry when it starts, and writes it back only
once its checks passed. A rootfs whose solve the pinned manifest rejected is therefore
never listed.

The rootfs takes its local repository from the compile stages' entries: the `.deb`s
each one published under the current lock, each held to its digest. The ffmpeg stage
compiles against the userspace stage's entry the same way. A compile stage with no
entry for the current lock is an error naming the stage to run. A `.deb` that an
earlier build of another version left in the artifact directory is never installed.

An image-only run takes its rootfs tar and bootloader payloads from those entries. It
holds them to the current lock and to their digests, and refuses ones that fail either.
An explicit `--rootfs-tar` is used as given and recorded as external. The image stage also removes
the containers and other-layout images an earlier run left that this run did not write
again.

Notable flags:

- **`--feature <name>`**, repeatable, selects which lock to build — the one `update
  --feature` pinned. It does not re-resolve one, so a selection that was never pinned
  is an error naming the `update` line to run. Naming the reference directly is
  equivalent:

  ```sh
  boot2deb build turing-rk1/forky+media-accel-rockchip+jellyfin
  ```

  A variant builds in its own work directory under its own image identity, so it never
  overwrites the recipe's artifacts.

- **`--stage <node>`** runs a single node, and the default builds everything. The nodes
  are `kernel`, `dtb`, `kmod`, `uboot`, `userspace`, `ffmpeg`, `app`, `rootfs`, and
  `image`.

  `kmod` builds the board's out-of-tree module `.deb`s (its
  [`device_kmods`](config-model.md#out-of-tree-modules-are-their-own-layer))
  against an existing kernel tree, so a driver bump need not rebuild the kernel. A
  `--stage uboot` run also emits a standalone, directly-flashable `<point>-boot.img`
  (see below). Where the recipe's BL31 provider is `tfa`, the `uboot` node also builds
  TF-A, in the same cross root, and packs the `bl31.elf` it produces. A u-boot restored
  from the artifact cache builds no TF-A.

  Asking for a node this recipe does not *have* is an error naming why, rather than a
  silent no-op. `--stage kernel` on a board that installs Debian's kernel is that case.
- **`--layout combined|split`** overrides the image packaging. `combined` is one
  whole-disk image. `split` emits a bootloader-only image and a separate rootfs image
  for a two-medium install. This is lock-independent, changing only how the image is
  packaged rather than any pinned source. Only a boot method that *has* a bootloader can
  split it off.
- **`--image-size <size>`** overrides the image size the same way. The rootfs grows to
  fill its medium on first boot, so this bounds the *artifact*, not the installed system.

  It also takes the measured form. `--image-size fit+20%` builds the smallest image
  that holds the rootfs with a fifth of it free. That is the quickest way to find out
  how large a new board's image actually needs to be. See
  [An image size can be stated or measured](config-model.md#an-image-size-can-be-stated-or-measured).
- **`--refresh-rootfs`** forces a clean rootfs bootstrap instead of restoring the
  content cache. **`--no-artifact-cache`** forces every compile node to rebuild instead
  of restoring stored `.deb`s (see [Two caches](#two-caches-and-what-each-one-keys-on)).

- **`--credentials-group <group>`** makes the credentials file readable by that group as
  well as by you, mode `0640`. It suits a build run by one account and flashed by another.
  The group must be one you are in, and is checked before any stage runs. See
  [Handing the password to a group](../access.md#handing-the-password-to-a-group).

- **`--kernel-src`, `--uboot-src`, `--tfa-src`, `--ffmpeg-base-src`, `--userspace-src`,
  `--kmod-src`** redirect where a tree is *cloned from*, without changing what is built.
  The commit still comes from the lock, so a local checkout holding it makes the fetch
  near-instant and produces the same result.

  A SoC declares several userspace trees and a board several out-of-tree modules, so
  those two name the one they apply to. Both are repeatable:
  `--userspace-src mpp=../mpp-rockchip` and `--kmod-src aic8800=../aic8800`. A name the
  recipe does not build is an error rather than a silently ignored flag.

`build` takes none of `--kernel`, `--suite`, `--board`, `--locale`, `--timezone` or
`--keymap`. Those axes come from the config the recipe's lock was resolved against,
rather than from a flag. `resolve` accepts them so you can see what a choice resolves
to, and then says so. It names the recipe file to write if you want to build it. See
[Adapting a shipped recipe](../tutorials/adapting-a-recipe.md) for that path, and
[Locale, timezone, and keyboard](../localization.md) for the localization axes in
particular.

### Two caches, and what each one keys on

Nothing about a rebuild is obvious from the outside, so it is worth knowing which of
the two caches answers which question. `why-rebuild` reports both, per node.

**The rootfs cache** keys on the *solved package set*. A rebuild whose solve is
unchanged restores the bootstrapped tree instead of re-running the multi-minute
bootstrap. The key is the solved set rather than the requested one, so a moved mirror
resolves new versions and rebuilds automatically. A hit is never stale.

The first-boot password is applied after restore rather than cached. Every image still
gets its own generated credential, and a supplied hash never enters the cache. The
*rest* of the account policy is part of the tree and part of the key: the sudo drop-in and the authorized keys. Authorizing a
key or tightening `sudo` therefore rebuilds, rather than restoring a tree with the old
rules. `--refresh-rootfs` forces a clean bootstrap.

**The artifact cache** keys on each compile node's *full set of output-determining
inputs*:

- The source pins and patch series.
- The kconfig fragments' contents, and the defconfig.
- The identity of the root the stage compiled in.
- The build-dependencies it layered over that root.

On a hit, `build` restores that node's stored `.deb`s and **skips the compile
entirely**. That is the single largest optimization there is. It is the difference between
restoring a file and a 30-minute kernel cross-compile, or a 70-minute emulated ffmpeg
build.

It lives at `<root>/cache/artifacts`, outside any recipe's work dir. It therefore
survives `clean`, and is shared across work dirs and recipes. A freshly cloned checkout
with no build tree at all can still restore every `.deb` and compile nothing.

`clean --artifacts` prunes it to the entries some lock's build would still restore, and
`--all-caches` empties it. `--no-artifact-cache` on a build ignores it and stores
nothing.

Because the key covers every input that can change the output, a hit is sound. Two
builds that would produce different `.deb`s cannot share an entry.

### Every package is checked before the image installs it

The rootfs installs the build's own `.deb`s from a *trusted* local repository, so a
defect in one ships with nothing to say so. Before a package is recorded as input to
that repository, it is held to a set of structural rules. That holds for a package
compiled on this run and for one restored from the artifact cache:

| rule | what it refuses |
| --- | --- |
| `control-field` | a control file without `Package`, `Version`, `Architecture`, `Maintainer` or `Description` |
| `architecture` | an `Architecture` that is neither `all` nor the build's target |
| `foreign-elf` | an ELF object for another architecture, the shape a host binary in a cross-built package takes |
| `elf-in-arch-all` | an ELF object in an `Architecture: all` package |
| `owner` | a member not owned by root, the build user's id leaking into the package |
| `setuid`, `world-writable` | either mode bit, which no package of boot2deb's needs |
| `usr-local` | anything under `/usr/local`, which Debian Policy reserves for the administrator |
| `member-path` | a member path that is not `./`-relative or that steps through `..` |
| `empty` | a package that installs only directories |

Firmware under `/lib/firmware` or `/usr/lib/firmware` runs on another processor, and is
exempt from the two ELF rules. A failure names every finding in every package, and none
of the packages enters the repository. `verify-image` runs the same rules again over the
packages the rootfs recorded as its inputs.

### Rebuilding only the board DTB

`build <recipe> --stage dtb` compiles just the board's device tree in the
already-cloned, already-patched kernel tree and stages the `.dtb` — seconds rather than
a full kernel build. It is the bring-up loop for a board with its own `device_dts`
source: edit the `.dts`, rebuild the DTB, reflash. The result is byte-identical to the
DTB a full `--stage kernel` ships inside the `linux-image` deb.

### Standalone bootloader image

`build <recipe> --stage uboot` writes `<point>-boot.img` next to the raw
`<point>-idbloader.img` and `<point>-u-boot.itb`. `<point>` is the build point with its
`/` flattened (`turing-rk1/forky` → `turing-rk1-forky`).

That image is a small, GPT-less one holding just the bootloader at its offsets. It
needs no rootfs, so you can produce a flashable eMMC/SPI bootloader image without building
a whole OS. The `split` layout emits the same image as part of a full build. See
[Turing RK1](../boards/turing-rk1.md) for the eMMC-plus-NVMe workflow this serves.

## try

```sh
# Boot the built image twice under QEMU and assert the userland works —
# multi-user with no failed units, the first-boot password logs in, first-boot
# completes and does not re-run, and the on-image selftest passes.
boot2deb try turing-rk1/forky

# A supplied first-boot password: the plaintext's file, first line.
boot2deb --overlay ~/b2d-private try turing-rk1/forky --password-file ~/b2d-private/pw
```

`try` logs in with a generated password from the image's credentials file, and with a
[supplied](../access.md#supplying-your-own-password) one from `--password-file`. The flag
is required for a supplied password and refused for a generated one. Before booting,
`try` checks the password the build recorded against the one the recipe resolves to now,
and refuses with "rebuild" when they differ. The first login must force a password change
exactly when the image is configured to expire the password.

The step between `build` and `press`. It catches the image that flashes fine and is
quietly broken, such as a userland fault or a brick-on-second-boot. It catches it while
the fix is still a rebuild rather than a reflash-and-serial-console session. The
board kernel is not booted (the guest runs the suite's generic kernel as a
fixture) and no board hardware exists under `-M virt`, so this tests the
userland and only the userland. [Trying an image before flashing](try.md) has
the full contract, including what the two boots each assert and the fixture
kernel's mechanics.

## press

```sh
# Produce the distributable image file, verified.
boot2deb press turing-rk1/forky card.img

# The same, personalized per unit and previewed first.
boot2deb press turing-rk1/forky rk1-03.img --hostname rk1-03 \
    --ssh-key "$(cat ~/.ssh/id_ed25519.pub)" --dry-run

# Per-site additions re-assemble the image from the kept artifacts.
boot2deb press asus-c201/forky card.img --embed-image \
    --copy site.conf:/etc/myapp/site.conf
```

What a press produces is derived from the resolved build rather than from flags. A
`combined` build is one file, and a u-boot deliverable is its boot image. A
`split` build refuses a single positional output and names `--boot-out` +
`--rootfs-out`.

A plain press streams the existing artifact and verifies the file it wrote, by a digest
re-read and a partition-table compare. A press with `--copy`/`--deb`/`--embed-image`
re-assembles the image from the kept rootfs
tar. Such an image gets its own first-boot password, in a credentials file that
`--credentials-group` can share with a group, as on `build`. boot2deb does not write
devices — hand the file to `dd` or a real flasher.
[Producing images](../press.md) is the full story, including the seed keys and
the pressed-image provenance marker.

## seed

```sh
# Re-personalize an already-pressed image file without re-pressing it.
boot2deb seed rk1-03.img --hostname rk1-04 --wifi-ssid lab --wifi-psk '...'
```

No recipe: the seed partition is found by its GPT label, so the file is the
whole input. With no keys the seed resets to the empty template. Files only —
a card that is already written is re-personalized by editing `seed.txt` on its
`B2D-SEED` volume directly.

## shell

```sh
# A shell in the root the kernel compiles in.
boot2deb shell turing-rk1/forky --stage kernel

# Or one command in it, non-interactively.
boot2deb shell turing-rk1/forky --stage kernel -- make olddefconfig
```

When a compile fails, `--verbose` shows you what it printed. `shell` is the other way
in. It stands the stage's root up and hands you a prompt inside it. That root has the
same base tree, layered build-dependencies and mounts the compile had, and the same
environment and identity map.

You start in the stage's own tree. `make` re-runs verbatim, `ARCH` and `CROSS_COMPILE`
are already set for the kbuild stages, and you are `root`, as every command in these
roots is.

`--stage` names the root, and is required, because the point is entering a *particular*
one:

| `--stage` | the root | layered with |
| --- | --- | --- |
| `kernel` | the host-arch cross root | the kernel stage's build-deps |
| `uboot` | the same cross root | the u-boot stage's build-deps |
| `tfa` | the same cross root | nothing, since the toolchain is the whole of TF-A's build-deps |
| `kmod` | the same cross root | the kernel's, which is what an out-of-tree module build needs |
| `userspace` | the target-arch build sandbox | the userspace stage's shared build-deps, plus each named tree's own (`--userspace <name>`) |
| `ffmpeg` | the same target-arch sandbox | the suite's codec libraries **plus this build's own `librga`/MPP `.deb`s**, so run `--stage userspace` first |
| `packaging` | the host-arch packaging root | nothing — it is never layered |

The work dir is bound at its host path, so every stage's tree, scratch and output is
there. Edits you make inside are on the host when you leave. So are the config root's
kernel fragments and board device trees, which the kernel stage binds the same way.

Everything else you write goes into the session's own overlay, and is gone when you
exit. The root has **no network**, exactly as a compile does not. Everything a build
root needs is resolved before it is entered.

Two things to know about what you are entering. The layer is **re-staged, not
reattached**. A build root is discarded when its stage ends. What you get is the root
that stage's declaration produces, not the failed run's writable layer. What the compile
wrote into the *work dir* is still there, and what it wrote into `/usr` is not.

The session's layer is also staged under its own name. Opening a shell while a build of
the same recipe is running therefore does not disturb it.

The session's exit status is `boot2deb`'s own, so `shell <recipe> --stage kernel -- make
foo` in a script reports what `make` reported. It needs a terminal. `shell` relays yours
to a pseudoterminal inside the sandbox, and refuses rather than starting a session with
nothing on one end.

The terminal is allocated inside the sandbox, so `tty`, `who` and `GPG_TTY` name it.
Full-screen programs, job control and `tmux` work as on a console. Resizing your
window resizes the session's. A `^C` you type reaches the program inside. A `SIGINT` or
`SIGTERM` sent to `boot2deb` from outside ends the session, and a second one kills it.
Your terminal is restored however the session ends.

If the root has never been provisioned in this work dir, the first `shell` bootstraps
it. That is the same minutes a first build would take. Later ones reuse the tree.

## reproduce

```sh
boot2deb reproduce turing-rk1/forky --from ./published
```

Rebuilds an image from the **plan document** a previous build published, rather than
resolving the archive afresh. It takes every `build` flag and runs the same pipeline.
What differs is the rootfs, which installs the plan's exact package set by the digests
the plan records. It reads neither a `Release` nor a package index.

The lock pins sources, patches, and the builder. It cannot pin *which package versions
the archive served*, so the same lock a month later resolves a different userland. The
plan pins exactly that, and it is written beside every image as `<point>.plan`:

```
turing-rk1-forky.img.xz
turing-rk1-forky.provenance.toml
turing-rk1-forky.plan          <- the document reproduce replays
turing-rk1-forky.pkgs.lock
```

It is deb822 — the archive's own control format — so it reviews as a diff. Each stanza
names a package's version, architecture, sha256, pool path, and which archive it came
from.

A leading stanza per archive records the mirror that answered, the suite and components,
and the sha256 of the release body that was verified. It also records that release's
`Date` and `Valid-Until`, and the fingerprint of the key that verified it.

`--from` names the directory holding that document. It defaults to this build point's
own output directory, so re-running a build to check that it *is* reproducible needs no
flag.

The rebuild writes to `artifacts/reproduce/` under the work dir, or to `--out-dir`, and
never over the build it is judged against. Both caches are off, since a restored output
proves nothing about this run. `--with-caches` turns them back on.

When the build ends, every output the original's provenance manifest recorded gets a
verdict: `identical`, `differs`, `missing` or `not comparable`. An image contains its
first-boot password, so it is compared through its disk and its
[file manifest](reproducibility.md#the-rootfs-file-manifest). The partition tables must
agree, and the files must agree everywhere but in the content of `/etc/shadow` when the
password is generated. When both builds supplied the same hash with the same expiry,
`/etc/shadow` is compared too, and a changed password is reported as one.

A `differs` or a `missing` exits non-zero. `--json` adds one `reproduction` record after
the build's event stream.

The provenance manifest beside it is read for one advisory line: which boot2deb produced
the image, and how the running checkout compares. That is advice and never a gate. A
stamped commit is the commit at which the build worked, never the commit past which it
breaks.

**This moves the trust anchor, deliberately.** An ordinary build's package digests come
from an index whose own digest a signed release vouched for, so they chain to the archive
signature. A replay never reads that index, so the digests chain to the plan document
instead.

Each `.deb` is still verified against the digest the plan records, so a mirror serving
different bytes is caught. What nothing re-checks is that the plan describes a set the
archive ever offered. That trade is right for reproducing a published image and wrong
for a routine build, which is why it is reachable only through this command. `build` has
no flag for it.

**A recipe that compiles its own packages replays only if those compiles are
byte-reproducible.** The plan pins the sha256 of the kernel `.deb` that the original
build produced, and on a media-accel recipe those of `ffmpeg-rk`, `librockchip-mpp1` and
`librga2`. Those install from the build's own local pool like any other
package. Replay them and either the digests match, which proves the whole image
reproduced, or the install fails naming the package that drifted. The second outcome is
the honest one: it says this recipe is not yet reproducible, rather than quietly
producing a different image. A recipe that installs Debian's own kernel and compiles
nothing has no such dependency.

Pair it with a snapshot pin for the strongest form. The plan says which versions. The
lock's `snapshot.debian.org` timestamp keeps those versions *fetchable* after they rotate
off the live mirror. See [Reproducibility](reproducibility.md).

## Verification

Four read-only commands catch config mistakes before any compile. Each exits non-zero
on failure, so they gate CI as well as an interactive bring-up.

They share the reproducibility split. Every one reads the recipe's lock for its pins.
Any that needs a source tree **auto-fetches it at the locked commit** into a durable
cache. All four therefore work on a fresh clone with no hand-cloned trees.

### Which verify when

| What changed / what you want to be sure of | Command |
| --- | --- |
| Imported or edited a patch — does the series still apply to the pinned kernel and u-boot (and ffmpeg/userspace)? | `verify-patches` |
| Edited a `.config` fragment or the base defconfig — does the kernel `.config` still generate cleanly (and match a reference)? | `verify-config` |
| A lock is old — are its pinned commits still fetchable upstream, or has a branch moved out from under them? | `verify-sources` |
| Added a package to a layer, a feature, or a recipe — does the suite you build against actually contain it? | `verify-packages` |
| A build finished — is the image it produced internally consistent, before you flash it? | `verify-image` |

The first `verify-patches` or `verify-config` on a cold cache clones the kernel, and
linux-stable is large. If you already have a local checkout, point `--kernel-src` at it
(a git URL or path holding the locked commit) to make the fetch near-instant.
`--ffmpeg-base-src` and `--userspace-src` do the same for the other trees.
`verify-sources` never clones, and only queries the remotes.

`verify-packages` clones nothing either. It runs the read half of a package resolve: the
archive's `Release` and its package indexes, and then stops.

It runs that against the same archives a build would use. Those are the mirror the
lock's snapshot pins (or the live one), plus every repository the selected features
contribute. One pass answers every name at once, which is why it is cheap enough to run
per board over every recipe.

It is worth having as its own command because the resolver cannot answer it. A recipe
naming a package the suite does not contain fails at resolve time, deep in a build, after
every compile node has already run.

It fails badly, too. A top-level include naming nothing makes the *whole* set
unsatisfiable. The error therefore says the set could not be resolved, and never which
names were the problem.

Two kinds of name are reported rather than failed. A package the build **produces** is
set aside, since the archives are rightly silent about it. That is anything a
`requires_media_accel` feature contributes, which comes from the SoC's source trees
through the build's own local pool.

A name something else `Provides` is listed with its providers, because apt then has a
choice the recipe did not make.

Once every name is accounted for, it asks the second question: does the set **close**?
A package being in the archive says nothing about its dependencies being there, and the
difference matters more than it sounds.

A package whose dependency is absent still installs, because dpkg configures with
`--force-depends`. The build succeeds, the image flashes, and what breaks is `apt` on the
running board, for every package rather than the one at fault. Resolving the closure
here is what turns that into a line of output before anything compiles:

```text
UNSATISFIED: jellyfin-server requires libicu76, and no configured archive offers it
             and no base layer supplies it
```

Every refusal is reported, not just the first, because the list is what a user has to
correct.

The closure is also held to `Conflicts` and `Breaks`, as apt holds an install to them.
Two packages the set would install that cannot be installed together fail the recipe,
each pair on a line of its own. Neither package is missing, so the remedy is to drop
one of them, or the package that pulls it in:

```text
CONFLICT : exim4-daemon-light 4.98-1 states Conflicts: mail-transport-agent, which names postfix 3.9.1-1
```

The closure runs only when the name check passed. A name the archive does not
contain refuses its own dependency group as well, and reporting that twice would bury
whatever else was found.

The same blind spot applies here as above, and the check accounts for it rather than
crying wolf. A dependency satisfied by a package this build produces, or by one of the
recipe's pre-built `[[extra_debs]]`, cannot be seen by a resolve. Neither is in an
archive, and the local pool does not exist until a build runs. Such a refusal is reported
as a note and does not fail the recipe:

```text
local : jellyfin-server requires libicu76 — supplied by this build, not by an archive
```

An `extra_debs` name comes from its filename (`<package>_<version>_<arch>.deb`). Reading
it out of the file would mean downloading and unpacking every pin, which is the one thing
this command promises not to do.

A filename that does not follow the convention explains nothing, and the refusal it
would have covered is reported. That is the safe direction for a heuristic.

Only the *name* is matched, never a version constraint. A local `.deb` is pinned by
digest, and this cannot know what version is inside it, so the constraint stays the
build's problem.

A resolution stopped that way has no closure size, and the output says that instead of
printing zero. Under `--json`, `closure.installed` is `null` in that case, `refusals`
contains what the recipe must correct, and `supplied_locally` contains what the check could
not see.

#### The free prerequisite: does the series even claim this version?

Before any of those, there is a question that needs no source tree at all. It asks
whether each composed series' declared envelope admits the version being pinned. It is
pure metadata, so `update` and `build` both ask it for free:

- **`update`** says so at pin time and keeps going, because pinning the new version is
  the first step of adopting it. Bumping onto a kernel the series predates is exactly
  the routine move that hits this.
- **`build`** refuses, before cloning anything. The compile nodes ask the same
  question, but only once the tree is on disk. That is a minute of network for an answer
  that was already in the manifests.

Each axis is asked about its own version: `applies_to_kernel` against the pinned kernel
tag, `applies_to_uboot` against the pinned u-boot tag. A u-boot series makes no claim
about a kernel, so the two never gate each other.

On the kernel axis both name the `verify-patches --kernel` line to run next. That
ordering is the point. The cheap check tells you a series makes no claim about your
kernel, and the expensive one tells you whether it would have worked anyway.

```
note: kernel v7.5-rc5 is outside series 'rk3588-accel' (declared >=7.4, <7.5) — a build
      will refuse it. Measure it first, which needs no re-pin:
  boot2deb verify-patches turing-rk1/forky --kernel v7.5-rc5 --kernel-path <checkout> --keep-going
then widen applies_to_kernel in the series if it comes back clean, or retire the
patches it names.
```

u-boot has no `--kernel` equivalent, since there is no "verify against a u-boot the lock
does not pin" mode. Its advisory therefore points straight at the claim:

```
note: u-boot v2027.04 is outside series 'rk3576-display' (declared >=2026.01, <2027.01) —
      a build will refuse it. Verify it first, which needs no re-pin:
  boot2deb verify-patches h96-max-m9/forky --keep-going
then widen applies_to_uboot in the series if it comes back clean, or retire the patches
it names.
```

u-boot's `vYYYY.MM` tags are zero-padded, and both sides of a range accept that
spelling: `applies_to_uboot = ">=2026.01, <2027.01"` matches the tag `v2026.04` as
written.

### verify-patches

```sh
# Dry-run every locked patch series against its source tree with `git am --3way`,
# hard-erroring on the first patch that does not apply. Omit the checkouts and each
# tree is auto-fetched at its pin.
boot2deb verify-patches turing-rk1/forky

# Every patch axis is covered: kernel, u-boot, and each compiled app's two trees.
# A u-boot-only recipe verifies its u-boot series...
boot2deb verify-patches rk3576-generic/loader

# ...and a recipe with both reports each at its own version:
#   kernel series applies (14 patches) against rk3576-mainline-7.4 @ v7.4
#   uboot  series applies (6 patches) against u-boot @ v2026.04
boot2deb verify-patches rk3576-evb1-v10/forky

# Fast path when you already have a local kernel checkout:
boot2deb verify-patches turing-rk1/forky --kernel-src ../linux

# "Would this series survive 7.4?" -- asked against a kernel you have not adopted,
# reporting every boundary at once rather than stopping at the first.
boot2deb verify-patches turing-rk1/forky \
    --kernel v7.4 --kernel-path ../linux --keep-going
```

#### Asking about a kernel you have not adopted

`--kernel <version>` verifies against a kernel the lock does not pin, and **leaves the
lock alone**. That ordering matters. Without it, finding out whether a series survives a
new kernel means re-pinning to that kernel first. That mutates state before knowing
whether the answer is yes, which is backwards for the one command whose job is finding
out.

Because the lock pins no commit for a kernel it does not name, a candidate needs
`--kernel-path` pointing at a checkout already at that version. Three rules shift on this
path:

- **The declared envelope does not gate the run.** A series is asked about 7.5 exactly
  while its `applies_to_kernel` still says `<7.5`. Refusing an out-of-envelope
  candidate would answer the question by assuming it. The only way past would be to
  widen the claim first, which is the very thing being tested.

  So the run reports that the kernel is outside the envelope and measures it anyway, and
  what `git am` does is the answer. A clean result is the *evidence for* widening the
  envelope, not a claim that it already covers that kernel.

  On the locked path an out-of-envelope kernel stays a hard error. There the series
  really would be applied to a kernel it makes no claim about. Per-entry
  `kernels` ranges still narrow the series, so a patch already marked obsolete at the
  candidate drops out rather than counting as a failure.
- **A release candidate is answerable.** By semver's rule `7.5.0-rc3` satisfies neither
  `<7.5` nor `>=7.5`, so a release-only range rejects every RC.

  That strictness is right for a build, since a series' envelope is a claim about
  *released* kernels. It is wrong here, where an RC is exactly the tree you want to
  measure. On the candidate path an RC is matched as its base release, and the build path
  stays release-strict.
- **`--keep-going` reports every failure in one pass.** A single boundary frequently
  spawns adjacent ones, because reworking a patch shifts the context every later patch
  applies against. Stopping at the first turns that into serial discovery: fix, re-run,
  find the next, re-run.

  Each failing patch is skipped so the rest still get measured. A batch report therefore
  shows the *shape* of the damage rather than a final verdict, and a rework can still
  change what comes after it.

`--kernel-path` / `--uboot-path` / `--ffmpeg-path` / `--userspace-path` are all
**optional**. An omitted tree is auto-fetched at its locked commit (ffmpeg and userspace
only when the series includes patches for that scope).

The `--kernel-src` / `--uboot-src` / `--ffmpeg-base-src` / `--userspace-src` flags
override the fetch *source*. That is a git URL or local path used in place of the
configured upstream. The first three have the same names and meaning as `build`'s, and
the last names the patched tree's source.

The tree is still checked out at exactly the locked commit. Those flags are consulted only on the
first materialization, and ignored when the matching `--*-path` is given.

The `patches` checkout is resolved the way `build` does. It takes an explicit
`--patches-path`, else `../patches` if present, else an auto-fetch at the pinned commit
from the repo the lock's pin names.

`--kernel` is kernel-axis only. A recipe that pins no kernel patch series rejects it
rather than quietly verifying its u-boot series and reporting a green that answers
nothing.

### verify-config

```sh
# Generate the kernel .config (base defconfig + fragments, via merge_config.sh) on the
# patched kernel tree and report the merge. Omit --kernel-path and the tree is fetched
# and the kernel patch series applied for you.
boot2deb verify-config turing-rk1/forky

# Assert byte-identical CONFIG_* parity against a reference config as well:
boot2deb verify-config turing-rk1/forky --reference-config /path/to/.config
```

`--kernel-path` is optional. Omitted, the kernel is auto-fetched at its pin and the
kernel patch series applied before the config run. `--kernel-src` supplies a local fetch
source the same way as `verify-patches`. With `--reference-config`, the run additionally
fails on any `CONFIG_*` difference from the reference.

### verify-image

```sh
# Hold a finished image to the invariants that are checkable without a board.
boot2deb verify-image turing-rk1/forky
boot2deb verify-image turing-rk1/forky --out-dir /path/to/artifacts

# Several points, one exit status: the form a gate pass checks its builds in.
boot2deb verify-image asus-c201/forky h96-max-m9/forky turing-rk1/forky
```

The off-board half of the hardware gate, and the last thing worth running before a flash.

It first reads the point's [build record](#build). The artifact directory holds whatever
the last build to finish a stage left there. Only the record says whether the newest
build of the point was a whole one that succeeded. A failed or unfinished build is not,
and neither is a later `--stage kernel` run. Either is the point's whole report.
Every other check would be judging files the newest build did not write.

The image it checks is the one the point's artifact inventory, `<point>.artifacts.toml`,
names. That is the image stage's entry for the current lock, in the layout that stage
laid out. A split build's rootfs image is therefore found as readily as a combined one.
It is never a file picked by its name. Then, per image, it checks:

- That **the artifact is the bytes the build recorded**. A file changed since, or an image
  formatted from an external `--rootfs-tar`, ends the report there.
- That the provenance manifest records this artifact, with the same digest.
- That the plan document parses, and its digest matches what the provenance manifest
  records.
- That `[[archives]]` is well formed. That is the mirror plus the build's own pool. The
  pool is marked `local` and contains no mirror URL, since a per-run path is not
  portable provenance.
- That the disk is the length both records state.
- That **both copies of the partition table validate**: the primary strictly (header and
  entry-array checksums, every extent inside the disk), and the backup on the disk's last
  sector, agreeing with it.
- That the rootfs partition is the one with the image's root PARTUUID, whatever
  `--rootfs-label` called it, and has the Linux filesystem type.
- That **the ext4 filesystem is exactly its GPT partition**, by the superblock on the disk
  and by the provenance.
- That the rootfs GPT entry is marked bootable, since U-Boot's `bootflow scan` looks
  only at marked partitions once any partition has the mark. Under the `efi` loader, the
  EFI system partition instead, which must also have the EFI system type.
- For a fitted `--image-size`, that the slack the recipe asked for actually survived
  into the shipped filesystem.
- Under `rockchip-rkbin`, that **the boot region holds the bootloader the image stage
  placed**. Each payload is read at its offset and held to the digest recorded for the
  file the stage consumed. A split build's boot image is held to the same record.
- That **the rootfs holds exactly the files its
  [file manifest](reproducibility.md#the-rootfs-file-manifest) lists**, every field of
  every path.
- Where the recipe commits an outputs record (`recipes/<recipe>.outputs`), that the
  artifact directory holds every file it names for this build host, byte for byte. See
  [the release ritual](reproducibility.md#the-release-ritual).
- Where the build compiles anything, that every `.deb` the rootfs installed from is its
  recorded bytes and holds to the
  [package rules](#every-package-is-checked-before-the-image-installs-it).

The filesystem and partition check is the one that matters most. Larger and it will not
mount at all, and smaller and the difference is wasted. It is checked on every image,
not only the fitted one, because it is the invariant the fit ordering exists to preserve.

Every structure is read by the code that *wrote* it, or by a strict reader of what the
writer produced. The check therefore cannot drift from the build by parsing the same
bytes differently. It needs no root, and changes nothing it verifies.

The disk checks read the image by offset, and every read is bounded by the disk. A
damaged image is therefore an error that says what is wrong with it. A `.img.xz` cannot
seek, so it is decompressed once into a sparse temporary file in the artifact directory.
A raw `.img` from `--keep-raw` is read in place. A failing invariant in any point exits
non-zero, and `--json` gives the whole run as one document.

### verify-sources

```sh
# Survey the durability of every source pin in the lock: for each, probe its configured
# upstream and report whether the commit is a durable tag, an ephemeral branch, or
# ORPHANED (no longer re-fetchable). Read-only: `git ls-remote` plus a bounded ancestry
# check -- no build, no checkout, no hardware.
boot2deb verify-sources turing-rk1/forky
```

`verify-sources` answers "will this lock still build a year from now?" An orphaned pin
(a branch force-pushed, a tag deleted upstream) exits non-zero, so a periodic run catches
a lock rotting before a build needs it. Capture a snapshot (`build --save-snapshot`) to
make the rootfs solve durable the same way.

It reads the same ref advertisement as [`outdated`](#what-has-moved-upstream), and
answers the other half of the question. This one is about whether a pin can still be
*fetched*, and that one about whether something *newer* exists. Neither implies the
other.

### patch import

`patch import` fetches a patch, normalizes it to canonical `git am`-ready mbox, and slots
it into a series — the first step of the patch-authoring loop. It is documented with its
full workflow (commit, re-pin, verify) on
[Adding a patch](../contributing/adding-a-patch.md):

```sh
boot2deb patch import https://patchwork.kernel.org/project/linux-rockchip/patch/NNNN/mbox/ \
  --series rk3588-accel --scope kernel
```

## Comparing two build points

```sh
# Two recipes.
boot2deb diff turing-rk1/forky turing-rk1/media-accel-forky

# One recipe against an older copy of its own lock — git supplies the older one.
git show HEAD~5:recipes/turing-rk1/media-accel-forky.lock > /tmp/old.lock
boot2deb diff /tmp/old.lock turing-rk1/media-accel-forky

# Two shipped images, from the provenance manifests beside them.
boot2deb diff a/turing-rk1-forky.provenance.toml b/turing-rk1-forky.provenance.toml
```

Each side is a **recipe name**, a path to a **`.lock`**, or a path to a
**`.provenance.toml`**. The two sides need not be the same kind. Everything it
reads is a document the build already wrote, so it runs offline and builds nothing.

Nine sections, in the order they answer the question:

| section | what it compares |
| --- | --- |
| `packages` | the solved manifest: added, removed, re-versioned, and *rebuilt* (same version, different `.deb`) |
| `kernel` | the pin — id, flavor, clone URL, ref, commit, package revision — and the requested kconfig, symbol by symbol |
| `patches` | series membership, each axis's ref and commit, and the patch **files** behind a moved commit |
| `sources` | every other pinned tree: u-boot with its package revision, the rkbin commit, the GPU firmware release, MPP, RGA, Mali, ffmpeg, each out-of-tree module |
| `blobs` | the rkbin pins, by sha256 |
| `gpu-firmware` | a Raspberry Pi's GPU firmware files, by name and sha256 |
| `extra-debs` | each pre-built `.deb` from outside the suite's archive, by URL or path: its sha256 and where it is staged |
| `builder` | which boot2deb ran, the host it cross-compiled from, and the archive state the rootfs resolved against |
| `files` | every file the image's rootfs holds: added, removed, and changed, with the fields that changed |

Narrow it with `--section`, which is repeatable. `--json` gives the whole report as one
document, with the patch-file deltas under `patch_files`.

**Unavailable is not unchanged.** A section neither side records says so rather than
reporting agreement:

```
builder: not compared — neither side records a provenance manifest, which is where
the builder and archive state are recorded
```

Which side is silent is named when only one is. You then know whether to go find the
other document, or accept that it does not exist.

The `files` section needs a provenance manifest on both sides. It reads the
[rootfs file manifest](reproducibility.md#the-rootfs-file-manifest) that each one
names, and a lock describes no image. It reports every difference, `/etc/shadow`
included:

```
files:
  + /usr/lib/aarch64-linux-gnu/libdav1d.so.7
  ~ /etc/shadow (size, sha256)
  ~ /usr/bin/ffmpeg (size, sha256)
```

That `/etc/shadow` line is the per-image first-boot password, which differs between
any two builds of a generated password. `reproduce` is the command that sets it aside.

Two sections answer more when you name a **recipe** than when you name a document.
The kconfig delta is one. A fragment set is resolved from the config tree, and no
document a build writes names it.

`diff` therefore reads the fragments a recipe's kernel merges, and reports each
differing symbol *with the fragment that set it*. Diffing two generated `.config` files
cannot do that. A distro-package kernel merges no
fragments at all, and that section reports itself unavailable rather than claiming
every symbol the other side enables is new.

The patch-file delta is the other reach outside those documents: it resolves a moved
patches-repo commit into named files by reading the `patches` repo.

```
patches:
  kernel:
    commit  adfdc19d7caf -> 659033b7e543
    rk3588-accel:
      +  rocket/088-rocket-drv-reset-before-iommu-detach.patch
      ~  media-accel/kernel/060-vepu580-rcawston-v3.patch
```

`+` added, `-` removed, `~` rewritten under an unchanged name. The last is the
case a membership comparison calls identical.

It needs a `patches` checkout containing both commits, from `--patches-path` or else the
config root's sibling `../patches`. Without one it reports "the commit moved, and here is
why the files could not be listed", rather than failing the rest of the comparison.

That section is what turns deciding whether a `validated` [support
claim](support-matrix.md) survives a kernel or patches bump from hand work into
reading a list.

## Bill of materials

```sh
# From a recipe's own published build.
boot2deb sbom turing-rk1/forky --format spdx --out turing-rk1-forky.spdx.json

# From an image someone handed you, by the provenance manifest that shipped with it.
boot2deb sbom ./turing-rk1-forky.provenance.toml --format cyclonedx

# Or write it as part of the build. Off by default; repeatable for both formats.
boot2deb build turing-rk1/forky --sbom spdx --sbom cyclonedx
```

**SPDX 2.3** and **CycloneDX 1.6**, both JSON, both from one internal model, so the two
documents state the same facts. What is in them:

| component | how it is identified |
| --- | --- |
| every installed package | name, exact version, sha256, and a `pkg:deb/debian/...` purl — containing `&upstream=<source>` where the source package is named separately |
| every pinned source tree | the ref and the exact commit — kernel, u-boot, the patch series, the media-accel trees, and each compiled app's tree, packaging tree and series |
| every rkbin blob | its sha256, and the rkbin commit it was fetched at as its download location |
| every GPU firmware file | its sha256, and the firmware commit it was fetched at as its download location |
| every externally-fetched `.deb` | its URL and sha256 |
| every NuGet package a compiled app ships | id, exact version, sha512, and a `pkg:nuget/...` purl |

The `upstream` qualifier is what ties the several binary packages of one source back to
the thing that was built. `libsystemd0`, `libsystemd-shared` and `systemd` are one
source package, and nothing else in the document says so.

It comes from the published plan beside the image. It is emitted only where the source
name *differs* from the binary package's own. That absence is how the ecosystem spells
"the source has this name".

An image handed over without its plan simply has no attribution. The SBOM is
complete without it, and a warning says what is missing rather than the command failing.

The one distinction worth reading is between what the image **contains** and what it was
**generated from**. A kernel source tree is compiled into the image, not installed in
it. SPDX says so with `CONTAINS` and `GENERATED_FROM`. CycloneDX has one relationship
kind, so it records the distinction in the component type and description instead.

**Licenses are `NOASSERTION`, deliberately.** boot2deb records no per-package license,
and synthesizing one by reading `/usr/share/doc/*/copyright` out of the rootfs would
produce a field that looks authoritative and is not. An honest absence is worth more to
a compliance scan than a wrong SPDX identifier.

**The document is reproducible.** Its identity is the SPDX `documentNamespace` and the
CycloneDX `serialNumber`. Both are derived from the solved manifest's digest, so two
SBOMs of one package set are byte-identical rather than differing in a random UUID.

The only field the image's own content does not determine is the creation timestamp,
which both formats require. Set `SOURCE_DATE_EPOCH` and the whole document is
byte-stable.

It reads a *published build*, not a recipe's lock. A lock says what an image would be
made of, and only a build says what one is. `sbom <recipe>` therefore reads the
`.provenance.toml` and `.pkgs.lock` beside that recipe's image, and says so if no build
has produced them yet. An image with a compiled .NET app also has the app's
`.nuget.lock` beside them, and the SBOM refuses to leave it out.

## Where the size went

```sh
# The heaviest packages in a recipe's published image.
boot2deb size turing-rk1/forky

# Rolled up by the source package that produced them, all rows.
boot2deb size turing-rk1/forky --by source --top 0

# Debian's packages against the ones this build compiled into its own pool.
boot2deb size turing-rk1/forky --by archive

# Or from a plan someone handed you with an image.
boot2deb size ./turing-rk1-forky.plan --json
```

Answers "why is this image 2.1 GiB" from the plan document a build published — the one
file that contains each package's `Installed-Size` and `Source`.

```
size build/turing-rk1/forky/artifacts/turing-rk1-forky.plan — by source package

  1. systemd       21.7 MiB   35.5%     3 pkg
  2. glibc         19.2 MiB   31.4%     1 pkg
  3. file          10.6 MiB   17.3%     1 pkg

total 61.2 MiB across 8 packages in 6 source packages
```

Three axes, because three are answerable from a plan:

| `--by` | one row per | what it is for |
| --- | --- | --- |
| `package` (default) | binary package | what is biggest |
| `source` | source package | attributing a source's several outputs to the thing that was built |
| `archive` | repository | separating what Debian shipped from what this build compiled |

**A fourth — which config layer asked for a package — is not answerable**, and the
command does not pretend otherwise. The plan records the *repository* a package came
from, not the layer that named it. Most of an image is transitive dependencies no layer
named at all.

**The figures are the archives' own estimates, not measurements.** `Installed-Size` is
what each package's builder computed over a staged tree, in the kibibytes Debian Policy
defines it in. It counts none of the filesystem overhead, the inodes shared by a hard
link, or anything the image gains after `dpkg`. That last covers the initramfs, the
`/boot` artifacts an install hook produces, and the ext4 metadata.

So the total is smaller than the image, and the report is for comparing rows against
each other rather than for predicting a card's occupancy. Policy also permits a package
to state no size at all. Those are counted apart rather than folded in as zero, and the
report says how many there were.

`--top` truncates the table and never the totals, so a partial view still states what it
is a view of. `--top 0` shows every row. `--json` prints the whole report, and a consumer
that asked for structure can slice it itself.

## What has moved upstream

```sh
# Every recipe in the tree, in one pass.
boot2deb outdated

# Or just the ones you are about to touch.
boot2deb outdated turing-rk1/forky h96-max-m9/forky
```

`outdated` is the read-only sibling of `update`: it says what a re-pin *would* find,
without writing a lock. It surveys every pin a lock holds, each against the listing its
upstream gives:

| pin | compared against |
| --- | --- |
| a git source, or a Raspberry Pi's GPU firmware release | the refs its remote advertises |
| an rkbin blob | the files of the directory its SoC layer names in `[rkbin.upstream]`, at the head of that table's `ref` |
| an `extra_debs` entry fetched by URL | the index of the pool directory the URL is in |
| a compiled app's .NET SDK | the SDK versions its channel has released |

For each it reports one of

| status | meaning |
| --- | --- |
| `current` | the pinned tag is the newest comparable release, or the pinned branch is still at the pinned commit |
| `behind` | newer releases exist — the next one in the pin's own line, and the newest upstream |
| `tip-moved` | the pin names a branch whose tip has moved, with both commits |
| `unknown` | nothing could be compared, and why — a bare-commit pin, a ref the remote no longer advertises, an upstream that could not be reached, or a `.deb` vendored in the config tree, which has no upstream to ask |

```
recipe                        axis     status     detail
turing-rk1/forky              kernel   behind     v7.1.6 -> v7.1.9 (3 newer in this line); newest upstream v7.3 (7 newer)
turing-rk1/forky              u-boot   behind     v2026.04 -> v2026.07 (1 newer release, none in this line)
turing-rk1/forky              patches  tip-moved  branch main: tip moved 659033b7e543 -> ed52b7fa4a3d
turing-rk1/forky              rkbin:atf  behind   rk3588_bl31_v1.51.elf -> rk3588_bl31_v1.56.elf (1 newer release)
```

Two figures because they are different moves. The **in-line** bump is the next stable
point release. It usually keeps the patch series inside its declared `applies_to_kernel`
envelope, and the kernel config where it was.

The **newest upstream** release usually does not, and is the one that wants a
[`verify-patches`](#verify-patches) run before it is pinned. A pin that is itself at the
newest release in its line reports only the wider move.

A release pin is never offered a **prerelease**. `v7.3-rc1` is not an upgrade from
`v7.1.6`, but a different question.

Nor is a pin compared across naming schemes. The Linux-libre `sources/v7.1.6-gnu` trees
and upstream's own `v7.1.6` live in the same repo, and their versions interleave. A
survey that mixed them would offer to swap a board's whole firmware posture as a point
release. The rule is that the pin states its own scheme, and only tags spelled the same
way are candidates. That is why no per-axis list of version patterns exists to fall out
of date.

A file pin follows the same rule. `rk3588_bl31_v1.51.elf` is compared with
`rk3588_bl31_v1.56.elf`, and never with `rk3588_bl31_primary_v1.60.elf`, a different
file of the same family. A pool `.deb` is compared with the same package for the same
architecture, in dpkg's version order. Its line is its upstream version, so a Debian
rebuild such as `76.1-4+b1` is the in-line move. An SDK's line is its feature band
(`10.0.4xx`).

The Raspberry Pi GPU firmware tags each release by date. `1.20260915` is compared with
the later `1.YYYYMMDD` tags, and every release is a line of its own.

Being behind is not a failure. `outdated` always exits zero. It is a survey, and
whether to move is a decision with hardware evidence behind it.

Its neighbour [`verify-sources`](#verify-sources) is the gate, and it asks the opposite
question. Not "is there something newer" but "is what the lock pins still fetchable at all".
A pin can be a durable tag and nine releases behind, or an ephemeral branch tip and
current.

Cost is one probe per **distinct listing**, not per pin. That is a `git ls-remote` per
remote and a blobless, depth-1 fetch per firmware directory. A pool directory or an SDK
channel is one HTTP read. The shipped recipes share a kernel repo, a patches repo and a firmware
directory, so surveying the whole tree is a handful of round-trips. Nothing is written.

A pin with no upstream to ask is a row too, `unknown` with the reason, so the survey
states everything it does not cover. A `.deb` vendored in the config tree is one. The
apt archive is pinned by the solved manifest rather than by a ref, and moves only when
someone changes the config, which [`diff`](#comparing-two-build-points) shows. A blob,
GPU firmware release, pool `.deb` or SDK that is behind moves by editing the config that
names it, after which `update` pins it.

## What a change reaches

```sh
# The build points a branch changes: compare the working tree against a revision.
boot2deb affected origin/main

# The validated support claims whose inputs have moved since their image was built.
boot2deb affected --claims
```

A build point's inputs are every file and directory its build reads from the config
tree. They are recorded while the same lookups `build` makes run. A new kind of input
therefore needs no second list kept in step with it. A change reaches a point when a changed
path is one of its inputs, or lies under a directory it walks. A path a lookup tried and
found missing counts too, since a file that appears there later changes what the
lookup finds.

The comparison is the working tree against the revision, untracked files included. A
config tree's loader walks directories, so a new overlay file is input the moment it
exists. TOML is compared as parsed documents, so a comment or a reflowed line changes nothing. A
recipe's own `[support]` table is not one of its inputs.

```
point                        changed inputs
turing-rk1/forky             fragments/soc/rk3588.config (+1 more)
turing-rk1/media-accel-forky fragments/soc/rk3588.config (+1 more)

the builder changed in 3 file(s) under crates, Cargo.toml, Cargo.lock: every build runs
different code, and which images that moves is not decidable from the files.
2 of 26 build point(s) reached; 24 unaffected.
```

A change to the builder's own source is reported once, apart from the points. It alters
what every build runs, and the files cannot say which images it moves.

`--claims` asks the question a [`validated` claim](config-model.md#a-recipe-declares-what-it-has-been-taken-through)
depends on. A validated claim names the commit its booted image was built from, and each
one is compared against that commit. `update` already warns when a re-pin moves a
claim's pins. This sees the rest: an edited fragment, overlay file or package list moves
the image as surely, and no lock records it.

```
recipe           validated                   status  detail
asus-c201/forky  2026-07-14 at 7d1c6f5ec599  moved   arches/armv7.toml (+31 more)
```

Both forms are surveys and exit zero, and a CI job gates on the `--json` document. The claim
form needs the history back to each claim's commit, so a shallow clone reports such a
claim `unknown` rather than comparing it.

## Rebuild planning and cleanup

```sh
# Explain, offline, what the next build will actually redo.
boot2deb why-rebuild turing-rk1/forky

# Remove a recipe's build scratch to reclaim disk or force a clean rebuild. --dry-run
# previews; --cache / --sandbox / --build-roots clean only that subtree.
boot2deb clean turing-rk1/forky --dry-run

# Drop the provisioned build roots (sparing the packaging root) so the next build
# provisions them against the archive as it stands now.
boot2deb clean turing-rk1/forky --build-roots

# Sweep the caches every recipe shares — no recipe to name. The routine one drops
# the auto-fetched checkouts and the stored outputs nothing pins any more, and
# verify-config's scratch.
boot2deb clean --verify-trees --artifacts --kconfig --dry-run
```

`why-rebuild` answers the question that decides how long a build takes, and it answers
it for [both caches](#two-caches-and-what-each-one-keys-on). Per compile node it reports:

- Whether the cloned-and-patched **source tree** is reused or rebuilt. It names the
  pinned input that moved when it will rebuild.
- Whether the **artifact cache** already holds that node's output, in which case the
  compile is skipped entirely.

The two are independent, and the second dominates. A node can rebuild its tree and still
compile nothing. The artifact store lives outside the work dir, so a fresh clone with no
tree at all can restore every `.deb`. Each verdict is computed by calling the same
function the build keys its own decision on, so the prediction cannot drift from what
happens next. It runs no build and touches no network.

```
why-rebuild turing-rk1/forky (work .../build/turing-rk1/forky)
  kernel             rebuild  (kernel.commit: kc1 → kc2)  [artifact cache hit — compile skipped]
  uboot              reuse
note: the per-node verdict is the *source tree*: whether the clone and patch run again.
      The compile itself is governed by the artifact cache ...
```

Pass `--no-artifact-cache` to see the prediction for a build that will not use the
store. Pass `--patches-path` / `--userspace <name>` to match a build that will use those.
`--json` gives each node's verdicts with the full store keys its restore reads.

`clean` removes only directories `build` created. Every work dir is stamped with a
`.boot2deb-work` marker, and an unmarked target is refused, so a mistyped
`--work-dir` cannot recursively delete an arbitrary tree. `--force` overrides the
check for a directory you are sure about.

`--build-roots` is the narrow selector, and the one to reach for when a build fails
with **`the <stage> build root does not satisfy its own dependencies`**. A build root
is provisioned once and cached. The packages layered over it are resolved against
the archive as it stands when the build runs.

The base's cache key covers the mirrors it bootstrapped from and the package set it
bootstrapped with, not the versions those resolved to. Nothing therefore invalidates the
tree when the archive moves underneath it, and an aged base cannot be told from a
current one by inspection. Dropping it is what clears the skew.

It sweeps the provisioned build roots, the `.lock` and `.pkgs` files beside each, and
the overlay layers staged over them. It spares the **packaging root**. That root is
never layered, since its contents are fixed at bootstrap, so it has no skew to hit.
`--sandbox`, which takes it too, charges a second bootstrap for nothing.

The two are mutually exclusive for that reason: they answer opposite questions about the
packaging root. Preview either with `--dry-run` to see the trees and their sizes.

### Sweeping the shared caches

Four durable stores live under `<root>/cache`, outside every work dir, and they are
what a checkout accumulates over months rather than over one build. Because they are
shared, the selectors that name them take **no recipe**:

| selector | store | what makes it reclaimable |
| --- | --- | --- |
| `--verify-trees` | `cache/verify-trees`, `cache/patches` | the checkouts no lock pins |
| `--kconfig` | `cache/kconfig` | all of it — `verify-config` scratch |
| `--artifacts` | `cache/artifacts` | the entries no lock's build would restore |
| `--all-caches` | `cache/` entire | all of it, pinned checkouts included |

`--verify-trees` and `--artifacts` are the routine ones, and the two selectors that prune
*within* a store rather than emptying it. Both auto-fetch caches are keyed on the commit
they hold, so liveness is decidable. A checkout whose commit no `recipes/*/*.lock` names
can only ever be re-fetched, never read back from, and is dead.

Re-pinning a kernel therefore strands the old tree the moment `update` writes the new
commit, and this is what collects it. The still-pinned checkouts stay, and they are what
makes `verify-patches` and `verify-config` start instantly.

Because a *narrower* pinned set would delete a live tree, a lock that will not parse
aborts the sweep instead of narrowing it. Nothing is removed until every lock in the
config tree has been read.

The artifact store is keyed on each node's output signature, and its liveness is decided
the same way. Every lock is resolved, and its compile nodes predicted exactly as
`why-rebuild` predicts them, once for every selection of the SoC's optional userspace
trees. An entry whose key no prediction asks for is never restored, and is dead. So is
one only a `--patches-path` co-dev build wrote, since no lock names that series. A lock
that does not resolve aborts this sweep too. A live entry deleted costs a recompile of
up to an hour.

The one narrowing that rule cannot catch is a missing `--overlay`. The locks are read
from the search paths. A sweep invoked without the overlays your builds use therefore
never sees their pins, and calls their checkouts dead.

Pass the same `--overlay` flags you build with. The run reports how many locks it read,
so a count short of the tree you know is the signal that something was left out.

`--kconfig` empties `verify-config`'s scratch, one work dir per recipe. Each holds a
provisioned cross root and an out-of-tree kbuild output dir, both re-created on the next
run. Each is also a base that ages against the archive exactly as a build root does.
Dropping them costs a re-provision, and frees the largest of the four stores after
the artifact cache.

A kernel re-pin strands every kernel, module and u-boot entry keyed on the old pins.
`--artifacts` collects them, and keeps what the current locks restore.

`--all-caches` takes the whole tree: the three above, the pinned checkouts, and the
pre-built `extra_debs` store. Everything there is reclaimable by construction, but
re-earning it costs a full re-fetch and a cache-cold rebuild. It is the answer to
"I need the disk back", not to routine housekeeping.
