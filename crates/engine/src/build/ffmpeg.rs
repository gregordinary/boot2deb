//! ffmpeg-rk compile stage: assemble the hybrid FFmpeg and package it as the
//! `ffmpeg-rk` `.deb`. It is mainline V4L2-request stateless *decode* from the Kwiboo
//! base, with Rockchip rkmpp *encode* and rkrga *scale* grafted on from nyanmisaka.
//!
//! The graft is the series' ffmpeg `git am` series: the nyanmisaka encode/scale
//! commits, resolved and materialized as patches, followed by the NV15 scale_rkrga
//! fix. One of them, the RKMPP hwcontext, needs a 3-way conflict resolution a plain
//! cherry-pick cannot reproduce. A patch that will not apply is a hard error naming
//! it, the "never silently skip" contract of the verify gate. The build fetches only
//! the base tree, and the series includes the graft.
//!
//! Then `./configure` + `make` + `make install` run inside a target-arch
//! [`BuildSandbox`]. The staged install tree is wrapped into a self-contained `.deb`
//! installing to `/opt/ffmpeg-rk`, so it coexists with any system FFmpeg.
//!
//! ffmpeg build-depends on the userspace `-dev` packages (`librockchip-mpp-dev` +
//! `librga-dev`) and runtime-depends on `librockchip-mpp1` + `librga2`. Those packages
//! are this build's own output. The stage therefore publishes the `.deb`s a prior
//! [`userspace`] run produced as a trusted `file://` pool, and layers them into its
//! build root from there. They are resolved like any other package, with their
//! transitive dependencies, rather than pushed into the tree behind the resolver's
//! back.
//!
//! [`userspace`]: crate::build::userspace

use crate::build::elf;
use crate::build::{
    self, pick_deb, stage_artifact, BuildEnv, CloneMode, ClonePinned, PatchScope, PatchSource,
    SeriesIdentity,
};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git;
use crate::repo::LocalDistsRepo;
use crate::sandbox::{BuildRoot, BuildRootSpec, BuildSandbox, SandboxRun};
use boot2deb_core::lock::{FfmpegPins, GitPin, Lock, UserspacePin};
use boot2deb_core::model::{ExtraDebTarget, FfmpegLib, UserspaceTree};
use std::path::{Path, PathBuf};

/// Install prefix baked into the build; keeps `ffmpeg-rk` out of the system FFmpeg's
/// paths so both can coexist. The coexistence is required, not merely tidy: this
/// tree's `libav*`/`libsw*` have the same sonames as the suite's own FFmpeg packages,
/// so the two sets must never meet on one search path — see [`rpath_ldflag`], which is
/// what makes the separation hold at runtime.
///
/// A caller runs the programs either by absolute path under this prefix or through
/// the `-rk`-suffixed links [`stage_path_symlinks`] puts in `/usr/bin`.
const INSTALL_PREFIX: &str = "/opt/ffmpeg-rk";

/// The artifact-store node this stage keys its outputs under, and the label
/// [`why-rebuild`](crate::plan) predicts against.
///
/// A constant because the two have to be the *same string*. The store is keyed by
/// `(node, signature)`. A prediction computed under a different node name would
/// answer a question about an entry no build ever wrote. It is the counterpart of the
/// path helper above — one says where the tree is, this says where the artifacts are.
pub const NODE: &str = "ffmpeg";

/// Stage-recipe version for the ffmpeg tree signature: bump when the
/// fetch/patch logic that shapes the reused tree changes.
const CLONE_STAGE_VERSION: u32 = 2;

/// Where this stage's scratch lives under `work_dir` (`<work_dir>/ffmpeg`). That is
/// the source tree at [`tree_dir`], the install staging beside it, and the pool the
/// layer resolves this build's own `.deb`s from. Exposed for the same reason
/// [`kernel::tree_dir`](crate::build::kernel::tree_dir) is. A reader of the tree
/// restates no layout literal, and [`crate::shell`] starts an interactive session in
/// it.
pub fn stage_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("ffmpeg")
}

/// The ffmpeg source tree this stage clones and reuses (`<work_dir>/ffmpeg/build`).
pub fn tree_dir(work_dir: &Path) -> PathBuf {
    stage_dir(work_dir).join("build")
}

/// Stage-recipe version for the ffmpeg **output** signature (Tier-2 artifact cache):
/// bump when the configure/compile/package logic changes the produced `.deb`
/// in a way the folded inputs do not already capture.
const OUTPUT_STAGE_VERSION: u32 = 3;

/// Debian package name.
const PKG_NAME: &str = "ffmpeg-rk";

/// Where the lookup probe appends, relative to the stage root — a bound host path, so
/// the record outlives the cage that wrote it and is not itself in the overlay under
/// investigation.
const LOOKUP_PROBE_REPORT: &str = "lookup-probe.log";

/// ffmpeg build-deps layered into its build root. The base tooling
/// (`build-essential`, `pkg-config`) is already in the sandbox base set; these are
/// the codec/format libraries `./configure` probes, and they come from the suite.
/// `librockchip-mpp-dev` / `librga-dev` are *not* here — they are this build's own
/// output, added per SoC by [`userspace_layer_packages`] and resolved from the pool.
///
/// The nonfree flavor's own dep is not here either, for the same reason it is not in
/// [`BASE_CONFIGURE_FLAGS`]: see [`NONFREE_DEPS`].
const FFMPEG_DEPS: &[&str] = &[
    "nasm",
    "libdrm-dev",
    "libudev-dev",
    "libass-dev",
    "libx264-dev",
    "libx265-dev",
    "libdav1d-dev",
    "libssl-dev",
    "libfreetype-dev",
    // Build-root only: headers and loader stub for `--enable-vulkan` in
    // [`BASE_CONFIGURE_FLAGS`]. `libvulkan-dev` is the largest entry in this list by
    // an order of magnitude (~37 MB, nearly all of it the registry XML and the
    // validation headers) and none of it is in an image.
    "libvulkan-dev",
    // The shader compiler FFmpeg's build runs. Every Vulkan filter's shaders are
    // compiled to SPIR-V when FFmpeg is built, and `./configure` builds none of those
    // filters unless `check_glslc` finds a `glslc` binary. Debian ships it in its own
    // package.
    "glslc",
    // The SPIR-V definitions swscale's Vulkan backend compiles against. Header-only.
    "spirv-headers",
];

/// A library the build links only on the suites that ship a version `./configure`
/// accepts, with the flag that asks for it and the build-root package it needs.
///
/// The suites are enumerated rather than given as a minimum version, as a
/// suite-conditional package's are: whether an archive ships a new enough library
/// is a fact about that archive, so listing the suite restates the claim whenever one
/// is added, and boot2deb keeps no ordering of releases. A suite that is not listed
/// builds without the library, which is a smaller FFmpeg rather than a failed
/// configure.
struct SuiteLib {
    /// The `./configure` flag, added to [`configure_flags`] on the named suites.
    flag: &'static str,
    /// The `-dev` package that satisfies the flag's probe, layered by
    /// [`layer_packages`] on exactly the same suites.
    dev: &'static str,
    /// The suites whose archive ships a version the pinned FFmpeg accepts.
    suites: &'static [&'static str],
}

/// The [`SuiteLib`]s, in the order their flags are passed.
///
/// `libplacebo` adds `vf_libplacebo`: scale, tone-map, deinterlace and alpha
/// compositing over the Vulkan context `--enable-vulkan` builds. The pinned FFmpeg
/// requires 7.351 or later. trixie ships 7.349, so a trixie build has every other
/// Vulkan filter and no `vf_libplacebo`.
const SUITE_LIBS: &[SuiteLib] = &[SuiteLib {
    flag: "--enable-libplacebo",
    dev: "libplacebo-dev",
    suites: &["forky", "sid", "resolute"],
}];

/// The [`SUITE_LIBS`] entries a build on `suite` links.
fn suite_libs(suite: &str) -> impl Iterator<Item = &'static SuiteLib> + '_ {
    SUITE_LIBS.iter().filter(move |l| l.suites.contains(&suite))
}

/// The build-deps the nonfree flavor adds, layered only when this build is one
/// ([`ResolvedImage::ffmpeg_nonfree`](boot2deb_core::ResolvedImage::ffmpeg_nonfree)).
///
/// `./configure` is a probe suite, so a `-dev` package left in the root of a free
/// build would be an input with no matching output: the flag that would compile
/// against it is absent, and the produced deb would be described by a dependency set
/// it does not reflect. It is dropped rather than left harmlessly present so the free
/// build's inputs state the same thing its binary does.
const NONFREE_DEPS: &[&str] = &["libfdk-aac-dev"];

/// The userspace libraries this build's ffmpeg is **configured against**, which is not
/// the same as the trees the SoC pins.
///
/// MPP is linked whenever the SoC declares it. RGA is linked only alongside MPP: the
/// rkrga filters allocate `AVRKMPPFramesContext` frames and ffmpeg's `./configure`
/// rejects `--enable-rkrga` without `--enable-rkmpp`, so a SoC that pins librga and no
/// MPP produces an ffmpeg with no librga `NEEDED` entry at all. That SoC still builds
/// and ships `librga2` for programs that speak the API directly — it is simply not
/// ffmpeg's library there.
///
/// One predicate, read by [`configure_flags`], the build root's package list and the
/// produced deb's runtime `Depends`, so those three cannot disagree about what was
/// linked — a disagreement fails the stage on a correct build, since the deb declares a
/// dependency the binary does not have.
fn linked_userspace(trees: &[UserspaceTree]) -> Vec<&UserspaceTree> {
    let have = |name: &str| trees.iter().any(|t| t.name == name);
    trees
        .iter()
        .filter(|t| {
            // A tree ffmpeg has no flag for is not something it links.
            t.ffmpeg_flag.is_some()
                // And one whose ffmpeg support needs another tree is linked only
                // alongside it — the rkrga case above.
                && t.ffmpeg_requires.iter().all(|need| have(need))
        })
        .collect()
}

/// The userspace `.deb` name prefixes ffmpeg build-depends on for this build, in
/// install order — each linked tree's runtime lib first, then its `-dev`.
///
/// Derived from [`linked_userspace`], not from the declared set: ffmpeg build-depends on
/// a userspace package exactly when it is configured against that library. Demanding
/// `librockchip-mpp-dev` on a SoC that builds no MPP would fail the stage looking for a
/// `.deb` nothing produces.
fn userspace_dep_prefixes(trees: &[UserspaceTree]) -> Vec<String> {
    linked_userspace(trees)
        .into_iter()
        .flat_map(|t| t.links.iter().map(|l| format!("{l}_")))
        .collect()
}

/// The userspace packages ffmpeg's build root layers in — **each tree's runtime library
/// and its `-dev`**, one pair per userspace tree the SoC declares. The layered
/// counterpart of [`userspace_dep_prefixes`], and deliberately the same set.
///
/// Names, not file paths: they are resolved from the build pool like any other package,
/// with their transitive dependencies, rather than pushed into the tree behind the
/// resolver's back.
///
/// **Both halves are named explicitly because the vendor packaging does not relate
/// them.** `librockchip-mpp-dev` declares `Depends: librockchip-mpp1`, but `librga-dev`
/// declares no dependencies at all — so asking only for the `-dev` packages yields a
/// build root with librga's headers and `librga.pc` but no `librga.so`, and ffmpeg's
/// `./configure` fails its link probe with "librga not found using pkg-config". The
/// runtime library is also what contains the `shlibs` `dpkg-shlibdeps` reads, so naming
/// it is what makes the produced deb's `Depends` resolvable at all.
///
/// Derived from [`linked_userspace`] for the same reason the prefixes are: asking for
/// `librockchip-mpp-dev` on a SoC that builds no MPP would fail the resolution on a
/// package the pool cannot hold, and layering a library this build does not configure
/// against puts headers in the root that no probe reads.
fn userspace_layer_packages(trees: &[UserspaceTree]) -> Vec<String> {
    linked_userspace(trees)
        .into_iter()
        .flat_map(|t| t.links.iter().cloned())
        .collect()
}

/// The whole build-dependency set this stage layers over the sandbox base: the suite's
/// codec libraries plus this build's own userspace `.deb`s.
///
/// One function, read by the [`BuildRootSpec`] that stages the layer *and* by the
/// output signature that keys on it. A package therefore cannot reach `./configure`
/// without reaching the key. That matters here more than anywhere: ffmpeg's
/// `./configure` is a probe suite, and every entry decides whether a codec is compiled
/// in. [`crate::shell`] reads it too, so an interactive session starts in the root this
/// stage compiles in rather than one that resembles it.
///
/// `nonfree` is the build's license flavor, and it moves this set in step with the
/// configure flags. The two flavors differ in what they ask `./configure` for *and* in
/// what is present for it to find. That is what makes them different builds rather
/// than the same build described differently. `suite` moves it the same way. Some
/// libraries are linked only on the suites that ship a version `./configure`
/// accepts. Each is layered on exactly the suites its flag is added on.
pub fn layer_packages(
    trees: &[UserspaceTree],
    nonfree: bool,
    libs: &[FfmpegLib],
    suite: &str,
) -> Vec<String> {
    let mut packages: Vec<String> = FFMPEG_DEPS.iter().map(|p| (*p).to_string()).collect();
    packages.extend(suite_libs(suite).map(|l| l.dev.to_string()));
    if nonfree {
        packages.extend(NONFREE_DEPS.iter().map(|p| (*p).to_string()));
    }
    packages.extend(userspace_layer_packages(trees));
    packages.extend(libs.iter().flat_map(|l| l.links.iter().cloned()));
    packages
}

