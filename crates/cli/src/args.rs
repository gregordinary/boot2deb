//! The clap surface: the command tree, each subcommand's argument group, and the
//! value parsers that turn flag strings into the typed model. Pure, parsing and
//! validation only. The handlers in [`crate::commands`] own every side effect.

use crate::commands;
use boot2deb_core::lock::SnapshotMode;
use boot2deb_core::model::{
    Bl31Provider, BootMethod, Keymap, Layout, Loader, Overrides, SudoPolicy,
};
use boot2deb_core::series::Scope;
use boot2deb_engine::image::ImageCompression;
use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::path::PathBuf;

/// The `boot2deb` binary's argument tree: the global config-root/overlay/output
/// flags plus the subcommand.
#[derive(Parser)]
#[command(name = "boot2deb", version, about = "Device → Debian builder")]
pub(crate) struct Cli {
    /// Config root (the boot2deb repo dir holding devices/, socs/, ...).
    #[arg(long, global = true, default_value = ".")]
    pub(crate) root: PathBuf,

    /// Out-of-tree overlay directory holding your own devices/, socs/, kernels/,
    /// features/, or recipes/ files. Repeatable. Later overlays win, and any
    /// overlay wins over the shipped root. A layer with the same name is deep-merged
    /// last-wins, and one with a new name adds a target. Fragments/blobs/overlay trees
    /// an overlay ships are resolved along the same path.
    #[arg(long = "overlay", global = true)]
    pub(crate) overlay: Vec<PathBuf>,

    /// Machine-readable output. `list-*`, `resolve`, `doctor`, the `verify-*` commands,
    /// `diff`, `size`, `outdated`, `affected` and `why-rebuild` print a JSON document.
    /// `build` and `reproduce` stream NDJSON events (one JSON object per line, tagged by
    /// its `event` field, artifacts included) instead of the human rendering. A command
    /// with no machine form rejects the flag rather than ignoring it. Errors still go to
    /// stderr as text.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Print only what a command produced — artifact paths and errors — and none of
    /// its progress. Conflicts with `--verbose`. Ignored under `--json`, where the
    /// stream is the record.
    #[arg(long, short, global = true, conflicts_with = "verbose")]
    pub(crate) quiet: bool,

