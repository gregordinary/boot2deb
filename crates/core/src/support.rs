//! The generated support matrix: every shipped recipe's declared support claim,
//! joined to the exact pins its lock records.
//!
//! Pure and deterministic — it reads the committed config and lock files and
//! formats them, resolving nothing upstream.
//!
//! The matrix exists so "which patch series worked with which kernel, on what
//! board" is answerable without decoding a SHA. It is *generated* on purpose. The
//! locks already hold every pin, so a table derived from them cannot drift from what
//! was actually built. There is no second copy for someone to forget.
//!
//! One thing no lock can know is whether a human booted the result, and when. That is
//! the recipe's [`Support`] claim, which is the only hand-written input here.

use crate::lock::{
    AppPin, BlobsPin, DotnetPins, FfmpegPins, GitPin, GpuFirmwarePin, KernelPin, KmodPin, Lock,
    NugetPin, PatchesPin, RootfsPin, TfaPin, UbootPin, UserspacePin,
};
use crate::model::{Caveat, CaveatScope, DotnetSdk, ExtraDeb, Support, SupportStatus};
use crate::{ConfigError, ConfigRoot};

/// Characters of a commit id shown in the matrix — the project's display
/// convention throughout.
const SHORT_COMMIT: usize = 12;

/// One row: a shipped recipe, the point it builds, and what is claimed about it.
///
/// Every field but [`status`](Self::status) and [`date`](Self::date) is read from
/// the recipe's resolution and its lock. A row therefore cannot describe a point the
/// build would not produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixRow {
    /// Recipe name — the handle `boot2deb build` takes.
    pub recipe: String,
    /// Device the recipe builds.
    pub device: String,
    /// Debian suite, or [`None`] for a u-boot-only recipe, which resolves no rootfs.
    pub suite: Option<String>,
    /// Kernel definition id (e.g. `rk3588-mainline-7.1`), or [`None`] for a
    /// u-boot-only recipe, which resolves no kernel.
    pub kernel: Option<String>,
    /// The exact kernel the lock pins (e.g. `v7.1.1`), or [`None`] for a distro kernel
    /// or a u-boot-only recipe. A distro kernel's version is set by the suite's package
    /// set rather than a commit, so the lock has none to state.
    pub kernel_ref: Option<String>,
    /// The kernel patch series pinned for this build: series, ref, and short commit.
    /// [`None`] where the kernel applies no series.
    pub patches: Option<PatchesCell>,
    /// The u-boot patch series pinned for this build: series, ref, and short commit.
    /// [`None`] where the boot method compiles no u-boot, or u-boot ships pristine.
    pub uboot: Option<PatchesCell>,
    /// The BL31 the u-boot packs, as the lock pins it. [`None`] where the boot method
    /// compiles no u-boot.
    pub bl31: Option<Bl31Cell>,
    /// The out-of-tree kernel modules the image ships, in lock order. Empty for a
    /// board that declares no `device_kmods`. Stated because a `.ko` built from a
    /// driver repo is shipped bytes like any other pin. It is also the one the board's
    /// Wi-Fi works or does not work by.
    pub kmods: Vec<KmodCell>,
    /// The maintainer's claim.
    pub status: SupportStatus,
    /// `YYYY-MM-DD` the claim was last established.
    pub date: String,
    /// The commit a validated claim's image was built from, truncated for display.
    /// [`None`] for any other claim.
    pub commit: Option<String>,
    /// What this build point does not do
    /// ([`ResolvedBuild::caveats`](crate::model::ResolvedBuild::caveats)): the SoC's,
    /// the board's, and the recipe's limitations concatenated. Empty for a point whose
    /// layers declare none.
    ///
    /// The one part of a row that is neither a pin nor a claim about a pin. It is
    /// here rather than in a document of its own, because a status without its
    /// limitations overstates itself. `validated` means an image booted, not that
    /// everything on the board works.
    pub caveats: Vec<Caveat>,
}

/// The three facts that identify a validated patch series: which subset applied,
/// the human-legible release it came from, and the exact commit under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchesCell {
    /// The selected series, in apply order (comma-joined for display).
    pub series: Vec<String>,
    /// The release tag or branch the pin was taken at.
    pub reference: String,
    /// The exact commit, truncated for display.
    pub commit: String,
}

/// The BL31 a build point packs: the rkbin blob it vendors, or the TF-A release and
/// commit it builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bl31Cell {
    /// Rockchip's prebuilt BL31.
    Rkbin {
        /// The vendored file's name.
        file: String,
    },
    /// Trusted Firmware-A built from source.
    Tfa {
        /// The release tag the pin was taken at.
        reference: String,
        /// The exact commit, truncated for display.
        commit: String,
    },
}

impl Bl31Cell {
    /// The cell for `lock`'s BL31, or `None` for a lock that builds no u-boot.
    fn of(lock: &Lock) -> Option<Bl31Cell> {
        if let Some(t) = &lock.tfa {
            return Some(Bl31Cell::Tfa {
                reference: t.reference.clone(),
                commit: t.commit.chars().take(SHORT_COMMIT).collect(),
            });
        }
        let pin = lock.blobs.as_ref()?.atf.as_deref()?;
        let file = pin.rsplit_once("@sha256:").map_or(pin, |(f, _)| f);
        Some(Bl31Cell::Rkbin {
            file: file.to_string(),
        })
    }
}

/// One out-of-tree kernel module the image contains: which driver, and the commit its
/// `.ko` was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmodCell {
    /// The `device_kmods` entry name, which is also the `<name>-modules-<kver>` deb's.
    pub name: String,
    /// The branch or tag the pin was taken at.
    pub reference: String,
    /// The exact commit, truncated for display.
    pub commit: String,
}

/// The matrix plus the recipes deliberately left out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matrix {
    /// One row per recipe declaring a support claim, ordered by recipe name.
    pub rows: Vec<MatrixRow>,
    /// Recipes containing no claim, ordered by name. Reported rather than silently
    /// dropped. For a locally authored recipe an absent claim is correct, but for one
    /// about to ship it is an omission. Only the caller knows which it is.
    pub unclaimed: Vec<String>,
    /// Recipes whose lock does not describe what they resolve to, ordered by name. They
    /// have no row: the claim is about one build, and the pins are another's.
    pub mismatched: Vec<Mismatch>,
}