/// The runtime packages the produced `.deb` must depend on — the runtime library of
/// each tree this build links from its own output, per [`linked_userspace`].
///
/// The *first* entry of each linked tree's `links`, which is that tree's runtime library
/// (the `-dev` follows it). It is what was linked, not what was pinned: on a SoC with
/// librga and no MPP the binary contains no librga soname, so requiring `librga2` here
/// would reject an ffmpeg that is correct for that SoC.
fn required_runtime_depends<'a>(trees: &'a [UserspaceTree], libs: &'a [FfmpegLib]) -> Vec<&'a str> {
    linked_userspace(trees)
        .into_iter()
        .filter_map(|t| t.links.first().map(String::as_str))
        .chain(
            libs.iter()
                .filter_map(|l| l.links.first().map(String::as_str)),
        )
        .collect()
}

/// Refuse a `depends` that omits a userspace library this build linked against.
///
/// `dpkg-shlibdeps` maps each `NEEDED` soname to the package whose `shlibs` claims it.
/// When that package is absent from the build root it **does not fail** — with
/// `--ignore-missing-info` it warns, and for a soname that is in no package it errors, but a
/// package present without usable `shlibs` metadata simply contributes nothing. The
/// result is an `ffmpeg-rk` deb with no `Depends: librga2` that installs cleanly and
/// breaks at runtime on the board, which no exit status reports.
///
/// So the resolved text is checked rather than the run's status. This is the exact string
/// [`control_text`] writes as `Depends:`, checked before the `.deb` is built, so a
/// dropped dependency stops the stage instead of shipping.
fn assert_userspace_depends(
    depends: &str,
    trees: &[UserspaceTree],
    libs: &[FfmpegLib],
) -> Result<(), EngineError> {
    // Field-split rather than substring-match: `librga2` must not be satisfied by
    // `librga2-dev`, and a version relation (`librga2 (>= 1.2)`) is the package plus a
    // constraint, so the name is the first token of a comma-separated field.
    let named: Vec<&str> = depends
        .split(',')
        .filter_map(|d| d.split_whitespace().next())
        .collect();
    let missing: Vec<&str> = required_runtime_depends(trees, libs)
        .into_iter()
        .filter(|want| !named.contains(want))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(EngineError::ArtifactMissing {
        what: format!(
            "runtime Depends on {} in the ffmpeg-rk control file — dpkg-shlibdeps \
             resolved `{depends}`, so the build root did not contain the shlibs of the \
             userspace package(s) this build links against",
            missing.join(", ")
        ),
        location: "debian/substvars (shlibs:Depends)".into(),
    })
}

/// `./configure` feature flags every build gets, whatever the SoC: the container
/// and codec set, plus `--enable-v4l2-request`, which needs no vendor userspace at
/// all — it decodes through the kernel's own stateless V4L2 API.
///
/// The Rockchip-specific flags are not here; they are decided per build by
/// [`configure_flags`] from the userspace trees the SoC actually declares.
///
/// `--enable-vulkan` compiles `libavutil/hwcontext_vulkan.c`, which is where a
/// V4L2-request DRM PRIME frame becomes importable at all, and with it the Vulkan
/// filters (`scale_vulkan`, `overlay_vulkan` and the rest) and swscale's Vulkan
/// compute backend. Their shaders are compiled to SPIR-V when FFmpeg is built, by the
/// `glslc` in [`FFMPEG_DEPS`], so nothing compiles a shader on the board.
/// `vf_libplacebo` is the one Vulkan path that depends on the suite: it is added per
/// suite by [`SUITE_LIBS`].
///
/// Linking them costs the image the Vulkan runtime libraries through the deb's
/// `Depends`, and nothing else: the GPU driver that actually executes the work is an
/// ICD loaded at runtime, is not a dependency of anything here, and is opted into per
/// image by the `vulkan` rootfs feature.
///
/// `--enable-libdav1d` is the software AV1 decoder. FFmpeg's native `av1` decoder only
/// drives hwaccels, so without it an AV1 stream that no hardware decoder takes cannot
/// be decoded at all, and an image that decodes in software cannot transcode AV1.
///
/// This set is redistributable: `--enable-gpl` and `--enable-version3` admit only
/// libraries whose licenses combine with the GPL, so the binary it produces may be
/// passed on. The flags that forfeit that are [`NONFREE_CONFIGURE_FLAGS`], and they
/// are added per build rather than kept here.
const BASE_CONFIGURE_FLAGS: &[&str] = &[
    "--enable-gpl",
    "--enable-version3",
    "--enable-shared",
    "--disable-static",
    "--enable-libdrm",
    "--enable-libudev",
    "--enable-v4l2-request",
    "--enable-libx264",
    "--enable-libx265",
    "--enable-libdav1d",
    "--enable-libass",
    "--enable-libfreetype",
    "--enable-openssl",
    "--enable-vulkan",
];

/// The `./configure` flags that make the produced binary undistributable, added only
/// for a build whose selection asked for them
/// ([`ResolvedImage::ffmpeg_nonfree`](boot2deb_core::ResolvedImage::ffmpeg_nonfree)).
///
/// The two are one flag, not two: `--enable-nonfree` is the license option that allows
/// encoders whose terms cannot be combined with the GPL, and FFmpeg's own
/// `./configure` *rejects* `--enable-libfdk-aac` against `--enable-gpl` without it. So
/// they are added together and removed together, and a build including one and not the
/// other does not configure.
///
/// FDK-AAC is today's only member of that class here. The set is named for the gate
/// rather than for the library so adding a second one is an entry in this list, not a
/// second axis.
const NONFREE_CONFIGURE_FLAGS: &[&str] = &["--enable-nonfree", "--enable-libfdk-aac"];

/// The linker flag that bakes the install `libdir` into every object this stage
/// builds, so each finds its siblings without help from the environment.
///
/// The bundled `libav*`/`libsw*` have the *same* sonames as Debian's own FFmpeg
/// packages — `libavcodec.so.62`, `libavutil.so.60`, `libavfilter.so.11` and the rest
/// — so the one thing this deb must never do is put its `libdir` on the system-wide
/// search path. An `/etc/ld.so.conf.d` drop-in would silently re-point every program
/// on the box that links `libavcodec.so.62` at this build, which is exactly the
/// shadowing [`INSTALL_PREFIX`] exists to prevent; a per-object `RUNPATH` keeps the
/// resolution local to these binaries and leaves the system FFmpeg alone.
///
/// It is written as an explicit linker flag rather than configure's `--enable-rpath`
/// so the emitted tag does not depend on how a given tree writes that option.
/// [`assert_runpath`] then proves it was emitted, rather than trusting that it was.
fn rpath_ldflag() -> String {
    format!("--extra-ldflags=-Wl,-rpath,{INSTALL_PREFIX}/lib")
}

/// The `./configure` flags for this build: [`BASE_CONFIGURE_FLAGS`] plus the
/// [`rpath_ldflag`] and one flag per Rockchip userspace tree the SoC declares.
///
/// The SoC's declared sources *are* the capability statement, so the configure
/// surface is derived from them rather than fixed: a part with no vendor
/// `mpp_service` pins no MPP and must not be asked for `--enable-rkmpp`, since the
/// library it would link does not exist for that build.
///
/// `--enable-rkrga` additionally requires `--enable-rkmpp` — the rkrga filters
/// allocate their frames as `AVRKMPPFramesContext`, and ffmpeg's own configure
/// rejects the pair — so librga alone yields no rkrga. On such a SoC librga is still
/// built and shipped for programs that speak its API directly; it just is not an
/// ffmpeg filter.
///
/// `nonfree` is the build's license flavor
/// ([`ResolvedImage::ffmpeg_nonfree`](boot2deb_core::ResolvedImage::ffmpeg_nonfree)):
/// it appends [`NONFREE_CONFIGURE_FLAGS`] and is the one input here that is a choice
/// rather than a consequence of the hardware.
///
/// `suite` is the build root's suite, and adds the flag of each [`SUITE_LIBS`] entry
/// that suite's archive satisfies. [`layer_packages`] reads the same table, so a flag
/// is never asked for without the package its probe needs.
fn configure_flags(
    trees: &[UserspaceTree],
    nonfree: bool,
    libs: &[FfmpegLib],
    suite: &str,
) -> Vec<String> {
    let mut flags: Vec<String> = BASE_CONFIGURE_FLAGS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    flags.extend(suite_libs(suite).map(|l| l.flag.to_string()));
    if nonfree {
        flags.extend(NONFREE_CONFIGURE_FLAGS.iter().map(|s| (*s).to_string()));
    }
    flags.push(rpath_ldflag());
    flags.extend(
        linked_userspace(trees)
            .into_iter()
            .filter_map(|t| t.ffmpeg_flag.clone()),
    );
    flags.extend(libs.iter().map(|l| l.flag.clone()));
    flags
}

/// Filesystem inputs for the ffmpeg stage.
pub struct FfmpegOptions<'a> {
    /// Kwiboo base clone source (git URL or local path). A local checkout of the
    /// FFmpeg tree makes the fetch near-instant.
    pub base_src: &'a str,
    /// The `ffmpeg` patch scope's checkout + pin — the materialized graft series plus
    /// the NV15 fix. `None` when the resolved kernel lists no patch series.
    pub patches: Option<PatchSource<'a>>,
    /// The packages the [`userspace`](crate::build::userspace) stage published for this
    /// build's lock, each already checked against its recorded digest. ffmpeg
    /// build-depends on some of them and takes those from this list, not from the
    /// output directory. It therefore never compiles against another lock's libraries.
    pub userspace_debs: &'a [PathBuf],
    /// Build FFmpeg under `--enable-nonfree` — the resolution's
    /// [`ffmpeg_nonfree`](boot2deb_core::ResolvedImage::ffmpeg_nonfree), passed through
    /// rather than re-derived so the stage cannot disagree with what was resolved.
    ///
    /// It is not in the lock because it is not a source pin. It is an axis of the
    /// build point, resolved from the selected features exactly like the feature list
    /// itself. The provenance manifest records it there. `true` produces a `.deb`
    /// that cannot be redistributed.
    pub nonfree: bool,
    /// The userspace trees this build compiles, as the SoC declares them and resolution
    /// narrowed them.
    ///
    /// The whole set, not only the ones ffmpeg links. A tree ffmpeg ignores still
    /// decides what the *userspace* stage layered over the shared sandbox base
    /// ([`layer_packages`](crate::build::userspace::layer_packages)). This stage's key
    /// folds those packages' output signatures. Recomputing them here from a smaller
    /// set would name `.deb`s that were never built.
    pub trees: &'a [UserspaceTree],
    /// Scratch directory. The ffmpeg tree, `pkg-stage`, and the built `.deb` live
    /// under `<work>/ffmpeg/`.
    pub work_dir: &'a Path,
    /// Directory the produced `.deb` is staged into.
    pub out_dir: &'a Path,
    /// Root of the Tier-2 artifact store ([`crate::artstore`]), or `None` to
    /// disable output caching. On a hit the `ffmpeg-rk` deb is restored. On a miss it
    /// is stored after the build.
    pub store: Option<&'a Path>,
    /// The prebuilt libraries this build links, from
    /// [`ResolvedImage::ffmpeg_libs`](boot2deb_core::ResolvedImage::ffmpeg_libs).
    ///
    /// They decide a `./configure` flag and a pair of build-root packages each, the
    /// same three things a linked [`UserspaceTree`] decides. The packages are resolved
    /// out of [`extra_debs`](Self::extra_debs) rather than the suite.
    pub libs: &'a [FfmpegLib],
    /// Materialized paths of the locked `extra_debs` that target this stage, which
    /// join this build's own userspace `.deb`s in the pool the build root resolves
    /// against.
    ///
    /// Paths rather than pins: the CLI materializes and verifies every locked deb
    /// once, so the stage takes bytes that are already the pinned ones.
    pub extra_debs: &'a [PathBuf],
}

/// The `ffmpeg-rk` `.deb` produced by [`build_ffmpeg`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegArtifacts {
    /// The staged `ffmpeg-rk_<version>_<arch>.deb`.
    pub deb: PathBuf,
}