    /// Print every line the build's subprocesses emit (`make`, `git`,
    /// `dpkg-buildpackage`) as well as the step boundaries and each stage's own
    /// decisions. The default shows the latter only, which keeps a tens-of-minutes
    /// compile readable. Reach for this when a stage fails or hangs.
    #[arg(long, short, global = true)]
    pub(crate) verbose: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

/// The subcommands, each dispatched to its handler in [`crate::commands`].
#[derive(Subcommand)]
pub(crate) enum Command {
    /// List available devices.
    ListDevices,
    /// List available recipes.
    ListRecipes,
    /// List available kernel definitions (the `--kernel` override's valid values).
    ListKernels,
    /// List available rootfs features (the `--feature` override's valid values).
    ListFeatures,
    /// List available out-of-tree kernel-module sets (a device's `device_kmods`
    /// entries).
    ListKmods,
    /// Print the support matrix: each shipped recipe's support claim joined to the
    /// exact pins its lock records. Each lock is checked against its recipe as `build`
    /// checks it. One that does not match leaves the recipe out and is an error.
    SupportMatrix {
        /// Emit the `docs/src/reference/support-matrix.md` page verbatim, for
        /// regenerating it after a claim changes or a lock is re-pinned. Emits nothing
        /// when a lock does not match its recipe.
        #[arg(long)]
        markdown: bool,
    },
    /// Print the complete flag reference: every command's positional arguments and
    /// flags, generated from this command tree so it cannot drift from the binary.
    /// `--help` gives this for one command. This gives it for all of them.
    CliReference {
        /// Emit the `docs/src/reference/cli-flags.md` page verbatim, for regenerating
        /// it after a flag is added, removed, or re-described.
        #[arg(long)]
        markdown: bool,
    },
    /// Print a shell completion script on stdout, for the shell you give. Redirect it to
    /// where your shell looks, for bash
    /// `~/.local/share/bash-completion/completions/boot2deb`. boot2deb writes no files
    /// itself, since where they belong is the packager's call.
    Completions {
        /// Shell to generate for.
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Print the `boot2deb(1)` man page (roff) on stdout, e.g.
    /// `boot2deb man > /usr/share/man/man1/boot2deb.1`.
    Man,
    /// Scaffold a new `devices/<name>.toml` (and, by default, a matching recipe)
    /// from the typed model. It offers the valid SoC/boot-method/kernel/feature
    /// choices and fills every derivable value. It marks the researched values
    /// (`kernel_dtb`, `uboot_defconfig`, the rkbin blobs) with `# TODO:` comments.
    /// Interactive on a terminal. Drive it with flags for scripting. Writes into the
    /// highest-precedence `--overlay` when one is given, else the primary root.
    NewDevice {
        /// Device name — the `devices/<name>.toml` (and recipe) file stem.
        name: String,
        #[command(flatten)]
        args: NewDeviceArgs,
    },
    /// Resolve a device or recipe to a complete build (no build work).
    Resolve {
        /// Device name (e.g. turing-rk1) or recipe name (e.g. turing-rk1/forky).
        target: String,
        #[command(flatten)]
        overrides: OverrideArgs,
    },
    /// Preflight the host: arch/OS facts, and whether every tool a build needs is
    /// present — with the exact per-distro install command for anything missing. With
    /// a target it asks only for what *that* recipe will invoke. Bare, it runs the
    /// requirements every board shares. A missing required tool is a non-zero exit.
    Doctor {
        /// Device/recipe to preflight. Omit to check only the requirements no board
        /// can opt out of (user namespaces, a seccomp filter, the vendored apt
        /// trust anchors) — the answerable half before a board is chosen.
        target: Option<String>,
        /// Scratch dir the target would build in. Default: `<root>/build/<target>`.
        /// Only the overlay check reads it, and it probes the filesystem that dir
        /// is on. Checking a build you will run with `--work-dir` therefore needs
        /// the same path here.
        #[arg(long)]
        work_dir: Option<std::path::PathBuf>,
        #[command(flatten)]
        overrides: OverrideArgs,
    },
    /// Resolve upstream refs, pin the firmware blobs (rkbin's, or a Raspberry Pi's GPU
    /// firmware), and write the recipe's `.lock`. The sole path that consults upstream.
    /// `build` reads only the lock.
    Update {
        /// Recipe to resolve (e.g. turing-rk1/forky).
        recipe: String,
        #[command(flatten)]
        args: UpdateArgs,
    },
    /// Dry-run the locked patch series against source checkouts with
    /// `git am --3way`, hard-erroring on the first patch that does not apply.
    VerifyPatches {
        /// Recipe whose lock pins the kernel ref + patch series.
        recipe: String,
        #[command(flatten)]
        args: VerifyArgs,
    },
    /// Generate the kernel `.config` (base defconfig + fragments via
    /// `merge_config.sh`) on a patched kernel tree. With a reference config, it
    /// additionally checks byte-identical `CONFIG_*` parity against it.
    VerifyConfig {
        /// Recipe whose resolved kernel sets the base defconfig + fragments.
        recipe: String,
        #[command(flatten)]
        args: ConfigArgs,
    },
    /// Ask the archives a build would resolve against whether they contain every
    /// package the recipe lists. If they do, also check that every dependency can be met
    /// without a conflict. Reads the release files and the package lists, and downloads no
    /// package. One pass reports every problem at once, before any build work starts.
    VerifyPackages {
        /// Recipe whose resolved package set to check (e.g. turing-rk1/forky).
        recipe: String,
    },
    /// Hold a finished image artifact to the invariants that are checkable without a
    /// board. It compares the files with the digests in the provenance manifest. It
    /// checks the partition table, the seed and boot partitions, a Chromebook's kernel
    /// partitions and the bootloader. It checks the
    /// root filesystem, its file list and the compiled packages. It checks the free space
    /// that a fitted `--image-size` asked for, and the recipe's committed outputs.
    ///
    /// Read-only, and needs no root. A compressed image is decompressed to a temporary
    /// file in its own directory, which needs the space for it.
    VerifyImage {
        /// Build points whose built images to verify (e.g. turing-rk1/forky). Each is
        /// verified in turn, and one exit status covers them all.
        #[arg(required = true, value_name = "RECIPE")]
        recipes: Vec<String>,
        /// Directory holding the built artifacts (default: each point's own
        /// `<work>/artifacts`). Points to one point's directory, so it takes one point.
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },
    /// Probe each locked source pin against its *configured* upstream URL and
    /// report whether it is a durable tag, an ephemeral branch, or ORPHANED (on no
    /// branch or tag, so a later fetch can fail). This is the source-pin durability survey as a command.
    /// Read-only: `git ls-remote` plus a timeout-bounded ancestry check, no build,
    /// no checkout, no hardware.
    VerifySources {
        /// Recipes whose locks contain the source pins (e.g. turing-rk1/forky). A pin
        /// that several of them share is probed once.
        #[arg(required = true, value_name = "RECIPE")]
        recipes: Vec<String>,
    },
    /// Curate the patch series. Subcommand: `import`.
    Patch {
        #[command(subcommand)]
        action: PatchAction,
    },
    /// Drive the build stages from the recipe's lock, streaming the structured build
    /// event stream. The stages are the kernel, u-boot, userspace and ffmpeg
    /// compiles, then the rootfs and the disk image.
    /// Reads only the lock for pinned sources. The lock-independent image axes
    /// (`--layout`, `--image-size`) are overridable, while re-pinning a source axis
    /// (kernel/suite/features/boot-method) is `update`'s job.
    Build {
        /// Build points to build, in order (e.g. turing-rk1/forky). Each one's `.lock`
        /// must exist. Several build one after another with the same flags, and then a
        /// flag that sets one point's paths or sources is refused.
        #[arg(required = true, value_name = "RECIPE")]
        recipes: Vec<String>,
        /// With several points, build the rest after one fails rather than stopping
        /// there. Every point's outcome is recorded beside its artifacts either way, and
        /// the run exits non-zero if any failed.
        #[arg(long)]
        keep_going: bool,
        #[command(flatten)]
        args: BuildArgs,
    },
    /// Rebuild an image from the plan document a previous build published, then judge
    /// every output against that build's record. The lock pins the sources, and the plan
    /// pins the package versions the archive served, which the lock cannot. The rootfs
    /// installs the plan's exact set by the digests it records, reading neither a
    /// release nor a package index. The rebuild writes to its own directory
    /// (`WORK_DIR/artifacts/reproduce` unless `--out-dir` gives one) with both caches
    /// off. Exits zero only when every recorded output is identical. One that differs, is
    /// missing or could not be compared is an error, and so is a build that recorded
    /// none.
    ///
    /// Takes every `build` flag. With `--stage`, only that stage's outputs are judged.
    Reproduce {
        /// Recipe to reproduce (e.g. turing-rk1/forky). Its `.lock` must exist.
        recipe: String,
        /// Directory holding the published `<stem>.plan` and `<stem>.provenance.toml`,
        /// the directory the image shipped from. Default: this build point's own output
        /// dir, which is where a build on this machine already published them.
        #[arg(long)]
        from: Option<PathBuf>,
        /// Keep the Tier-2 artifact cache and the rootfs cache on. By default a
        /// reproduction restores nothing, since a restored output is the earlier build's
        /// and proves nothing about this one.
        #[arg(long)]
        with_caches: bool,
        #[command(flatten)]
        args: BuildArgs,
    },
    /// Compare two build points on the packages, the kernel pin and its requested
    /// config, and the patch series and the patch files behind them. It also compares
    /// every other source pin, the rkbin blobs, the GPU firmware, the rootfs inputs and
    /// what built each side. Two images compare file by file. Each side is a recipe
    /// name, a `.lock`, or a `.provenance.toml`. Mixing is allowed. A section or a value
    /// that only one side records is reported as not compared, never as a change.
    ///
    /// Offline: it reads documents the build already wrote.
    Diff {
        /// The left side: a recipe (e.g. turing-rk1/forky), or a path to a `.lock`
        /// or `.provenance.toml`.
        left: String,
        /// The right side, in any of the same forms.
        right: String,
        /// Report only these sections (repeatable), in the text and in `--json`.
        /// Default: all of them.
        #[arg(long = "section", value_enum)]
        sections: Vec<commands::diff::SectionArg>,
        /// `patches` checkout to resolve a moved patches commit into the files that
        /// changed. Default: the config root's sibling `../patches`.
        #[arg(long)]
        patches_path: Option<PathBuf>,
    },
    /// Export an image's bill of materials as SPDX 2.3 or CycloneDX 1.6 JSON, from the
    /// provenance manifest and solved package manifest a build published. Lists every
    /// installed package with its version and sha256, and every pinned source tree the
    /// image was compiled from. It also lists every firmware blob (rkbin or GPU
    /// firmware) and every externally-fetched `.deb`. Licenses are declared NOASSERTION
    /// — boot2deb records none, and inventing them would produce a field that looks
    /// authoritative and is not. Offline, and builds nothing.
    Sbom {
        /// Recipe whose published image to describe (e.g. turing-rk1/forky), or a path
        /// to a `.provenance.toml` shipped with an image.
        target: String,
        /// Document format to write.
        #[arg(long, value_enum, default_value = "spdx")]
        format: commands::sbom::FormatArg,
        /// Write to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Rootfs feature the published image was built with, repeatable — the same
        /// selection `build --feature` used. It selects which image's documents to
        /// read, and passing the reference directly
        /// (`sbom turing-rk1/forky+jellyfin`) is equivalent. Ignored when a
        /// `.provenance.toml` path is given, which is already for one image.
        #[arg(long = "feature")]
        features: Vec<String>,
    },
    /// Break down what an image's package set weighs, from the plan document a build
    /// published — per binary package, per source package, or per repository. The
    /// figures are the archives' own `Installed-Size` estimates in kibibytes, so they
    /// answer "what did the packages contribute" and not "how large is the image".
    /// They exclude filesystem overhead and everything the image gains after `dpkg`.
    /// Offline, and builds nothing.
    Size {
        /// Recipe whose published image to weigh (e.g. turing-rk1/forky), or a path to
        /// a `.plan` shipped with an image.
        target: String,
        /// Axis to roll up on: one row per binary package, per source package (which
        /// attributes a source's several outputs to the thing that was built), or per
        /// repository (which separates what Debian shipped from what this build
        /// compiled).
        #[arg(long, value_enum, default_value = "package")]
        by: commands::size::ByArg,
        /// Show only the heaviest N rows. `0` shows every row. The totals always
        /// describe the whole set, so a truncated view still says what it is a view of.
        #[arg(long, default_value = "25")]
        top: usize,
        /// Rootfs feature the published image was built with, repeatable — the same
        /// selection `build --feature` used. It selects which image's plan to read, and
        /// passing the reference directly (`size turing-rk1/forky+jellyfin`) is
        /// equivalent. Ignored when a `.plan` path is given, which is already for
        /// one image.
        #[arg(long = "feature")]
        features: Vec<String>,
    },
    /// Survey what has moved upstream since the locks were pinned. For each recipe's
    /// git source pins, it reports whether a newer release tag exists (and how far
    /// behind the pin is), or whether a pinned branch's tip has moved. It also looks for
    /// newer Rockchip firmware files, packages fetched by URL and .NET SDKs. Read-only:
    /// one listing per distinct upstream, no fetch and no re-pin. Being behind is
    /// not a failure, so this always exits zero. `verify-sources` is the gate, and it
    /// checks something else: whether a pin is still fetchable at all.
    Outdated {
        /// Recipes to survey (e.g. turing-rk1/forky). Default: every recipe in the
        /// config tree.
        recipes: Vec<String>,
    },
    /// List the build points a change affects: those whose build reads a file that
    /// differs between a git revision and the working tree. A point's inputs are the
    /// files and directories its build looks up in the config tree, recorded as the
    /// build's own lookups run. TOML is compared as parsed documents, so a comment or
    /// a reflowed line changes nothing. A recipe's `[support]` claim is not one of its
    /// inputs. A change to the builder's own source is reported once, apart from the
    /// points. Read-only, and offline: it reads git and the config tree.
    Affected {
        /// The revision to compare the working tree against: a commit, branch or tag
        /// (e.g. origin/main).
        #[arg(required_unless_present = "claims", conflicts_with = "claims")]
        since: Option<String>,
        /// Check every `validated` support claim against the commit it records instead,
        /// and report each one whose inputs have changed since its image was built.
        #[arg(long)]
        claims: bool,
    },
    /// Explain, per compile node, what the next `build` will actually redo. It says
    /// whether the cached source tree is reused or rebuilt (naming the pinned input
    /// that moved), and whether the durable artifact cache lets it skip the compile
    /// entirely. A lock that is out of date is an error, as it is for `build`.
    ///
    /// Offline: it reads the lock, the build stamps and the artifact store, and runs no
    /// build.
    WhyRebuild {
        /// Recipe to inspect (e.g. turing-rk1/forky). Its `.lock` must exist.
        recipe: String,
        #[command(flatten)]
        args: WhyRebuildArgs,
    },
    /// Open an interactive shell in the root a build stage compiles in. It has the
    /// same base tree, the same layered build-dependencies, and the same mounts and
    /// environment the compile has. The way to diagnose a failed compile by looking at
    /// it rather than by reading what it printed. Provisions the root if this work dir
    /// has none. Can be opened during a build of the same recipe. Needs a terminal.
    Shell {
        /// Recipe whose root to enter (e.g. turing-rk1/forky). Its `.lock` must exist.
        recipe: String,
        #[command(flatten)]
        args: ShellArgs,
    },
    /// Remove a recipe's build scratch (clones, build layers, rootfs cache) under its work
    /// dir, or sweep the durable caches every recipe shares. Either reclaims disk or
    /// forces a clean rebuild. Waits for any command that is using the work dir.
    Clean {
        /// Recipe whose build scratch to remove (e.g. turing-rk1/forky). Optional
        /// when every selector given is root-scoped (`--artifacts`,
        /// `--sources`, `--kconfig`, `--all-caches`), since those name a shared
        /// store rather than one recipe's work dir.
        recipe: Option<String>,
        #[command(flatten)]
        args: CleanArgs,
    },
    /// Produce a ready-to-flash image file from a build's artifacts, verified and
    /// optionally personalized per unit (`--hostname`/`--ssh-key`/`--wifi-ssid` seed
    /// keys) or extended with per-site files (`--copy`/`--deb`/`--embed-image`, which
    /// re-assemble the image from the kept rootfs tar). boot2deb does not write
    /// devices — hand the pressed file to any flasher, `dd` included.
    Press {
        /// Recipe whose artifacts to press (e.g. turing-rk1/forky).
        recipe: String,
        /// The image file to write, for a build with one artifact (a combined image
        /// or a u-boot deliverable). A split build is two files for two media and
        /// takes `--boot-out` + `--rootfs-out` instead.
        output: Option<PathBuf>,
        #[command(flatten)]
        args: PressArgs,
    },
    /// Rewrite the per-unit seed partition of an already-pressed image file — the
    /// same personalization `press` applies, without re-pressing. With no keys the
    /// seed resets to the empty template. Takes a file: to re-personalize a card
    /// that is already written, edit `seed.txt` on its `B2D-SEED` volume directly.
    Seed {
        /// The pressed image file whose seed partition to rewrite.
        image: PathBuf,
        #[command(flatten)]
        args: SeedArgs,
    },
    /// Boot the built image under QEMU before it is flashed, and assert the
    /// userland works. It checks that systemd gets to multi-user with no failed unit,
    /// that the first-boot password logs in, and that first-boot completes. The first
    /// login must force a change exactly when the image is configured to expire it. The
    /// on-image selftest must pass in userland mode, and a second boot of the same disk
    /// must still do all of that.
    ///
    /// Uses KVM where the image's CPU matches the host's and `/dev/kvm` opens. Boots
    /// the suite's generic kernel as a fixture. The shipped kernel and the board are not
    /// under test.
    Try {
        /// Recipe whose built image to boot (e.g. turing-rk1/forky). Run
        /// `boot2deb build` first.
        recipe: String,
        #[command(flatten)]
        args: TryArgs,
    },
}

/// A `--compress` value: one of the image containers, or `none`.
///
/// `none` is a value of this option rather than a separate `--no-compress` flag so
/// that "how is the image packaged" has exactly one spelling. It is only meaningful
/// on its own, which [`image_compression`] enforces.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ImageCompressionArg {
    /// `.xz` — the smallest artifact, and what an operator pipes into `dd`.
    Xz,
    /// `.gz` — larger, but the only container u-boot's `gzwrite` can read. This is
    /// the one for an image a board writes to its own disk from the bootloader.
    Gz,
    /// Emit the raw `.img` only.
    None,
}

/// Resolve the `--compress` values into the engine's ordered container list.
///
/// Order is the operator's preference and is preserved. A format given twice is
/// kept once, at its first position, since emitting the same container twice would
/// just overwrite it.
///
/// `none` mixed with a real format is rejected rather than silently resolved either
/// way. The two readings ("no compression" and "compress, plus nothing") contradict,
/// and guessing would delete a raw image the operator asked to keep.
pub(crate) fn image_compression(
    args: &[ImageCompressionArg],
) -> Result<Vec<ImageCompression>, String> {
    if args.contains(&ImageCompressionArg::None) {
        return if args.len() == 1 {
            Ok(Vec::new())
        } else {
            Err("--compress none cannot be combined with a compression format".into())
        };
    }
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        let format = match arg {
            ImageCompressionArg::Xz => ImageCompression::Xz,
            ImageCompressionArg::Gz => ImageCompression::Gz,
            ImageCompressionArg::None => unreachable!("handled above"),
        };
        if !out.contains(&format) {
            out.push(format);
        }
    }
    Ok(out)
}

