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
use crate::build::userspace;
use crate::build::{
    self, pick_deb, stage_artifact, ApplyScope, Archiver, BuildEnv, ControlStanza, Keys,
    PatchCheckout, PatchSource,
};
use crate::error::EngineError;
use crate::event::{EventSink, Step};
use crate::git;
use crate::git::PinnedTree;
use crate::package_inputs::Inputs;
use crate::repo::LocalDistsRepo;
use crate::sandbox::{BuildRootSpec, BuildSandbox, CompileRoot};
use crate::signature::SignatureBuilder;
use crate::srcfetch::place_tree;
use boot2deb_core::debdep::groups;
use boot2deb_core::lock::{FfmpegPins, Lock, PackagePin};
use boot2deb_core::model::{ExtraDebTarget, FfmpegLib, UserspaceTree};
use boot2deb_core::pins::PinKind;
use boot2deb_core::series::Scope;
use boot2deb_core::ResolvedImage;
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
const OUTPUT_STAGE_VERSION: u32 = 5;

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
pub(crate) fn linked_userspace(trees: &[UserspaceTree]) -> Vec<&UserspaceTree> {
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

/// What a build's FFmpeg is configured with beyond its source pins. The configure flags,
/// the build root's packages and the produced `Depends` all follow from these axes.
///
/// One value, passed to every function that derives something from it, so a flag and the
/// package its probe needs cannot come from two selections.
#[derive(Clone, Copy)]
pub struct Selection<'a> {
    /// The userspace trees this build compiles, as the SoC declares them and resolution
    /// narrowed them.
    ///
    /// The whole set, not only the ones FFmpeg links. A tree
    /// FFmpeg ignores still decides what the *userspace* stage layered over the shared
    /// sandbox base ([`userspace::layer_packages`]), and this stage's key folds those
    /// packages' keys. Computed from a smaller set, they would name `.deb`s that were
    /// never built.
    pub trees: &'a [UserspaceTree],
    /// The license flavor
    /// ([`ResolvedImage::ffmpeg_nonfree`](boot2deb_core::ResolvedImage::ffmpeg_nonfree)).
    ///
    /// It is not in the lock because it is not a source pin. It is an axis of the build
    /// point, resolved from the selected features exactly like the feature list itself.
    /// The provenance manifest records it there. `true` produces a `.deb` that cannot be
    /// redistributed.
    pub nonfree: bool,
    /// The prebuilt libraries this build links
    /// ([`ResolvedImage::ffmpeg_libs`](boot2deb_core::ResolvedImage::ffmpeg_libs)).
    ///
    /// Each decides a `./configure` flag and a pair of build-root packages, the same
    /// things a linked [`UserspaceTree`] decides. The packages come from the locked
    /// `extra_debs` rather than the suite.
    pub libs: &'a [FfmpegLib],
}

impl<'a> Selection<'a> {
    /// The selection of a run that compiles `trees` for `image`.
    pub fn of(image: &'a ResolvedImage, trees: &'a [UserspaceTree]) -> Self {
        Selection {
            trees,
            nonfree: image.ffmpeg_nonfree,
            libs: &image.ffmpeg_libs,
        }
    }
}

/// The whole build-dependency set this stage layers over the sandbox base: the suite's
/// codec libraries plus this build's own userspace `.deb`s.
///
/// One function, read by the [`BuildRootSpec`] that stages the layer *and* by the
/// input list the stage is keyed on. A package therefore cannot reach `./configure`
/// without reaching the key. That matters here more than anywhere: ffmpeg's
/// `./configure` is a probe suite, and every entry decides whether a codec is compiled
/// in. [`crate::shell`] reads it too, so an interactive session starts in the root this
/// stage compiles in rather than one that resembles it.
///
/// The license flavor moves this set in step with the configure flags. The two flavors
/// differ in what they ask `./configure` for *and* in what is present for it to find.
/// That is what makes them different builds rather than the same build described
/// differently. `suite` moves it the same way. Some libraries are linked only on the
/// suites that ship a version `./configure` accepts. Each is layered on exactly the
/// suites its flag is added on.
pub fn layer_packages(selection: &Selection, suite: &str) -> Vec<String> {
    let mut packages: Vec<String> = FFMPEG_DEPS.iter().map(|p| (*p).to_string()).collect();
    packages.extend(suite_libs(suite).map(|l| l.dev.to_string()));
    if selection.nonfree {
        packages.extend(NONFREE_DEPS.iter().map(|p| (*p).to_string()));
    }
    packages.extend(userspace_layer_packages(selection.trees));
    packages.extend(selection.libs.iter().flat_map(|l| l.links.iter().cloned()));
    packages
}