/// Run the ffmpeg stage, emitting its [`Event`](crate::event::Event)s to `sink`.
///
/// Reads only the [`Lock`] for pins: the base commit and the patch series.
/// `arch` is the Debian architecture for the control file and deb name (e.g.
/// `arm64`). The `sandbox` supplies the target-arch build environment. A tree
/// already present at `<work>/ffmpeg/build` is reused (already patched) and only
/// rebuilt.
pub fn build_ffmpeg(
    lock: &Lock,
    opts: &FfmpegOptions,
    arch: &str,
    env: &BuildEnv,
    sandbox: &dyn BuildSandbox,
    sink: &dyn EventSink,
) -> Result<FfmpegArtifacts, EngineError> {
    let step = Step::start(sink, "ffmpeg");
    let stage_root = stage_dir(opts.work_dir);
    let tree = tree_dir(opts.work_dir);

    // ffmpeg build-depends on the userspace debs, so a media-accel build always
    // contains both pin sets; the CLI schedules this stage only then. Reaching it
    // without pins is an internal scheduling bug.
    let ffmpeg = lock
        .ffmpeg
        .as_ref()
        .ok_or(EngineError::MissingMediaAccelPins { stage: "ffmpeg" })?;
    if lock.userspace.is_empty() {
        return Err(EngineError::MissingMediaAccelPins { stage: "ffmpeg" });
    }
    let userspace = &lock.userspace;

    // The applied patch series identities for the signatures: ffmpeg's own tree
    // series, plus — for the userspace-dependency fold — the `userspace` scope
    // (the MPP CMA fix). Pinned by commit, or fingerprinted from the live checkout in
    // co-dev mode so an edited patch restamps the tree/deb. The `*_fp` locals
    // outlive the borrowed `SeriesIdentity`.
    let ffmpeg_fp = build::dev_series_fingerprint(opts.patches, PatchScope::Ffmpeg);
    let us_fp = build::dev_series_fingerprint(opts.patches, PatchScope::Userspace);
    let (ffmpeg_patches, us_patches) = (
        build::series_identity(opts.patches, &ffmpeg_fp),
        build::series_identity(opts.patches, &us_fp),
    );

    // Tier-2 output cache: restore the `ffmpeg-rk` deb and skip the whole
    // fetch/patch/configure/compile — the largest single-node payoff (the ~70 min
    // qemu build). Checked before the userspace-deb dependency: a cached ffmpeg
    // needs neither the sandbox nor the userspace `.deb`s (the userspace dep identity
    // in the key is recomputed from the lock, not read from the built debs).
    let key = OutputKeyInputs {
        arch,
        sandbox_id: &env.sandbox_id,
        trees: opts.trees,
        nonfree: opts.nonfree,
        patches: ffmpeg_patches,
        us_patches,
        libs: opts.libs,
    };
    let out_man = output_manifest(lock, ffmpeg, userspace, &key);
    if let Some([deb]) = build::restore_stage_outputs(
        opts.store,
        NODE,
        &out_man.signature(),
        opts.out_dir,
        &["deb"],
        &step,
    )?
    .as_deref()
    {
        step.progress(100);
        step.finish();
        return Ok(FfmpegArtifacts { deb: deb.clone() });
    }

    // Fail fast on the build-time dependency (the userspace `.deb`s) before the
    // expensive source fetch, so a forgotten userspace stage errors immediately.
    let debs = required_userspace_debs(opts.userspace_debs, opts.trees)?;
    // The ffmpeg node runs only for a media-accel image build, which resolves a suite;
    // the pool and the layer are both stamped with it.
    let suite = lock
        .rootfs
        .as_ref()
        .expect("the ffmpeg node runs only for an image build, which pins a rootfs")
        .suite
        .as_str();

    // Tier-1 reuse of the fetched+patched tree: a lock bump (base commit
    // or patch pin) rebuilds it; configure/compile re-run regardless.
    let man = clone_manifest(lock, ffmpeg, ffmpeg_patches);
    let reused = build::reuse_or_refresh_tree(&tree, &man, "ffmpeg", &step, || {
        fetch_and_patch(ffmpeg, opts, &tree, &step)
    })?;
    if reused {
        // `./configure` and `make` write into the source tree, and `make` relinks only
        // what it sees as changed. A new set of flags over old objects would give a
        // binary that neither set describes.
        build::restore_pristine_tree(&tree, "ffmpeg", &step)?;
    }
    step.progress(30);

    step.log(format!("sandbox: {}", sandbox.describe()));
    sandbox.ensure_ready(&step)?;
    // The build's own userspace `.deb`s as a trusted `file://` pool, so ffmpeg's layer
    // resolves them the way it resolves anything else — the package *and* its transitive
    // dependencies, in one resolution. This is ffmpeg's own pool, assembled from the
    // packages it build-depends on. The rootfs node's pool is a per-build snapshot of
    // every published package that it clears and rewrites on each run, so it cannot
    // keep anything.
    // Deterministic build timestamp from the locked base commit; the tree's HEAD is a
    // `git am` patch commit stamped now, so read the base explicitly. It dates both the
    // pool's `Release` — without which a publish takes the wall clock and is not
    // byte-reproducible — and the compile itself.
    let source_date_epoch = git::commit_epoch(&tree, &ffmpeg.base.commit)?;
    let pool_dir = stage_root.join("build-pool");
    // The pinned `extra_debs` this stage was given join the pool beside them, so a
    // library Debian does not include is resolved by name with its own dependencies
    // rather than unpacked into the root behind the resolver's back — the same
    // contract the build's own `.deb`s get.
    let mut debs = debs;
    debs.extend(opts.extra_debs.iter().cloned());
    let pool = LocalDistsRepo::assemble(
        &pool_dir,
        &debs,
        suite,
        arch,
        Some(source_date_epoch),
        &step,
    )?;
    let packages = layer_packages(opts.trees, opts.nonfree, opts.libs, suite);
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    let root = sandbox.build_root(
        &BuildRootSpec {
            packages: &packages,
            pool: Some(pool.file_url()),
            stage: "ffmpeg",
        },
        &step,
    )?;
    step.progress(45);

    // Bind the ffmpeg stage root so the build tree, pkg-stage, and produced .deb
    // are all visible inside the sandbox at their host paths.
    let binds = [stage_root.clone()];
    let pkg_stage = stage_root.join("pkg-stage");
    // A stale pkg-stage from an interrupted run would poison `make install`.
    let _ = std::fs::remove_dir_all(&pkg_stage);

    let build_env = [(
        "SOURCE_DATE_EPOCH".to_string(),
        source_date_epoch.to_string(),
    )];

    configure(
        &root,
        &tree,
        &binds,
        &build_env,
        &configure_flags(opts.trees, opts.nonfree, opts.libs, suite),
        &step,
    )?;
    step.progress(55);
    compile(
        &root,
        env,
        &tree,
        &stage_root.join(LOOKUP_PROBE_REPORT),
        &binds,
        &build_env,
        &step,
    )?;
    step.progress(85);
    install_to_stage(&root, &tree, &pkg_stage, &binds, &step)?;
    // The staged tree must be able to run from where it will be installed before it is
    // worth archiving: a missing RUNPATH is invisible to `make install` and fatal on
    // the board. Checked here, so the stage fails rather than shipping.
    assert_runpath(&pkg_stage, &step)?;
    stage_path_symlinks(&pkg_stage, &step)?;
    step.progress(88);

    // Derive the runtime Depends from what the built binaries actually link
    // (`dpkg-shlibdeps`), rather than a hand-maintained soname list — so the deb
    // tracks whatever library versions the target suite currently ships.
    let depends = resolve_depends(&root, &stage_root, &pkg_stage, arch, &binds, &step)?;
    // A missing `shlibs` entry does not fail `dpkg-shlibdeps`; it silently drops the
    // dependency. So the run's exit status proves nothing about the one thing the pool
    // exists to deliver, and the resolved text is checked instead.
    assert_userspace_depends(&depends, opts.trees, opts.libs)?;
    step.progress(90);

    let version = deb_version(
        &ffmpeg.base,
        source_date_epoch,
        patches_epoch(opts.patches)?,
        &recipe_manifest(lock, ffmpeg, userspace, &key).signature(),
    );
    let control = control_text(
        arch,
        &version,
        &depends,
        &configure_flags(opts.trees, opts.nonfree, opts.libs, suite),
    );
    write_control(&pkg_stage, &control)?;
    let deb_name = format!("{PKG_NAME}_{version}_{arch}.deb");
    let deb_in_stage = stage_root.join(&deb_name);
    package_deb(&root, &pkg_stage, &deb_in_stage, &build_env, &binds, &step)?;

    let deb = stage_artifact(opts.out_dir, &deb_in_stage)?;
    step.log(format!("staged {deb_name}"));

    // Store the deb under the output signature.
    build::store_stage_outputs(
        opts.store,
        NODE,
        &out_man.signature(),
        &[("deb", deb.as_path())],
        &step,
    )?;
    step.progress(100);
    step.finish();
    Ok(FfmpegArtifacts { deb })
}

/// The build-shaped half of the ffmpeg output key: everything that decides the produced
/// `.deb` and is not already in the lock.
///
/// A struct rather than six positional arguments, for the reason
/// [`rootcache::CacheKeyInputs`](crate::rootcache::CacheKeyInputs) gives. Most of these
/// are `&str`- or `bool`-shaped, so a swapped pair would silently change every key
/// rather than fail to compile. A wrong key here restores a deb built from something
/// else.
#[derive(Clone, Copy)]
pub struct OutputKeyInputs<'a> {
    /// The Debian architecture the deb is built for.
    pub arch: &'a str,
    /// The sandbox instance that compiles it: which mirror its userland came from, and
    /// which `qemu-user` runs its compiler.
    pub sandbox_id: &'a str,
    /// The userspace trees this build compiles, as the SoC declares them and resolution
    /// narrowed them. They decide the configure flags, the layered build-deps and the
    /// folded dependency signatures at once. The key therefore contains the set rather
    /// than a flag per tree.
    pub trees: &'a [UserspaceTree],
    /// The license flavor — `--enable-nonfree`. It moves both folded inputs at once
    /// (the ordered `configure_flags` and the `build_deps` set), so the key separates
    /// the two flavors without a term of its own.
    pub nonfree: bool,
    /// The ffmpeg patch series' identity.
    pub patches: SeriesIdentity<'a>,
    /// The userspace patch series' identity, folded through MPP's dep signature.
    pub us_patches: SeriesIdentity<'a>,
    /// The prebuilt libraries this build links. They move the configure flags and the
    /// layered build-deps together, and their bytes are folded separately from the
    /// lock. A re-cut deb of the same library therefore rebuilds rather than restores.
    pub libs: &'a [FfmpegLib],
}

/// The Tier-2 output signature manifest of the `ffmpeg-rk` deb. It folds the
/// Tier-1 tree signature ([`clone_manifest`]) as a dependency (base commit + patch
/// series), then the inputs the sandbox build adds:
///
/// - The `./configure` feature flags (order-sensitive)
/// - The target arch
/// - The base ref, which becomes the deb version
/// - The **suite**
/// - The host's sandbox identity and what is layered over it
///
/// Unlike the host-cross kernel/u-boot nodes, ffmpeg compiles inside the target-arch
/// sandbox, whose toolchain is the suite's `gcc`. The suite stands in for that
/// toolchain identity, and the runtime `Depends` `dpkg-shlibdeps` resolves against the
/// suite's libraries. The residual within-suite `gcc` point-release drift is bounded
/// and these accel debs are not byte-gated, so a hit restores a functionally
/// equivalent deb. `--no-artifact-cache` forces a rebuild.
///
/// It also folds the Tier-2 output signatures of the **MPP** and **RGA** userspace
/// packages ffmpeg build-depends on (`--enable-rkmpp`/`--enable-rkrga`), recomputed
/// from the lock. The built ffmpeg deb links against those `.deb`s. A change to a
/// userspace pin, patch series, suite, or arch must invalidate the cached deb rather
/// than restore a stale one. Only
/// MPP has the `userspace` patch scope, so its dep folds `us_patches`
/// while RGA is unpatched. Folding the lock-derived dep *signatures* (not the built
/// deb bytes) keeps the key computable without the userspace `.deb`s present.
///
/// Public so `why-rebuild` ([`crate::plan`]) asks the artifact store the same
/// question this stage does, rather than reimplementing the key it is asking under.
pub fn output_manifest(
    lock: &Lock,
    ffmpeg: &FfmpegPins,
    userspace: &[UserspacePin],
    key: &OutputKeyInputs,
) -> crate::signature::SignatureManifest {
    let &OutputKeyInputs {
        arch,
        sandbox_id,
        trees,
        nonfree,
        // Ffmpeg's own series, which the recipe folds.
        patches: _,
        us_patches,
        libs,
    } = key;
    // The ffmpeg node runs only for a media-accel image build, which resolves a suite.
    let suite = lock
        .rootfs
        .as_ref()
        .expect("the ffmpeg node runs only for an image build, which pins a rootfs")
        .suite
        .as_str();
    let recipe = recipe_manifest(lock, ffmpeg, userspace, key).signature();
    let us_inputs = crate::build::userspace::PatchInputs::from_lock(lock, us_patches);
    let mut b = crate::signature::SignatureBuilder::new("ffmpeg:out", OUTPUT_STAGE_VERSION);
    b.fold_dep(&recipe)
        .fold_scalar("arch", arch)
        .fold_scalar("suite", suite)
        // The sandbox instance that compiles this deb — which mirror its userland came
        // from, and which `qemu-user` runs its compiler. See
        // [`BuildEnv::sandbox_id`](crate::build::BuildEnv::sandbox_id).
        .fold_scalar("sandbox", sandbox_id)
        // What was layered over that sandbox, from the same function that stages it.
        // `./configure` is a probe suite, so every entry decides whether a codec is
        // compiled in.
        .fold_set("build_deps", &layer_packages(trees, nonfree, libs, suite));
    // Fold a dependency only for a tree this build has. Folding the absent ones as
    // empty would make two SoCs with different hardware hash alike; omitting them
    // keeps the signature a statement about what was actually linked. The recipe's
    // flags already record *which* trees those were, so the two cannot disagree.
    for (tree, pin) in linked_pins(trees, userspace) {
        let dep = crate::build::userspace::output_manifest_for(
            &tree.name,
            &pin.commit,
            suite,
            arch,
            sandbox_id,
            trees,
            crate::build::userspace::receives_userspace_patches(tree).then_some(&us_inputs),
        )
        .signature();
        b.fold_dep(&dep);
    }
    b.manifest()
}