/// Which stage(s) `build` runs.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum StageArg {
    /// The full pipeline: kernel, u-boot, userspace, ffmpeg, the apps, rootfs, then
    /// the disk image. A complete device image from the lock.
    All,
    /// Only the kernel `.deb`s.
    Kernel,
    /// Only the board DTB, rebuilt in the already-patched kernel tree. This is the
    /// board-bring-up loop (edit the `device_dts` source, rebuild, reflash) without a
    /// full kernel build.
    Dtb,
    /// Only the out-of-tree kernel-module `.deb`s, built against the kernel tree from
    /// the board's `device_kmods` (e.g. the AIC8800 Wi-Fi driver). Reuses an existing
    /// kernel tree when one is present, so it need not rebuild the kernel.
    Kmod,
    /// Only the u-boot boot payloads.
    Uboot,
    /// Only the userspace media-accel `.deb`s (MPP/RGA).
    Userspace,
    /// Only the ffmpeg-rk `.deb` (build the userspace stage first).
    Ffmpeg,
    /// Only the `.deb`s of the applications the selected features compile from source
    /// (the patched `jellyfin-server`).
    App,
    /// Only the rootfs tarball + solved manifest. Installs the `.deb`s the compile
    /// stages published for the current lock, so run the compile stages first.
    Rootfs,
    /// Only the disk image. Uses the rootfs tar from `--stage rootfs` (or
    /// `--rootfs-tar`) plus the u-boot payloads (run `--stage uboot` first).
    Image,
}

/// `build`'s flags: the stage selector, per-tree clone-source overrides, the
/// scratch/output locations, and the lock-independent image + cache options.
#[derive(Args, Clone)]
pub(crate) struct BuildArgs {
    /// Rootfs feature to select, repeatable — the same selection `update --feature`
    /// pinned. It selects which lock to build from (`<recipe>+<feature>...`), and does
    /// not re-resolve one. `update` must have written that variant's lock first, and
    /// a selection with no lock is an error naming the `update` line to run. Passing
    /// the reference directly (`build turing-rk1/forky+jellyfin`) is equivalent.
    #[arg(long = "feature")]
    pub(crate) features: Vec<String>,
    /// Which stage(s) to run.
    #[arg(long, value_enum, default_value_t = StageArg::All)]
    pub(crate) stage: StageArg,
    /// Kernel clone source (git URL or local path). Default: the kernel
    /// definition's source URL. A local clone (e.g. ../linux) is far faster. This flag
    /// and its siblings are refused when the recipe does not have the source they set.
    #[arg(long)]
    pub(crate) kernel_src: Option<String>,
    /// u-boot clone source (git URL or local path). Default: the boot method's
    /// `uboot_source`.
    #[arg(long)]
    pub(crate) uboot_src: Option<String>,
    /// Trusted Firmware-A clone source (git URL or local path), for a build point
    /// whose BL31 provider is `tfa`. Default: the SoC's `[tfa].git`. A mirror with the
    /// same tags serves where the canonical host is unreachable.
    #[arg(long)]
    pub(crate) tfa_src: Option<String>,
    /// Media-accel userspace clone source, as `NAME=SRC`, repeatable. Default: that
    /// tree's own `[[userspace]]` URL. The SoC declares which trees it has, so each
    /// override is for one (`--userspace-src mpp=../mpp-rockchip`). A local checkout is
    /// far faster than a fresh clone. The clone is still made at the locked commit, so
    /// that checkout must contain it.
    #[arg(long = "userspace-src", value_name = "NAME=SRC", value_parser = parse_named_source)]
    pub(crate) userspace_srcs: Vec<(String, String)>,
    /// ffmpeg base clone source. Default: the SoC layer's `ffmpeg.base`
    /// URL. A local checkout makes the fetch near-instant.
    #[arg(long)]
    pub(crate) ffmpeg_base_src: Option<String>,
    /// Out-of-tree module clone source, as `NAME=SRC`, repeatable. Default: that
    /// kmod's locked `source`. Unlike the single-tree axes there are several modules,
    /// so each override gives the `device_kmods` entry it applies to
    /// (`--kmod-src aic8800=../aic8800`). The clone is still made at the locked
    /// commit, so that checkout must contain it.
    #[arg(long = "kmod-src", value_name = "NAME=SRC", value_parser = parse_named_source)]
    pub(crate) kmod_srcs: Vec<(String, String)>,
    /// Also build an *optional* media-accel userspace tree, by name, repeatable.
    ///
    /// A tree the SoC marks `optional` is skipped unless listed here. libmali is the
    /// live case. The transcode pipeline runs on the VPU and the RGA rather than the
    /// GPU, so a headless box never needs the blob. Compiling its variant matrix
    /// is minutes for nothing. Naming an optional tree also changes what the *whole*
    /// userspace stage layers, so every tree's cache key moves with it.
    #[arg(long = "userspace", value_name = "NAME")]
    pub(crate) userspace: Vec<String>,
    /// `patches` repo checkout the series is read from. Omit to use the config
    /// root's sibling `../patches` (if present, with the lock's `patches.commit`
    /// enforced), else auto-fetch the series at the pinned commit from
    /// `--patches-url`/the repo in the pin. Pass an explicit path to
    /// co-develop the series from a working checkout, which downgrades a pin
    /// mismatch to a loud warning.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// Clone URL for auto-fetching the `patches` series when no local checkout is
    /// present. Default: the repo in the lock's patch pin. The series is
    /// fetched at the lock's `patches.commit` into a durable cache and its pin
    /// enforced. Ignored when `--patches-path` or the sibling `../patches` supplies a
    /// checkout.
    #[arg(long)]
    pub(crate) patches_url: Option<String>,
    /// Read the rkbin blobs from this directory instead of fetching them from the
    /// rkbin repository at the locked commit. Each file is still verified against
    /// the lock's sha256 pin. For an offline build or a blob under test.
    #[arg(long)]
    pub(crate) blobs_dir: Option<PathBuf>,
    /// Archive keyring the roots this build provisions from the recipe's distribution
    /// are verified against. Default: the one the distribution's layer sets, under
    /// `blobs/keyrings/`.
    #[arg(long)]
    pub(crate) keyring: Option<PathBuf>,
    /// Trust an overlay-shipped copy of a distribution's archive keyring. By default an
    /// overlay that ships one, such as blobs/keyrings/debian-archive-keyring.gpg, is
    /// refused as a trust-anchor swap. This opts into the overlay's copy explicitly.
    #[arg(long)]
    pub(crate) unsafe_overlay_keyring: bool,
    /// Scratch dir for clones + builds (default: `<root>/build/RECIPE`).
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Where produced artifacts are staged (default: WORK_DIR/artifacts). Every
    /// artifact has the recipe in its name, so several builds can share one directory.
    #[arg(long)]
    pub(crate) out_dir: Option<PathBuf>,
    /// `make -j` parallelism (default: host available parallelism). Must be at
    /// least 1, since 0 would reach `make -j0` ("unlimited"), never what a typo means.
    #[arg(long, value_parser = parse_jobs)]
    pub(crate) jobs: Option<usize>,
    /// Rootfs `tar` archive for the image stage. Optional: `--stage image` otherwise
    /// uses the tar the rootfs stage recorded in the artifact inventory for the current
    /// lock. Pass it only for a tar built elsewhere, and with `--stage image`: any other
    /// stage selection is refused.
    #[arg(long)]
    pub(crate) rootfs_tar: Option<PathBuf>,
    /// ext4 volume label / GPT partition name for the image rootfs. At most 16 bytes.
    #[arg(long, default_value = "rootfs", value_parser = parse_rootfs_label)]
    pub(crate) rootfs_label: String,
    /// Containers to compress the finished image(s) into, comma-separated and in
    /// preference order — `xz` (default), `gz`, or `none`. Use `gz` for an image
    /// u-boot will write to a disk itself: `gzwrite` reads gzip only, never xz.
    /// `--compress xz,gz` emits both, and the first in the list is what the `next:` hint
    /// points at.
    #[arg(
        long,
        default_value = "xz",
        value_delimiter = ',',
        value_name = "FMT[,FMT]"
    )]
    pub(crate) compress: Vec<ImageCompressionArg>,
    /// Keep the raw `.img` after compressing it (default: delete it once every
    /// requested container is written, since it is derivable and the largest
    /// artifact). Has no effect under `--compress none`, where the raw image is the
    /// only output anyway.
    #[arg(long)]
    pub(crate) keep_raw: bool,
    /// Make the image's credential document, which contains a generated first-boot
    /// password, readable by this group as well as by you (mode `0640`). Use it when a
    /// service account builds and someone else flashes. The group is a name or id you
    /// are in, checked before any stage runs. Default: the document is yours only
    /// (`0600`).
    #[arg(long, value_name = "GROUP")]
    pub(crate) credentials_group: Option<String>,
    /// Image layout override (`combined` | `split`). Default: the recipe/device
    /// layout. Lock-independent — it changes only image packaging, not any pinned
    /// source, so it is safe to set against an existing lock.
    #[arg(long, value_parser = parse_layout)]
    pub(crate) layout: Option<Layout>,
    /// Image-size override (e.g. `4G`, or `fit+20%` to size the image to its contents
    /// with a fifth of the rootfs left free). Default: the recipe/device `image_size`.
    /// Lock-independent — it changes only image geometry, not any pinned source.
    #[arg(long = "image-size")]
    pub(crate) image_size: Option<String>,
    /// Snapshot activation for the rootfs bootstrap: `off` (live mirror),
    /// `fallback` (live first, the snapshot archive fills 404s), `pin` (snapshot
    /// only, fully deterministic). Default: the lock's captured mode (off if none).
    /// `fallback`/`pin` need a captured snapshot (`--save-snapshot`).
    #[arg(long, value_parser = parse_snapshot_mode)]
    pub(crate) snapshot: Option<SnapshotMode>,
    /// After a successful build, capture the current UTC time as a
    /// snapshot timestamp into the lock (dormant, `mode = off`). The
    /// solved versions then stay fetchable after they rotate off the live mirror. A later
    /// build activates it with `--snapshot fallback|pin`. Needs the rootfs stage, or a
    /// whole build. Refused if the lock's pins change while the build runs.
    #[arg(long)]
    pub(crate) save_snapshot: bool,
    /// After the rootfs stage, commit the solved package manifest beside the lock
    /// and record its sha256 in the lock (`[rootfs].manifest_sha256`). That is the
    /// reproducibility pin later builds verify a fresh solve against. A `--stage` without
    /// it is refused, and so is a lock whose pins change while the build runs.
    #[arg(long)]
    pub(crate) save_manifest: bool,
    /// After a whole build, record the sha256 of every output it wrote as this lock's
    /// committed outputs, `recipes/<recipe>.outputs`, under this build host's
    /// architecture. `verify-image` then compares a later build of the lock with those
    /// bytes. Outputs that contain the per-image password are left out.
    #[arg(long)]
    pub(crate) save_outputs: bool,
    /// Downgrade a solved-manifest drift from the committed pin to a warning instead
    /// of a hard error — for co-development or a knowingly-moved mirror. Re-pin
    /// deliberately with `--save-manifest` (which skips the drift check entirely,
    /// so combining the two is rejected as contradictory).
    #[arg(long, conflicts_with = "save_manifest")]
    pub(crate) allow_manifest_drift: bool,
    /// Also write a software bill of materials beside the image, in this format
    /// (repeatable — `--sbom spdx --sbom cyclonedx` writes both). Off by default, so
    /// a build never silently gains a file. The same documents can be produced later
    /// from the published provenance manifest with `boot2deb sbom`. Set
    /// `SOURCE_DATE_EPOCH` for a byte-reproducible document — everything else in it is
    /// derived from the image's own content. Needs a stage that assembles an image, and
    /// is refused with `--rootfs-tar`, whose packages nothing records.
    #[arg(long = "sbom", value_enum)]
    pub(crate) sbom: Vec<commands::sbom::FormatArg>,
    /// Ignore a rootfs cache hit and re-bootstrap, refreshing the stored tree.
    /// The plan is still resolved. The rootfs cache keys on the *solved* set, so a
    /// moved mirror already rebuilds automatically. This is the manual escape for when
    /// you want a clean bootstrap regardless.
    #[arg(long)]
    pub(crate) refresh_rootfs: bool,
    /// Disable the Tier-2 artifact cache. The kernel, u-boot, userspace and ffmpeg
    /// `.deb`s are always recompiled instead of restored on a signature hit, and this
    /// build's outputs are not stored. The durable store at
    /// `<root>/cache/artifacts` is left untouched.
    #[arg(long)]
    pub(crate) no_artifact_cache: bool,
    /// Build even though this `boot2deb` binary does not match the source checkout it
    /// is being run from. It was compiled before the checkout's current commit, or
    /// before edits under `crates/`. The image is built by the *running* binary either
    /// way. What the mismatch costs is the truth of the `[built_with]` stamp, which
    /// would name a commit that is not what ran. The fix is normally `cargo build`,
    /// which takes seconds. This is for the case where you mean it.
    #[arg(long)]
    pub(crate) allow_stale_builder: bool,
}