/// A recipe whose committed lock is not a lock of it. The lock is another recipe's, copied
/// over, or its own from before the recipe or the config tree changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The recipe.
    pub recipe: String,
    /// What the lock and the resolved recipe disagree about.
    pub why: String,
}

/// Build the matrix from the committed recipes and locks under `root`.
///
/// Resolution supplies the declarative axes (device, kernel id, suite), so a recipe
/// that omits one and inherits the device default is still described completely. The
/// lock supplies the exact refs and commits.
///
/// A recipe whose lock is missing is an error rather than an empty row. A shipped
/// recipe without one is not buildable, so there is no validated point to describe.
///
/// A row joins a claim to the pins of a lock, and a lock does not say whose it is. `check` therefore decides whether the lock is one of what the recipe resolves to, and
/// says what differs where it is not. It is the caller's because the check a build makes
/// also reads the kernel fragments, which this crate does not. A recipe it refuses goes
/// in [`Matrix::mismatched`].
pub fn matrix(
    root: &ConfigRoot,
    check: impl Fn(&crate::ResolvedBuild, &Lock) -> Result<(), String>,
) -> Result<Matrix, ConfigError> {
    let mut out = Matrix::default();
    for recipe in root.list_recipes()? {
        let Some(claim) = root.recipe(&recipe)?.support else {
            out.unclaimed.push(recipe);
            continue;
        };
        let build = crate::resolve_recipe(root, &recipe, &Default::default())?;
        let lock = root.lock(&recipe)?;
        if let Err(why) = check(&build, &lock) {
            out.mismatched.push(Mismatch { recipe, why });
            continue;
        }
        out.rows.push(row(recipe, &claim, &build, &lock));
    }
    Ok(out)
}

/// The series/ref/short-commit cell for a pinned patch series, or [`None`] when
/// the lock records no such pin.
fn patches_cell(pin: Option<&crate::lock::PatchesPin>) -> Option<PatchesCell> {
    pin.map(|p| PatchesCell {
        series: p.series.clone(),
        reference: p.reference.clone(),
        commit: p.commit.chars().take(SHORT_COMMIT).collect(),
    })
}

/// Assemble one row from a recipe's claim, its resolution, and its lock.
fn row(
    recipe: String,
    claim: &Support,
    build: &crate::model::ResolvedBuild,
    lock: &Lock,
) -> MatrixRow {
    MatrixRow {
        recipe,
        device: build.device.clone(),
        suite: build.image.as_ref().map(|i| i.suite.clone()),
        kernel: build.image.as_ref().map(|i| i.kernel.id().to_string()),
        kernel_ref: lock.kernel.as_ref().map(|k| k.reference.clone()),
        patches: patches_cell(lock.patches.as_ref()),
        uboot: patches_cell(lock.uboot_patches.as_ref()),
        bl31: Bl31Cell::of(lock),
        kmods: lock
            .kmods
            .iter()
            .map(|k| KmodCell {
                name: k.name.clone(),
                reference: k.reference.clone(),
                commit: k.commit.chars().take(SHORT_COMMIT).collect(),
            })
            .collect(),
        status: claim.status,
        date: claim.date.clone(),
        commit: claim
            .commit
            .as_ref()
            .map(|c| c.chars().take(SHORT_COMMIT).collect()),
        // From the resolution, not from `claim`: the recipe's own caveats are only
        // the narrowest of the three scopes, and resolution is what joins them to the
        // board's and the silicon's.
        caveats: build.caveats.clone(),
    }
}

impl MatrixRow {
    /// The caveats the hardware imposes, meaning the SoC's and the board's. They are
    /// the same under every recipe for this device, and so are rendered once per
    /// device.
    ///
    /// Membership is by scope rather than by "not a recipe's". A feature's caveats
    /// hold only where that feature is selected. Listing them under the device would
    /// claim them for every recipe on the board, including the ones that did not
    /// select it.
    pub fn hardware_caveats(&self) -> impl Iterator<Item = &Caveat> {
        self.caveats
            .iter()
            .filter(|c| matches!(c.scope, CaveatScope::Soc | CaveatScope::Device))
    }

    /// The caveats this build point imposes on top of the hardware's: its own, and
    /// those of the features it selected. Both vary between recipes for one device,
    /// which is what makes them a per-recipe list.
    pub fn build_point_caveats(&self) -> impl Iterator<Item = &Caveat> {
        self.caveats
            .iter()
            .filter(|c| matches!(c.scope, CaveatScope::Feature | CaveatScope::Recipe))
    }

    /// Whether this build point states any limitation beyond the hardware's.
    pub fn has_build_point_caveats(&self) -> bool {
        self.build_point_caveats().next().is_some()
    }

    /// The kernel cell: the definition id, plus the pinned tag where the lock has
    /// one. A distro kernel is marked as taking its version from the suite, which is
    /// the honest reading of a lock that pins no kernel commit.
    ///
    /// Plain text, so the terminal and markdown renderings state the same thing and
    /// only their decoration differs.
    pub fn kernel_cell(&self) -> String {
        match (&self.kernel, &self.kernel_ref) {
            (Some(k), Some(r)) => format!("{k} {r}"),
            (Some(k), None) => format!("{k} (from the suite)"),
            (None, _) => "(u-boot only)".to_string(),
        }
    }

    /// The suite cell, or an em dash for a u-boot-only recipe with no rootfs.
    pub fn suite_cell(&self) -> &str {
        self.suite.as_deref().unwrap_or("—")
    }

    /// The kernel-patches cell: series, release handle, and short commit, or `none`
    /// where the kernel applies no series. Plain text, like
    /// [`kernel_cell`](Self::kernel_cell).
    pub fn patches_cell(&self) -> String {
        Self::pin_cell(self.patches.as_ref())
    }

    /// The u-boot-patches cell, in the same shape as [`patches_cell`](Self::patches_cell).
    pub fn uboot_cell(&self) -> String {
        Self::pin_cell(self.uboot.as_ref())
    }