/// What the lock and the config tree say about the `ffmpeg-rk` package, whichever host
/// builds it:
///
/// - The base ref and commit, and the patch series
/// - The `./configure` flags
/// - The source of each userspace library it links
/// - The sha256 of each prebuilt library it links
///
/// It is the part of [`output_manifest`] that the package's version is written from
/// ([`deb_version`]). The host's `qemu-user` and the sandbox's mirror are not in it, so
/// two hosts that build one lock give the package one version.
fn recipe_manifest(
    lock: &Lock,
    ffmpeg: &FfmpegPins,
    userspace: &[UserspacePin],
    key: &OutputKeyInputs,
) -> crate::signature::SignatureManifest {
    let &OutputKeyInputs {
        trees,
        nonfree,
        patches,
        us_patches,
        libs,
        // The build's own surroundings, which the output key folds beside this.
        arch: _,
        sandbox_id: _,
    } = key;
    let suite = lock.rootfs.as_ref().map_or("", |r| r.suite.as_str());
    let us_inputs = crate::build::userspace::PatchInputs::from_lock(lock, us_patches);
    // The bytes behind the prebuilt libraries, from the lock rather than from the staged
    // files: the key has to be computable without materializing anything, and the
    // pin *is* the content hash. A re-cut deb of the same library is a different
    // build, so the cached one must not be restored for it.
    let lib_debs: Vec<&str> = lock
        .extra_debs
        .iter()
        .filter(|d| d.wanted_at(ExtraDebTarget::Ffmpeg))
        .map(|d| d.sha256.as_str())
        .collect();
    let mut b = crate::signature::SignatureBuilder::new("ffmpeg:recipe", OUTPUT_STAGE_VERSION);
    b.fold_dep(&clone_manifest(lock, ffmpeg, patches).signature())
        .fold_ordered(
            "configure_flags",
            &configure_flags(trees, nonfree, libs, suite),
        )
        .fold_set("ffmpeg_libs", &lib_debs)
        .fold_scalar("base.reference", &ffmpeg.base.reference)
        .fold_scalar("pkg_name", PKG_NAME);
    for (tree, pin) in linked_pins(trees, userspace) {
        let source = crate::build::userspace::signature_manifest(
            &tree.name,
            &pin.commit,
            crate::build::userspace::receives_userspace_patches(tree).then_some(&us_inputs),
        );
        b.fold_dep(&source.signature());
    }
    b.manifest()
}

/// Each userspace tree ffmpeg links, with the lock's pin for it.
fn linked_pins<'a>(
    trees: &'a [UserspaceTree],
    userspace: &'a [UserspacePin],
) -> Vec<(&'a UserspaceTree, &'a UserspacePin)> {
    linked_userspace(trees)
        .into_iter()
        .filter_map(|tree| Some((tree, userspace.iter().find(|p| p.name == tree.name)?)))
        .collect()
}

/// The Tier-1 signature manifest of the fetched+patched ffmpeg tree: the
/// base commit and the patch series (`build::fold_patch_series`) that together
/// determine the tree. The kernel version is one of the inputs, because it selects which
/// of the series' patches apply. The source URL is excluded (the commit
/// content-addresses the base).
///
/// The [`SeriesIdentity`] fold covers the pinned patch commit and, in co-dev mode, the
/// live-series fingerprint. A co-dev build therefore never shares a stamp
/// with a pinned one, and an edited patch restamps. Public so `why-rebuild`
/// ([`crate::plan`]) recomputes the same signature it stamps here. Takes the
/// [`FfmpegPins`] beside the [`Lock`] they came from, since it is only meaningful for a
/// media-accel build (one that has ffmpeg pins).
pub fn clone_manifest(
    lock: &Lock,
    ffmpeg: &FfmpegPins,
    patches: SeriesIdentity,
) -> crate::signature::SignatureManifest {
    let mut b = crate::signature::SignatureBuilder::new("ffmpeg", CLONE_STAGE_VERSION);
    let FfmpegPins {
        base,
        // Provenance of the graft patches. The build does not fetch it.
        rockchip: _,
    } = ffmpeg;
    b.fold_scalar("ffmpeg.base.commit", &base.commit);
    build::fold_patch_series(
        &mut b,
        lock.patches.as_ref(),
        build::kernel_series_version(lock),
        patches,
    );
    b.manifest()
}

/// Fetch the base at its locked commit and `git am` the series' ffmpeg series —
/// the materialized nyanmisaka graft plus the NV15 fix — leaving the tree at
/// the fully-assembled source the build compiles.
///
/// On any failure the partial tree is removed, so a re-run after a failed `git am`
/// starts clean rather than silently reusing a half-applied series (the reuse
/// check in [`build_ffmpeg`] only ever sees a completed tree). The graft is part of
/// the series' ffmpeg scope; no kernel-range gate here — that guards the kernel
/// node, and the series is already validated there.
fn fetch_and_patch(
    ffmpeg: &FfmpegPins,
    opts: &FfmpegOptions,
    tree: &Path,
    step: &Step,
) -> Result<(), EngineError> {
    let target = format!("ffmpeg-rk @ {}", ffmpeg.base.reference);
    let spec = ClonePinned {
        source: opts.base_src,
        reference: &ffmpeg.base.reference,
        commit: &ffmpeg.base.commit,
        mode: CloneMode::Fetch,
        tree,
        what: "ffmpeg base",
        patches: opts.patches,
        scope: PatchScope::Ffmpeg,
        target: &target,
        gate_reference: None,
    };
    let n = build::clone_pinned(&spec, step)?;
    if let Some(p) = opts.patches {
        step.log(format!(
            "applied {n} ffmpeg patch(es) ({})",
            p.pin.series.join(", ")
        ));
    }
    Ok(())
}

/// Run `configure` with the resolved flags inside the sandbox.
///
/// The program is the tree's absolute `configure` path (the tree is bound at the
/// same path in the cross sandbox), not a relative `./configure`: a relative
/// program path is resolved against the *parent* process's cwd, not the run's
/// working dir, so it would misfire on the native path.
fn configure(
    root: &BuildRoot,
    tree: &Path,
    binds: &[PathBuf],
    env: &[(String, String)],
    flags: &[String],
    step: &Step,
) -> Result<(), EngineError> {
    let mut argv = vec![
        tree.join("configure").to_string_lossy().into_owned(),
        format!("--prefix={INSTALL_PREFIX}"),
    ];
    argv.extend(flags.iter().cloned());
    let spec = SandboxRun {
        work: tree,
        binds,
        env,
        argv: &argv,
        context: "ffmpeg ./configure",
        probe: None,
    };
    root.run(&spec, step)
}

/// Run `make -j` inside the sandbox. The build is target-native there (the sandbox
/// is a target-arch userland, reached via qemu-user on a cross host), so no
/// `CROSS_COMPILE` — unlike the kernel and u-boot stages, which cross-compile in a
/// host-arch root.
///
/// This is the build's one parallel command in a freshly mounted overlay, and the only
/// place a header has ever gone missing that was not, so it runs under
/// [`the lookup probe`](crate::build::probe) — free on success, and the difference
/// between a transient and a durably wrong mount when it is not.
fn compile(
    root: &BuildRoot,
    env: &BuildEnv,
    tree: &Path,
    report: &Path,
    binds: &[PathBuf],
    run_env: &[(String, String)],
    step: &Step,
) -> Result<(), EngineError> {
    let make = vec!["make".to_string(), format!("-j{}", env.jobs())];
    let spec = SandboxRun {
        work: tree,
        binds,
        env: run_env,
        argv: &make,
        context: "ffmpeg make",
        probe: Some(report),
    };
    root.run(&spec, step)
}

/// Run `make install DESTDIR=<pkg_stage>` inside the sandbox, staging the install
/// tree under the prefix for packaging.
fn install_to_stage(
    root: &BuildRoot,
    tree: &Path,
    pkg_stage: &Path,
    binds: &[PathBuf],
    step: &Step,
) -> Result<(), EngineError> {
    let argv = vec![
        "make".to_string(),
        "install".to_string(),
        format!("DESTDIR={}", pkg_stage.display()),
    ];
    let spec = SandboxRun {
        work: tree,
        binds,
        env: &[],
        argv: &argv,
        context: "ffmpeg make install",
        probe: None,
    };
    root.run(&spec, step)
}

/// Build the `.deb` from the staged install tree with `dpkg-deb`, run in the build
/// root — the same root that compiled the tree, so the archiver is the suite's rather
/// than the host's.
///
/// No `fakeroot`: the root maps the caller to uid 0
/// ([`sandbox`](crate::sandbox) module docs), so a tree `make install` staged is
/// already `root:root` where it is archived, and `dpkg-deb` records the ownership a
/// `.deb` must have with nothing faking anything.
///
/// `build_env` contains `SOURCE_DATE_EPOCH` (the locked base commit's committer
/// date), so `dpkg-deb` clamps every archive member's mtime to it — the `.deb`
/// is byte-reproducible rather than stamped with the build clock.
fn package_deb(
    root: &BuildRoot,
    pkg_stage: &Path,
    deb_out: &Path,
    build_env: &[(String, String)],
    binds: &[PathBuf],
    step: &Step,
) -> Result<(), EngineError> {
    let argv = vec![
        "dpkg-deb".to_string(),
        "--build".to_string(),
        pkg_stage.to_string_lossy().into_owned(),
        deb_out.to_string_lossy().into_owned(),
    ];
    let spec = SandboxRun {
        work: pkg_stage,
        binds,
        env: build_env,
        argv: &argv,
        context: "dpkg-deb --build ffmpeg-rk",
        probe: None,
    };
    root.run(&spec, step)
}

/// Select the userspace `.deb`s ffmpeg build-depends on from `published`, the packages
/// the userspace stage published, in install order.
///
/// # Errors
///
/// [`EngineError::ArtifactMissing`] when a package ffmpeg build-depends on is not among
/// them: the userspace stage published none by that name.
pub(crate) fn required_userspace_debs(
    published: &[PathBuf],
    trees: &[UserspaceTree],
) -> Result<Vec<PathBuf>, EngineError> {
    let names: Vec<String> = published
        .iter()
        .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
        .collect();
    let mut debs = Vec::new();
    for prefix in userspace_dep_prefixes(trees) {
        let picked = pick_deb(&names, &prefix).and_then(|name| {
            published
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name.as_str()))
        });
        match picked {
            Some(deb) => debs.push(deb.clone()),
            None => {
                return Err(EngineError::ArtifactMissing {
                    what: format!(
                        "userspace dependency {prefix}*.deb (run the userspace stage first)"
                    ),
                    location: "the userspace stage's published packages".into(),
                })
            }
        }
    }
    Ok(debs)
}

/// Compute the runtime `Depends:` from the built binaries with `dpkg-shlibdeps`,
/// run inside the build root so it reads the target-arch ELFs against the target's
/// dpkg/shlibs data — including the `shlibs` of the userspace packages the root
/// layered in from this build's own pool.
///
/// `dpkg-shlibdeps` scans the installed executables and private shared libraries,
/// maps each `NEEDED` soname to the package + minimum version providing it (system
/// libs from the suite, plus our own `librockchip-mpp1`/`librga2` via their
/// `shlibs`). The bundled `libav*`/`libsw*` under the install prefix belong to no
/// package, so a generated `debian/shlibs.local` declares their sonames as
/// internally satisfied (empty dependency) — otherwise `dpkg-shlibdeps` errors on
/// them. It needs a minimal `debian/control` in its working dir and writes the
/// result to `debian/substvars`, read back from the host (the stage root is bound
/// into the sandbox at its host path). A *system* soname with no provider stays a
/// hard error (no `--ignore-missing-info`): a missing dep must fail loud, not ship
/// broken.
fn resolve_depends(
    root: &BuildRoot,
    stage_root: &Path,
    pkg_stage: &Path,
    arch: &str,
    binds: &[PathBuf],
    step: &Step,
) -> Result<String, EngineError> {
    let work = stage_root.join("shlibdeps");
    let _ = std::fs::remove_dir_all(&work);
    let debian = work.join("debian");
    std::fs::create_dir_all(&debian).map_err(|s| EngineError::io(&debian, s))?;
    // Minimal source stanza — dpkg-shlibdeps reads the package name and arch from
    // it, and the empty substvars gives it a file to write the result into.
    let control = format!("Source: {PKG_NAME}\n\nPackage: {PKG_NAME}\nArchitecture: {arch}\n");
    std::fs::write(debian.join("control"), control)
        .map_err(|s| EngineError::io(&debian.join("control"), s))?;
    let substvars = debian.join("substvars");
    std::fs::write(&substvars, "").map_err(|s| EngineError::io(&substvars, s))?;

    let lib_dir = pkg_stage.join(&INSTALL_PREFIX[1..]).join("lib");
    // Declare the bundled private sonames as internally satisfied so dpkg-shlibdeps
    // emits no dependency on them (and does not error for want of a provider).
    let shlibs_local = private_shlibs_local(&lib_dir)?;
    std::fs::write(debian.join("shlibs.local"), &shlibs_local)
        .map_err(|s| EngineError::io(&debian.join("shlibs.local"), s))?;

    let bins = scan_binaries(pkg_stage)?;
    if bins.is_empty() {
        return Err(EngineError::ArtifactMissing {
            what: "ffmpeg binaries to scan for dependencies".into(),
            location: pkg_stage.display().to_string(),
        });
    }
    let mut argv = vec![
        "dpkg-shlibdeps".to_string(),
        format!("-l{}", lib_dir.display()),
    ];
    argv.extend(bins.iter().map(|p| p.to_string_lossy().into_owned()));
    let spec = SandboxRun {
        work: &work,
        binds,
        env: &[],
        argv: &argv,
        context: "dpkg-shlibdeps ffmpeg-rk",
        probe: None,
    };
    root.run(&spec, step)?;

    let vars = std::fs::read_to_string(&substvars).map_err(|s| EngineError::io(&substvars, s))?;
    let depends = parse_shlibs_depends(&vars).ok_or_else(|| EngineError::ArtifactMissing {
        what: "shlibs:Depends from dpkg-shlibdeps".into(),
        location: substvars.display().to_string(),
    })?;
    let _ = std::fs::remove_dir_all(&work);
    step.log(format!("resolved runtime Depends: {depends}"));
    Ok(depends)
}