/// `why-rebuild`'s flags: the work dir whose stamps are read, plus the build options
/// that change what the prediction assumes.
#[derive(Args)]
pub(crate) struct WhyRebuildArgs {
    /// Build scratch dir to inspect (default: `<root>/build/RECIPE`). It must match
    /// the dir the build used, since the stamps live there.
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// The build being reasoned about used an explicit `--patches-path` co-dev
    /// checkout (folded into the kernel/u-boot/ffmpeg signatures). Pass the same
    /// value so the prediction matches what that build would reuse.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// The build being reasoned about selects these optional userspace trees
    /// (`--userspace <name>`). Pass the same set. An optional tree changes what the
    /// whole userspace stage layers, so it moves every userspace node's key.
    #[arg(long = "userspace", value_name = "NAME")]
    pub(crate) userspace: Vec<String>,
    /// The build being reasoned about passes `--no-artifact-cache`. The Tier-2
    /// artifact cache is then off, so no node restores a stored `.deb` and every one
    /// recompiles. Pass it here to see that prediction rather than the cached one.
    #[arg(long)]
    pub(crate) no_artifact_cache: bool,
}

/// Which root `shell` enters. One per root a build command can fail in.
///
/// A stage that `build --stage` also has takes the same name here, because it is the
/// same work. A `--stage kernel` that failed is diagnosed with `shell --stage
/// kernel`. `packaging` is here and not there: it is a root rather than a build node,
/// shared by every stage that archives a `.deb`. The build stages with no root of their
/// own (`dtb` compiles in the kernel's, `rootfs` and `image` assemble trees) have no
/// entry.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ShellStageArg {
    /// The cross root the kernel compiles in.
    Kernel,
    /// The cross root u-boot compiles in.
    Uboot,
    /// The cross root Trusted Firmware-A compiles in, for a build point whose BL31
    /// provider is `tfa`.
    Tfa,
    /// The cross root an out-of-tree module compiles in.
    Kmod,
    /// The target-arch root the MPP/RGA/Mali packages compile in.
    Userspace,
    /// The target-arch root ffmpeg compiles in, containing this build's own userspace
    /// `.deb`s. The userspace stage therefore has to have produced them first.
    Ffmpeg,
    /// The host-arch packaging root a staged tree becomes a `.deb` in.
    Packaging,
}

impl From<ShellStageArg> for boot2deb_engine::shell::ShellStage {
    fn from(stage: ShellStageArg) -> Self {
        match stage {
            ShellStageArg::Kernel => Self::Kernel,
            ShellStageArg::Uboot => Self::Uboot,
            ShellStageArg::Tfa => Self::Tfa,
            ShellStageArg::Kmod => Self::Kmod,
            ShellStageArg::Userspace => Self::Userspace,
            ShellStageArg::Ffmpeg => Self::Ffmpeg,
            ShellStageArg::Packaging => Self::Packaging,
        }
    }
}