/// The packages of this build that FFmpeg's root resolves out of a local pool, because
/// no suite has them.
///
/// The stage and [`crate::shell`] both get their pool from [`assemble`](Self::assemble),
/// so a library the layer asks for is there for a session exactly when it is there for
/// the compile.
#[derive(Clone, Copy)]
pub(crate) struct BuildPool<'a> {
    /// What the build links.
    pub selection: Selection<'a>,
    /// The packages the userspace stage published for this lock.
    pub userspace_debs: &'a [PathBuf],
    /// The locked `extra_debs` that target this stage, materialized and verified.
    pub extra_debs: &'a [PathBuf],
}

impl BuildPool<'_> {
    /// The `.deb`s in the pool: the published packages FFmpeg build-depends on, in
    /// install order, then the prebuilt ones.
    ///
    /// # Errors
    ///
    /// [`required_userspace_debs`]'s, for a package the userspace stage did not publish.
    pub(crate) fn debs(&self) -> Result<Vec<PathBuf>, EngineError> {
        let mut debs = required_userspace_debs(self.userspace_debs, self.selection.trees)?;
        debs.extend(self.extra_debs.iter().cloned());
        Ok(debs)
    }

    /// Write the trusted `file://` pool to `dir`, or `None` where the build links no
    /// package of its own.
    ///
    /// The root's layer then resolves these packages the way it resolves anything else:
    /// the package *and* its transitive dependencies, in one resolution. `dir` belongs to
    /// the caller. The rootfs node's pool is a per-build snapshot of every published
    /// package that it clears and rewrites on each run, so it cannot serve here.
    ///
    /// `epoch` dates the pool's `Release`. Without one a publish takes the wall clock,
    /// which only a session may do.
    pub(crate) fn assemble(
        &self,
        dir: &Path,
        suite: &str,
        arch: &str,
        epoch: Option<u64>,
        step: &Step,
    ) -> Result<Option<LocalDistsRepo>, EngineError> {
        let debs = self.debs()?;
        if debs.is_empty() {
            return Ok(None);
        }
        LocalDistsRepo::assemble(dir, &debs, suite, arch, epoch, step).map(Some)
    }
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
/// [`control`] writes as `Depends:`, checked before the `.deb` is built, so a
/// dropped dependency stops the stage instead of shipping.
fn assert_userspace_depends(
    depends: &str,
    trees: &[UserspaceTree],
    libs: &[FfmpegLib],
) -> Result<(), EngineError> {
    // Each entry's first alternative: that is the package apt installs, and a later one
    // is no promise that the library is there.
    let named: Vec<&str> = groups(depends).map(|g| g.alternatives[0].name).collect();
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
/// [`Selection::nonfree`] appends [`NONFREE_CONFIGURE_FLAGS`]. It is the one input here
/// that is a choice rather than a consequence of the hardware.
///
/// `suite` is the build root's suite, and adds the flag of each [`SUITE_LIBS`] entry
/// that suite's archive satisfies. [`layer_packages`] reads the same table, so a flag
/// is never asked for without the package its probe needs.
pub(crate) fn configure_flags(selection: &Selection, suite: &str) -> Vec<String> {
    let mut flags: Vec<String> = BASE_CONFIGURE_FLAGS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    flags.extend(suite_libs(suite).map(|l| l.flag.to_string()));
    if selection.nonfree {
        flags.extend(NONFREE_CONFIGURE_FLAGS.iter().map(|s| (*s).to_string()));
    }
    flags.push(rpath_ldflag());
    flags.extend(
        linked_userspace(selection.trees)
            .into_iter()
            .filter_map(|t| t.ffmpeg_flag.clone()),
    );
    flags.extend(selection.libs.iter().map(|l| l.flag.clone()));
    flags
}

/// Filesystem inputs for the ffmpeg stage.
pub struct FfmpegOptions<'a> {
    /// Kwiboo base clone source (git URL or local path). A local checkout of the
    /// FFmpeg tree makes the fetch near-instant.
    pub base_src: &'a str,
    /// The checkout the `ffmpeg` patches are read from: the materialized graft series plus
    /// the NV15 fix. `None` in a build that applies none.
    pub patches: Option<PatchCheckout<'a>>,
    /// The packages the [`userspace`] stage published for this
    /// build's lock, each already checked against its recorded digest. ffmpeg
    /// build-depends on some of them and takes those from this list, not from the
    /// output directory. It therefore never compiles against another lock's libraries.
    pub userspace_debs: &'a [PathBuf],
    /// What this FFmpeg is configured with and links.
    pub selection: Selection<'a>,
    /// Scratch directory. The ffmpeg tree, `pkg-stage`, and the built `.deb` live
    /// under `<work>/ffmpeg/`.
    pub work_dir: &'a Path,
    /// Directory the produced `.deb` is staged into.
    pub out_dir: &'a Path,
    /// Root of the Tier-2 artifact store ([`crate::artstore`]), or `None` to
    /// disable output caching. On a hit the `ffmpeg-rk` deb is restored. On a miss it
    /// is stored after the build.
    pub store: Option<&'a Path>,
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

    let pins = pins(lock)?;
    let suite = build::image_suite(lock, NODE)?;

    // Tier-2 output cache: restore the `ffmpeg-rk` deb and skip the whole
    // fetch/patch/configure/compile — the largest single-node payoff (the ~70 min
    // qemu build). Checked before the userspace-deb dependency: a cached ffmpeg
    // needs neither the sandbox nor the userspace `.deb`s (the userspace dep identity
    // in the key is recomputed from the lock, not read from the built debs).
    let selection = &opts.selection;
    let dev = build::dev_patches(opts.patches);
    let keys = keys(lock, selection, dev, arch, env)?;
    if let Some([deb]) = build::restore_stage_outputs(
        opts.store,
        NODE,
        &keys.output.signature(),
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
    let pool = BuildPool {
        selection: *selection,
        userspace_debs: opts.userspace_debs,
        extra_debs: opts.extra_debs,
    };
    pool.debs()?;

    // Tier-1 reuse of the fetched+patched tree: a lock bump (base commit
    // or patch pin) rebuilds it; configure/compile re-run regardless.
    let reused = build::reuse_or_refresh_tree(
        &tree,
        &keys.tree,
        "ffmpeg",
        &step,
        || {
            let pin = PinnedTree {
                what: "ffmpeg base",
                url: opts.base_src,
                reference: &pins.base.reference,
                commit: &pins.base.commit,
            };
            place_tree(&pin, env.source_cache.as_deref(), &tree, &step)
        },
        // The series' ffmpeg scope: the materialized nyanmisaka graft and the NV15 fix.
        || {
            build::apply_series_scope(
                &ApplyScope {
                    tree: &tree,
                    patches: PatchSource::of(lock, &PinKind::FfmpegBase, opts.patches)?,
                    scope: Scope::Ffmpeg,
                    target: &format!("ffmpeg-rk @ {}", pins.base.reference),
                },
                &step,
            )
        },
    )?;
    if reused {
        // `./configure` and `make` write into the source tree, and `make` relinks only
        // what it sees as changed. A new set of flags over old objects would give a
        // binary that neither set describes.
        build::restore_pristine_tree(&tree, "ffmpeg", &step)?;
    }
    step.progress(30);

    step.log(format!("sandbox: {}", sandbox.describe()));
    // Deterministic build timestamp from the locked base commit; the tree's HEAD is a
    // `git am` patch commit stamped now, so read the base explicitly. It dates both the
    // pool's `Release` and the compile itself.
    let source_date_epoch = git::commit_epoch(&tree, &pins.base.commit)?;
    let pool = pool.assemble(
        &stage_root.join("build-pool"),
        suite,
        arch,
        Some(source_date_epoch),
        &step,
    )?;
    let packages = layer_packages(selection, suite);
    let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
    // The ffmpeg stage root is the one bind: the build tree, pkg-stage and the produced
    // `.deb` are all under it.
    let root = build::stage_root(
        sandbox,
        &BuildRootSpec {
            packages: &packages,
            pool: pool.as_ref().map(LocalDistsRepo::file_url),
            stage: NODE,
        },
        std::slice::from_ref(&stage_root),
        &step,
    )?;
    step.progress(45);

    let pkg_stage = stage_root.join("pkg-stage");
    // A stale pkg-stage from an interrupted run would poison `make install`.
    build::remove_tree(&pkg_stage)?;

    let build_env = [(
        "SOURCE_DATE_EPOCH".to_string(),
        source_date_epoch.to_string(),
    )];

    let flags = configure_flags(selection, suite);
    configure(&root, &tree, &build_env, &flags, &step)?;
    step.progress(55);
    // The build is target-native in there (the sandbox is a target-arch userland, reached
    // via qemu-user on a cross host), so there is no `CROSS_COMPILE`, unlike in the kernel
    // and u-boot stages.
    //
    // It is the build's one parallel command in a freshly mounted overlay, and the only
    // place a header has ever gone missing that was not, so it runs under
    // [`the lookup probe`](crate::build::probe) — free on success, and the difference
    // between a transient and a durably wrong mount when it is not.
    build::run_in_root(
        &root,
        &tree,
        &build::make_argv(&tree, env.jobs()),
        &build_env,
        "ffmpeg make",
        Some(&stage_root.join(LOOKUP_PROBE_REPORT)),
        &step,
    )?;
    step.progress(85);
    let mut install = build::make_argv(&tree, 1);
    install.push("install".to_string());
    install.push(format!("DESTDIR={}", pkg_stage.display()));
    build::run_in_root(
        &root,
        &tree,
        &install,
        &[],
        "ffmpeg make install",
        None,
        &step,
    )?;
    // The staged tree must be able to run from where it will be installed before it is
    // worth archiving: a missing RUNPATH is invisible to `make install` and fatal on
    // the board. Checked here, so the stage fails rather than shipping.
    assert_runpath(&pkg_stage, &step)?;
    stage_path_symlinks(&pkg_stage, &step)?;
    step.progress(88);

    // Derive the runtime Depends from what the built binaries actually link
    // (`dpkg-shlibdeps`), rather than a hand-maintained soname list — so the deb
    // tracks whatever library versions the target suite currently ships.
    let depends = resolve_depends(&root, &stage_root, &pkg_stage, arch, &step)?;
    // A missing `shlibs` entry does not fail `dpkg-shlibdeps`; it silently drops the
    // dependency. So the run's exit status proves nothing about the one thing the pool
    // exists to deliver, and the resolved text is checked instead.
    assert_userspace_depends(&depends, selection.trees, selection.libs)?;
    step.progress(90);

    // Archived in the root that compiled the tree, which is where `dpkg-shlibdeps` ran.
    let version = deb_version(pins);
    let deb_in_stage = build::write_deb(
        Archiver::BuildRoot(&root.root),
        &stage_root,
        &pkg_stage,
        &control(arch, &version, &depends, &flags),
        &[],
        source_date_epoch,
        &step,
    )?;
    let deb = stage_artifact(opts.out_dir, &deb_in_stage)?;
    step.log(format!("staged {}", deb.display()));

    // Store the deb under the output signature.
    build::store_stage_outputs(
        opts.store,
        NODE,
        &keys.output.signature(),
        &[("deb", deb.as_path())],
        &step,
    )?;
    step.progress(100);
    step.finish();
    Ok(FfmpegArtifacts { deb })
}

/// The lock's FFmpeg pins.
///
/// # Errors
///
/// [`EngineError::MissingMediaAccelPins`] for a lock without them, or without the
/// userspace pins every media-accel lock has beside them. The caller schedules this stage
/// only for a build whose lock has both.
pub(crate) fn pins(lock: &Lock) -> Result<&FfmpegPins, EngineError> {
    match &lock.ffmpeg {
        Some(pins) if !lock.userspace.is_empty() => Ok(pins),
        _ => Err(EngineError::MissingMediaAccelPins { stage: NODE }),
    }
}

/// What the `ffmpeg-rk` package is built from.
///
/// The linked userspace trees are here by the digest the lock records for each, and the
/// prebuilt libraries by their sha256, so a re-cut `.deb` of the same library is another
/// build.
pub(crate) fn inputs(lock: &Lock, selection: &Selection) -> Result<Inputs, EngineError> {
    // Destructured in full, so a field added to the model is a compile error here until
    // its part in the digest and the cache key is decided.
    let FfmpegPins {
        base,
        patches,
        // Provenance of the graft patches. The build does not fetch it.
        rockchip: _,
        // In the package's version, so in the key, and moved on by the digest.
        revision: _,
        inputs_sha256: _,
    } = pins(lock)?;
    let suite = build::image_suite(lock, NODE)?;
    let mut inputs = Inputs::new();
    inputs
        .one("ref", &base.reference)
        .one("commit", &base.commit)
        .one("suite", suite)
        .patches(patches.as_ref())
        .ordered("configure_flag", configure_flags(selection, suite))
        .set("build_dep", layer_packages(selection, suite))
        .set("lib_deb", lib_debs(lock))
        .ordered(
            "linked",
            linked_pins(lock, selection.trees).map(|(_, pin)| &pin.inputs_sha256),
        );
    Ok(inputs)
}

/// The [`inputs`] a lock's digest covers, or `None` for a lock that pins no FFmpeg. The
/// trees are the ones a build compiles without being asked, since the lock does not record
/// what a run asks for.
pub(crate) fn recorded_inputs(
    lock: &Lock,
    image: &ResolvedImage,
) -> Result<Option<Inputs>, EngineError> {
    if lock.ffmpeg.is_none() {
        return Ok(None);
    }
    let trees: Vec<UserspaceTree> = image
        .userspace
        .iter()
        .filter(|t| !t.optional)
        .cloned()
        .collect();
    inputs(lock, &Selection::of(image, &trees)).map(Some)
}

/// The cache keys of the `ffmpeg-rk` package.
///
/// The tree key folds the base commit, which content-addresses the source, and the digest
/// of the patches applied to it.
///
/// The output key folds the tree key and the package's inputs. The build host then adds
/// `arch` and [`BuildEnv::sandbox_id`], which identifies the root it compiles in.
/// Last come the output keys of the userspace packages it links. The `.deb` links
/// against those, so one built from another sandbox's libraries is another package. They
/// are computed from the lock, so the key needs none of the built `.deb`s.
///
/// `dev` is the patches checkout of a co-development build.
pub fn keys(
    lock: &Lock,
    selection: &Selection,
    dev: Option<&Path>,
    arch: &str,
    env: &BuildEnv,
) -> Result<Keys, EngineError> {
    let pins = pins(lock)?;
    let mut b = SignatureBuilder::new(NODE, CLONE_STAGE_VERSION);
    b.fold_scalar("ffmpeg.base.commit", &pins.base.commit);
    build::fold_patches(&mut b, lock, &PinKind::FfmpegBase, dev)?;
    let tree = b.manifest();
    let mut b = SignatureBuilder::new("ffmpeg:out", OUTPUT_STAGE_VERSION);
    b.fold_dep(&tree.signature());
    inputs(lock, selection)?.fold_into(&mut b);
    b.fold_scalar("version", &deb_version(pins))
        .fold_scalar("arch", arch)
        .fold_scalar("sandbox", &env.sandbox_id);
    for (tree, pin) in linked_pins(lock, selection.trees) {
        let linked = userspace::keys(lock, tree, pin, selection.trees, dev, arch, env)?;
        b.fold_dep(&linked.output.signature());
    }
    Ok(Keys {
        tree,
        output: b.manifest(),
    })
}

/// The sha256 of each prebuilt library the lock pins for ffmpeg to link, in lock order.
fn lib_debs(lock: &Lock) -> Vec<&str> {
    lock.extra_debs
        .iter()
        .filter(|d| d.wanted_at(ExtraDebTarget::Ffmpeg))
        .map(|d| d.sha256.as_str())
        .collect()
}

/// Each userspace tree FFmpeg links, with the lock's pin for it. A tree the build does not
/// have is left out rather than keyed as empty, which would make two SoCs with different
/// hardware key alike.
fn linked_pins<'a>(
    lock: &'a Lock,
    trees: &'a [UserspaceTree],
) -> impl Iterator<Item = (&'a UserspaceTree, &'a PackagePin)> {
    let linked = linked_userspace(trees);
    userspace::pinned(lock, trees)
        .filter(move |(tree, _)| linked.iter().any(|l| l.name == tree.name))
}