    /// The BL31 cell: `rkbin <file>`, `tf-a <ref> (<commit>)`, or `none` where the
    /// boot method compiles no u-boot. Plain text, like
    /// [`kernel_cell`](Self::kernel_cell).
    pub fn bl31_cell(&self) -> String {
        match &self.bl31 {
            Some(Bl31Cell::Rkbin { file }) => format!("rkbin {file}"),
            Some(Bl31Cell::Tfa { reference, commit }) => format!("tf-a {reference} ({commit})"),
            None => "none".to_string(),
        }
    }

    /// The out-of-tree-modules cell: `name ref (commit)` per module, comma-joined, or
    /// `none` for a board that declares none. Plain text, like
    /// [`kernel_cell`](Self::kernel_cell).
    pub fn kmods_cell(&self) -> String {
        if self.kmods.is_empty() {
            return "none".to_string();
        }
        self.kmods
            .iter()
            .map(|k| format!("{} {} ({})", k.name, k.reference, k.commit))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Render a patch-pin cell as `series ref (commit)` (series comma-joined), or
    /// `none` when absent.
    fn pin_cell(pin: Option<&PatchesCell>) -> String {
        match pin {
            Some(p) => format!("{} {} ({})", p.series.join(", "), p.reference, p.commit),
            None => "none".to_string(),
        }
    }
}

/// One value a claim rests on: a label, and the pin that identifies it.
///
/// The label is owned rather than static because the per-item axes (one per out-of-tree
/// module, one per pre-built `.deb`) name the item they pin, and that name is what makes
/// two locks' axes comparable.
struct AxisPin {
    label: String,
    /// [`None`] where the lock records no pin for the axis.
    value: Option<String>,
    /// Whether this is a property of another axis, such as the kernel's revision. It is
    /// compared only between two locks that both have it: where the axis itself is gained
    /// or lost, that move is reported once and not once per property.
    detail: bool,
}

/// The axes of one lock, in report order.
#[derive(Default)]
struct Axes(Vec<AxisPin>);

impl Axes {
    fn pin(&mut self, label: impl Into<String>, value: Option<String>) {
        self.0.push(AxisPin {
            label: label.into(),
            value,
            detail: false,
        });
    }

    fn detail(&mut self, label: impl Into<String>, value: impl Into<String>) {
        self.0.push(AxisPin {
            label: label.into(),
            value: Some(value.into()),
            detail: true,
        });
    }

    /// The revision of the packages built from the `label` axis, and the digest of their
    /// inputs, which moves with a setting that no pin records.
    fn package(&mut self, label: &str, revision: u32, inputs_sha256: &str) {
        self.detail(format!("{label} revision"), revision.to_string());
        self.detail(format!("{label} inputs"), short_hex(inputs_sha256));
    }