/// `shell`'s flags: which root to enter, which build point's roots those are, and what
/// to run in it.
///
/// A subset of [`BuildArgs`], and deliberately only the flags that decide *which tree*
/// is entered. Those are the work dir it lives under, and the feature selection that
/// picks the lock. They also include the snapshot activation and mirror list its key
/// covers, and the one layer input (`--userspace`) that changes what is staged
/// over it. A flag that only changes what a build *produces* has nothing to say to a
/// session.
#[derive(Args)]
pub(crate) struct ShellArgs {
    /// Which root to enter. Required, because the whole point is entering a
    /// *particular* stage's root, and no default is more likely right than another.
    #[arg(long, value_enum)]
    pub(crate) stage: ShellStageArg,
    /// Rootfs feature to select, repeatable — the same selection `build --feature`
    /// used, since a variant builds in a work dir of its own. Passing the reference
    /// directly (`shell turing-rk1/forky+jellyfin`) is equivalent.
    #[arg(long = "feature")]
    pub(crate) features: Vec<String>,
    /// Build scratch dir whose roots to enter (default: `<root>/build/RECIPE`). That
    /// is the same default `build` uses, so a session enters the tree a build made.
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Directory holding the `.deb`s the compile stages staged (default:
    /// `WORK_DIR/artifacts`). Read only by `--stage ffmpeg`, whose root layers this
    /// build's own userspace packages out of it.
    #[arg(long)]
    pub(crate) out_dir: Option<PathBuf>,
    /// Enter the userspace root as a build naming these optional trees would see it,
    /// containing the development packages their own probes need. This is the same set
    /// the userspace stage ran under.
    #[arg(long = "userspace", value_name = "NAME")]
    pub(crate) userspace: Vec<String>,
    /// Snapshot activation, as `build` takes it. Default: the lock's captured mode.
    /// It is in every provisioned root's cache key. A session opened under a
    /// different mode than the build ran under would therefore enter a different tree.
    #[arg(long, value_parser = parse_snapshot_mode)]
    pub(crate) snapshot: Option<SnapshotMode>,
    /// Archive keyring for the bootstrap, if the root has to be provisioned. Default:
    /// the one the distribution's layer sets, under `blobs/keyrings/`.
    #[arg(long)]
    pub(crate) keyring: Option<PathBuf>,
    /// The command to run in the root, and its arguments. Default: an interactive
    /// `bash`. Everything after `--` is taken verbatim, so a command's own flags reach
    /// it rather than boot2deb.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) command: Vec<String>,
}

/// `clean`'s flags: which subtree to remove, and the two safety options
/// (`--dry-run` preview, `--force` past the ownership stamp).
///
/// The selectors fall in two scopes, and which scope is asked for decides whether the
/// `RECIPE` positional is required. `--cache` (and the no-selector whole-tree default)
/// are for *one recipe's* work dir. Every other selector is for a store under the config
/// root that every recipe shares. Those sweep without a recipe and refuse one on its own.
#[derive(Args)]
pub(crate) struct CleanArgs {
    /// Build scratch dir to clean (default: `<root>/build/RECIPE`).
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Remove only the rootfs early-cutoff cache (WORK_DIR/cache), keeping the
    /// compiled source trees and artifacts.
    #[arg(long)]
    pub(crate) cache: bool,
    /// Prune the base roots that builds compile and package in (`<root>/cache/sandbox`).
    /// What stays is the newest one for each package set, architecture and archive that
    /// some lock's build asks for. A root in use by another run is kept. Every build sets
    /// up the roots it lacks, so this only reclaims space. Root-scoped. Pass the same
    /// `--overlay` flags a build uses, for the reason given under `--sources`.
    #[arg(long, conflicts_with = "all_caches")]
    pub(crate) sandbox: bool,
    /// Remove the downloaded `.deb`s (`<root>/cache/provisioner-debs`) that base roots,
    /// build roots and images are installed from. The next build downloads what it needs
    /// again. The cache is kept while another run is using it. Root-scoped.
    #[arg(long, conflicts_with = "all_caches")]
    pub(crate) packages: bool,
    /// Prune the durable Tier-2 artifact store (`<root>/cache/artifacts`) down to the
    /// entries a build of some lock would restore. Each entry is keyed by its node's
    /// full input signature, so one no lock's build asks for is never read again and
    /// is dead. The keys are the ones `why-rebuild` predicts, taken for every lock and
    /// every selection of optional userspace trees. An entry only a `--patches-path`
    /// co-dev build wrote is dead by this rule.
    ///
    /// Root-scoped. A lock whose keys cannot be computed aborts the sweep, since a
    /// narrower live set deletes entries that are still read. Pass the same `--overlay`
    /// flags a build uses, for the reason given under `--sources`. `--all-caches`
    /// empties the store outright.
    #[arg(long, conflicts_with = "all_caches")]
    pub(crate) artifacts: bool,
    /// Prune the auto-fetched source checkouts (`<root>/cache/sources`, the
    /// `patches` checkouts beside them, and the fetched rkbin and GPU firmware blobs in
    /// `<root>/cache/blobs`) down to what is still pinned. A checkout is
    /// commit-addressed, so one whose commit no `recipes/*/*.lock` pins can only be
    /// re-fetched, never reconstructed from, and is dead. Root-scoped. Pinned
    /// checkouts stay, with the submodules they record, and `--all-caches` is what takes
    /// those too. Pass the same
    /// `--overlay` flags a build of these recipes uses. The pinned set is read from the
    /// search paths, so a sweep that omits an overlay calls its checkouts dead. The run
    /// reports how many locks it read, which is what makes a narrow set visible.
    #[arg(long, conflicts_with = "all_caches")]
    pub(crate) sources: bool,
    /// Remove `verify-config`'s scratch tree (`<root>/cache/kconfig`), one work dir
    /// per recipe holding a kbuild output dir. Pure scratch, since the next
    /// `verify-config` makes it again. Root-scoped.
    #[arg(long, conflicts_with = "all_caches")]
    pub(crate) kconfig: bool,
    /// Remove the whole durable cache tree (`<root>/cache`). It contains artifacts, the
    /// base roots, the downloaded `.deb`s, the kconfig scratch and the pre-built
    /// extra-deb store. It also contains every auto-fetched checkout, *including the
    /// pinned ones*. Refused while another run is using part of it. Root-scoped, and the
    /// nuclear option. Everything here is reclaimable by construction, but re-earning it
    /// costs a full re-fetch and a cache-cold rebuild.
    #[arg(long)]
    pub(crate) all_caches: bool,
    /// Show what would be removed (with sizes) without removing anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Remove the work dir even when it is not stamped as boot2deb-created (no
    /// `.boot2deb-work` marker). A build stamps only a directory it finds absent or
    /// empty. Without this, `clean` refuses such a target, so
    /// a mistyped `--work-dir` cannot recursively delete an arbitrary tree.
    #[arg(long)]
    pub(crate) force: bool,
}

/// The per-unit seed keys, shared by `press` (stamping a fresh file) and `seed`
/// (re-stamping an existing one) so the two cannot drift.
#[derive(Args)]
pub(crate) struct SeedKeyArgs {
    /// Per-unit hostname, written into the image's seed partition and applied by
    /// the device at first boot.
    #[arg(long)]
    pub(crate) hostname: Option<String>,
    /// SSH public key (the full `ssh-ed25519 AAAA... comment` line), repeatable —
    /// appended to the default account's `authorized_keys` at first boot. The image's
    /// password still expires, so the first login asks for it and for a new one.
    #[arg(long = "ssh-key")]
    pub(crate) ssh_keys: Vec<String>,
    /// Wi-Fi network the device joins at first boot (images with NetworkManager
    /// only — every Wi-Fi-capable board's has it). The per-site value that never
    /// belongs in a committed recipe.
    #[arg(long = "wifi-ssid")]
    pub(crate) wifi_ssid: Option<String>,
    /// WPA passphrase for `--wifi-ssid` (8-63 characters, or 64 hex digits).
    /// Omit for an open network. Stored as plain text in the seed partition,
    /// like every seed key. Any user of this machine can read the value in the process
    /// list while the command runs. `--wifi-psk-file` keeps it out of there.
    #[arg(long = "wifi-psk", requires = "wifi_ssid")]
    pub(crate) wifi_psk: Option<String>,
    /// File whose first line is the WPA passphrase for `--wifi-ssid`, or `-` to read it
    /// from standard input.
    #[arg(
        long = "wifi-psk-file",
        value_name = "PATH",
        requires = "wifi_ssid",
        conflicts_with = "wifi_psk"
    )]
    pub(crate) wifi_psk_file: Option<PathBuf>,
    /// Static IPv4 (`ADDRESS/PREFIX[,GATEWAY[,DNS...]]`) for the connection the
    /// seed sets up. That is the Wi-Fi profile when `--wifi-ssid` is present, and the
    /// wired port otherwise. It goes through NetworkManager, netplan or
    /// dhcpcd, whichever the image contains. Omit for DHCP.
    #[arg(long = "static-ip", value_name = "ADDR/PREFIX[,GW[,DNS...]]")]
    pub(crate) static_ip: Option<String>,
    /// The wired port `--static-ip` is for, by its interface name on the board, such as
    /// `eth0`. A board with one wired port does not need it. Without it, a board with
    /// several uses the one port that has a cable connected at first boot. If that is not
    /// exactly one port, the board stays on DHCP.
    #[arg(
        long = "static-ip-interface",
        value_name = "NAME",
        requires = "static_ip",
        conflicts_with = "wifi_ssid"
    )]
    pub(crate) static_ip_interface: Option<String>,
}

impl SeedKeyArgs {
    /// Whether any key was given at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.hostname.is_none()
            && self.ssh_keys.is_empty()
            && self.wifi_ssid.is_none()
            && self.wifi_psk.is_none()
            && self.wifi_psk_file.is_none()
            && self.static_ip.is_none()
            && self.static_ip_interface.is_none()
    }
}

/// `press`'s flags. These are the split-build output names, the per-unit seed keys,
/// the tree additions, and the verification option.
#[derive(Args)]
pub(crate) struct PressArgs {
    /// The boot image's output file, for a `split` build — what goes onto the
    /// eMMC/SPI medium the board boots from.
    #[arg(long = "boot-out")]
    pub(crate) boot_out: Option<PathBuf>,
    /// The rootfs image's output file, for a `split` build — what goes onto the
    /// disk the OS lives on.
    #[arg(long = "rootfs-out")]
    pub(crate) rootfs_out: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) keys: SeedKeyArgs,
    /// Copy a host file into the image at an absolute path (`SRC:DEST`),
    /// repeatable — a site config, a one-off script. Mode 0644 (0755 when the
    /// source is executable), owner root. Re-assembles the image from the kept
    /// rootfs tar, so the build must have run. A `*.tmpl` source is a
    /// template: its `{{image.<name>}}` references (hostname, PARTUUIDs, suite,
    /// …) are expanded at press time and it is written to DEST.
    #[arg(long = "copy", value_name = "SRC:DEST")]
    pub(crate) copy: Vec<String>,
    /// Copy a whole directory that mirrors the target rootfs, repeatable —
    /// `DIR/etc/site.conf` is placed at `/etc/site.conf`. Every regular file and
    /// symlink under it is placed. Directories are not, since the parents each
    /// file needs are created root-owned 0755. Same modes as `--copy`, and a
    /// `*.tmpl` file is expanded and placed without the suffix.
    #[arg(long = "copy-tree", value_name = "DIR")]
    pub(crate) copy_tree: Vec<PathBuf>,
    /// Stage a local .deb (repeatable) for installation at first boot via
    /// `dpkg -i`. Dependencies already in the image resolve immediately.
    /// Missing ones are fetched only if the board has network by then.
    #[arg(long = "deb", value_name = "PATH")]
    pub(crate) debs: Vec<PathBuf>,
    /// Include the recipe's own compressed image artifact inside the pressed image
    /// (at /var/lib/boot2deb/install/), so the booted board can install itself to
    /// internal storage with `boot2deb-install-to`. This is the boot-from-card,
    /// install-to-eMMC workflow. Implies `--fresh-identity`, because the card stays in
    /// the machine beside the disk it installs.
    #[arg(long)]
    pub(crate) embed_image: bool,
    /// Give the pressed image identifiers of its own: a new GPT disk GUID, root
    /// PARTUUID, ext4 UUID and seed serial. `/etc/fstab`, the bootloader's `root=`, and a
    /// depthcharge board's signed kernel are rewritten to match. Use it for a medium that
    /// shares a machine with another install of the same recipe. Re-assembles the image
    /// from the kept rootfs tar.
    #[arg(long)]
    pub(crate) fresh_identity: bool,
    /// Skip the post-write verification of the pressed file. The press is not
    /// faster, and only the re-read is saved.
    #[arg(long)]
    pub(crate) no_verify: bool,
    /// Replace output files that already exist. Without it a press refuses, before
    /// writing anything, when any file it would produce (the image, its file manifest,
    /// its credentials file) is already there. A replaced file is swapped in whole once
    /// its replacement is verified, never written into.
    #[arg(long)]
    pub(crate) overwrite: bool,
    /// Make the credential document a re-assembled image gets readable by this group
    /// as well as by you (mode `0640`). The group is a name or id you are in, checked
    /// before anything is written. Default: the document is yours only (`0600`). A
    /// press that writes no credential document refuses it.
    #[arg(long, value_name = "GROUP")]
    pub(crate) credentials_group: Option<String>,
    /// Print what would be pressed — artifacts, outputs, additions, seed keys —
    /// without writing anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Image layout override (`combined` | `split`), matching the `build` that
    /// produced the artifacts.
    #[arg(long, value_parser = parse_layout)]
    pub(crate) layout: Option<Layout>,
    /// ext4 volume label / GPT partition name for a re-assembled rootfs (default:
    /// `rootfs`) — match the `build --rootfs-label` the artifacts were made with. At most
    /// 16 bytes. Refused when the press copies the build's image unchanged.
    #[arg(long, value_parser = parse_rootfs_label)]
    pub(crate) rootfs_label: Option<String>,
    /// Build scratch dir holding the artifacts (default: `<root>/build/RECIPE`).
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Directory the build wrote its artifacts to (default: `WORK_DIR/artifacts`).
    #[arg(long)]
    pub(crate) out_dir: Option<PathBuf>,
}