/// Assert every staged executable and private library resolves its siblings through
/// the install prefix, before the tree is archived into a `.deb`.
///
/// A `make install` that produces a *runnable* tree is not the same as one that
/// produces a **self-sufficient** one. With no `RUNPATH`, `/opt/ffmpeg-rk/bin/ffmpeg`
/// starts only for a caller that has already set `LD_LIBRARY_PATH` — so the binary
/// the media-accel image exists to ship dies with `libavdevice.so.62: cannot open
/// shared object file`, and the failure surfaces on the board instead of in the build
/// that caused it.
///
/// Every object is checked, not just the executables: `DT_RUNPATH` is consulted only
/// for the object that contains it and is **not** inherited by that object's own
/// dependencies, so an `ffmpeg` binary that resolves perfectly proves nothing about
/// whether `libavcodec` can find `libavutil`.
fn assert_runpath(pkg_stage: &Path, step: &Step) -> Result<(), EngineError> {
    let libdir = format!("{INSTALL_PREFIX}/lib");
    let objects = scan_binaries(pkg_stage)?;
    let mut found: Vec<(String, Option<String>)> = Vec::new();
    for path in &objects {
        let bytes = std::fs::read(path).map_err(|source| EngineError::io(path, source))?;
        let name = path.file_name().unwrap_or(path.as_os_str());
        found.push((name.to_string_lossy().into_owned(), elf::runpath(&bytes)));
    }
    let missing = objects_missing_runpath(&found, &libdir);
    if missing.is_empty() {
        step.log(format!(
            "verified RUNPATH {libdir} on {} staged object(s)",
            objects.len()
        ));
        return Ok(());
    }
    Err(EngineError::ArtifactMissing {
        what: format!(
            "RUNPATH {libdir} on {} of {} staged object(s) — {} — so the built tree \
             would resolve its own libraries only under LD_LIBRARY_PATH; the \
             `--extra-ldflags=-Wl,-rpath` passed to ./configure did not reach the link",
            missing.len(),
            objects.len(),
            missing.join(", ")
        ),
        location: pkg_stage.display().to_string(),
    })
}

/// The staged objects whose search path does not name `libdir`, rendered as
/// `name (its RUNPATH)` for the failure message. Pure, so the policy is
/// testable without staging a build tree.
///
/// The search path is field-split on `:` rather than substring-matched: a `RUNPATH` of
/// `/opt/ffmpeg-rk/lib-old` contains the libdir as a prefix but does not resolve to
/// it, and would otherwise pass.
fn objects_missing_runpath(found: &[(String, Option<String>)], libdir: &str) -> Vec<String> {
    found
        .iter()
        .filter(|(_, path)| {
            !path
                .iter()
                .any(|r| r.split(':').any(|entry| entry == libdir))
        })
        .map(|(name, path)| format!("{name} ({})", path.as_deref().unwrap_or("no RUNPATH")))
        .collect()
}

/// Stage a `/usr/bin/<name>-rk` symlink for each program under the install prefix, so
/// the build is reachable without typing an absolute path.
///
/// The `-rk` suffix is not decoration. Debian's own `ffmpeg` package contains
/// `/usr/bin/ffmpeg`, so claiming that path would be a dpkg file conflict *and* would
/// put this build in front of the distro's for every caller on the box — the same
/// shadowing [`rpath_ldflag`] keeps out of the loader. A distinct name coexists.
///
/// The links are staged into the `.deb` rather than shipped in a feature overlay so
/// that dpkg tracks them: an overlay file belongs to no package and would outlive a
/// purge of `ffmpeg-rk` as a dangling link.
fn stage_path_symlinks(pkg_stage: &Path, step: &Step) -> Result<(), EngineError> {
    let bin_dir = pkg_stage.join(&INSTALL_PREFIX[1..]).join("bin");
    let mut names: Vec<String> = read_dir_entries(&bin_dir)?
        .iter()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    if names.is_empty() {
        return Ok(());
    }
    let usr_bin = pkg_stage.join("usr/bin");
    std::fs::create_dir_all(&usr_bin).map_err(|source| EngineError::io(&usr_bin, source))?;
    // Mode-normalized like the control metadata: the host umask must not decide the
    // permissions of a directory that ships in the archive.
    build::set_mode(&usr_bin, 0o755)?;
    for name in &names {
        let link = usr_bin.join(format!("{name}-rk"));
        // A stale link from an interrupted run would make `symlink` fail with EEXIST.
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(format!("{INSTALL_PREFIX}/bin/{name}"), &link)
            .map_err(|source| EngineError::io(&link, source))?;
    }
    step.log(format!(
        "linked {} into /usr/bin",
        names
            .iter()
            .map(|n| format!("{n}-rk"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    Ok(())
}

/// The executables and private shared libraries under the install prefix that
/// `dpkg-shlibdeps` scans: everything in `bin/` plus the versioned `.so.*` files
/// in `lib/` (the unversioned `.so` symlinks and `pkgconfig/` are skipped). Sorted
/// for a deterministic argv.
fn scan_binaries(pkg_stage: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let prefix = pkg_stage.join(&INSTALL_PREFIX[1..]);
    let mut out = Vec::new();
    for e in read_dir_entries(&prefix.join("bin"))? {
        let p = e.path();
        if p.is_file() {
            out.push(p);
        }
    }
    for e in read_dir_entries(&prefix.join("lib"))? {
        let p = e.path();
        // Versioned shared objects — the `.so.` infix matches both the real
        // `libfoo.so.N.M.P` and the `libfoo.so.N` SONAME symlink (which
        // `is_file()` follows, so it is included too; harmless for shlibdeps).
        // The unversioned `.so` dev symlink has no `.so.` infix and is excluded.
        let name = e.file_name();
        let name = name.to_string_lossy();
        if p.is_file() && name.contains(".so.") {
            out.push(p);
        }
    }
    out.sort();
    Ok(out)
}

/// `read_dir` that treats an *absent* directory as empty but surfaces an
/// unreadable one: an I/O or permissions failure here would otherwise silently
/// shrink the `dpkg-shlibdeps` input set and ship an incomplete runtime
/// `Depends`.
fn read_dir_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, EngineError> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.map_err(|s| EngineError::io(dir, s)))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(EngineError::io(dir, e)),
    }
}

/// A `debian/shlibs.local` marking every private soname under `lib_dir` as
/// internally satisfied (empty dependency), so `dpkg-shlibdeps` neither errors on
/// nor emits a dependency for the bundled `libav*`/`libsw*`. Each line is
/// `<libname> <soversion> ` (trailing space = empty dependency) per the deb
/// `shlibs` format, derived from the SONAME symlinks (`libfoo.so.N`, not the real
/// `libfoo.so.N.M.P`). Sorted + deduped for determinism.
fn private_shlibs_local(lib_dir: &Path) -> Result<String, EngineError> {
    let mut lines: Vec<String> = Vec::new();
    for e in read_dir_entries(lib_dir)? {
        if let Some((lib, ver)) = soname_entry(&e.file_name().to_string_lossy()) {
            lines.push(format!("{lib} {ver} \n"));
        }
    }
    lines.sort();
    lines.dedup();
    Ok(lines.concat())
}

/// Parse a SONAME-symlink filename into its shlibs `(libname, soversion)` — e.g.
/// `libavutil.so.60` → `("libavutil", "60")`. Returns `None` for real versioned
/// files (`libfoo.so.N.M.P`), the `.so` dev symlink, and non-libraries. Pure, so
/// the mapping is testable.
fn soname_entry(name: &str) -> Option<(&str, &str)> {
    let (lib, ver) = name.split_once(".so.")?;
    (lib.starts_with("lib") && !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()))
        .then_some((lib, ver))
}

/// Extract the `shlibs:Depends=` value from a `dpkg-shlibdeps` substvars file.
/// Pure, so the parse is testable. Returns `None` if the variable is absent.
fn parse_shlibs_depends(substvars: &str) -> Option<String> {
    substvars.lines().find_map(|l| {
        l.strip_prefix("shlibs:Depends=")
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string)
    })
}

/// Write the `DEBIAN/control` file into the staged package tree.
///
/// The dir and file are mode-normalized (0755/0644) so the host umask does not leak
/// into the packaged control metadata. Only the metadata this code writes is
/// normalized — the `make install` payload has its own explicit install modes.
fn write_control(pkg_stage: &Path, control: &str) -> Result<(), EngineError> {
    let debian = pkg_stage.join("DEBIAN");
    std::fs::create_dir_all(&debian).map_err(|source| EngineError::io(&debian, source))?;
    build::set_mode(&debian, 0o755)?;
    let path = debian.join("control");
    std::fs::write(&path, control).map_err(|source| EngineError::io(&path, source))?;
    build::set_mode(&path, 0o644)
}

/// The `DEBIAN/control` contents for `arch` at `version`, with the
/// `dpkg-shlibdeps`-derived runtime `depends` and the `flags` this build's
/// `./configure` ran with. Pure, so the control stanza is testable.
///
/// The Description is composed from `flags` rather than written out, because the
/// configure surface is itself derived from what the SoC declares
/// ([`configure_flags`]): a part with no vendor MPP builds no rkmpp encoder, and a
/// stanza naming one would be describing a different deb. Deriving both from the
/// same list is what keeps `apt show ffmpeg-rk` and the binary in agreement.
fn control_text(arch: &str, version: &str, depends: &str, flags: &[String]) -> String {
    let has = |flag: &str| flags.iter().any(|f| f == flag);

    let mut caps: Vec<&str> = Vec::new();
    if has("--enable-v4l2-request") {
        caps.push("* -hwaccel v4l2request decode, through the kernel's stateless V4L2 API");
    }
    if has("--enable-rkmpp") {
        caps.push("* h264_rkmpp / hevc_rkmpp encode via MPP userspace");
    }
    if has("--enable-rkrga") {
        caps.push("* scale_rkrga / vpp_rkrga via librga");
    }
    if has("--enable-vulkan") {
        caps.push("* Vulkan filters and swscale's Vulkan backend");
    }
    if has("--enable-libplacebo") {
        caps.push("* the libplacebo renderer");
    }

    // The synopsis lists the hardware paths the flags actually delivered. An ffmpeg
    // with neither is still a complete FFmpeg, so it says so rather than claiming an
    // acceleration it does not have.
    let synopsis = match (has("--enable-v4l2-request"), has("--enable-rkmpp")) {
        (true, true) => "FFmpeg with V4L2 stateless decode and Rockchip MPP encode",
        (true, false) => "FFmpeg with V4L2 stateless hardware decode",
        (false, true) => "FFmpeg with Rockchip MPP hardware encode",
        (false, false) => "FFmpeg built for this board",
    };

    let body: String = caps.iter().map(|c| format!("\x20{c}\n")).collect();
    let maintainer = build::DEB_MAINTAINER;
    format!(
        "Package: {PKG_NAME}\n\
         Version: {version}\n\
         Section: video\n\
         Priority: optional\n\
         Architecture: {arch}\n\
         Depends: {depends}\n\
         Maintainer: {maintainer}\n\
         Description: {synopsis}\n\
        {body}\
        \x20Installs to {INSTALL_PREFIX} so it coexists with the system FFmpeg.\n"
    )
}

/// The committer date of the commit the ffmpeg patches come from, or 0 for a build that
/// applies none.
///
/// That is the lock's `patches` commit. A co-dev checkout (`--patches-path`) is on a
/// commit of its own, so its `HEAD` is read instead.
fn patches_epoch(patches: Option<PatchSource>) -> Result<u64, EngineError> {
    match patches {
        None => Ok(0),
        Some(p) if p.dev => git::commit_epoch(p.root, "HEAD"),
        Some(p) => git::commit_epoch(p.root, &p.pin.commit),
    }
}