    /// A patches pin: its ref and commit under `label`, and the ordered series list.
    ///
    /// The list is an axis of its own because it can change under an unchanged commit,
    /// which already contains every series.
    fn patches(&mut self, label: String, pin: Option<&PatchesPin>) {
        self.pin(
            label.clone(),
            pin.map(|p| {
                let PatchesPin {
                    series: _,
                    source: _,
                    reference,
                    commit,
                } = p;
                git_pin(reference, commit)
            }),
        );
        if let Some(p) = pin {
            self.detail(format!("{label} series"), p.series.join(", "));
        }
    }
}

/// The first characters of a commit or a digest, as an axis shows them.
fn short_hex(hex: &str) -> String {
    hex.chars().take(SHORT_COMMIT).collect()
}

/// A source pin as an axis shows it, `ref (short commit)`.
fn git_pin(reference: &str, commit: &str) -> String {
    format!("{reference} ({})", short_hex(commit))
}

/// Every value a lock pins that decides what a build produces, in report order.
///
/// Ordered kernel-first because that is the axis a re-pin usually moves and the one
/// a reader checks first.
///
/// **Every pin in the lock is here, or is dropped by name with the reason.** An axis
/// left out silently is one a re-pin can move under a
/// [`Validated`](SupportStatus::Validated) claim with nobody told, which is exactly the
/// failure [`pin_changes`] exists to prevent. The lock and each of its tables are
/// therefore taken apart field by field, and a pin added to one does not compile until it
/// is placed.
///
/// No clone URL is an axis. A commit id identifies the tree whichever repository serves
/// it, so a repository that moved leaves the claim standing.
fn axis_pins(lock: &Lock) -> Vec<AxisPin> {
    let Lock {
        kernel,
        patches,
        uboot,
        uboot_patches,
        tfa,
        userspace,
        ffmpeg,
        kmods,
        apps,
        rootfs,
        blobs,
        gpu_firmware,
        extra_debs,
        // A capture of a build and not an input of one. `update` reports dropping it.
        snapshot: _,
    } = lock;
    let mut v = Axes::default();
    v.pin(
        "kernel",
        kernel.as_ref().map(|k| git_pin(&k.reference, &k.commit)),
    );
    if let Some(KernelPin {
        id,
        source: _,
        reference: _,
        commit: _,
        revision,
        config_sha256,
    }) = kernel
    {
        v.detail("kernel definition", id);
        v.detail("kernel revision", revision.to_string());
        v.detail("kernel config", short_hex(config_sha256));
    }
    v.patches("patches".into(), patches.as_ref());
    v.pin(
        "u-boot",
        uboot.as_ref().map(|u| git_pin(&u.reference, &u.commit)),
    );
    if let Some(UbootPin {
        source: _,
        reference: _,
        commit: _,
        revision,
        config_sha256,
    }) = uboot
    {
        v.detail("u-boot revision", revision.to_string());
        v.detail("u-boot config", short_hex(config_sha256));
    }
    v.patches("u-boot patches".into(), uboot_patches.as_ref());
    // The TF-A tree, on its own axis rather than folded into the blob pins: moving
    // between providers shows as this axis and `blob atf` trading places.
    v.pin(
        "tf-a",
        tfa.as_ref().map(|t| {
            let TfaPin {
                source: _,
                reference,
                commit,
            } = t;
            git_pin(reference, commit)
        }),
    );
    v.pin("suite", rootfs.as_ref().map(|r| r.suite.clone()));
    if let Some(RootfsPin {
        distro,
        suite: _,
        // The name and the digest of what a build solved, not an input of one. The
        // release's packages move under every claim, and `update` reports dropping them.
        manifest: _,
        manifest_sha256: _,
        // Follows from this comparison: the epoch moves when an axis does.
        source_date_epoch: _,
    }) = rootfs
    {
        v.detail("distro", distro);
    }
    // A tree the SoC does not declare has no row at all, rather than a row reading
    // "none": these axes exist only for a build whose SoC has that hardware.
    for pin in userspace {
        let UserspacePin {
            name,
            source: _,
            reference,
            commit,
            revision,
            inputs_sha256,
        } = pin;
        v.pin(name, Some(git_pin(reference, commit)));
        v.package(name, *revision, inputs_sha256);
    }
    if let Some(FfmpegPins {
        revision,
        inputs_sha256,
        base,
        rockchip,
    }) = ffmpeg
    {
        for (label, pin) in [("ffmpeg", Some(base)), ("ffmpeg-rk", rockchip.as_ref())] {
            if let Some(GitPin {
                source: _,
                reference,
                commit,
            }) = pin
            {
                v.pin(label, Some(git_pin(reference, commit)));
            }
        }
        v.package("ffmpeg", *revision, inputs_sha256);
    }
    // One axis per out-of-tree module, keyed by the module's own name: a board's kmods
    // move independently, and moving one changes a `.ko` the image ships. Adding or
    // dropping a module shows up as the label appearing or disappearing, which
    // `pin_changes` already reports as a move to/from `none`.
    for pin in kmods {
        let KmodPin {
            name,
            source: _,
            reference,
            commit,
            revision,
            inputs_sha256,
        } = pin;
        v.pin(format!("kmod {name}"), Some(git_pin(reference, commit)));
        v.package(&format!("kmod {name}"), *revision, inputs_sha256);
    }
    // One axis per compiled application, keyed by its name, for the same reason: an
    // app's commit decides a binary the image ships. So does every other input its
    // build pins, each on an axis of its own: the app's patches, its packaging tree,
    // the SDK that compiles it, and the NuGet packages it restores (whose sidecar
    // digest stands for the whole set).
    for app in apps {
        let AppPin {
            name,
            source: _,
            reference,
            commit,
            revision,
            inputs_sha256,
            patches,
            dotnet,
        } = app;
        v.pin(format!("app {name}"), Some(git_pin(reference, commit)));
        v.package(&format!("app {name}"), *revision, inputs_sha256);
        if patches.is_some() {
            v.patches(format!("app {name} patches"), patches.as_ref());
        }
        if let Some(DotnetPins {
            packaging:
                GitPin {
                    source: _,
                    reference,
                    commit,
                },
            sdk,
            nuget:
                NugetPin {
                    manifest: _,
                    manifest_sha256,
                },
        }) = dotnet
        {
            v.pin(
                format!("app {name} packaging"),
                Some(git_pin(reference, commit)),
            );
            let DotnetSdk { version, sha512 } = sdk;
            v.pin(format!("app {name} sdk"), Some(version.clone()));
            for (arch, sha) in sha512 {
                v.detail(format!("app {name} sdk {arch} tarball"), short_hex(sha));
            }
            v.pin(
                format!("app {name} nuget"),
                Some(short_hex(manifest_sha256)),
            );
        }
    }
    // Pre-built `.deb`s are content pins, so the sha256 *is* the axis — a changed hash
    // is changed shipped bytes with no ref or commit standing between. Keyed by
    // locator, the only stable name they have.
    for deb in extra_debs {
        let locator = crate::diff::deb_location(deb);
        let ExtraDeb {
            url: _,
            path: _,
            sha256,
            targets: _,
        } = deb;
        v.pin(format!("extra deb {locator}"), Some(short_hex(sha256)));
        v.detail(
            format!("extra deb {locator} targets"),
            crate::diff::deb_targets(deb),
        );
    }
    // The blobs are content pins too. The rkbin commit is where they are fetched from,
    // not what ships: a commit that moved with every hash unchanged ships the same
    // bytes, so it is not an axis here.
    if let Some(BlobsPin {
        source: _,
        reference: _,
        commit: _,
        atf,
        tpl,
        bl32,
    }) = blobs
    {
        v.pin("blob atf", atf.clone());
        v.pin("blob tpl", tpl.clone());
        v.pin("blob bl32", bl32.clone());
    }
    // The GPU firmware likewise, one axis per file, keyed by its name.
    if let Some(GpuFirmwarePin {
        source: _,
        reference: _,
        commit: _,
        files,
    }) = gpu_firmware
    {
        for pin in files {
            v.pin(
                format!("gpu firmware {}", crate::lock::blob_pin_file(pin)),
                Some(pin.clone()),
            );
        }
    }
    v.0
}

/// Describe what moved between two locks, one line per changed axis.
///
/// This is the evidence question behind a [`Validated`](SupportStatus::Validated)
/// claim. The claim rests on a build from specific pins, so a re-pin that moves any
/// of them retires the evidence. The claim would otherwise transfer, silently, to a
/// combination nobody booted.
///
/// `update` has both locks, which makes it the one place the drift can be caught as it
/// is introduced rather than audited for later.
///
/// An axis absent from one lock and present in the other is a change. Gaining or
/// losing a patch series or a bootloader is exactly the kind of move that invalidates
/// a boot claim.
///
/// Both locks have their final revisions when this compares them, so a caller that
/// replaces a lock takes the old one's revisions over first
/// ([`Lock::follow`](crate::lock::Lock::follow)).
pub fn pin_changes(prev: &Lock, next: &Lock) -> Vec<String> {
    let (before, after) = (axis_pins(prev), axis_pins(next));
    let mut out = Vec::new();
    // Axes are keyed by label rather than zipped: the optional userspace/ffmpeg/blob
    // groups and the per-item kmod/extra-deb axes make the two vectors different
    // lengths whenever one of those appears or disappears, which is precisely a case
    // worth reporting.
    let labels: Vec<&str> = before
        .iter()
        .chain(after.iter())
        .map(|p| p.label.as_str())
        .fold(Vec::new(), |mut acc, l| {
            if !acc.contains(&l) {
                acc.push(l);
            }
            acc
        });
    for label in labels {
        let find = |v: &'_ [AxisPin]| v.iter().position(|p| p.label == label);
        let (was, now) = (
            find(&before).map(|i| &before[i]),
            find(&after).map(|i| &after[i]),
        );
        let one_sided = was.is_none() || now.is_none();
        if one_sided && was.or(now).is_some_and(|p| p.detail) {
            continue;
        }
        let value = |p: Option<&AxisPin>| p.and_then(|p| p.value.clone());
        let (was, now) = (value(was), value(now));
        if was != now {
            let show = |p: Option<String>| p.unwrap_or_else(|| "none".to_string());
            out.push(format!("{label} {} -> {}", show(was), show(now)));
        }
    }
    out
}

/// Header marking the rendered page generated, in the spirit of the lock banner:
/// the file is an output, and editing it is a change that the next generation
/// discards.
const PAGE_BANNER: &str = "\
<!-- Generated by `boot2deb support-matrix --markdown`; do not hand-edit.
     Regenerate after changing a recipe's [support] claim or re-pinning a lock. -->
";

/// The prose above the table. Fixed text, emitted with the table so the whole page
/// is one generated artifact — a page half generated and half hand-written has a
/// seam someone eventually edits on the wrong side.
const PAGE_INTRO: &str = "\
# Support matrix

What each shipped recipe has been taken through, and against which pins. Every
column but the last two is read from the recipe's lock — the exact pins a build
resolves — so this table cannot claim a combination that was never built.

| Status | Meaning |
|---|---|
| `validated` | An image built from this recipe booted on the hardware. |
| `expected` | Derived from a validated sibling, differing only along an axis not expected to change the outcome; never built, or built and never booted. |
| `experimental` | Under active bring-up. It may not build. |

The date is when the claim was last established: for `validated`, the day the image
booted, beside the commit that image was built from; otherwise the day the claim was
last assessed. Re-pinning a lock under a `validated` claim is flagged by
`boot2deb update`, because moving the pins retires the evidence the claim rested on.
An edit to the configuration a build reads retires it as surely, and
`boot2deb affected --claims` names each `validated` claim whose inputs have changed
since its commit.

A status says how far a build point has been taken, not that everything on the board
works. What each one does *not* do is under [Caveats](#caveats) below, and is printed
at the end of a build of that recipe.
";

/// Heading and prose above the caveat list.
const CAVEATS_INTRO: &str = "
## Caveats

Limitations that hold whatever you build: they come from the silicon, the board, a
capability the recipe selected, or the build point itself, and no rebuild lifts them.
The first two are listed once per device, since they hold for every recipe on it; the
rest are listed per recipe, and a `(feature)` tag marks the ones that follow their
capability onto any other recipe composing it. A recipe with none listed is not a
recipe with none — nothing mechanical establishes that — only one that states none.

Anything a running system could be asked about belongs in that board's selftest
expectations instead, where it fails rather than merely informs. These are the ones
that cannot be checked from the running system.
";

/// Render the matrix as the complete `docs/src/reference/support-matrix.md` page.
///
/// The output is byte-for-byte what the committed page must contain. A test
/// regenerates it and compares, which is what keeps the page from going stale
/// without anyone noticing.
pub fn render_markdown(matrix: &Matrix) -> String {
    let mut s = String::from(PAGE_BANNER);
    s.push('\n');
    s.push_str(PAGE_INTRO);
    s.push_str(
        "\n| Recipe | Device | Suite | Kernel | Patches | U-boot | BL31 | Modules | Status | As of |\n",
    );
    s.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for r in &matrix.rows {
        // Code spans mark the values a reader would copy — an id, a tag, a commit.
        // The qualifiers around them ("from the suite", "none") are prose about the
        // build, and setting them in code would invite reading them as values.
        let kernel = match (&r.kernel, &r.kernel_ref) {
            (Some(k), Some(rf)) => format!("`{k}` `{rf}`"),
            (Some(k), None) => format!("`{k}` (from the suite)"),
            (None, _) => "(u-boot only)".to_string(),
        };
        let pins = |c: &Option<PatchesCell>| match c {
            Some(p) => {
                let series = p
                    .series
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{series} `{}` (`{}`)", p.reference, p.commit)
            }
            None => "none".to_string(),
        };
        let kmods = if r.kmods.is_empty() {
            "none".to_string()
        } else {
            r.kmods
                .iter()
                .map(|k| format!("`{}` `{}` (`{}`)", k.name, k.reference, k.commit))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let bl31 = match &r.bl31 {
            Some(Bl31Cell::Rkbin { file }) => format!("rkbin `{file}`"),
            Some(Bl31Cell::Tfa { reference, commit }) => {
                format!("TF-A `{reference}` (`{commit}`)")
            }
            None => "none".to_string(),
        };
        let as_of = match &r.commit {
            Some(c) => format!("{} (`{c}`)", r.date),
            None => r.date.clone(),
        };
        s.push_str(&format!(
            "| `{}` | {} | {} | {kernel} | {} | {} | {bl31} | {kmods} | `{}` | {as_of} |\n",
            r.recipe,
            r.device,
            r.suite_cell(),
            pins(&r.patches),
            pins(&r.uboot),
            r.status,
        ));
    }
    // Below the table rather than in it: a caveat is a sentence, and sentences in a
    // cell make a table nothing can read. Omitted entirely when no recipe declares
    // one, so the page does not contain an empty heading.
    if matrix.rows.iter().any(|r| !r.caveats.is_empty()) {
        s.push_str(CAVEATS_INTRO);
        s.push_str(&render_caveats(matrix));
    }
    s
}

/// The caveat sections: one per device for what the hardware imposes, then one per
/// recipe for what only that build point does.
///
/// Grouped rather than listed per recipe because a board's limitations are the same
/// under each of its recipes, and repeating them three times buries the one line that
/// differs. Devices and recipes both appear in the matrix's own order, which is the
/// order of the table above.
fn render_caveats(matrix: &Matrix) -> String {
    let mut s = String::new();
    let mut seen_device: Vec<&str> = Vec::new();
    for r in &matrix.rows {
        if seen_device.contains(&r.device.as_str()) {
            continue;
        }
        let hardware: Vec<&Caveat> = r.hardware_caveats().collect();
        if hardware.is_empty() {
            continue;
        }
        seen_device.push(&r.device);
        s.push_str(&format!("\n### `{}`\n\n", r.device));
        for c in hardware {
            // The scope is shown because "the chip cannot" and "this board does not"
            // are different replies to "would another board do it".
            s.push_str(&format!("- *({})* {}\n", c.scope.as_str(), c.text));
        }
    }
    for r in matrix.rows.iter().filter(|r| r.has_build_point_caveats()) {
        s.push_str(&format!("\n### `{}`\n\n", r.recipe));
        for c in r.build_point_caveats() {
            // Only a feature's scope is named. The heading is already the recipe, so
            // tagging its own caveats `(recipe)` restates it, while "this came from a
            // capability you selected" is the one thing the heading does not say —
            // and it is what tells a reader the limitation follows the feature onto
            // any other recipe that composes it.
            match c.scope {
                CaveatScope::Feature => {
                    s.push_str(&format!("- *({})* {}\n", c.scope.as_str(), c.text))
                }
                _ => s.push_str(&format!("- {}\n", c.text)),
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row's cells describe the lock, including the two shapes a lock can take:
    /// a compiled kernel with a patch series, and a distro kernel with neither.
    #[test]
    fn cells_report_what_the_lock_pins() {
        let compiled = MatrixRow {
            recipe: "turing-rk1/forky".into(),
            device: "turing-rk1".into(),
            suite: Some("forky".into()),
            kernel: Some("rk3588-mainline-7.1".into()),
            kernel_ref: Some("v7.1.1".into()),
            patches: Some(PatchesCell {
                series: vec!["rk3588-accel".into()],
                reference: "main".into(),
                commit: "527d03d54ea6".into(),
            }),
            uboot: None,
            bl31: None,
            kmods: vec![],
            status: SupportStatus::Validated,
            date: "2026-07-14".into(),
            commit: Some("7d1c6f5ec599".into()),
            caveats: vec![],
        };
        assert_eq!(compiled.kernel_cell(), "rk3588-mainline-7.1 v7.1.1");
        assert_eq!(compiled.patches_cell(), "rk3588-accel main (527d03d54ea6)");
        assert_eq!(compiled.uboot_cell(), "none");
        assert_eq!(compiled.bl31_cell(), "none");
        assert_eq!(compiled.kmods_cell(), "none");
        // Each BL31 provider states its own identity: a file, or a release and commit.
        let rkbin = MatrixRow {
            bl31: Some(Bl31Cell::Rkbin {
                file: "rk3588_bl31_v1.56.elf".into(),
            }),
            ..compiled.clone()
        };
        assert_eq!(rkbin.bl31_cell(), "rkbin rk3588_bl31_v1.56.elf");
        let tfa = MatrixRow {
            bl31: Some(Bl31Cell::Tfa {
                reference: "v2.16.0".into(),
                commit: "9347b8bbd8d5".into(),
            }),
            ..compiled.clone()
        };
        assert_eq!(tfa.bl31_cell(), "tf-a v2.16.0 (9347b8bbd8d5)");

        // A distro kernel pins no commit — its version comes from the suite — and
        // applies no series. Neither cell may imply a pin the lock does not hold.
        let distro = MatrixRow {
            kernel: Some("debian-armmp".into()),
            kernel_ref: None,
            patches: None,
            ..compiled
        };
        assert_eq!(distro.kernel_cell(), "debian-armmp (from the suite)");
        assert_eq!(distro.patches_cell(), "none");

        // A u-boot-only recipe has no kernel or suite; its cells say so, and the
        // u-boot pin contains the series.
        let uboot_only = MatrixRow {
            recipe: "rk3576-generic/loader".into(),
            device: "rk3576-generic".into(),
            suite: None,
            kernel: None,
            kernel_ref: None,
            patches: None,
            uboot: Some(PatchesCell {
                series: vec!["rk3576-loader".into()],
                reference: "main".into(),
                commit: "e86ef2a00000".into(),
            }),
            bl31: None,
            kmods: vec![],
            status: SupportStatus::Expected,
            date: "2026-07-21".into(),
            commit: None,
            caveats: vec![],
        };
        assert_eq!(uboot_only.kernel_cell(), "(u-boot only)");
        assert_eq!(uboot_only.suite_cell(), "—");
        assert_eq!(uboot_only.uboot_cell(), "rk3576-loader main (e86ef2a00000)");

        // A board with out-of-tree modules states each one's pin: the driver `.ko` is
        // shipped bytes, and a reader asking "which AIC8800 does this image contain"
        // gets an answer instead of an omission.
        let with_kmods = MatrixRow {
            kmods: vec![
                KmodCell {
                    name: "aic8800".into(),
                    reference: "main".into(),
                    commit: "abc123def456".into(),
                },
                KmodCell {
                    name: "sunplus".into(),
                    reference: "v1.2".into(),
                    commit: "0011223344ff".into(),
                },
            ],
            ..uboot_only
        };
        assert_eq!(
            with_kmods.kmods_cell(),
            "aic8800 main (abc123def456), sunplus v1.2 (0011223344ff)"
        );
    }

    /// The rendered page contains the generated banner and one table row per matrix
    /// row, in matrix order.
    #[test]
    fn the_rendered_page_is_a_generated_artifact() {
        let page = render_markdown(&Matrix {
            rows: vec![MatrixRow {
                recipe: "asus-c201/forky".into(),
                device: "asus-c201".into(),
                suite: Some("forky".into()),
                kernel: Some("debian-armmp".into()),
                kernel_ref: None,
                patches: None,
                uboot: None,
                bl31: None,
                kmods: vec![],
                status: SupportStatus::Expected,
                date: "2026-07-20".into(),
                commit: None,
                caveats: vec![],
            }],
            unclaimed: vec![],
            mismatched: Vec::new(),
        });
        assert!(page.starts_with("<!-- Generated by"));
        assert!(page.contains("| `asus-c201/forky` | asus-c201 | forky |"));
        assert!(page.contains("| `expected` | 2026-07-20 |"));
        // A validated row shows the commit its claim rests on beside the boot date.
        let validated = render_markdown(&Matrix {
            rows: vec![MatrixRow {
                recipe: "asus-c201/forky".into(),
                device: "asus-c201".into(),
                suite: Some("forky".into()),
                kernel: Some("debian-armmp".into()),
                kernel_ref: None,
                patches: None,
                uboot: None,
                bl31: None,
                kmods: vec![],
                status: SupportStatus::Validated,
                date: "2026-07-14".into(),
                commit: Some("7d1c6f5ec599".into()),
                caveats: vec![],
            }],
            unclaimed: vec![],
            mismatched: Vec::new(),
        });
        assert!(
            validated.contains("| `validated` | 2026-07-14 (`7d1c6f5ec599`) |"),
            "{validated}"
        );
        // A distro kernel's qualifier is prose, not a value: setting "(from the
        // suite)" in a code span would read as something to copy into a config.
        assert!(page.contains("| `debian-armmp` (from the suite) | none |"));
        // Every status the enum has is documented in the legend, so a new
        // variant cannot ship into the table undescribed.
        for status in SupportStatus::all() {
            assert!(
                PAGE_INTRO.contains(&format!("`{status}`")),
                "the page legend does not describe status '{status}'"
            );
        }
    }

    /// A lock parsed from its committed TOML form, for the pin-diff tests.
    fn lock(toml: &str) -> Lock {
        toml::from_str(toml).unwrap()
    }

    const BASE: &str = "\
[kernel]
id = \"rk3588-mainline-7.1\"
source = \"https://example.invalid/linux.git\"
ref = \"v7.1.1\"
commit = \"c9acdc466e9aa96352f658b9276aa8a45b8e817d\"
revision = 1
config_sha256 = \"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd\"

[patches]
series = [\"rk3588-accel\"]
source = \"https://example.invalid/patches.git\"
ref = \"main\"
commit = \"527d03d54ea68a375b814ccb3314901530cb8b32\"

[rootfs]
distro = \"debian\"
suite = \"forky\"
manifest = \"r.pkgs.lock\"
source_date_epoch = 1790347034
";

    #[test]
    fn a_re_pin_reports_every_axis_that_moved() {
        // An unchanged lock has moved nothing: the guard must not cry wolf on a
        // routine `update` that re-resolves to the same commits.
        assert!(pin_changes(&lock(BASE), &lock(BASE)).is_empty());

        // A kernel bump shows the axis and both sides of the move, so a reader can
        // see what the claim used to rest on.
        let bumped = BASE.replace("v7.1.1", "v7.1.4").replace(
            "c9acdc466e9aa96352f658b9276aa8a45b8e817d",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        );
        assert_eq!(
            pin_changes(&lock(BASE), &lock(&bumped)),
            ["kernel v7.1.1 (c9acdc466e9a) -> v7.1.4 (a1b2c3d4e5f6)"]
        );

        // Losing a whole axis is a change, not an absence to skip over: a build that
        // stops applying a patch series is not the build that was validated.
        let (head, tail) = (
            BASE.find("[patches]").unwrap(),
            BASE.find("[rootfs]").unwrap(),
        );
        let no_patches = lock(&format!("{}{}", &BASE[..head], &BASE[tail..]));
        assert_eq!(
            pin_changes(&lock(BASE), &no_patches),
            ["patches main (527d03d54ea6) -> none"]
        );

        // Independent moves are reported together rather than one per run.
        let suite_and_kernel = bumped.replace("suite = \"forky\"", "suite = \"trixie\"");
        assert_eq!(
            pin_changes(&lock(BASE), &lock(&suite_and_kernel)),
            [
                "kernel v7.1.1 (c9acdc466e9a) -> v7.1.4 (a1b2c3d4e5f6)",
                "suite forky -> trixie",
            ]
        );
    }

    /// The pins that move without a ref or a commit moving. Each is part of what was
    /// booted: a series taken out of the list, a fragment edited under an unchanged
    /// kernel, another definition at the same tag, a revision. A re-pin that moves one
    /// moves the claim's basis.
    #[test]
    fn a_pin_that_moves_under_an_unchanged_commit_is_a_reported_move() {
        type Edit = fn(&mut Lock);
        let edits: [(Edit, &str); 14] = [
            (
                |l| l.patches.as_mut().unwrap().series.push("rocket".into()),
                "patches series rk3588-accel -> rk3588-accel, rocket",
            ),
            (
                |l| l.uboot_patches.as_mut().unwrap().series.reverse(),
                "u-boot patches series rk3588-uboot-fixes, turing-rk1-uboot -> \
                 turing-rk1-uboot, rk3588-uboot-fixes",
            ),
            (
                |l| l.kernel.as_mut().unwrap().config_sha256 = "0".repeat(64),
                "kernel config dddddddddddd -> 000000000000",
            ),
            (
                |l| l.uboot.as_mut().unwrap().config_sha256 = "0".repeat(64),
                "u-boot config 999999999999 -> 000000000000",
            ),
            (
                |l| l.kernel.as_mut().unwrap().id = "other".into(),
                "kernel definition rk3588-mainline-7.4 -> other",
            ),
            (
                |l| l.kernel.as_mut().unwrap().revision = 2,
                "kernel revision 1 -> 2",
            ),
            (
                |l| l.uboot.as_mut().unwrap().revision = 2,
                "u-boot revision 1 -> 2",
            ),
            (
                |l| l.rootfs.as_mut().unwrap().distro = "ubuntu".into(),
                "distro debian -> ubuntu",
            ),
            (
                |l| l.extra_debs[0].targets = vec![crate::model::ExtraDebTarget::Ffmpeg],
                "extra deb https://vendor.example/foo_1.2_arm64.deb targets image -> ffmpeg",
            ),
            (
                |l| l.apps[0].patches.as_mut().unwrap().series.clear(),
                "app jellyfin patches series jellyfin -> ",
            ),
            (
                |l| {
                    let sdk = &mut l.apps[0].dotnet.as_mut().unwrap().sdk;
                    sdk.sha512.insert("amd64".into(), "b".repeat(128));
                },
                "app jellyfin sdk amd64 tarball aaaaaaaaaaaa -> bbbbbbbbbbbb",
            ),
            (
                |l| l.tfa.as_mut().unwrap().commit = "other".into(),
                "tf-a v2.16.0 (tc) -> v2.16.0 (other)",
            ),
            (
                |l| l.blobs.as_mut().unwrap().tpl = Some("tpl@sha256:2".into()),
                "blob tpl tpl@sha256:1 -> tpl@sha256:2",
            ),
            (
                |l| l.gpu_firmware.as_mut().unwrap().files = vec!["start.elf@sha256:3".into()],
                "gpu firmware start.elf start.elf@sha256:2 -> start.elf@sha256:3",
            ),
        ];
        let base = crate::provenance::tests::full_lock();
        for (edit, expected) in edits {
            let mut next = base.clone();
            edit(&mut next);
            assert_eq!(pin_changes(&base, &next), [expected]);
        }
    }

    /// What a claim does not rest on: where a tree is cloned from, since the commit
    /// identifies it, and what an earlier build captured.
    #[test]
    fn a_moved_url_or_a_dropped_capture_is_not_a_moved_pin() {
        let base = crate::provenance::tests::full_lock();
        let mut next = base.clone();
        next.kernel.as_mut().unwrap().source = "https://mirror.invalid/linux.git".into();
        next.blobs.as_mut().unwrap().commit = "0".repeat(40);
        next.rootfs.as_mut().unwrap().manifest_sha256 = None;
        next.snapshot = None;
        assert!(pin_changes(&base, &next).is_empty());
    }

    /// A lock's per-item pins — one per out-of-tree module, one per pre-built `.deb` —
    /// are part of its identity too: each is a `.ko` or a package the image ships,
    /// so moving one under a `validated` claim leaves the claim describing different
    /// bytes. Keyed by the item's own name, so a board's modules move independently.
    #[test]
    fn moving_a_kmod_or_an_extra_deb_is_a_reported_move() {
        const WITH_ITEMS: &str = "\
[[kmods]]
name = \"aic8800\"
source = \"https://example.invalid/aic8800.git\"
ref = \"main\"
commit = \"1111111111111111111111111111111111111111\"
revision = 1
inputs_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"

[[kmods]]
name = \"sunplus\"
source = \"https://example.invalid/sunplus.git\"
ref = \"v1.2\"
commit = \"2222222222222222222222222222222222222222\"
revision = 1
inputs_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"

[[extra_debs]]
url = \"https://example.invalid/vendor-firmware.deb\"
sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
";
        assert!(pin_changes(&lock(WITH_ITEMS), &lock(WITH_ITEMS)).is_empty());

        // One module bumped: named individually, so the reader sees which driver moved
        // rather than "kmods changed".
        let bumped = WITH_ITEMS.replace(
            "1111111111111111111111111111111111111111",
            "3333333333333333333333333333333333333333",
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&bumped)),
            ["kmod aic8800 main (111111111111) -> main (333333333333)"]
        );

        // A content-pinned deb has no ref or commit between the claim and the bytes,
        // so the sha256 is the axis.
        let rehashed = WITH_ITEMS.replace(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&rehashed)),
            ["extra deb https://example.invalid/vendor-firmware.deb \
                 aaaaaaaaaaaa -> bbbbbbbbbbbb"]
        );

        // A setting that moved with no pin moves the revision and the digest. The image
        // ships another module, so it is a move like any other.
        let resettled = WITH_ITEMS
            .replacen("revision = 1", "revision = 2", 1)
            .replacen(&"0".repeat(64), &"1".repeat(64), 1);
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&resettled)),
            [
                "kmod aic8800 revision 1 -> 2",
                "kmod aic8800 inputs 000000000000 -> 111111111111",
            ]
        );

        // Dropping a module entirely is a move to `none`, not silence.
        let (head, _) =
            WITH_ITEMS.split_at(WITH_ITEMS.find("[[kmods]]\nname = \"sunplus\"").unwrap());
        let dropped = format!(
            "{head}{}",
            &WITH_ITEMS[WITH_ITEMS.find("[[extra_debs]]").unwrap()..]
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&dropped)),
            ["kmod sunplus v1.2 (222222222222) -> none"]
        );
    }

    /// An application's commit decides a binary the image ships, so moving it is a move
    /// like any other pin's, keyed by the app's name.
    #[test]
    fn moving_an_app_pin_is_a_reported_move() {
        let with_app = format!(
            "\
[[apps]]
name = \"jellyfin\"
source = \"https://example.invalid/jellyfin.git\"
ref = \"v12.1\"
commit = \"{app}\"
revision = 1
inputs_sha256 = \"{inputs}\"

[apps.dotnet.packaging]
source = \"https://example.invalid/jellyfin-packaging.git\"
ref = \"v12.1-1\"
commit = \"{packaging}\"

[apps.dotnet.sdk]
version = \"10.0.401\"

[apps.dotnet.sdk.sha512]
amd64 = \"{sha512}\"

[apps.dotnet.nuget]
manifest = \"x.jellyfin.nuget.lock\"
manifest_sha256 = \"{nuget}\"
",
            app = "4".repeat(40),
            inputs = "0".repeat(64),
            packaging = "6".repeat(40),
            sha512 = "a".repeat(128),
            nuget = "7".repeat(64),
        );
        assert!(pin_changes(&lock(&with_app), &lock(&with_app)).is_empty());
        let bumped = with_app
            .replace("v12.1\"", "v12.2\"")
            .replace(&"4".repeat(40), &"5".repeat(40));
        assert_eq!(
            pin_changes(&lock(&with_app), &lock(&bumped)),
            ["app jellyfin v12.1 (444444444444) -> v12.2 (555555555555)"]
        );
        // Each other input the app's build pins moves on its own axis, so a new SDK
        // or a re-resolved NuGet set is reported even when the app's commit stays put.
        let rebuilt = with_app
            .replace("10.0.401", "10.0.402")
            .replace(&"7".repeat(64), &"8".repeat(64));
        assert_eq!(
            pin_changes(&lock(&with_app), &lock(&rebuilt)),
            [
                "app jellyfin sdk 10.0.401 -> 10.0.402",
                "app jellyfin nuget 777777777777 -> 888888888888",
            ]
        );
    }
}