/// `seed`'s flags: the keys to write, or none to reset the seed to the empty
/// template.
#[derive(Args)]
pub(crate) struct SeedArgs {
    #[command(flatten)]
    pub(crate) keys: SeedKeyArgs,
    /// Print what the seed would say without writing anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

/// `try`'s flags: how patient one boot is allowed to be, and what survives the run.
#[derive(Args)]
pub(crate) struct TryArgs {
    /// Seconds one boot is allowed to take to reach a login prompt (and to settle
    /// after it). The default is sized for TCG emulation on a loaded host. With KVM
    /// a boot takes a fraction of it, and the timeout is a limit, not a wait.
    #[arg(long, default_value_t = 900)]
    pub(crate) timeout: u64,
    /// Keep the booted disk copy under the work dir after the run, for a
    /// post-mortem or to boot it by hand. Its account password was changed at
    /// first login, and the run's report prints the one now set.
    #[arg(long)]
    pub(crate) keep_disk: bool,
    /// Discard the cached fixture kernel and harvest the suite's current one. This
    /// is how a new point release of the generic kernel is picked up.
    #[arg(long)]
    pub(crate) refresh_fixture: bool,
    /// Build scratch directory (default `build/<recipe>` under the config root),
    /// where the disk copy and the fixture kernel live.
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Where the build's artifacts were written, when not the default
    /// `<work-dir>/artifacts`.
    #[arg(long)]
    pub(crate) out_dir: Option<PathBuf>,
    /// Archive keyring for the fixture-kernel root's bootstrap. Default: the one the
    /// distribution's layer sets, under `blobs/keyrings/`.
    #[arg(long)]
    pub(crate) keyring: Option<PathBuf>,
    /// File whose first line is the plaintext of a supplied first-boot password
    /// (`first_boot_password = "supplied"`), which `try` logs in with. Required for a
    /// supplied password, since the build never saw it. Refused for a generated one,
    /// whose credential document beside the image is its only source. A file rather than
    /// a value, so the password never appears in a command line other users can read.
    #[arg(long, value_name = "PATH")]
    pub(crate) password_file: Option<PathBuf>,
}

/// `new-device`'s flags: one per scaffolded axis (each prompted when omitted on a
/// terminal), plus the write-behavior options.
#[derive(Args)]
pub(crate) struct NewDeviceArgs {
    /// Board description. Prompted if omitted on a terminal.
    #[arg(long)]
    pub(crate) description: Option<String>,
    /// SoC (e.g. rk3588). Must already have a `socs/<soc>.toml`. Prompted if
    /// omitted on a terminal, and required otherwise.
    #[arg(long)]
    pub(crate) soc: Option<String>,
    /// Boot method (e.g. rockchip-rkbin). Prompted/defaulted if omitted.
    #[arg(long)]
    pub(crate) boot_method: Option<String>,
    /// Kernel definition id (e.g. rk3588-mainline-7.4). Must support the chosen
    /// SoC. Prompted/defaulted if omitted.
    #[arg(long)]
    pub(crate) kernel: Option<String>,
    /// Default Debian suite. Prompted/defaulted (forky) if omitted.
    #[arg(long)]
    pub(crate) suite: Option<String>,
    /// Default image layout (combined | split). Prompted/defaulted if omitted.
    #[arg(long)]
    pub(crate) layout: Option<String>,
    /// Default image hostname. Defaults to the device name.
    #[arg(long)]
    pub(crate) hostname: Option<String>,
    /// Default image size (e.g. 2G). Prompted/defaulted if omitted.
    #[arg(long)]
    pub(crate) image_size: Option<String>,
    /// A feature the scaffolded recipe selects (repeatable). Must be compatible with
    /// the chosen SoC/arch. Prompted from the compatible set on a terminal.
    #[arg(long = "feature")]
    pub(crate) features: Vec<String>,
    /// Do not scaffold a recipe. Write only the device file.
    #[arg(long)]
    pub(crate) no_recipe: bool,
    /// Overwrite existing files instead of refusing.
    #[arg(long)]
    pub(crate) force: bool,
    /// Never prompt, and take every value from flags/defaults. Implied when stdin is
    /// not a terminal.
    #[arg(long)]
    pub(crate) non_interactive: bool,
}

/// `update`'s flags: the per-tree refs to pin (each following its config layer's
/// declared ref when omitted) plus the blob/patches/manifest inputs.
#[derive(Args)]
pub(crate) struct UpdateArgs {
    /// Rootfs feature to select, repeatable (`--feature jellyfin --feature
    /// media-accel-rockchip`). Replaces the recipe's own feature list and pins the
    /// result as a *variant* of the recipe. The lock, its solved package manifest,
    /// and the build directory are all called `<recipe>+<feature>...`. The recipe's
    /// own lock is left alone, and two selections never collide. Order is significant,
    /// because kernel fragments and patch series compose in selection order. A variant
    /// has no `[support]` claim, since the claim belongs to the recipe.
    #[arg(long = "feature")]
    pub(crate) features: Vec<String>,
    /// Kernel ref to pin, resolved to a commit (e.g. v7.4). Optional once a lock
    /// exists. Omitting it re-pins the *previous lock's* kernel ref, so a routine
    /// re-pin (e.g. after importing a patch) needs no kernel tag the user did not
    /// touch. Required only for the first update, which has no prior ref to inherit.
    /// Auto-resolving a kernel `track` to its latest tag is a later refinement.
    /// This flag and its siblings are refused when the recipe does not have the source
    /// they pin.
    #[arg(long)]
    pub(crate) kernel_ref: Option<String>,
    /// u-boot ref to pin. Defaults to the boot-method's `uboot_ref`, re-read on every
    /// update, so bumping that one constraint moves every board on the method. The
    /// exception is a lock already pinned to a bare commit sha, which is kept as the
    /// deliberate hand-pin only this flag can have created.
    #[arg(long)]
    pub(crate) uboot_ref: Option<String>,
    /// Trusted Firmware-A ref to pin, for a recipe whose BL31 provider is `tfa`.
    /// Defaults to the SoC's `[tfa].ref`, re-read on every update. A feature-release
    /// tag does not move, so the pin moves only when the constraint or this flag does.
    /// A lock pinned to a bare commit sha is kept instead.
    #[arg(long)]
    pub(crate) tfa_ref: Option<String>,
    /// Media-accel userspace ref to pin, as `NAME=REF`, repeatable. Defaults to that
    /// tree's own `[[userspace]]` ref, re-read on every update. A lock pinned to a bare
    /// commit sha is kept instead. The SoC declares which trees it has, so each override
    /// is for one (`--userspace-ref mpp=v1.5.0`).
    #[arg(long = "userspace-ref", value_name = "NAME=REF", value_parser = parse_named_source)]
    pub(crate) userspace_refs: Vec<(String, String)>,
    /// ffmpeg base (V4L2) ref to pin. Defaults to the SoC layer's `ffmpeg.base`,
    /// re-read on every update. A lock pinned to a bare commit sha is kept instead.
    #[arg(long)]
    pub(crate) ffmpeg_base_ref: Option<String>,
    /// ffmpeg Rockchip provenance-tree ref to pin. Defaults to the SoC layer's
    /// `ffmpeg.rockchip`, re-read on every update. A lock pinned to a bare commit sha
    /// is kept instead. Recorded as the graft's provenance, and not fetched.
    #[arg(long)]
    pub(crate) ffmpeg_rockchip_ref: Option<String>,
    /// `patches` repo checkout whose HEAD pins the series (default: the config
    /// root's sibling `../patches`). `update` requires this local clone when the
    /// kernel has a patch series, because the pin *is* its HEAD. `build` differs: it
    /// auto-fetches the already-pinned commit and needs no checkout.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// Name recorded for the solved package manifest the rootfs stage writes
    /// (default: RECIPE.pkgs.lock).
    #[arg(long)]
    pub(crate) rootfs_manifest: Option<String>,
}

/// `verify-patches`' flags: an explicit checkout per source tree, or the clone
/// source to auto-fetch it from at the locked pin.
#[derive(Args)]
pub(crate) struct VerifyArgs {
    /// Kernel checkout to verify the kernel series against. Optional. Omit it and
    /// the locked kernel is auto-fetched at its pinned ref into a durable cache.
    /// Verification then works on a fresh clone, with no hand-cloned tree.
    #[arg(long)]
    pub(crate) kernel_path: Option<PathBuf>,
    /// Kernel clone source (git URL or local path) for the auto-fetch, in place of
    /// the kernel definition's upstream URL. A local checkout (e.g. ../linux) that
    /// contains the locked commit makes the fetch near-instant. Ignored with
    /// `--kernel-path`, and only used on the first materialization (the cache keys on
    /// the commit, so later runs are hits regardless).
    #[arg(long)]
    pub(crate) kernel_src: Option<String>,
    /// ffmpeg checkout to verify the ffmpeg series against. Optional. Omit it and,
    /// when the series includes ffmpeg patches, the locked ffmpeg base is
    /// auto-fetched at its pin.
    #[arg(long)]
    pub(crate) ffmpeg_path: Option<PathBuf>,
    /// ffmpeg base clone source (git URL or local path) for the auto-fetch, in place
    /// of the SoC layer's `ffmpeg.base` URL. A local checkout makes the fetch
    /// near-instant. Ignored with `--ffmpeg-path`.
    #[arg(long)]
    pub(crate) ffmpeg_base_src: Option<String>,
    /// u-boot checkout to verify the u-boot series against. Optional. Omit it and,
    /// when the recipe pins a u-boot series, the locked u-boot is auto-fetched at
    /// its pin.
    #[arg(long)]
    pub(crate) uboot_path: Option<PathBuf>,
    /// u-boot clone source (git URL or local path) for the auto-fetch, in place of
    /// the boot method's `uboot_source`. Ignored with `--uboot-path`.
    #[arg(long)]
    pub(crate) uboot_src: Option<String>,
    /// Userspace (MPP/RGA) checkout to verify the userspace series against. Optional.
    /// Omit it and, when the series includes userspace patches, the locked MPP tree
    /// is auto-fetched at its pin.
    #[arg(long)]
    pub(crate) userspace_path: Option<PathBuf>,
    /// Clone source (git URL or local path) for the auto-fetch of the *patched*
    /// userspace tree, in place of that tree's own `[[userspace]]` URL. A local checkout
    /// makes the fetch near-instant. Ignored with `--userspace-path`.
    #[arg(long)]
    pub(crate) userspace_src: Option<String>,
    /// `patches` repo checkout the series + patches are read from. Omit to use the
    /// config root's sibling `../patches` if present, else auto-fetch the series at
    /// the lock's `patches.commit`.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// Clone URL for auto-fetching the `patches` series when no local checkout is
    /// present. Default: the repo in the lock's patch pin.
    #[arg(long)]
    pub(crate) patches_url: Option<String>,
    /// Verify against this kernel version instead of the one the lock pins, leaving
    /// the lock untouched. It shows whether the series would survive 7.4 before
    /// adopting 7.4. Takes a kernel tag (`v7.4`, `v7.4-rc3`). Needs `--kernel-path`
    /// pointing at a tree that contains it. `--kernel-src` does not serve, since the
    /// auto-fetch only gets the locked commit.
    ///
    /// A version outside the series' declared `applies_to_kernel` is measured rather
    /// than refused. That is the case worth asking about, and gating on the envelope
    /// would answer the question by assuming it. The run says so and reports what
    /// `git am` actually does, so a clean result is the evidence for widening the
    /// envelope.
    ///
    /// A release candidate is matched against its base release here, so an `-rc`
    /// tree is answerable. The build path stays release-strict.
    ///
    /// Kernel axis only. A recipe that pins no kernel (a `deliverable = "uboot"`
    /// one) rejects it, rather than quietly verifying its u-boot series and
    /// reporting a green that means nothing.
    #[arg(long, value_name = "VERSION")]
    pub(crate) kernel: Option<String>,
    /// Report every patch that fails to apply rather than stopping at the first.
    ///
    /// One boundary usually spawns adjacent ones, so the first failure is rarely the
    /// whole story. Note that each failing patch is skipped, so later results are
    /// measured against a tree missing it. That is a map of the damage, not a final
    /// verdict.
    #[arg(long)]
    pub(crate) keep_going: bool,
}

/// `verify-config`'s flags: the kernel tree to configure (explicit or auto-fetched)
/// and the optional reference `.config` to check parity against.
#[derive(Args)]
pub(crate) struct ConfigArgs {
    /// Kernel checkout (at the locked ref, patch series applied) to configure.
    /// Optional. Omit it and the locked kernel is auto-fetched at its pinned ref,
    /// with the kernel patch series applied for you. The gate then works on a fresh
    /// clone.
    #[arg(long)]
    pub(crate) kernel_path: Option<PathBuf>,
    /// Reference `.config` to check byte-identical `CONFIG_*` parity against. Omit
    /// for a clean-merge check only.
    #[arg(long)]
    pub(crate) reference_config: Option<PathBuf>,
    /// Directory for the two out-of-tree config builds (default:
    /// `<root>/cache/kconfig/`, with one directory per recipe).
    #[arg(long)]
    pub(crate) work_dir: Option<PathBuf>,
    /// Kernel clone source (git URL or local path) for the auto-fetch, in place of
    /// the kernel definition's upstream URL. A local checkout (e.g. ../linux) that
    /// contains the locked commit makes the fetch near-instant. Ignored with
    /// `--kernel-path`.
    #[arg(long)]
    pub(crate) kernel_src: Option<String>,
    /// `patches` repo checkout the kernel series is read from when auto-fetching the
    /// tree (ignored with `--kernel-path`, which is assumed already patched). Omit to
    /// use the config root's sibling `../patches` if present, else auto-fetch at the
    /// lock's `patches.commit`.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// Clone URL for auto-fetching the `patches` series. Default: the repo in the
    /// lock's patch pin. Used only when auto-fetching the kernel tree.
    #[arg(long)]
    pub(crate) patches_url: Option<String>,
}

/// `patch`'s subcommands.
#[derive(Subcommand)]
pub(crate) enum PatchAction {
    /// Fetch a patch (patchwork/mbox URL, a file, or `-` for stdin), normalize it to
    /// canonical `git am`-ready mbox, and slot it into a series' scope at a position.
    /// With `--verify-tree` it then dry-run `git am`-verifies the resulting series.
    Import {
        /// Patch source: an `http(s)://` URL (a patchwork mbox), a local file path,
        /// or `-` to read from stdin.
        source: String,
        #[command(flatten)]
        args: PatchImportArgs,
    },
}

/// `patch import`'s flags: where the patch goes (series, scope, position, name)
/// and how it is verified before the series edit is kept.
#[derive(Args)]
pub(crate) struct PatchImportArgs {
    /// Series to slot the patch into (e.g. rk3588-accel), from
    /// `series/<name>.toml` in the patches repo.
    #[arg(long)]
    pub(crate) series: String,
    /// Which source tree's ordered list to insert into.
    #[arg(long, value_parser = parse_scope)]
    pub(crate) scope: Scope,
    /// 1-based position in the scope list to insert at (default: append to the
    /// end). 0 or a value past one-beyond-the-end is an error, not a clamp.
    #[arg(long)]
    pub(crate) position: Option<usize>,
    /// Repo subdirectory to write the patch into (default: `media-accel/<scope>`).
    /// Use e.g. `rocket` to target the NPU scope of the kernel list.
    #[arg(long)]
    pub(crate) dest_dir: Option<String>,
    /// Filename slug override (default: a kebab-case slug of the subject). The
    /// written file is `<dest-dir>/<prefix>-<slug>.patch`.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Explicit repo-relative destination label, overriding the derived
    /// dir/prefix/slug entirely (e.g. `media-accel/kernel/045-fix.patch`).
    #[arg(long = "as")]
    pub(crate) label: Option<String>,
    /// `From:` author for a synthesized header (bare diff / `git show` fallback).
    #[arg(long, default_value = "boot2deb import <import@boot2deb>")]
    pub(crate) author: String,
    /// Subject override — the title for a bare diff containing none, or an override
    /// for `git show`. Ignored for an already-formatted mbox.
    #[arg(long)]
    pub(crate) subject: Option<String>,
    /// DEP-3 `Origin:` provenance trailer to add to the commit message.
    #[arg(long)]
    pub(crate) origin: Option<String>,
    /// `patches` repo checkout to write into (default: the config root's sibling
    /// `../patches`). `patch import` requires this local clone — it writes the patch
    /// file and edits the series there — unlike `build`, which auto-fetches pinned
    /// commits.
    #[arg(long)]
    pub(crate) patches_path: Option<PathBuf>,
    /// Source checkout to dry-run `git am`-verify the spliced series against.
    /// The patches repo is written only if it applies. Omit to import without verifying
    /// (a warning is printed).
    #[arg(long)]
    pub(crate) verify_tree: Option<PathBuf>,
    /// Replace the destination file if it already exists (default: refuse). A patch the
    /// series already lists keeps its place in it.
    #[arg(long)]
    pub(crate) force: bool,
}

/// The axis overrides `resolve` and `doctor` accept, mapped onto [`Overrides`].
#[derive(Args, Default)]
pub(crate) struct OverrideArgs {
    /// Kernel definition id (`list-kernels` shows the valid values). Default: the
    /// recipe/device `default_kernel`. Must be one of the device's
    /// `supported_kernels`.
    #[arg(long)]
    pub(crate) kernel: Option<String>,
    /// u-boot patch series (e.g. `rk3576-display`). Default: the recipe/device
    /// `default_uboot_series`. Must be one of the device's `supported_uboot_series`.
    /// An error on a board whose boot method builds no u-boot.
    #[arg(long = "uboot-series")]
    pub(crate) uboot_series: Option<String>,
    /// Where the BL31 inside `u-boot.itb` comes from: `rkbin` (Rockchip's prebuilt
    /// blob) or `tfa` (Trusted Firmware-A built from source). Default: the
    /// recipe/device `default_bl31`. Must be one of the device's `supported_bl31`.
    #[arg(long, value_parser = parse_bl31)]
    pub(crate) bl31: Option<Bl31Provider>,
    /// Debian suite the image is built for (e.g. `forky`, `trixie`). Default: the
    /// recipe/device `default_suite`. Re-pinning it for a build is `update`'s job —
    /// here it resolves a different build point.
    #[arg(long)]
    pub(crate) suite: Option<String>,
    /// Image packaging: `combined` (one whole-disk image) or `split` (a
    /// bootloader-only image plus a separate rootfs image, for a two-medium install).
    /// Default: the recipe/device `default_layout`.
    #[arg(long, value_parser = parse_layout)]
    pub(crate) layout: Option<Layout>,
    /// What finds the kernel on the image and starts it: `extlinux` (u-boot reads
    /// `/boot/extlinux/extlinux.conf`) or `efi` (the firmware starts GRUB from an EFI
    /// system partition). Default: the recipe's `loader`, else the boot method's
    /// `default_loader`. Must be one of the boot method's `loaders`.
    #[arg(long, value_parser = parse_loader)]
    pub(crate) loader: Option<Loader>,
    /// How the board boots: `rockchip-rkbin` (u-boot compiled into a raw gap),
    /// `depthcharge` (a signed ChromeOS kernel partition) or `rpi-firmware` (the
    /// Raspberry Pi firmware loads u-boot from a FAT partition). Default: the device's own.
    /// Must be one of the device's `supported_boot_methods`.
    #[arg(long = "boot-method", value_parser = parse_boot_method)]
    pub(crate) boot_method: Option<BootMethod>,
    /// Depthcharge board profile (e.g. `speedy-libreboot`). A profile describes the
    /// *firmware* a unit runs, not the board model, so a unit with replacement
    /// firmware can take a different one. Must be in the device's
    /// `supported_boards`. An error under a boot method with no board profile.
    #[arg(long)]
    pub(crate) board: Option<String>,
    /// Rootfs feature add-in, repeatable (`--feature media-accel-rockchip`). When
    /// any is given, replaces the recipe's feature list.
    #[arg(long = "feature")]
    pub(crate) features: Vec<String>,
    /// Total image size (e.g. `4G`). Default: the recipe/device `image_size`. The
    /// rootfs grows to fill its medium on first boot, so this bounds the *artifact*,
    /// not the installed system.
    #[arg(long = "image-size")]
    pub(crate) image_size: Option<String>,
    /// System locale — the image's `LANG` (e.g. `de_DE.UTF-8`). Default: the
    /// recipe/base `locale`. Always generated into the image, so it is safe to name a
    /// locale nothing else lists.
    #[arg(long)]
    pub(crate) locale: Option<String>,
    /// Extra locale to generate into the image, repeatable (`--locale-gen
    /// fr_FR.UTF-8`). When any is given, replaces the base `locales_generate` list.
    /// The system locale is generated regardless.
    #[arg(long = "locale-gen")]
    pub(crate) locales_generate: Vec<String>,
    /// System timezone (e.g. `America/New_York`). Default: the recipe/base `timezone`.
    #[arg(long)]
    pub(crate) timezone: Option<String>,
    /// NTP server the image prefers, repeatable (`--ntp-server ntp.lan`). Default: the
    /// recipe/base `ntp_servers`. When any is given, replaces that list. The
    /// distribution's own servers are kept either way, so this sets a preference rather
    /// than the only source. It is worth setting for a board that boots on a network the
    /// public servers cannot be reached from.
    #[arg(long = "ntp-server")]
    pub(crate) ntp_servers: Vec<String>,
    /// Console keyboard layout (e.g. `gb`). Default: the recipe/device `keymap`, and
    /// none at all on a headless board. Sets `XKBLAYOUT`. The model, variant, and
    /// options keep their defaults — set those in the device's `[keymap]` table.
    #[arg(long)]
    pub(crate) keymap: Option<String>,
    /// What `sudo` asks of the default account: `nopasswd` (root with no prompt) or
    /// `password` (prompts for the account's own). Default: the recipe/base `sudo`.
    #[arg(long, value_parser = parse_sudo_policy)]
    pub(crate) sudo: Option<SudoPolicy>,
    /// Length of the generated per-image first-boot password. Default: the recipe/base
    /// `first_boot_password_length`. Shorter is friendlier to transcribe at a console,
    /// and weaker in exactly one way: an attack on the password hash inside a shared
    /// image. To log in without it, authorize an SSH key (`ssh_authorized_keys`) rather
    /// than shortening this. `sudo` and the console still ask for it. Refused on a point whose
    /// password is supplied (`first_boot_password = "supplied"`), which draws none.
    #[arg(long = "password-length")]
    pub(crate) password_length: Option<u8>,
}

impl From<OverrideArgs> for Overrides {
    fn from(a: OverrideArgs) -> Self {
        Overrides {
            // The deliverable is a recipe property, not a CLI override; a direct device
            // build is always an image.
            deliverable: Default::default(),
            kernel: a.kernel,
            uboot_series: a.uboot_series,
            bl31: a.bl31,
            suite: a.suite,
            // Recipe-only: the generator decides what the image's own kernel upgrades
            // run, which is a property of the build point rather than of one invocation.
            initramfs_generator: None,
            layout: a.layout,
            loader: a.loader,
            boot_method: a.boot_method,
            board: a.board,
            features: (!a.features.is_empty()).then_some(a.features),
            image_size: a.image_size,
            locale: a.locale,
            locales_generate: (!a.locales_generate.is_empty()).then_some(a.locales_generate),
            timezone: a.timezone,
            ntp_servers: (!a.ntp_servers.is_empty()).then_some(a.ntp_servers),
            keymap: a.keymap.as_deref().map(Keymap::from_layout),
            sudo: a.sudo,
            // Config-only: the source, the hash it selects and the expiry describe the
            // image a point produces. The hash has a second reason. Other users can read
            // a command line in `ps`.
            first_boot_password: None,
            first_boot_password_length: a.password_length,
            first_boot_password_hash: None,
            first_boot_password_expire: None,
            // Authorized keys are config-only. A key is written down so that *every*
            // build of a point includes it, which a per-invocation flag cannot express —
            // and a flag on `resolve` would name a point `build` could not reach.
            ssh_authorized_keys: None,
            // Config-only for the same reason, and one more: the resolved list is a
            // union across the hardware layers, so a flag would have to say whether it
            // added to that or replaced it. A recipe's `groups` replaces; there is no
            // second spelling.
            groups: None,
        }
    }
}

// clap value parsing reuses the model's FromStr (kebab-case).
fn parse_layout(s: &str) -> Result<Layout, String> {
    s.parse()
}
fn parse_rootfs_label(s: &str) -> Result<String, String> {
    boot2deb_engine::image::check_rootfs_label(s).map_err(|e| e.to_string())?;
    Ok(s.to_string())
}
fn parse_loader(s: &str) -> Result<Loader, String> {
    s.parse()
}
fn parse_boot_method(s: &str) -> Result<BootMethod, String> {
    s.parse()
}
fn parse_bl31(s: &str) -> Result<Bl31Provider, String> {
    s.parse()
}
fn parse_sudo_policy(s: &str) -> Result<SudoPolicy, String> {
    s.parse()
}
/// Parse the `--snapshot` activation mode, matching the lock's serialized form.
fn parse_snapshot_mode(s: &str) -> Result<SnapshotMode, String> {
    match s {
        "off" => Ok(SnapshotMode::Off),
        "fallback" => Ok(SnapshotMode::Fallback),
        "pin" => Ok(SnapshotMode::Pin),
        other => Err(format!(
            "unknown snapshot mode '{other}' (expected off|fallback|pin)"
        )),
    }
}
/// Parse the `patch import --scope` value, reusing the model's `FromStr`.
fn parse_scope(s: &str) -> Result<Scope, String> {
    s.parse()
}

/// Parse a `NAME=SRC` clone-source override into its two halves.
///
/// Split at the *first* `=`, because a source can contain one (a URL query, a path)
/// while a `device_kmods` entry name cannot: it is a bare identifier. Both halves
/// must be non-empty: `--kmod-src aic8800=` is a truncated command line, not a request
/// to clone from nowhere.
fn parse_named_source(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, src)) if !name.is_empty() && !src.is_empty() => {
            Ok((name.to_string(), src.to_string()))
        }
        _ => Err(format!(
            "expected NAME=SRC (e.g. aic8800=../aic8800), got '{s}'"
        )),
    }
}