/// The Debian version of the `ffmpeg-rk` deb:
/// `<ref>+<base date>.<patches date>.g<commit12>.<recipe8>`.
///
/// Every part is derived from the lock. dpkg compares them in this order:
///
/// - The pinned base ref, with a leading `v`/`n` tag marker dropped.
/// - The committer dates of the base commit and of the `patches` commit. They order two
///   builds of one ref, so a rebuild from newer patches is an upgrade to `apt`.
/// - The base commit, which says what was built.
/// - The start of the `recipe` signature ([`recipe_manifest`]). It tells apart two
///   builds that differ only in configuration, though it gives them no order.
///
/// The result is sanitized to the Debian upstream-version set
/// ([`sanitize_deb_version`](boot2deb_core::version::sanitize_deb_version), which
/// guarantees that it starts with a digit).
///
/// `git describe` is unusable here: the base is fetched depth-1, so it has no
/// ancestor tags and would fall through to a bare short hash.
fn deb_version(
    base: &GitPin,
    base_epoch: u64,
    patches_epoch: u64,
    recipe: &crate::signature::Signature,
) -> String {
    let reference = base
        .reference
        .strip_prefix('v')
        .or_else(|| base.reference.strip_prefix('n'))
        .unwrap_or(&base.reference);
    boot2deb_core::version::sanitize_deb_version(&format!(
        "{reference}+{}.{}.g{}.{}",
        build::version_timestamp(base_epoch),
        build::version_timestamp(patches_epoch),
        &base.commit[..base.commit.len().min(12)],
        &recipe.as_str()[..8]
    ))
}

#[cfg(test)]
mod tests {

    /// A [`UserspacePin`] from a name and a [`GitPin`]-shaped fixture.
    fn named_pin(name: &str, p: GitPin) -> UserspacePin {
        UserspacePin {
            name: name.into(),
            source: p.source,
            reference: p.reference,
            commit: p.commit,
        }
    }
    use super::*;
    use boot2deb_core::lock::{
        BlobsPin, FfmpegPins, GitPin, KernelPin, PatchesPin, RootfsPin, UbootPin,
    };
    use boot2deb_core::model::UserspaceTree;

    /// A build with no prebuilt ffmpeg library — what every case here but the
    /// prebuilt-library tests is.
    const NO_LIBS: &[FfmpegLib] = &[];

    /// The suite most builds here run on, and one whose archive satisfies every
    /// [`SUITE_LIBS`] entry.
    const TEST_SUITE: &str = "forky";

    /// A tree that ffmpeg links, with its runtime library and its `-dev`. The package
    /// names are the shipped ones: several assertions below are about the *exact* names that
    /// the build root layers and the deb depends on.
    fn tree(name: &str, lib: &str, dev: &str, flag: &str, requires: &[&str]) -> UserspaceTree {
        UserspaceTree {
            name: name.into(),
            git: "s".into(),
            git_ref: "r".into(),
            debs: vec![lib.to_string(), dev.to_string()],
            links: vec![lib.to_string(), dev.to_string()],
            ffmpeg_flag: Some(flag.into()),
            ffmpeg_requires: requires.iter().map(|r| (*r).to_string()).collect(),
            patched: false,
            optional: false,
            build_deps: Vec::new(),
            targets_filter: None,
        }
    }

    /// Every userspace tree ffmpeg links — the RK3588-shaped stack.
    fn all_trees() -> Vec<UserspaceTree> {
        vec![
            tree(
                "mpp",
                "librockchip-mpp1",
                "librockchip-mpp-dev",
                "--enable-rkmpp",
                &[],
            ),
            tree(
                "librga",
                "librga2",
                "librga-dev",
                "--enable-rkrga",
                &["mpp"],
            ),
        ]
    }

    /// librga but no MPP — the RK3576-shaped stack, where decode is the kernel's own
    /// V4L2 path and the GPU runs on Mesa. Its `ffmpeg_requires` is unsatisfied, so
    /// ffmpeg links neither.
    fn rga_only() -> Vec<UserspaceTree> {
        vec![tree(
            "librga",
            "librga2",
            "librga-dev",
            "--enable-rkrga",
            &["mpp"],
        )]
    }

    /// A SoC declaring no vendor userspace at all.
    fn no_trees() -> Vec<UserspaceTree> {
        Vec::new()
    }

    #[test]
    fn configure_flags_follow_the_socs_declared_trees() {
        // Everything declared: the full vendor pipeline.
        let full = configure_flags(&all_trees(), false, NO_LIBS, TEST_SUITE);
        assert!(full.contains(&"--enable-rkmpp".to_string()));
        assert!(full.contains(&"--enable-rkrga".to_string()));

        // librga without MPP yields *neither* rkmpp nor rkrga: ffmpeg's own configure
        // rejects rkrga without rkmpp, so asking for it would fail the build. librga is
        // still built and shipped — it just is not an ffmpeg filter.
        let rga = configure_flags(&rga_only(), false, NO_LIBS, TEST_SUITE);
        assert!(!rga.contains(&"--enable-rkmpp".to_string()));
        assert!(!rga.contains(&"--enable-rkrga".to_string()));

        // v4l2-request is unconditional: it needs no vendor userspace, only the
        // kernel's stateless decoder, which is the whole point on a mainline SoC.
        for flags in [
            &full,
            &rga,
            &configure_flags(&no_trees(), false, NO_LIBS, TEST_SUITE),
        ] {
            assert!(flags.contains(&"--enable-v4l2-request".to_string()));
        }
    }

    /// Every flavor includes a software AV1 decoder, and its build root the library it
    /// links. A build without it succeeds and decodes everything else, so its loss
    /// would show only as AV1 sources that fail to transcode.
    #[test]
    fn every_build_decodes_av1_in_software() {
        for nonfree in [false, true] {
            for trees in [all_trees(), rga_only(), no_trees()] {
                let flags = configure_flags(&trees, nonfree, NO_LIBS, TEST_SUITE);
                assert!(flags.contains(&"--enable-libdav1d".to_string()));
            }
        }
        assert!(FFMPEG_DEPS.contains(&"libdav1d-dev"));
    }

    /// A suite-conditional library moves its flag and its package together, and only
    /// on the suites that name it.
    ///
    /// trixie's `libplacebo` is older than the pinned FFmpeg accepts, so asking for it
    /// there fails `./configure`, and layering its headers without the flag would make
    /// the build's inputs describe a binary it did not produce. Every build keeps the
    /// rest of the Vulkan set, and none asks for a flag the base no longer knows.
    #[test]
    fn libplacebo_is_linked_only_on_the_suites_that_ship_a_new_enough_one() {
        let placebo = "--enable-libplacebo".to_string();
        let dev = "libplacebo-dev".to_string();
        for suite in ["forky", "sid", "resolute"] {
            assert!(configure_flags(&all_trees(), false, NO_LIBS, suite).contains(&placebo));
            assert!(layer_packages(&all_trees(), false, NO_LIBS, suite).contains(&dev));
        }
        let trixie = configure_flags(&all_trees(), false, NO_LIBS, "trixie");
        assert!(!trixie.contains(&placebo));
        assert!(!layer_packages(&all_trees(), false, NO_LIBS, "trixie").contains(&dev));

        for suite in ["forky", "trixie"] {
            let flags = configure_flags(&all_trees(), false, NO_LIBS, suite);
            assert!(flags.contains(&"--enable-vulkan".to_string()));
            assert!(!flags.iter().any(|f| f == "--enable-libshaderc"));
            let packages = layer_packages(&all_trees(), false, NO_LIBS, suite);
            assert!(packages.contains(&"glslc".to_string()));
            assert!(packages.contains(&"spirv-headers".to_string()));
        }
    }

    /// The default build is redistributable, and it takes an explicit ask to make one
    /// that is not.
    ///
    /// This is the assertion the whole license axis rests on: `--enable-nonfree`
    /// forfeits the right to pass the binary on, so its absence from the default is
    /// what every image boot2deb ships depends on. A regression here is silent — the
    /// build succeeds and the binary works — which is why it is pinned rather than
    /// left to the flag list being read correctly.
    #[test]
    fn the_default_flavor_is_free_and_the_nonfree_flags_move_together() {
        let free = configure_flags(&all_trees(), false, NO_LIBS, TEST_SUITE);
        for flag in NONFREE_CONFIGURE_FLAGS {
            assert!(
                !free.contains(&(*flag).to_string()),
                "the default build must not include {flag}"
            );
        }
        // What the free build *is*: GPL + version3, which admit only licenses that
        // combine for redistribution.
        assert!(free.contains(&"--enable-gpl".to_string()));
        assert!(free.contains(&"--enable-version3".to_string()));

        // The opt-in adds the whole set and nothing else. Both halves matter:
        // ffmpeg's configure rejects `--enable-libfdk-aac` against `--enable-gpl`
        // without `--enable-nonfree`, so a flavor including one and not the other
        // does not configure at all.
        let nonfree = configure_flags(&all_trees(), true, NO_LIBS, TEST_SUITE);
        for flag in NONFREE_CONFIGURE_FLAGS {
            assert!(nonfree.contains(&(*flag).to_string()));
        }
        assert_eq!(nonfree.len(), free.len() + NONFREE_CONFIGURE_FLAGS.len());

        // The license axis is orthogonal to the hardware one: flavoring a build must
        // not disturb what the SoC's declared trees derive.
        for trees in [all_trees(), rga_only(), no_trees()] {
            let (free, nonfree) = (
                configure_flags(&trees, false, NO_LIBS, TEST_SUITE),
                configure_flags(&trees, true, NO_LIBS, TEST_SUITE),
            );
            for flag in ["--enable-rkmpp", "--enable-rkrga", "--enable-v4l2-request"] {
                assert_eq!(
                    free.contains(&flag.to_string()),
                    nonfree.contains(&flag.to_string()),
                    "{flag} must not depend on the license flavor"
                );
            }
        }
    }

    /// The flavor moves the configure flags and the build root's packages together.
    ///
    /// `./configure` is a probe suite, so these two are one decision: leaving the
    /// nonfree encoder's headers in a free build's root would make its inputs describe
    /// a binary it did not produce, and asking for the flag without them would fail the
    /// probe. Asserted from the same constants both sides read.
    #[test]
    fn the_license_flavor_moves_the_build_deps_with_the_flags() {
        let free = layer_packages(&all_trees(), false, NO_LIBS, TEST_SUITE);
        let nonfree = layer_packages(&all_trees(), true, NO_LIBS, TEST_SUITE);
        for pkg in NONFREE_DEPS {
            assert!(
                !free.contains(&(*pkg).to_string()),
                "the free build must not layer {pkg}"
            );
            assert!(nonfree.contains(&(*pkg).to_string()));
        }
        assert_eq!(nonfree.len(), free.len() + NONFREE_DEPS.len());
        // The userspace half is untouched by the license axis, as in the flags.
        assert_eq!(
            userspace_layer_packages(&all_trees()).len(),
            free.len() - FFMPEG_DEPS.len() - suite_libs(TEST_SUITE).count()
        );
    }

    #[test]
    fn a_soc_with_rga_and_no_mpp_neither_layers_nor_requires_librga() {
        // The three consumers of LinkedUserspace must agree with configure_flags: an
        // ffmpeg built without --enable-rkrga contains no librga soname, so demanding
        // `librga2` in its Depends rejects a correct build, and layering librga-dev
        // puts headers in the root that no `./configure` probe reads.
        let rga = rga_only();
        assert!(!configure_flags(&rga, false, NO_LIBS, TEST_SUITE)
            .contains(&"--enable-rkrga".to_string()));
        assert!(userspace_dep_prefixes(&rga).is_empty());
        assert!(userspace_layer_packages(&rga).is_empty());
        assert!(required_runtime_depends(&rga, NO_LIBS).is_empty());

        // So shlibs resolving no userspace library at all is a pass, not the failure it
        // is on a SoC that does link one.
        let suite_only = "libc6 (>= 2.38), libdrm2 (>= 2.4.101)";
        assert!(assert_userspace_depends(suite_only, &rga, NO_LIBS).is_ok());
        assert!(assert_userspace_depends(suite_only, &all_trees(), NO_LIBS).is_err());
    }

    #[test]
    fn a_soc_with_both_trees_links_layers_and_requires_both() {
        let full = all_trees();
        assert_eq!(
            userspace_layer_packages(&full),
            [
                "librockchip-mpp1",
                "librockchip-mpp-dev",
                "librga2",
                "librga-dev"
            ]
        );
        assert_eq!(
            required_runtime_depends(&full, NO_LIBS),
            ["librockchip-mpp1", "librga2"]
        );
        assert!(assert_userspace_depends(
            "librockchip-mpp1 (>= 1.0), librga2 (>= 1.2)",
            &full,
            NO_LIBS
        )
        .is_ok());
    }