/// Run `configure` with the resolved flags inside the sandbox.
///
/// The program is the tree's absolute `configure` path (the tree is bound at the
/// same path in the cross sandbox), not a relative `./configure`: a relative
/// program path is resolved against the *parent* process's cwd, not the run's
/// working dir, so it would misfire on the native path.
fn configure(
    root: &CompileRoot,
    tree: &Path,
    env: &[(String, String)],
    flags: &[String],
    step: &Step,
) -> Result<(), EngineError> {
    let mut argv = vec![
        tree.join("configure").to_string_lossy().into_owned(),
        format!("--prefix={INSTALL_PREFIX}"),
    ];
    argv.extend(flags.iter().cloned());
    build::run_in_root(root, tree, &argv, env, "ffmpeg ./configure", None, step)
}

/// Select the userspace `.deb`s ffmpeg build-depends on from `published`, the packages
/// the userspace stage published, in install order.
///
/// # Errors
///
/// [`EngineError::ArtifactMissing`] when a package ffmpeg build-depends on is not among
/// them: the userspace stage published none by that name.
fn required_userspace_debs(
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
    root: &CompileRoot,
    stage_root: &Path,
    pkg_stage: &Path,
    arch: &str,
    step: &Step,
) -> Result<String, EngineError> {
    let work = stage_root.join("shlibdeps");
    build::remove_tree(&work)?;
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
    build::run_in_root(
        root,
        &work,
        &argv,
        &[],
        "dpkg-shlibdeps ffmpeg-rk",
        None,
        step,
    )?;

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

/// The executables and private shared libraries under the install prefix: everything in
/// `bin/`, and each versioned object in `lib/` once, as the file `libfoo.so.N.M.P`.
/// Sorted for a deterministic argv.
///
/// The `libfoo.so.N` and `libfoo.so` beside it are symlinks to that file. Listing them as
/// well would have every library read and scanned twice.
fn scan_binaries(pkg_stage: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let prefix = pkg_stage.join(&INSTALL_PREFIX[1..]);
    let mut out = Vec::new();
    for (dir, infix) in [("bin", ""), ("lib", ".so.")] {
        for entry in read_dir_entries(&prefix.join(dir))? {
            // The entry's own type, so a symlink is not a file.
            let path = entry.path();
            let kind = entry.file_type().map_err(|s| EngineError::io(&path, s))?;
            if kind.is_file() && entry.file_name().to_string_lossy().contains(infix) {
                out.push(path);
            }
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

/// The `DEBIAN/control` fields for `arch` at `version`, with the
/// `dpkg-shlibdeps`-derived runtime `depends` and the `flags` this build's
/// `./configure` ran with. Pure, so the control stanza is testable.
///
/// The Description is composed from `flags` rather than written out, because the
/// configure surface is itself derived from what the SoC declares
/// ([`configure_flags`]): a part with no vendor MPP builds no rkmpp encoder, and a
/// stanza naming one would be describing a different deb. Deriving both from the
/// same list is what keeps `apt show ffmpeg-rk` and the binary in agreement.
fn control<'a>(
    arch: &'a str,
    version: &'a str,
    depends: &'a str,
    flags: &[String],
) -> ControlStanza<'a> {
    let has = |flag: &str| flags.iter().any(|f| f == flag);
    let mut description: Vec<String> = [
        (
            "--enable-v4l2-request",
            "* -hwaccel v4l2request decode, through the kernel's stateless V4L2 API",
        ),
        (
            "--enable-rkmpp",
            "* h264_rkmpp / hevc_rkmpp encode via MPP userspace",
        ),
        ("--enable-rkrga", "* scale_rkrga / vpp_rkrga via librga"),
        (
            "--enable-vulkan",
            "* Vulkan filters and swscale's Vulkan backend",
        ),
        ("--enable-libplacebo", "* the libplacebo renderer"),
    ]
    .into_iter()
    .filter(|(flag, _)| has(flag))
    .map(|(_, line)| line.to_string())
    .collect();
    description.push(format!(
        "Installs to {INSTALL_PREFIX} so it coexists with the system FFmpeg."
    ));

    // The synopsis lists the hardware paths the flags actually delivered. An ffmpeg
    // with neither is still a complete FFmpeg, so it says so rather than claiming an
    // acceleration it does not have.
    let synopsis = match (has("--enable-v4l2-request"), has("--enable-rkmpp")) {
        (true, true) => "FFmpeg with V4L2 stateless decode and Rockchip MPP encode",
        (true, false) => "FFmpeg with V4L2 stateless hardware decode",
        (false, true) => "FFmpeg with Rockchip MPP hardware encode",
        (false, false) => "FFmpeg built for this board",
    };
    ControlStanza {
        package: PKG_NAME,
        version,
        section: "video",
        architecture: arch,
        depends: Some(depends),
        synopsis: synopsis.to_string(),
        description,
    }
}

/// The Debian version of the `ffmpeg-rk` deb, `<release>-<revision>` (`9.1-1`): the
/// release the base ref states, and the lock's
/// [`revision`](boot2deb_core::lock::FfmpegPins::revision)
/// ([`source_deb_version`](boot2deb_core::version::source_deb_version)).
///
/// The revision moves on with every input of the package, so `apt` reads each rebuild
/// from another lock as an upgrade.
fn deb_version(ffmpeg: &FfmpegPins) -> String {
    boot2deb_core::version::source_deb_version(
        &ffmpeg.base.reference,
        &ffmpeg.base.commit,
        ffmpeg.revision,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{cross_build_env, rk1_lock};

    /// A build with no prebuilt ffmpeg library — what every case here but the
    /// prebuilt-library tests is.
    const NO_LIBS: &[FfmpegLib] = &[];

    fn sel<'a>(trees: &'a [UserspaceTree], nonfree: bool, libs: &'a [FfmpegLib]) -> Selection<'a> {
        Selection {
            trees,
            nonfree,
            libs,
        }
    }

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
        let full = configure_flags(&sel(&all_trees(), false, NO_LIBS), TEST_SUITE);
        assert!(full.contains(&"--enable-rkmpp".to_string()));
        assert!(full.contains(&"--enable-rkrga".to_string()));

        // librga without MPP yields *neither* rkmpp nor rkrga: ffmpeg's own configure
        // rejects rkrga without rkmpp, so asking for it would fail the build. librga is
        // still built and shipped — it just is not an ffmpeg filter.
        let rga = configure_flags(&sel(&rga_only(), false, NO_LIBS), TEST_SUITE);
        assert!(!rga.contains(&"--enable-rkmpp".to_string()));
        assert!(!rga.contains(&"--enable-rkrga".to_string()));

        // v4l2-request is unconditional: it needs no vendor userspace, only the
        // kernel's stateless decoder, which is the whole point on a mainline SoC.
        for flags in [
            &full,
            &rga,
            &configure_flags(&sel(&no_trees(), false, NO_LIBS), TEST_SUITE),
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
                let flags = configure_flags(&sel(&trees, nonfree, NO_LIBS), TEST_SUITE);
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
            assert!(configure_flags(&sel(&all_trees(), false, NO_LIBS), suite).contains(&placebo));
            assert!(layer_packages(&sel(&all_trees(), false, NO_LIBS), suite).contains(&dev));
        }
        let trixie = configure_flags(&sel(&all_trees(), false, NO_LIBS), "trixie");
        assert!(!trixie.contains(&placebo));
        assert!(!layer_packages(&sel(&all_trees(), false, NO_LIBS), "trixie").contains(&dev));

        for suite in ["forky", "trixie"] {
            let flags = configure_flags(&sel(&all_trees(), false, NO_LIBS), suite);
            assert!(flags.contains(&"--enable-vulkan".to_string()));
            assert!(!flags.iter().any(|f| f == "--enable-libshaderc"));
            let packages = layer_packages(&sel(&all_trees(), false, NO_LIBS), suite);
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
        let free = configure_flags(&sel(&all_trees(), false, NO_LIBS), TEST_SUITE);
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
        let nonfree = configure_flags(&sel(&all_trees(), true, NO_LIBS), TEST_SUITE);
        for flag in NONFREE_CONFIGURE_FLAGS {
            assert!(nonfree.contains(&(*flag).to_string()));
        }
        assert_eq!(nonfree.len(), free.len() + NONFREE_CONFIGURE_FLAGS.len());

        // The license axis is orthogonal to the hardware one: flavoring a build must
        // not disturb what the SoC's declared trees derive.
        for trees in [all_trees(), rga_only(), no_trees()] {
            let (free, nonfree) = (
                configure_flags(&sel(&trees, false, NO_LIBS), TEST_SUITE),
                configure_flags(&sel(&trees, true, NO_LIBS), TEST_SUITE),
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
        let free = layer_packages(&sel(&all_trees(), false, NO_LIBS), TEST_SUITE);
        let nonfree = layer_packages(&sel(&all_trees(), true, NO_LIBS), TEST_SUITE);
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
        assert!(!configure_flags(&sel(&rga, false, NO_LIBS), TEST_SUITE)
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
            assert!(configure_flags(&sel(&trees, false, NO_LIBS), TEST_SUITE).contains(&want));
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

    /// The keys of a build of `lock` that links the RK3588 stack.
    fn keys_of(lock: &Lock) -> Keys {
        let trees = all_trees();
        let env = cross_build_env();
        keys(lock, &sel(&trees, false, NO_LIBS), None, "arm64", &env).unwrap()
    }

    /// Each input reaches the keys of what it changes: the pins the source tree, and
    /// everything the package, which links the userspace packages too.
    #[test]
    fn each_input_moves_the_keys_of_what_it_reaches() {
        let base = keys_of(&rk1_lock());
        // Whether the tree key and the output key differ from the base's.
        let moved = |keys: Keys| {
            [
                keys.tree.signature() != base.tree.signature(),
                keys.output.signature() != base.output.signature(),
            ]
        };
        let edited = |edit: &dyn Fn(&mut Lock)| {
            let mut lock = rk1_lock();
            edit(&mut lock);
            moved(keys_of(&lock))
        };
        assert_eq!(edited(&|_| {}), [false; 2]);
        assert_eq!(
            edited(&|l| l.ffmpeg.as_mut().unwrap().base.commit = "0".repeat(40)),
            [true; 2]
        );
        assert_eq!(
            edited(&|l| {
                let patches = l.ffmpeg.as_mut().unwrap().patches.as_mut();
                patches.unwrap().sha256 = "0".repeat(64);
            }),
            [true; 2]
        );
        assert_eq!(
            edited(&|l| l.patches.as_mut().unwrap().commit = "0".repeat(40)),
            [false; 2]
        );
        // The suite decides the root's libraries, and the revision the version.
        assert_eq!(
            edited(&|l| l.rootfs.as_mut().unwrap().suite = "sid".into()),
            [false, true]
        );
        assert_eq!(
            edited(&|l| l.ffmpeg.as_mut().unwrap().revision += 1),
            [false, true]
        );
        for linked in ["mpp", "librga"] {
            let bump = |l: &mut Lock| {
                let mut pins = l.userspace.iter_mut();
                pins.find(|p| p.name == linked).unwrap().commit = "0".repeat(40);
            };
            assert_eq!(edited(&bump), [false, true], "{linked}");
        }

        let lock = rk1_lock();
        let trees = all_trees();
        let selection = sel(&trees, false, NO_LIBS);
        let env = cross_build_env();
        let foreign = keys(&lock, &selection, None, "armhf", &env).unwrap();
        assert_eq!(moved(foreign), [false, true]);
        // A co-development build is keyed on the patches in its checkout, which has to
        // have the series.
        let checkout = tempfile::tempdir().unwrap();
        let dev = || keys(&lock, &selection, Some(checkout.path()), "arm64", &env);
        assert!(dev().is_err());
        let series = checkout.path().join("series");
        std::fs::create_dir(&series).unwrap();
        for name in &lock.applied(&PinKind::FfmpegBase).unwrap().series {
            std::fs::write(series.join(format!("{name}.toml")), "ffmpeg = []\n").unwrap();
        }
        assert_eq!(moved(dev().unwrap()), [true; 2]);
        // Another sandbox of the same suite compiles it with another gcc.
        let env = BuildEnv {
            sandbox_id: "target-b".into(),
            ..env
        };
        let sandbox = keys(&lock, &selection, None, "arm64", &env).unwrap();
        assert_eq!(moved(sandbox), [false, true]);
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
        let flags = configure_flags(&sel(&all_trees(), false, &libs), TEST_SUITE);
        assert!(flags.contains(&"--enable-libdavs2".to_string()));

        // Both halves are layered: a `-dev` alone gives headers and a `.pc` file with
        // no `shlibs`, and the dependency is then dropped rather than failing.
        let packages = layer_packages(&sel(&all_trees(), false, &libs), TEST_SUITE);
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
    /// the *sources* separates them. Without this a `+ffmpeg-nonfree` build would restore
    /// the free deb from the artifact store, or the reverse, which is the dangerous
    /// direction: an image that must not be redistributed shipped as one that may.
    #[test]
    fn the_two_license_flavors_never_share_an_output_entry() {
        let (lock, trees, env) = (rk1_lock(), all_trees(), cross_build_env());
        let output = |nonfree| {
            let keys = keys(&lock, &sel(&trees, nonfree, NO_LIBS), None, "arm64", &env);
            keys.unwrap().output.signature()
        };
        assert_ne!(output(false), output(true));
        assert_eq!(output(true), output(true));
    }

    #[test]
    fn deb_version_is_the_release_and_the_lock_revision() {
        let mut pins = rk1_lock().ffmpeg.unwrap();
        pins.base.commit = "abcdef01234567890".into();
        let mut version = |reference: &str, revision: u32| {
            pins.base.reference = reference.into();
            pins.revision = revision;
            deb_version(&pins)
        };
        // A leading `n` (FFmpeg tag marker) is dropped like `v`.
        assert_eq!(version("n9.1", 1), "9.1-1");
        assert_eq!(version("n9.1", 12), "9.1-12");
        // A branch states no release, so the commit says what was built.
        assert_eq!(version("main", 2), "0-2+gabcdef012345");
    }

    #[test]
    fn control_text_has_arch_version_and_runtime_deps() {
        let c = control(
            "arm64",
            "8.1-19-g942418aa06",
            "librockchip-mpp1, librga2, libc6",
            &configure_flags(&sel(&all_trees(), false, NO_LIBS), TEST_SUITE),
        )
        .text();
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
        let rga = control(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&sel(&rga_only(), false, NO_LIBS), TEST_SUITE),
        )
        .text();
        assert!(rga.contains("Description: FFmpeg with V4L2 stateless hardware decode\n"));
        assert!(rga
            .lines()
            .any(|l| l.starts_with(" * -hwaccel v4l2request")));
        assert!(!rga.contains("rkmpp"));
        assert!(!rga.contains("rkrga"));

        let full = control(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&sel(&all_trees(), false, NO_LIBS), TEST_SUITE),
        )
        .text();
        assert!(full
            .contains("Description: FFmpeg with V4L2 stateless decode and Rockchip MPP encode\n"));
        assert!(full.lines().any(|l| l.starts_with(" * h264_rkmpp")));
        assert!(full.lines().any(|l| l.starts_with(" * scale_rkrga")));

        // No SoC tree at all is still a complete FFmpeg, and says so.
        let none = control(
            "arm64",
            "1.0",
            "libc6",
            &configure_flags(&sel(&no_trees(), false, NO_LIBS), TEST_SUITE),
        )
        .text();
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