/// Parse `--jobs`: a positive `make -j` count. 0 is rejected — `make -j0` means
/// "unlimited", which is never what a typo intends.
fn parse_jobs(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(0) => Err("must be at least 1 (omit --jobs to use all cores)".into()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_jobs_rejects_zero() {
        assert_eq!(parse_jobs("4"), Ok(4));
        assert!(parse_jobs("0").unwrap_err().contains("at least 1"));
        assert!(parse_jobs("x").is_err());
    }

    #[test]
    fn compress_none_stands_alone_and_anything_else_keeps_its_order() {
        use ImageCompressionArg as A;
        assert_eq!(image_compression(&[A::None]), Ok(Vec::new()));
        // Order is the operator's preference and decides which container the
        // finished-build hint points at, so it is preserved, not normalized.
        assert_eq!(
            image_compression(&[A::Gz, A::Xz]),
            Ok(vec![ImageCompression::Gz, ImageCompression::Xz])
        );
        // A format given twice would just overwrite its own artifact.
        assert_eq!(
            image_compression(&[A::Xz, A::Gz, A::Xz]),
            Ok(vec![ImageCompression::Xz, ImageCompression::Gz])
        );
        // `none` alongside a format is two contradictory readings, so it is an
        // error rather than a guess that could delete a raw image.
        assert!(image_compression(&[A::None, A::Xz]).is_err());
        assert!(image_compression(&[A::Xz, A::None]).is_err());
    }

    #[test]
    fn a_named_source_splits_at_the_first_equals() {
        assert_eq!(
            parse_named_source("aic8800=../aic8800"),
            Ok(("aic8800".into(), "../aic8800".into()))
        );
        // A source may hold `=` (a URL query); a kmod name may not, so the first
        // separator is the right one and the rest belongs to the source.
        assert_eq!(
            parse_named_source("aic8800=https://host/r.git?a=b"),
            Ok(("aic8800".into(), "https://host/r.git?a=b".into()))
        );
        for bad in ["aic8800", "=../src", "aic8800=", ""] {
            assert!(
                parse_named_source(bad).unwrap_err().contains("NAME=SRC"),
                "'{bad}' should be rejected"
            );
        }
    }

    #[test]
    fn the_command_tree_is_well_formed() {
        // clap's own consistency checks (duplicate flags, bad conflicts_with targets,
        // ill-formed defaults) run here rather than surfacing as a runtime panic.
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