    #[test]
    fn the_runpath_check_names_every_object_that_would_ship_unresolvable() {
        let libdir = "/opt/ffmpeg-rk/lib";
        let staged = [
            ("ffmpeg".to_string(), Some(libdir.to_string())),
            // The shape the deb shipped before the flag existed.
            ("ffprobe".to_string(), None),
            // Present but pointing elsewhere: a tag alone is not the guarantee.
            (
                "libavcodec.so.62".to_string(),
                Some("/usr/lib/aarch64-linux-gnu".to_string()),
            ),
            // A prefix of the libdir is not the libdir.
            (
                "libavutil.so.60".to_string(),
                Some("/opt/ffmpeg-rk/lib-old".to_string()),
            ),
            // One entry among several still satisfies it.
            (
                "libavfilter.so.11".to_string(),
                Some(format!("/some/other/dir:{libdir}")),
            ),
        ];
        assert_eq!(
            objects_missing_runpath(&staged, libdir),
            vec![
                "ffprobe (no RUNPATH)".to_string(),
                "libavcodec.so.62 (/usr/lib/aarch64-linux-gnu)".to_string(),
                "libavutil.so.60 (/opt/ffmpeg-rk/lib-old)".to_string(),
            ]
        );
        // A fully-linked tree is silent.
        assert!(objects_missing_runpath(
            &[("ffmpeg".to_string(), Some(libdir.to_string()))],
            libdir
        )
        .is_empty());
    }

    #[test]
    fn every_build_bakes_the_install_libdir_into_its_objects() {
        // Unconditional, and named exactly: the deb is unusable without it, and an
        // ld.so.conf.d drop-in is not an alternative — these sonames collide with the
        // suite's own FFmpeg, so a global search path would shadow it system-wide.
        let want = "--extra-ldflags=-Wl,-rpath,/opt/ffmpeg-rk/lib".to_string();
        for trees in [all_trees(), rga_only(), no_trees()] {
            assert!(configure_flags(&trees, false, NO_LIBS, TEST_SUITE).contains(&want));
        }
        // The flag must name the same prefix the tree installs to, or the objects
        // would resolve against a directory the deb never ships.
        assert!(rpath_ldflag().ends_with(&format!("{INSTALL_PREFIX}/lib")));
    }

    #[test]
    fn the_build_dep_debs_track_the_same_trees_as_the_configure_flags() {
        // The two must not disagree: ffmpeg build-depends on a userspace package
        // exactly when it is configured against that library.
        assert_eq!(
            userspace_dep_prefixes(&all_trees()),
            vec![
                "librockchip-mpp1_",
                "librockchip-mpp-dev_",
                "librga2_",
                "librga-dev_"
            ]
        );
        // librga without MPP is configured against nothing, so it build-depends on
        // nothing: ffmpeg's configure rejects rkrga without rkmpp. See
        // `a_soc_with_rga_and_no_mpp_neither_layers_nor_requires_librga`.
        assert!(userspace_dep_prefixes(&rga_only()).is_empty());
        assert!(userspace_dep_prefixes(&no_trees()).is_empty());
    }

    /// The packages the build root layers in track the same trees the configure flags
    /// and the deb prefixes do — the three must not disagree about which userspace this
    /// build has — and each tree contributes **both** its runtime library and its `-dev`.
    ///
    /// Naming only the `-dev` half is the shape that fails: `librga-dev` declares no
    /// dependencies, so nothing would pull `librga2` in, and `./configure` would fail
    /// its link probe on a build root holding the headers without the library.
    #[test]
    fn the_layered_packages_track_the_socs_declared_trees() {
        assert_eq!(
            userspace_layer_packages(&all_trees()),
            vec![
                "librockchip-mpp1",
                "librockchip-mpp-dev",
                "librga2",
                "librga-dev"
            ]
        );
        assert!(userspace_layer_packages(&rga_only()).is_empty());
        assert!(userspace_layer_packages(&no_trees()).is_empty());
        // The build-root layer and the runtime `Depends` name the same trees, so the
        // two cannot disagree about what a build root contains.
        assert_eq!(
            userspace_layer_packages(&all_trees()).len(),
            userspace_dep_prefixes(&all_trees()).len()
        );
        // The runtime half, which the produced deb must depend on.
        assert_eq!(
            required_runtime_depends(&all_trees(), NO_LIBS),
            vec!["librockchip-mpp1", "librga2"]
        );
        assert!(required_runtime_depends(&rga_only(), NO_LIBS).is_empty());
        assert!(required_runtime_depends(&no_trees(), NO_LIBS).is_empty());
    }

    /// A dropped userspace dependency fails the stage rather than shipping.
    ///
    /// This is the regression the layered build root could introduce and that no exit
    /// status would report: the packages arrive through the pool's resolution instead of
    /// `apt-get install /path/to.deb`, and if their `shlibs` are not where
    /// `dpkg-shlibdeps` looks it emits a `Depends` without them, producing a deb that
    /// installs cleanly and breaks on the board.
    #[test]
    fn a_depends_missing_a_userspace_lib_is_refused() {
        // The real resolved value from a good build.
        let good = "libass9 (>= 1:0.15.0), libc6 (>= 2.38), librga2, librockchip-mpp1, \
                    libx265-216 (>= 4.2)";
        assert!(assert_userspace_depends(good, &all_trees(), NO_LIBS).is_ok());
        // Order is irrelevant, and a version relation still gives its package.
        assert!(assert_userspace_depends(
            "librockchip-mpp1 (>= 1.5.0), libc6, librga2 (>= 2.2.0)",
            &all_trees(),
            NO_LIBS
        )
        .is_ok());

        // rkrga dropped: the exact silent failure correction 3 describes.
        let dropped = "libass9 (>= 1:0.15.0), libc6 (>= 2.38), librockchip-mpp1";
        let err = assert_userspace_depends(dropped, &all_trees(), NO_LIBS).unwrap_err();
        match &err {
            EngineError::ArtifactMissing { what, .. } => {
                assert!(what.contains("librga2"), "{what}");
                // The error contains what was resolved, so the failure is diagnosable
                // without re-running the build.
                assert!(what.contains(dropped), "{what}");
            }
            other => panic!("expected ArtifactMissing, got {other:?}"),
        }

        // A prefix must not satisfy the requirement: `librga2-dev` is not `librga2`.
        assert!(assert_userspace_depends(
            "libc6, librga2-dev, librockchip-mpp1",
            &all_trees(),
            NO_LIBS
        )
        .is_err());
        // An empty Depends fails rather than passing vacuously.
        assert!(assert_userspace_depends("", &all_trees(), NO_LIBS).is_err());

        // A SoC that builds no vendor userspace requires none of it, so any Depends
        // satisfies the check — including one naming no userspace package at all.
        assert!(assert_userspace_depends("libc6 (>= 2.38)", &no_trees(), NO_LIBS).is_ok());
        // An RGA-only stack links neither, because rkrga needs rkmpp — so a Depends
        // naming no userspace package is the correct outcome there, not a dropped one.
        assert!(assert_userspace_depends("libc6", &rga_only(), NO_LIBS).is_ok());
    }

    #[test]
    fn a_stack_with_no_vendor_userspace_demands_no_debs() {
        assert!(required_userspace_debs(&[], &no_trees())
            .unwrap()
            .is_empty());
    }

    fn lock_with(base_commit: &str, patches_commit: &str) -> Lock {
        let git = |c: &str| GitPin {
            source: "s".into(),
            reference: "r".into(),
            commit: c.into(),
        };
        Lock {
            kernel: Some(KernelPin {
                id: "k".into(),
                source: "ks".into(),
                reference: "v".into(),
                commit: "kc".into(),
                revision: 1,
                config_sha256: "d".repeat(64),
            }),
            patches: Some(PatchesPin {
                series: vec!["rk3588-accel".into()],
                source: "ps".into(),
                reference: "main".into(),
                commit: patches_commit.into(),
            }),
            uboot: Some(UbootPin {
                source: "us".into(),
                reference: "v".into(),
                commit: "uc".into(),
                revision: 1,
                config_sha256: "9".repeat(64),
            }),
            uboot_patches: None,
            tfa: None,
            userspace: vec![
                named_pin("mpp", git("m")),
                named_pin("librga", git("r")),
                named_pin("libmali", git("l")),
            ],
            ffmpeg: Some(FfmpegPins {
                base: git(base_commit),
                rockchip: Some(git("rk")),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest: "m".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some("a".into()),
                tpl: "t".into(),
                bl32: None,
            }),
            kmods: vec![],
            apps: vec![],
            gpu_firmware: None,
            extra_debs: vec![],
            snapshot: None,
        }
    }

    #[test]
    fn unreadable_scan_dir_is_an_error_not_an_empty_scan() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // An absent directory is a legitimate empty scan...
        assert!(read_dir_entries(&tmp.path().join("missing"))
            .unwrap()
            .is_empty());
        // ...but an unreadable one must surface, or `dpkg-shlibdeps` would compute
        // an incomplete Depends from a silently-shrunk input set.
        let dir = tmp.path().join("noread");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        // With DAC override (root), the mode does not bite; skip rather than
        // assert something the host cannot produce.
        let mode_bites = std::fs::read_dir(&dir).is_err();
        let result = read_dir_entries(&dir);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !mode_bites {
            eprintln!("skipping: running with permission override (root)");
            return;
        }
        result.unwrap_err();
    }

    #[test]
    fn clone_manifest_tracks_base_commit_and_patch_pin() {
        let sig = |bc: &str, pc: &str, patches| {
            let lock = lock_with(bc, pc);
            let ff = lock.ffmpeg.as_ref().unwrap();
            clone_manifest(&lock, ff, patches).signature
        };
        let base = sig("bc1", "pc1", SeriesIdentity::Pinned);
        assert_eq!(base, sig("bc1", "pc1", SeriesIdentity::Pinned));
        // A base-tree bump or a patch-pin bump each invalidate the reused tree.
        assert_ne!(base, sig("bc2", "pc1", SeriesIdentity::Pinned));
        assert_ne!(base, sig("bc1", "pc2", SeriesIdentity::Pinned));
        // Co-dev mode splits the key; a co-dev content change restamps.
        let empty: Vec<String> = vec![];
        assert_ne!(base, sig("bc1", "pc1", SeriesIdentity::Dev(&empty)));
        let fp1 = vec!["media-accel/ffmpeg/0001.patch=aaa".to_string()];
        let fp2 = vec!["media-accel/ffmpeg/0001.patch=bbb".to_string()];
        assert_ne!(
            sig("bc1", "pc1", SeriesIdentity::Dev(&fp1)),
            sig("bc1", "pc1", SeriesIdentity::Dev(&fp2))
        );
    }

    /// A stand-in for [`BuildEnv::sandbox_id`](crate::build::BuildEnv::sandbox_id) in
    /// the signature tests.
    const SANDBOX: &str = "http://deb.debian.org/debian | qemu-aarch64 version 9.2.0";

    #[test]
    fn output_manifest_covers_tree_arch_and_suite() {
        let sig = |lock: &Lock, arch: &str| {
            let ff = lock.ffmpeg.as_ref().unwrap();
            let us = &lock.userspace;
            output_manifest(
                lock,
                ff,
                us,
                &OutputKeyInputs {
                    arch,
                    sandbox_id: SANDBOX,
                    trees: &all_trees(),
                    nonfree: false,
                    patches: SeriesIdentity::Pinned,
                    us_patches: SeriesIdentity::Pinned,
                    libs: NO_LIBS,
                },
            )
            .signature
            .clone()
        };
        let base = sig(&lock_with("bc1", "pc1"), "arm64");
        // Stable under identical inputs.
        assert_eq!(base, sig(&lock_with("bc1", "pc1"), "arm64"));
        // A base/patch pin bump changes the output signature through the tree dep.
        assert_ne!(base, sig(&lock_with("bc2", "pc1"), "arm64"));
        assert_ne!(base, sig(&lock_with("bc1", "pc2"), "arm64"));
        // Arch splits the key (a hit must not restore a foreign-arch deb).
        assert_ne!(base, sig(&lock_with("bc1", "pc1"), "armhf"));
        // The suite decides the sandbox's userland, so it splits the key...
        let mut sid = lock_with("bc1", "pc1");
        sid.rootfs.as_mut().unwrap().suite = "sid".into();
        assert_ne!(base, sig(&sid, "arm64"));
        // ...and so does the sandbox instance within one suite: a snapshot-pinned
        // userland compiles this deb with a different gcc than the live mirror's.
        let lock = lock_with("bc1", "pc1");
        assert_ne!(
            base,
            output_manifest(
                &lock,
                lock.ffmpeg.as_ref().unwrap(),
                &lock.userspace,
                &OutputKeyInputs {
                    arch: "arm64",
                    sandbox_id: "https://snapshot.debian.org/archive/debian/20260628T083000Z/",
                    trees: &all_trees(),
                    nonfree: false,
                    patches: SeriesIdentity::Pinned,
                    us_patches: SeriesIdentity::Pinned,
                    libs: NO_LIBS,
                },
            )
            .signature
        );
        // Co-dev mode never shares an output entry with a pinned build.
        let dev_lock = lock_with("bc1", "pc1");
        assert_ne!(
            base,
            output_manifest(
                &dev_lock,
                dev_lock.ffmpeg.as_ref().unwrap(),
                &dev_lock.userspace,
                &OutputKeyInputs {
                    arch: "arm64",
                    sandbox_id: SANDBOX,
                    trees: &all_trees(),
                    nonfree: false,
                    patches: SeriesIdentity::Dev(&[]),
                    us_patches: SeriesIdentity::Dev(&[]),
                    libs: NO_LIBS,
                },
            )
            .signature
        );
    }

    /// A library supplied as pinned bytes goes to the same three places a compiled
    /// tree does: the configure surface, the build root, and the produced deb's
    /// runtime `Depends`.
    #[test]
    fn a_prebuilt_library_reaches_configure_the_build_root_and_the_depends() {
        let libs = vec![FfmpegLib {
            flag: "--enable-libdavs2".into(),
            links: vec!["libdavs2-16".into(), "libdavs2-dev".into()],
        }];
        let flags = configure_flags(&all_trees(), false, &libs, TEST_SUITE);
        assert!(flags.contains(&"--enable-libdavs2".to_string()));

        // Both halves are layered: a `-dev` alone gives headers and a `.pc` file with
        // no `shlibs`, and the dependency is then dropped rather than failing.
        let packages = layer_packages(&all_trees(), false, &libs, TEST_SUITE);
        assert!(packages.contains(&"libdavs2-16".to_string()));
        assert!(packages.contains(&"libdavs2-dev".to_string()));

        // And `links[0]` is what the deb must end up depending on.
        assert!(required_runtime_depends(&all_trees(), &libs).contains(&"libdavs2-16"));
    }

    /// The runtime-`Depends` check covers a prebuilt library too, for the reason it
    /// covers a compiled one: `dpkg-shlibdeps` drops a dependency it cannot resolve
    /// without failing, and the deb then installs cleanly and breaks on the board.
    #[test]
    fn a_dropped_prebuilt_dependency_fails_the_stage() {
        let libs = vec![FfmpegLib {
            flag: "--enable-libdavs2".into(),
            links: vec!["libdavs2-16".into(), "libdavs2-dev".into()],
        }];
        let resolved = "librockchip-mpp1 (>= 1.5.0), libc6, librga2 (>= 2.2.0)";
        assert!(assert_userspace_depends(resolved, &all_trees(), &libs).is_err());
        assert!(assert_userspace_depends(
            &format!("{resolved}, libdavs2-16 (>= 1.7.1)"),
            &all_trees(),
            &libs
        )
        .is_ok());
    }

    /// The two license flavors of one recipe never share a cached `.deb`.
    ///
    /// They are the same source tree at the same pins built two ways, so nothing about
    /// the *sources* separates them — only the configure surface and the build root do,
    /// and both are folded. Without this a `+ffmpeg-nonfree` build would restore the
    /// free deb from the artifact store (or the reverse, which is the dangerous
    /// direction: an image that must not be redistributed shipped as one that may).
    #[test]
    fn the_two_license_flavors_never_share_an_output_entry() {
        let lock = lock_with("bc1", "pc1");
        let sig = |nonfree| {
            output_manifest(
                &lock,
                lock.ffmpeg.as_ref().unwrap(),
                &lock.userspace,
                &OutputKeyInputs {
                    arch: "arm64",
                    sandbox_id: SANDBOX,
                    trees: &all_trees(),
                    nonfree,
                    patches: SeriesIdentity::Pinned,
                    us_patches: SeriesIdentity::Pinned,
                    libs: NO_LIBS,
                },
            )
            .signature
            .clone()
        };
        assert_ne!(sig(false), sig(true));
        // And each is stable, so the separation is the flavor and not noise.
        assert_eq!(sig(false), sig(false));
        assert_eq!(sig(true), sig(true));
    }

    #[test]
    fn output_manifest_folds_userspace_dependency_identity() {
        // ffmpeg links against the MPP + RGA userspace debs, so a change to
        // either userspace pin must invalidate the cached ffmpeg deb.
        let sig = |lock: &Lock| {
            let ff = lock.ffmpeg.as_ref().unwrap();
            let us = &lock.userspace;
            output_manifest(
                lock,
                ff,
                us,
                &OutputKeyInputs {
                    arch: "arm64",
                    sandbox_id: SANDBOX,
                    trees: &all_trees(),
                    nonfree: false,
                    patches: SeriesIdentity::Pinned,
                    us_patches: SeriesIdentity::Pinned,
                    libs: NO_LIBS,
                },
            )
            .signature
            .clone()
        };
        let base = sig(&lock_with("bc1", "pc1"));
        // An MPP pin bump (ffmpeg base/patch/suite/arch unchanged) splits the key.
        let mut mpp_bump = lock_with("bc1", "pc1");
        mpp_bump
            .userspace
            .iter_mut()
            .find(|p| p.name == "mpp")
            .expect("the fixture pins mpp")
            .commit = "m2".into();
        assert_ne!(base, sig(&mpp_bump));
        // An RGA pin bump likewise splits it.
        let mut rga_bump = lock_with("bc1", "pc1");
        rga_bump
            .userspace
            .iter_mut()
            .find(|p| p.name == "librga")
            .expect("the fixture pins librga")
            .commit = "r2".into();
        assert_ne!(base, sig(&rga_bump));
    }

    #[test]
    fn deb_version_states_the_ref_the_dates_the_commit_and_the_recipe() {
        let recipe = recipe_sig("one");
        let r8 = &recipe.as_str()[..8];
        let version = |reference: &str, commit: &str| {
            let pin = GitPin {
                source: "s".into(),
                reference: reference.into(),
                commit: commit.into(),
            };
            deb_version(&pin, 1_600_000_000, 1_700_000_000, &recipe)
        };
        // A leading `n` (FFmpeg tag marker) is dropped like `v`, and the commit is cut.
        assert_eq!(
            version("n8.1", "abcdef01234567890"),
            format!("8.1+20200913122640.20231114221320.gabcdef012345.{r8}")
        );
        assert!(version("v4l2-request-n8.1", "b57fbbe5c0de12").starts_with("4l2-request-n8.1+"));
        assert!(version("8.1", "fadff234400011").starts_with("8.1+"));
        // A letter-leading branch name gets the `0` prefix (Debian needs a digit).
        assert!(version("main", "abc123def456").starts_with("0main+"));
    }

    fn recipe_sig(what: &str) -> crate::signature::Signature {
        let mut b = crate::signature::SignatureBuilder::new("ffmpeg", 1);
        b.fold_scalar("what", what);
        b.manifest().signature()
    }

    /// `apt` upgrades to a rebuild from newer patches or a newer base commit, whatever
    /// the hashes in the two versions happen to be. A build that differs only in its
    /// configuration has another version too.
    #[test]
    fn a_rebuild_from_newer_pins_is_an_upgrade() {
        use boot2deb_core::debdep::compare_versions;
        use std::cmp::Ordering;
        let version = |commit: &str, base: u64, patches: u64, recipe: &str| {
            let pin = GitPin {
                source: "s".into(),
                reference: "n9.1".into(),
                commit: commit.into(),
            };
            deb_version(&pin, base, patches, &recipe_sig(recipe))
        };
        for (old, new) in [("f", "0"), ("0", "f")] {
            let (old_commit, new_commit) = (old.repeat(40), new.repeat(40));
            // Newer patches over one base commit, one second apart.
            assert_eq!(
                compare_versions(
                    &version(&old_commit, 1_600_000_000, 1_700_000_000, old),
                    &version(&old_commit, 1_600_000_000, 1_700_000_001, new),
                ),
                Ordering::Less
            );
            // A newer base commit under one ref.
            assert_eq!(
                compare_versions(
                    &version(&old_commit, 1_600_000_000, 1_700_000_000, old),
                    &version(&new_commit, 1_600_000_001, 1_700_000_000, new),
                ),
                Ordering::Less
            );
        }
        let commit = "a".repeat(40);
        assert_ne!(
            version(&commit, 1, 2, "--enable-x"),
            version(&commit, 1, 2, "--enable-y")
        );
    }

    #[test]
    fn control_text_has_arch_version_and_runtime_deps() {
        let c = control_text(
            "arm64",
            "8.1-19-g942418aa06",
            "librockchip-mpp1, librga2, libc6",
            &configure_flags(&all_trees(), false, NO_LIBS, TEST_SUITE),
        );
        assert!(c.contains("Package: ffmpeg-rk"));
        assert!(c.contains("Version: 8.1-19-g942418aa06"));
        assert!(c.contains("Architecture: arm64"));
        // The resolved (dpkg-shlibdeps) Depends is inserted verbatim.
        assert!(c.contains("Depends: librockchip-mpp1, librga2, libc6\n"));
        // Continuation lines of the Description are space-prefixed per deb-control.
        assert!(c.lines().any(|l| l.starts_with(" * -hwaccel")));
        assert!(c.contains(INSTALL_PREFIX));
    }

    /// The stanza describes the build it belongs to. A SoC with no vendor MPP gets
    /// no rkmpp or rkrga line, because `configure_flags` asked for neither — the
    /// case that previously shipped an RK3588 MPP description on an RK3576 deb.
    #[test]
    fn control_text_describes_only_the_flags_the_build_ran_with() {
        let rga = control_text(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&rga_only(), false, NO_LIBS, TEST_SUITE),
        );
        assert!(rga.contains("Description: FFmpeg with V4L2 stateless hardware decode\n"));
        assert!(rga
            .lines()
            .any(|l| l.starts_with(" * -hwaccel v4l2request")));
        assert!(!rga.contains("rkmpp"));
        assert!(!rga.contains("rkrga"));

        let full = control_text(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&all_trees(), false, NO_LIBS, TEST_SUITE),
        );
        assert!(full
            .contains("Description: FFmpeg with V4L2 stateless decode and Rockchip MPP encode\n"));
        assert!(full.lines().any(|l| l.starts_with(" * h264_rkmpp")));
        assert!(full.lines().any(|l| l.starts_with(" * scale_rkrga")));

        // No SoC tree at all is still a complete FFmpeg, and says so.
        let none = control_text(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&no_trees(), false, NO_LIBS, TEST_SUITE),
        );
        assert!(none.contains("Description: FFmpeg with V4L2 stateless hardware decode\n"));
        assert!(!none.contains("rkmpp"));
    }

    #[test]
    fn soname_entry_matches_only_soname_symlinks() {
        assert_eq!(soname_entry("libavutil.so.60"), Some(("libavutil", "60")));
        assert_eq!(soname_entry("libswscale.so.9"), Some(("libswscale", "9")));
        // The real versioned file, the `.so` dev symlink, and non-libs are skipped.
        assert_eq!(soname_entry("libavutil.so.60.26.100"), None);
        assert_eq!(soname_entry("libavutil.so"), None);
        assert_eq!(soname_entry("ffmpeg"), None);
    }

    #[test]
    fn private_shlibs_local_lists_sonames_with_empty_deps() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // A realistic install lib dir: SONAME symlinks + real files + a dev symlink.
        for n in [
            "libavutil.so.60",
            "libavutil.so.60.26.100",
            "libavutil.so",
            "libswscale.so.9",
            "pkgconfig",
        ] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let local = private_shlibs_local(dir).unwrap();
        // One line per soname symlink, trailing space (empty dependency), sorted.
        assert_eq!(local, "libavutil 60 \nlibswscale 9 \n");
    }

    #[test]
    fn parse_shlibs_depends_extracts_the_value() {
        let vars = "shlibs:Depends=libc6 (>= 2.38), libx265-216 (>= 4.2), librga2\n";
        assert_eq!(
            parse_shlibs_depends(vars).as_deref(),
            Some("libc6 (>= 2.38), libx265-216 (>= 4.2), librga2")
        );
        // A file with other substvars but no shlibs:Depends yields None.
        assert_eq!(parse_shlibs_depends("misc:Depends=foo\n"), None);
        // An empty value (no libraries resolved) is treated as absent.
        assert_eq!(parse_shlibs_depends("shlibs:Depends=\n"), None);
    }

    #[test]
    fn required_userspace_debs_selects_in_install_order() {
        let published: Vec<PathBuf> = [
            "rockchip-mpp-demos_1.5.0-1_arm64.deb", // published but not a build dep
            "librga-dev_2.2.0-1_arm64.deb",
            "librga2_2.2.0-1_arm64.deb",
            "librockchip-mpp-dev_1.5.0-1_arm64.deb",
            "librockchip-mpp1_1.5.0-1_arm64.deb",
        ]
        .iter()
        .map(|n| PathBuf::from("/out").join(n))
        .collect();
        let debs = required_userspace_debs(&published, &all_trees()).unwrap();
        assert!(debs.iter().all(|d| d.starts_with("/out")), "{debs:?}");
        let names: Vec<String> = debs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "librockchip-mpp1_1.5.0-1_arm64.deb",
                "librockchip-mpp-dev_1.5.0-1_arm64.deb",
                "librga2_2.2.0-1_arm64.deb",
                "librga-dev_2.2.0-1_arm64.deb",
            ]
        );
    }

    #[test]
    fn required_userspace_debs_errors_when_a_dep_is_missing() {
        // Only the runtime libs, no -dev packages.
        let published = [
            PathBuf::from("/out/librockchip-mpp1_1_arm64.deb"),
            PathBuf::from("/out/librga2_2_arm64.deb"),
        ];
        let err = required_userspace_debs(&published, &all_trees()).unwrap_err();
        match err {
            EngineError::ArtifactMissing { what, .. } => assert!(what.contains("-dev")),
            other => panic!("expected ArtifactMissing, got {other:?}"),
        }
        // With nothing published at all, the error gives the first missing dependency.
        assert!(matches!(
            required_userspace_debs(&[], &all_trees()).unwrap_err(),
            EngineError::ArtifactMissing { .. }
        ));
    }
}
