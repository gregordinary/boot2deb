//! Typed configuration errors.
//!
//! Every failure of loading or resolving config is one of these variants. The whole
//! "is this build well-formed?" question is therefore decided, with an actionable
//! message, *before* any build work starts.

/// An error from loading a config layer or resolving a build.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A referenced config file does not exist. `kind` is the layer kind
    /// (`"device"`, `"kernel"`, …) for a readable message.
    #[error(
        "{kind} '{name}' not found (looked at {path}){}",
        not_found_hint(kind, similar)
    )]
    NotFound {
        /// Layer kind, e.g. `"device"`.
        kind: &'static str,
        /// The name that was looked up.
        name: String,
        /// The path that was tried.
        path: String,
        /// Names of the same kind close enough to `name` to be the intended one,
        /// best match first, or empty when nothing is near.
        ///
        /// A name is an *open* set — unlike a closed axis such as `--kernel`, whose
        /// error can name every valid value — so the honest answer to a typo is the
        /// handful it might have been, not the whole inventory. Empty is not "no such
        /// names exist"; it is "none of them look like this one", and the message then
        /// falls back to naming the command that lists them.
        similar: Vec<String>,
    },

    /// A flat layer name or manifest filename (from a CLI argument or a config
    /// cross-reference) is not a bare identifier, so it cannot be trusted to join
    /// into a filesystem path. Names follow [`bare_token`](crate::names::bare_token), or
    /// [`bare_file_name`](crate::names::bare_file_name) for a file beside a lock, whose
    /// name can contain a variant's `+`. This stops a `../`
    /// traversal or an absolute path from escaping the config root (both a read *and*,
    /// via `lock_path`, a write target). Recipe references, which nest one level and
    /// so admit a single `/`, are validated separately ([`InvalidRecipeRef`](Self::InvalidRecipeRef)).
    #[error("invalid {kind} name '{name}': must be a bare identifier of [A-Za-z0-9._-] that starts with a letter or digit")]
    InvalidName {
        /// Layer kind, e.g. `"soc"`.
        kind: &'static str,
        /// The offending name.
        name: String,
    },

    /// A device slug is not a valid host name. Tighter than
    /// [`InvalidName`](Self::InvalidName), which the slug also has to satisfy and
    /// automatically does. A board's slug is the host name its image comes up under,
    /// unless the board states another. A slug outside the host-name shape would
    /// therefore make the default `boot2deb new-device` writes one no image could
    /// have.
    #[error(
        "invalid device name '{name}': {why} — the slug is also the image's default \
         hostname, so it must be a valid host name (e.g. 'my-board')"
    )]
    InvalidDeviceName {
        /// The offending slug.
        name: String,
        /// Which part of the host-name shape it fails.
        why: &'static str,
    },

    /// An `extends` chain closes on itself, so there is no base-most layer to start the
    /// merge from. Reported with the whole walk, base-most last, because the offending
    /// edge is rarely in the layer that was asked for.
    #[error("{kind} '{name}' extends itself through {chain}")]
    ExtendsCycle {
        /// The kind of layer (`device`, `kernel`).
        kind: &'static str,
        /// The layer whose resolution was requested.
        name: String,
        /// The walk that closed, joined with `-> `.
        chain: String,
    },

    /// A layer's `extends` is present but not a string, so it identifies no parent.
    /// Caught while walking the chain, before deserialization, which is where the key's
    /// own type would otherwise be checked. The message therefore reports the layer
    /// rather than a merged value's field.
    #[error("{kind} '{name}': extends must be a {kind} name (a string), found {found}")]
    InvalidExtends {
        /// The kind of layer (`device`, `kernel`).
        kind: &'static str,
        /// The layer whose file contains the bad value.
        name: String,
        /// The TOML type that was found instead.
        found: &'static str,
    },

    /// A `distro-package` kernel definition `extends` another. It has nothing to inherit:
    /// the package's name is all of it.
    #[error(
        "kernel '{kernel}': a distro-package kernel cannot use extends, because its package \
         name is its whole definition ({path})"
    )]
    DistroKernelExtends {
        /// The kernel id.
        kernel: String,
        /// Its definition file.
        path: String,
    },

    /// A device layer's value for one of the accumulating array keys (listed at
    /// [`DeviceLayer::extends`](crate::model::DeviceLayer::extends)) is present but is
    /// not an array.
    ///
    /// Caught while walking the `extends` chain rather than at deserialization, so the
    /// message gives the file that contains it. That attribution is the whole point. The
    /// merge is last-wins, so a malformed value in an ancestor that the child overrides
    /// would deserialize cleanly and never be reported.
    #[error("{path}: {field} must be an array, found {found}")]
    InvalidDeviceField {
        /// The device file that contains the bad value.
        path: String,
        /// The key whose value is not an array.
        field: &'static str,
        /// The TOML type that was found instead.
        found: &'static str,
    },

    /// Two recipes of the tree give their artifacts the same names, because the names
    /// flatten the `/` of a recipe reference to `-`. One would publish over the other in a
    /// shared output directory.
    #[error(
        "recipe '{recipe}' and recipe '{other}' both name their artifacts '{stem}' — rename \
         one of them"
    )]
    ArtifactNameCollision {
        /// The recipe being resolved.
        recipe: String,
        /// The other recipe.
        other: String,
        /// The artifact name both produce.
        stem: String,
    },

    /// A recipe reference (a CLI argument or config cross-reference) is not a valid
    /// `<device>/<leaf>` — or bare `<leaf>` — path. Recipes are the one layer that
    /// nests one level under a device folder, so a reference can contain a *single*
    /// interior `/`. Both halves must be bare identifiers (`[A-Za-z0-9._-]`, non-empty,
    /// no leading dot). That bars `..`, a leading/trailing/absolute/doubled slash, and
    /// more than one separator. A reference can therefore never escape `recipes/` when
    /// joined into `recipes/<ref>.toml`, its `.lock`, or its manifest sibling.
    #[error(
        "invalid recipe name '{name}': must be `<device>/<leaf>` or a bare identifier \
         (at most one '/', each part [A-Za-z0-9._-], no '..')"
    )]
    InvalidRecipeRef {
        /// The offending reference.
        name: String,
    },

    /// An overlay ships a copy of a *trust anchor* asset (the Debian archive
    /// keyring) that the shipped root also provides. Overlays are operator-supplied
    /// but not necessarily audited line-by-line, and honoring an overlay's archive
    /// keyring silently changes which `Release` signatures apt accepts — a
    /// trust-anchor swap. Resolution fails closed rather than pick the overlay's
    /// copy. `--unsafe-overlay-keyring` opts into the overlay explicitly.
    #[error(
        "overlay trust-anchor conflict: an overlay ships '{asset}', which shadows the \
         shipped archive keyring — refusing to trust an unaudited keyring. Pass \
         --unsafe-overlay-keyring to use the overlay's copy, or remove it from the overlay."
    )]
    OverlayTrustAnchor {
        /// The repo-relative asset path an overlay tried to shadow.
        asset: String,
    },

    /// A file that a layer uses is on no root of the config search path.
    #[error("{what} not found: {path} (searched the config path)")]
    AssetNotFound {
        /// What the file is, as a message names it.
        what: String,
        /// The path looked for, relative to a config root.
        path: String,
    },

    /// A third-party apt source is signed by a keyring that is not in the config tree.
    #[error(
        "apt source '{apt_source}' requires signing keyring '{keyring}', but it is not \
         vendored — add it under {dir}/ (see {dir}/README.md)",
        dir = crate::assets::KEYRING_DIR
    )]
    AptKeyringNotVendored {
        /// The apt source's name.
        apt_source: String,
        /// The keyring's file name.
        keyring: String,
    },

    /// A signing keyring in the config tree is a link to a file outside the tree.
    #[error(
        "keyring '{keyring}' resolves to {resolved}, outside {dir}/ — a trust anchor must \
         be a file vendored in the config tree, not a link out of it",
        dir = crate::assets::KEYRING_DIR
    )]
    KeyringOutsideTree {
        /// The keyring's file name.
        keyring: String,
        /// The file it resolves to.
        resolved: String,
    },

    /// A config file exists but could not be read (permissions, etc.).
    #[error("failed to read {path}: {source}")]
    Io {
        /// The file that failed to read.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A config file was read but is not valid TOML for its type (bad syntax,
    /// unknown field, wrong value type).
    #[error("failed to parse {path}: {source}")]
    Parse {
        /// The file that failed to parse.
        path: String,
        /// Underlying deserialization error.
        #[source]
        source: toml::de::Error,
    },

    /// A kernel definition has no `flavor`. The flavor selects which *shape* the
    /// definition has: a compiled kernel's source ref and fragments, or a distro
    /// kernel's package name. Without it there is no struct to validate the file
    /// against.
    #[error("kernel '{kernel}' has no `flavor` (expected mainline, vendor, or distro-package) in {path}")]
    MissingKernelFlavor {
        /// The kernel definition id.
        kernel: String,
        /// The file that lacks the key.
        path: String,
    },

    /// A solved package manifest has a line that is not
    /// `name version arch sha256` — see [`manifest::parse`](crate::manifest::parse).
    ///
    /// Attributed to a line rather than to the file as a whole, because a manifest is
    /// a content pin. Dropping the line would silently shrink the package set the file
    /// claims to pin, and a reader could not tell that had happened.
    #[error("{path}:{line}: not a `name version arch sha256` manifest line: {content}")]
    InvalidManifest {
        /// The manifest that failed to parse.
        path: String,
        /// 1-based line number of the offending line.
        line: usize,
        /// The line itself, trimmed.
        content: String,
    },

    /// A generated artifact (e.g. a lock) could not be serialized to TOML.
    #[error("failed to serialize {what}: {source}")]
    Serialize {
        /// What was being serialized.
        what: &'static str,
        /// Underlying serialization error.
        #[source]
        source: toml::ser::Error,
    },

    /// The build selects a value that is not in the list a layer supports. The layer is a
    /// device (its kernels, suites, boot methods, BL31 providers, u-boot series and board
    /// profiles), or a kernel or feature that does not support the board's SoC or
    /// architecture.
    ///
    /// One variant for every such axis, with the axis as data. Built by
    /// `ConfigError::unsupported`.
    #[error("{kind} '{name}' does not support {what} '{value}' (supported: {supported})")]
    Unsupported {
        /// The kind of layer with the list (`device`, `kernel`, `feature`).
        kind: &'static str,
        /// That layer's name.
        name: String,
        /// The axis, as the message shows it (`suite`, `u-boot series`).
        what: &'static str,
        /// The value selected.
        value: String,
        /// Comma-separated list of what the layer supports.
        supported: String,
    },

    /// An override was set on an axis the resolved deliverable does not have. A
    /// `deliverable = "uboot"` recipe resolves no kernel, suite, or rootfs, so a rootfs
    /// axis such as `--suite` or `--feature` has nothing to apply to.
    ///
    /// Reported rather than dropped. An inapplicable *stage* is already a user error
    /// worth reporting rather than a silent skip. An inapplicable *axis* is the same
    /// mistake one level up. Silently discarding it would accept a misspelled feature
    /// name, or an `--image-size` that is a hard error on every other path, and exit 0.
    #[error(
        "{flag} does not apply to a u-boot-only build of '{device}': the deliverable is \
         the bootloader alone, so it resolves no kernel, suite, or rootfs for that axis \
         to change — drop the flag (or the recipe key that sets it), or build an image \
         recipe"
    )]
    OverrideNotApplicable {
        /// The device being resolved.
        device: String,
        /// The offending axis as its flag is written (e.g. `--suite`, `--image-size`),
        /// or as its recipe key is written for an axis that has no flag
        /// (`ssh_authorized_keys`).
        flag: &'static str,
    },

    /// A device lists the values of an axis it supports (`supported_uboot_series`,
    /// `supported_bl31`) but no default, and none was selected.
    #[error(
        "device '{device}' lists supported_{what} but no default_{what} — set one, or \
         select one with the recipe's `{what}` or --{}",
        what.replace('_', "-")
    )]
    MissingDefault {
        /// The device being resolved.
        device: String,
        /// The axis, as its recipe key is written (`uboot_series`, `bl31`).
        what: &'static str,
    },

    /// A selection the board's boot method has no use for. It is a BL31 or a u-boot series
    /// where no u-boot is built, or a board profile where there are none. It is a loader
    /// where the firmware loads the kernel itself. The selection is a recipe key, its flag,
    /// or the device's own default.
    /// Refused rather than ignored, since nothing would act on it.
    #[error("device '{device}' boots via '{boot_method}', {why} — drop `{what} = \"{value}\"`")]
    SelectionNotApplicable {
        /// The device being resolved.
        device: String,
        /// The resolved boot method.
        boot_method: &'static str,
        /// The key of the selection (`bl31`, `default_uboot_series`, `loader`).
        what: &'static str,
        /// The value selected.
        value: String,
        /// What about the boot method leaves it unused, as a clause on the method.
        why: &'static str,
    },

    /// Nothing selects a suite, and neither the device nor `base.toml` has a default.
    #[error(
        "device '{device}' has no default suite — set `default_suite` in base.toml or in \
         devices/{device}.toml, or select a suite in the recipe or with --suite"
    )]
    NoDefaultSuite {
        /// The device being resolved.
        device: String,
    },

    /// The `tfa` BL31 provider is selected but the SoC's `[tfa]` source cannot be
    /// built from: it is absent, or a field fails its shape check.
    #[error("device '{device}' selects BL31 provider 'tfa', but {why}")]
    BadTfaSource {
        /// The device being resolved.
        device: String,
        /// What is missing or malformed.
        why: String,
    },

    /// A lock's tables contradict each other about the boot firmware it pins. A
    /// `rockchip-rkbin` lock has both `[uboot]` and `[blobs]` and pins exactly one BL31:
    /// `[blobs].atf` for the rkbin provider or a `[tfa]` table for TF-A. Any other lock
    /// builds no u-boot and has none of them.
    #[error("lock {path} is inconsistent: {why}")]
    LockShape {
        /// The lock file.
        path: String,
        /// Which tables contradict each other.
        why: String,
    },

    /// The boot method does not list the device's SoC in `supported_socs`. The part
    /// cannot start that way, whatever the device's own `supported_boot_methods` says.
    #[error(
        "device '{device}': boot method '{boot_method}' does not support soc '{soc}' \
         (supported: {supported})"
    )]
    BootMethodSocMismatch {
        /// The device being resolved.
        device: String,
        /// The boot method.
        boot_method: String,
        /// The device's SoC.
        soc: String,
        /// Comma-separated SoCs the boot method supports.
        supported: String,
    },

    /// A required blob field (e.g. `rkbin.tpl`) is empty.
    #[error("device '{device}' is missing a required blob: {what}")]
    MissingBlob {
        /// The device being resolved.
        device: String,
        /// Which blob field is missing.
        what: String,
    },

    /// No layer declares the blob repository a boot method fetches from
    /// (`[rkbin.upstream]`, `[gpu_firmware.upstream]`), or the one declared cannot name a
    /// place to fetch blobs from.
    #[error("device '{device}' has no usable [{table}]: {why}")]
    BadBlobUpstream {
        /// The device being resolved.
        device: String,
        /// The TOML table, such as `rkbin.upstream`.
        table: &'static str,
        /// What is wrong with it.
        why: String,
    },

    /// The device omits a field the *resolved boot method* requires. The
    /// requirement is method-scoped, not universal. A board that boots depthcharge
    /// has no `uboot_defconfig`, because it compiles no u-boot, and one that boots
    /// rkbin has no `[depthcharge]` block. The error therefore gives the method that
    /// wants it, rather than implying every device must contain it.
    #[error("device '{device}' boots via '{boot_method}', which requires `{what}` — add it to devices/{device}.toml")]
    MissingBootField {
        /// The device being resolved.
        device: String,
        /// The boot method that requires the field.
        boot_method: &'static str,
        /// The missing field, as authored in the device layer.
        what: &'static str,
    },

    /// The derived rootfs offset (`kpart_offset + slots × kpart_size`) overflows
    /// [`u64`]. Only reachable from author-supplied sizes near the type's maximum, and
    /// reported rather than wrapped. A wrapped value would place the rootfs partition
    /// inside the kernel slots.
    #[error(
        "depthcharge geometry overflows: kpart offset {offset} + {slots} × {size} does \
         not fit a 64-bit byte offset"
    )]
    KpartGeometryOverflow {
        /// The authored first-slot offset.
        offset: String,
        /// The authored per-slot size (the device's if it states one).
        size: String,
        /// The slot count.
        slots: u8,
    },

    /// The selected loader is not one the boot method lists in its `loaders`.
    #[error(
        "device '{device}' boots by '{boot_method}', which does not support the \
         '{loader}' loader (supported: {supported})"
    )]
    UnsupportedLoader {
        /// The device being resolved.
        device: String,
        /// The resolved boot method.
        boot_method: &'static str,
        /// The selected loader.
        loader: String,
        /// Comma-separated loaders the boot method lists.
        supported: String,
    },

    /// A boot method's `default_loader` is not among its own `loaders`.
    #[error(
        "boot method '{boot_method}' defaults to the '{loader}' loader, which its \
         `loaders` list ({supported}) does not contain"
    )]
    DefaultLoaderNotListed {
        /// The boot method layer at fault.
        boot_method: &'static str,
        /// Its `default_loader`.
        loader: String,
        /// Comma-separated `loaders`.
        supported: String,
    },

    /// The requested image layout has no meaning under the resolved boot method.
    #[error("boot method '{boot_method}' does not support the '{layout}' layout: {why}")]
    UnsupportedLayout {
        /// The resolved boot method.
        boot_method: &'static str,
        /// The requested layout.
        layout: String,
        /// Why the combination cannot be built.
        why: &'static str,
    },

    /// A ChromeOS kernel-partition attribute does not fit its field. `priority` and
    /// `tries` are 4 bits each, so a value above 15 cannot be written — see
    /// [`SlotAttributes`](cros_kpart::SlotAttributes).
    #[error("{field} = {value} does not fit its 4-bit GPT attribute field (0-15)")]
    InvalidKpartAttr {
        /// The offending field (`kpart_priority` or `kpart_tries`).
        field: &'static str,
        /// The authored value.
        value: u8,
    },

    /// `kpart_slots` is outside `1..=MAX_KPART_SLOTS`. Zero slots would leave the
    /// firmware nothing to boot. Above the cap is a typo, not an intent — see
    /// [`MAX_KPART_SLOTS`](crate::model::MAX_KPART_SLOTS).
    #[error(
        "kpart_slots = {value} is out of range (1-{max}); 2 is what gives a kernel \
         upgrade a slot to fall back to"
    )]
    InvalidKpartSlots {
        /// The authored value.
        value: u8,
        /// The cap ([`MAX_KPART_SLOTS`](crate::model::MAX_KPART_SLOTS)).
        max: u8,
    },

    /// A device or a selected feature declares an input that only a *compiled* kernel
    /// consumes, such as a board device tree or a patch series. The resolved kernel is a
    /// distro package that compiles nothing. Nothing would build the
    /// DTB or the driver, so the image would read as configured and boot as broken.
    #[error(
        "{kind} '{name}' declares `{what}`, but kernel '{kernel}' is a distro-package \
         kernel that compiles nothing — the value would never be used"
    )]
    DistroKernelCompilesNothing {
        /// The kind of layer that declares it (`device`, `feature`).
        kind: &'static str,
        /// That layer's name.
        name: String,
        /// The distro-package kernel it was paired with.
        kernel: String,
        /// The compile-only field that would be ignored.
        what: &'static str,
    },

    /// An `--overlay` argument does not name an existing directory. An empty path
    /// would resolve assets against the current directory and a mistyped one would
    /// shadow nothing, so both fail before any layer is read.
    #[error("invalid overlay '{path}': {why}")]
    InvalidOverlay {
        /// The offending overlay path.
        path: String,
        /// What is wrong with it.
        why: &'static str,
    },

    /// A `device_dts` entry is not a contained, relative device-tree source path.
    /// The entries are joined onto every config-root search path. One that is not a
    /// [plain relative path](crate::names::plain_relative) could read a file from outside the config tree, and later copy
    /// it into the kernel tree.
    #[error(
        "device '{device}' has an invalid device_dts entry '{path}': {why} \
         (expected a config-root-relative path to a .dts or .dtsi)"
    )]
    InvalidDeviceDts {
        /// The device being resolved.
        device: String,
        /// The offending entry.
        path: String,
        /// What is wrong with it.
        why: &'static str,
    },

    /// A board lists `device_dts` sources, but none of them compiles the DTB given
    /// by `kernel_dtb`. The boot would look for a DTB the kernel never builds. The
    /// basenames must correspond (`rockchip/board.dtb` ← `.../board.dts`).
    #[error(
        "device '{device}': kernel_dtb '{kernel_dtb}' is not built by any device_dts \
         source ({sources}) — expected a '{expected}' among them"
    )]
    KernelDtbNotInDeviceDts {
        /// The device being resolved.
        device: String,
        /// The DTB the board is configured to boot.
        kernel_dtb: String,
        /// Comma-separated `device_dts` entries.
        sources: String,
        /// The `.dts` basename that would satisfy the check.
        expected: String,
    },

    /// A `kmods/<name>.toml` layer is malformed: a non-package-safe name, or a
    /// `subdir`/`patch_dir`/patch/module path that is absolute or escapes the tree it is
    /// joined onto. The subdir feeds `make M=` and the local patches are read from the
    /// config root. An escaping value would build or read a file from outside the
    /// intended tree.
    #[error("kmod '{kmod}' is invalid (kmods/{kmod}.toml): {why}")]
    InvalidKmod {
        /// The kmod file stem — the offending value itself when the name is what is
        /// wrong.
        kmod: String,
        /// What is wrong with it, the field included.
        why: String,
    },

    /// A device's `device_kmods` lists the same kmod twice. One kmod is one build node,
    /// one deb, and one lock pin. A repeat is a config mistake with no meaning, rather
    /// than a request to build it twice.
    #[error("device '{device}' names kmod '{kmod}' more than once")]
    DuplicateKmod {
        /// The device being resolved.
        device: String,
        /// The repeated kmod name.
        kmod: String,
    },

    /// A patch series' `applies_to_kernel` is not a valid semver requirement.
    #[error("series '{series}' has invalid applies_to_kernel '{value}': {source}")]
    InvalidVersionReq {
        /// The series whose range failed to parse.
        series: String,
        /// The offending `applies_to_kernel` string.
        value: String,
        /// Underlying semver parse error.
        #[source]
        source: semver::Error,
    },

    /// A size / offset string could not be parsed to bytes (bad number, missing
    /// or unknown unit, or overflow) — see [`Size`](crate::size::Size).
    #[error("invalid size '{value}' (expected e.g. '512', '32KiB', '8MiB', '2G')")]
    InvalidSize {
        /// The offending size string.
        value: String,
    },

    /// An `image_size` could not be parsed — see
    /// [`ImageSize`](crate::size::ImageSize).
    ///
    /// Distinct from [`InvalidSize`](Self::InvalidSize) because `image_size` accepts a
    /// form the offsets do not: a size measured from the rootfs. An author who wrote a
    /// bare `fit` needs to be shown the slack forms, and an author who mistyped an offset
    /// must not be.
    #[error(
        "invalid image size '{value}' (expected a size like '4G', or a measured size \
         like 'fit+20%' / 'fit+512M' — a bare 'fit' names no slack, and a fitted \
         filesystem with nothing free boots into a full disk)"
    )]
    InvalidImageSize {
        /// The offending `image_size` string.
        value: String,
    },

    /// A version tag could not be parsed as a semver version, so no series range
    /// can be matched against it. Raised for either axis — a kernel tag or a u-boot
    /// one — hence the axis-neutral wording.
    #[error("'{value}' is not a version a series range can be matched against: {source}")]
    InvalidVersion {
        /// The offending version string.
        value: String,
        /// Underlying semver parse error.
        #[source]
        source: semver::Error,
    },

    /// A patch series is selected and no layer says which repository it comes from. The
    /// lock records the source beside the commit, and a commit id is meaningless outside
    /// the repo it came from. A series without a source cannot be pinned honestly.
    #[error(
        "{what} names patch series [{series}], and no layer says which repository they are \
         in — set `patches_url` in base.toml or in {file} (the lock records it beside the \
         pinned commit, which means nothing without the repo it is in)"
    )]
    MissingPatchesUrl {
        /// What selects the series, as the message shows it (`kernel 'rk3588-mainline'`).
        what: String,
        /// The series, comma-joined.
        series: String,
        /// The layer file the key belongs in.
        file: String,
    },

    /// A NuGet manifest parses but is not a usable, canonical pin set. An entry is
    /// malformed or pinned twice, the list is unsorted, or the runtime is not one .NET
    /// publishes for.
    #[error("NuGet manifest {path}: {why}")]
    NugetManifestInvalid {
        /// The manifest, as the caller refers to it.
        path: String,
        /// What is wrong with it.
        why: String,
    },

    /// The first `update` of a recipe that compiles a kernel, with no kernel ref given. The
    /// config has a kernel's `track` and not a tag, so nothing else says which to pin.
    #[error(
        "no --kernel-ref given and no existing lock for '{recipe}' to inherit it from — pass \
         --kernel-ref <tag> (e.g. v7.2) for the first update"
    )]
    NoKernelRef {
        /// The recipe being updated.
        recipe: String,
    },

    /// A feature declares an app for a target architecture its toolchain cannot
    /// build for. A `dotnet-deb` app publishes a self-contained runtime, and .NET
    /// publishes one only for the architectures [`dotnet_rid`](crate::model::dotnet_rid)
    /// covers.
    #[error(
        "app '{app}' in feature '{feature}' cannot be built for {arch}: .NET publishes \
         no runtime for it"
    )]
    AppArchUnsupported {
        /// The app's name.
        app: String,
        /// The feature declaring it.
        feature: String,
        /// The target's Debian architecture.
        arch: String,
    },

    /// The version a scope is built at falls outside the range a series declares for that
    /// scope. It is the "declared intent" mismatch, caught before any patch is applied.
    #[error("series '{series}' does not target {what} {version} ({key} = '{applies_to}')")]
    OutsideSeriesRange {
        /// The patch series.
        series: String,
        /// What the version is of (`kernel`, `u-boot`, `app version`).
        what: &'static str,
        /// The resolved version that is out of range.
        version: String,
        /// The manifest key that declares the range (`applies_to_kernel`).
        key: &'static str,
        /// The series' declared range, as authored.
        applies_to: String,
    },

    /// A recipe's `[[data_volumes]]` entry has an unusable value, or one another entry has
    /// too. The mount path has to be one `/etc/fstab` reads as itself, outside the system's
    /// own directories. The label is the volume's identity across a reimage, and the match
    /// has to identify a disk.
    #[error("data volume {what} {value:?} {why}")]
    DataVolume {
        /// Which key it is (`mount`, `label`, `match`).
        what: &'static str,
        /// The offending value.
        value: String,
        /// What is wrong with it, as a predicate completing the message.
        why: String,
    },

    /// A recipe declares `[[data_volumes]]` without selecting the `data-volume`
    /// feature, or selects that feature without declaring any volume. The two
    /// halves are useless apart. The feature includes the first-boot hook that acts
    /// on the declarations, and the declarations are inert without it. Pulling the
    /// feature in implicitly would be the provider auto-resolution this config
    /// model does not do.
    #[error(
        "recipe '{recipe}' {problem} — a data volume needs both the 'data-volume' \
         feature (which includes the first-boot hook) and at least one \
         [[data_volumes]] entry (which says what to mount where)"
    )]
    DataVolumeFeatureMismatch {
        /// The recipe with only one of the two halves.
        recipe: String,
        /// Which half is missing, as a phrase completing the message.
        problem: String,
    },

    /// A recipe declares a `[support]` claim while selecting a feature that builds
    /// FFmpeg `--enable-nonfree`. A claim is a statement that a configuration is fit
    /// to publish. This one cannot be published at all, so the two cannot both stand.
    ///
    /// It is a gate on *authored* recipes only. The nonfree flavor is reached as a
    /// feature-variant reference (`<recipe>+<feature>`), which has no claim of its
    /// own and appears in no support matrix. That path is unaffected.
    #[error(
        "recipe '{recipe}' declares a [support] claim but selects '{feature}', which \
         builds FFmpeg with --enable-nonfree — the result may be built and used but \
         not redistributed, so it cannot claim to be fit to publish. \
         Reach the nonfree flavor as '{recipe}+{feature}' instead of authoring a \
         recipe for it, or drop the [support] block"
    )]
    NonfreeSupportClaim {
        /// The recipe containing the claim.
        recipe: String,
        /// The selected feature that makes the build undistributable.
        feature: String,
    },

    /// A selected feature declares `requires_media_accel` but the resolved SoC cannot
    /// build the stack. It provides no `[ffmpeg]` source stanza, or no `[[userspace]]`
    /// tree that builds without being asked for. An optional tree does not count,
    /// because a build that enables none would leave the userspace stage with no
    /// package to publish. The remedy is to add those stanzas at the SoC layer (as
    /// RK3588 does) or drop the feature for this target.
    #[error(
        "feature '{feature}' builds the media-accel stack but soc '{soc}' declares no \
         [ffmpeg] source or no [[userspace]] tree that is not optional — add them at \
         socs/{soc}.toml or drop the feature"
    )]
    FeatureRequiresMediaAccel {
        /// The feature that requires the media-accel source trees.
        feature: String,
        /// The resolved SoC that lacks them.
        soc: String,
    },

    /// Two selected features declare the same thing and do not agree on it. Apt sources and
    /// apps are the same by name, FFmpeg libraries by their `./configure` flag. Identical
    /// declarations are one. Keeping the first of two that differ would build a version
    /// one feature did not ask for, or leave out a package it needs.
    #[error("features '{feature}' and '{other}' declare {what} '{name}' differently")]
    ConflictingDeclaration {
        /// What is declared twice, as the message shows it (`apt source`).
        what: &'static str,
        /// The name both features give it.
        name: String,
        /// The first feature, in selection order.
        feature: String,
        /// The later feature, whose declaration differs.
        other: String,
    },

    /// An `apt_sources` field cannot be rendered into the apt one-line source
    /// (`deb [signed-by=…] <uri> <suite> <components…>`). The line is positional and
    /// space-separated. An empty value, or one containing whitespace or `[`/`]`, would
    /// be parsed as line structure rather than content. A non-http(s) URI would point
    /// the bootstrap solve at an arbitrary transport.
    ///
    /// `name` and `signed_by` have the tighter rule that they be portable
    /// file-name stems (`[A-Za-z0-9._-]`, not `.` or `..`), because each becomes a file
    /// name. `name` is the rootfs's `sources.list.d` entry and keyring, and `signed_by`
    /// is the vendored keyring the repo is verified against. A separator or dot segment
    /// in either would place a file — or read a trust anchor — outside the directory
    /// that contains it.
    #[error("feature '{feature}': apt source '{name}' has an unusable {field}: {value:?}")]
    AptSourceBadField {
        /// The feature contributing the source.
        feature: String,
        /// The apt source's `name`.
        name: String,
        /// Which field is unusable (`name`, `uri`, `suite`, `components`, or
        /// `signed_by`).
        field: &'static str,
        /// The offending value.
        value: String,
    },

    /// The same feature was selected more than once. Features apply their overlay
    /// and packages, so a duplicate would apply an overlay twice — rejected rather
    /// than silently deduplicated.
    ///
    /// Also raised when building a [`BuildPoint`](crate::buildpoint::BuildPoint),
    /// which rejects it earlier still. Folding a repeat there would make the
    /// reference disagree with what was asked for. The reference is what identifies the
    /// lock, the solved manifest, and the build directory.
    #[error("feature '{feature}' selected more than once")]
    DuplicateFeature {
        /// The repeated feature name.
        feature: String,
    },

    /// A feature is selected that a hardware layer already gives every image for the
    /// board. Refused so that one build has one
    /// [reference](crate::buildpoint::BuildPoint::reference), and so one lock.
    #[error(
        "feature '{feature}' is already in every image for this board, because {layer} \
         lists it — remove it from {selector}"
    )]
    HardwareFeature {
        /// The repeated feature name.
        feature: String,
        /// The layer that lists it, such as `soc 'rk3576'`.
        layer: String,
        /// What lists it again.
        selector: String,
    },

    /// Two selected features declare a mutual conflict, so they cannot be
    /// combined in one build.
    #[error("features '{feature}' and '{conflicts_with}' cannot be combined")]
    ConflictingFeatures {
        /// One feature in the conflicting pair.
        feature: String,
        /// The other feature it conflicts with.
        conflicts_with: String,
    },

    /// A selected feature requires a capability no other selected feature provides.
    /// That is an incomplete composition, caught at resolve because the image it would
    /// build is bootable but broken (`jellyfin` with no FFmpeg provider installs a
    /// server that exits at startup).
    ///
    /// The message lists the providers the config tree contains, because the fix is
    /// always to add one. The user cannot be expected to know which features declare
    /// the capability.
    #[error("feature '{feature}' requires capability '{capability}', which no selected feature provides{}", providers_hint(.providers))]
    MissingCapability {
        /// The feature whose requirement is unmet.
        feature: String,
        /// The capability name it asked for.
        capability: String,
        /// Every feature in the config tree providing that capability, sorted. Empty
        /// if the tree has none, which means the requirement is misspelled or the
        /// provider was never authored.
        providers: Vec<String>,
    },

    /// A configured value cannot be passed to the file, line, or command line it has
    /// to reach. Resolution refuses it rather than emitting an image built around it.
    ///
    /// **One variant for every such axis**, because they are one failure: a value the
    /// config authored is not a value its destination can hold. Among them are the
    /// locale, the hostname, the suite, the kernel cmdline, a DTB path and a userspace
    /// tree's name.
    ///
    /// The message says which axis and why. Its `what` field contains the axis as data,
    /// so a test can assert `what == "hostname"`.
    ///
    /// The value is rendered with `{:?}`, not quoted by hand. Several of these are
    /// rejected *for* containing a newline or a quote. Printing one raw would put the
    /// thing being rejected into the operator's terminal unescaped.
    ///
    /// Axes with more to say keep their own variant — [`InvalidKmod`](Self::InvalidKmod)
    /// reports the file, [`InvalidDeviceDts`](Self::InvalidDeviceDts) the device,
    /// [`AptSourceBadField`](Self::AptSourceBadField) the feature and the source. What
    /// is collapsed here is what contained nothing the message did not already say.
    #[error("invalid {what} {value:?}: {why}")]
    InvalidField {
        /// The axis, as the message shows it: a config key (`kernel_dtb`) or a plain
        /// name for the value (`NTP server`, `keymap layout`).
        what: &'static str,
        /// The offending value.
        value: String,
        /// Why its destination cannot hold it.
        why: &'static str,
    },

    /// A device's `supported_suites` mixes the `*` wildcard with specific codenames.
    /// The wildcard already allows everything, so the other entries can only be a
    /// narrowing the list does not perform. They are two incompatible claims in one
    /// field.
    #[error(
        "device '{device}' lists supported_suites = [{supported}]: the '*' wildcard \
         admits every codename, so naming others alongside it states two different \
         claims — use either ['*'] or the explicit list"
    )]
    SuiteWildcardMixed {
        /// The device whose list is contradictory.
        device: String,
        /// Comma-separated entries as authored.
        supported: String,
    },

    /// A device declares an empty `supported_suites`, which allows nothing. Every
    /// suite, including its own `default_suite`, would be rejected, so no image
    /// could ever be built for it.
    #[error(
        "device '{device}' declares an empty supported_suites, so no suite resolves — \
         list the codenames this board is built for, or ['*'] for any"
    )]
    NoSupportedSuites {
        /// The device with the empty list.
        device: String,
    },

    /// A conditional package entry states no usable condition: it sets neither `suites`
    /// nor `distros`, sets both, or sets one to an empty list. Config that can never
    /// take effect is a mistake rather than a no-op. Two conditions on one entry leave a
    /// reader to guess how they combine.
    #[error(
        "package '{package}' in {layer} {problem}; give the entry exactly one non-empty \
         `suites` or `distros` list, or write the bare name to install it everywhere"
    )]
    PackageCondition {
        /// The package the entry is for.
        package: String,
        /// The layer or feature the entry was read from, for a message that points at
        /// the file to edit.
        layer: String,
        /// What is wrong with the condition, as a phrase completing the message.
        problem: &'static str,
    },

    /// A conditional package entry's `distros` list matches no distro layer in the config
    /// tree. The entry would never apply, and the package would go missing from every
    /// image with nothing said.
    #[error(
        "package '{package}' in {layer} names distro '{distro}', which no distros/ layer \
         defines (defined: {known})"
    )]
    UnknownPackageDistro {
        /// The package the entry is for.
        package: String,
        /// The layer or feature the entry was read from.
        layer: String,
        /// The distro name that matched no layer.
        distro: String,
        /// Comma-separated distro layers the tree does define.
        known: String,
    },

    /// A distro layer contains a value a bootstrap or an apt sources file could not
    /// hold. Caught when the layer is resolved, before any archive is contacted.
    #[error("distro '{distro}': {field} '{value}' {why}")]
    DistroField {
        /// The distro layer's stem.
        distro: String,
        /// The key containing the bad value.
        field: &'static str,
        /// The value as written.
        value: String,
        /// Why it is refused, as a phrase completing the message.
        why: &'static str,
    },

    /// No distro layer lists the suite for the board's architecture, so nothing says
    /// which archive serves it. The fix is a line in the right `distros/<name>.toml`,
    /// written by someone who checked that archive.
    #[error("suite '{suite}' is served for {arch} by no distro layer ({served})")]
    UnknownSuite {
        /// The requested suite.
        suite: String,
        /// The board's architecture.
        arch: &'static str,
        /// Each distro layer, its architectures and the suites it serves, for the
        /// message.
        served: String,
    },

    /// More than one distro layer lists the suite for the board's architecture. The
    /// archive it resolves against would then depend on which file was read first.
    #[error("suite '{suite}' is listed for {arch} by more than one distro layer: {distros}")]
    AmbiguousSuite {
        /// The requested suite.
        suite: String,
        /// The board's architecture.
        arch: &'static str,
        /// Comma-separated layers that list it.
        distros: String,
    },

    /// A distro layer's `host_distro` cannot provision the build's host roots.
    #[error("distro '{distro}' names host distro '{host}', which {why} ('{suite}')")]
    BadHostDistro {
        /// The distro layer naming it.
        distro: String,
        /// The host distro it asks for.
        host: String,
        /// The suite being built.
        suite: String,
        /// Why it is refused, as a phrase completing the message.
        why: &'static str,
    },

    /// A Linux-libre kernel on a distribution whose layer has no free component set.
    /// The image's archive would offer the nonfree firmware that kernel has no loader
    /// for. Containing none of it is the one thing a libre image promises.
    #[error(
        "kernel '{kernel}' is Linux-libre, and distro '{distro}' names no \
         free_components to provision a libre image from"
    )]
    LibreWithoutFreeComponents {
        /// The libre kernel definition.
        kernel: String,
        /// The distro layer the suite resolved to.
        distro: String,
    },

    /// An initramfs generator the board's boot method has no configuration for. The
    /// image would boot an initrd built without the boot method's own settings.
    #[error(
        "device '{device}' boots by {boot_method}, which has initramfs \
         configuration for initramfs-tools only, not {generator}"
    )]
    InitramfsGeneratorUnsupported {
        /// The device being resolved.
        device: String,
        /// Its boot method.
        boot_method: String,
        /// The generator the build resolved.
        generator: String,
    },

    /// An `extra_debs` entry the build could not use. It has no locator or two, a `path`
    /// that leaves the config root, no destination, or a sha256 that is not one. The
    /// sha256 is the content pin the fetched bytes are verified against. A `path` is
    /// resolved within a config root, which an overlay can be.
    #[error("extra_deb '{entry}' {why}")]
    InvalidExtraDeb {
        /// The entry, by its locator, or by its sha256 where it has none.
        entry: String,
        /// What is wrong with it, as a predicate completing the message.
        why: String,
    },

    /// A patch handed to `patch import` had no content to normalize.
    #[error("patch is empty")]
    PatchEmpty,

    /// A patch handed to `patch import` contained no diff payload — a
    /// metadata-only mail or prose, which would be written as an empty patch.
    #[error("patch has no diff (no `diff --git`/`--- a/…` payload found)")]
    PatchNoDiff,

    /// A patch handed to `patch import` has no subject and none could be derived.
    /// That is a bare diff whose changed file could not be identified, or an mbox
    /// missing its `Subject:` header. Pass `--subject`.
    #[error("patch has no subject and none could be derived (pass --subject)")]
    PatchMissingSubject,

    /// `patch import` could not choose a filename prefix for the requested position.
    /// Consecutive integer neighbors auto-degrade to a lettered sub-prefix
    /// ([`derive_prefix`](crate::series::derive_prefix)). This remains only for the
    /// one case with no room below it, prepending before a `000`-prefixed first
    /// entry. Pass an explicit destination label with `--as`.
    #[error(
        "cannot place a patch before prefix {after:03} (nothing sorts below it); \
         pass an explicit label with --as (e.g. --as media-accel/kernel/000a-<slug>.patch)"
    )]
    PatchPrefixNoGap {
        /// The prefix of the first entry, which the new patch would precede (`0`,
        /// since a higher first entry leaves integer room and does not reach here).
        after: u32,
    },

    /// An `ssh_authorized_keys` entry is not a usable `authorized_keys` line. Rejected
    /// at resolution because `sshd` reports a line it cannot parse only in its own log,
    /// and the board need not have a console. The alternative to this error is an
    /// image whose key silently does not work.
    ///
    /// The entry is quoted back truncated: a key blob is ~70 to ~700 characters, and a
    /// message that reprints one buries its own explanation.
    #[error(
        "invalid ssh_authorized_keys entry {index} ('{}'): {why}",
        crate::error::elide(value, 40)
    )]
    InvalidAuthorizedKey {
        /// Position in the authored list, 1-based — the entry's only name.
        index: usize,
        /// The offending entry.
        value: String,
        /// Why it cannot be used.
        why: &'static str,
    },

    /// A `first_boot_password_length` outside the accepted range. A short generated
    /// password is the one setting whose weakness is invisible on the finished image.
    /// Nothing about a booted board reveals how much entropy its first credential had.
    #[error(
        "first_boot_password_length {value} is outside {min}..={max} — \
         {min} is the minimum at which guessing the login over the network stays \
         infeasible, and the default {default} keeps that margin even if the image \
         itself (and so the password hash in it) is shared"
    )]
    InvalidPasswordLength {
        /// The offending length.
        value: u32,
        /// Smallest accepted length.
        min: u32,
        /// Largest accepted length.
        max: u32,
        /// The length a config root that says nothing gets.
        default: u32,
    },

    /// `first_boot_password = "supplied"` with no `first_boot_password_hash` in any
    /// layer. Refused rather than falling back to a generated password, which would
    /// leave the operator expecting a password the image does not have.
    #[error(
        "first_boot_password is \"supplied\", and no layer sets first_boot_password_hash \
         — add the hash beside it (`mkpasswd -m yescrypt` or `openssl passwd -6` makes \
         one), or set first_boot_password = \"generated\""
    )]
    MissingPasswordHash,

    /// A `first_boot_password_hash` that is not an accepted crypt hash.
    ///
    /// The value is never quoted. It can be a mistyped hash or a plaintext password
    /// pasted into the wrong key. An error that quoted either puts it in a build log.
    #[error(
        "first_boot_password_hash is not usable: {why}. boot2deb accepts yescrypt ($y$) \
         and sha512crypt ($6$); `mkpasswd -m yescrypt` (package whois) or \
         `openssl passwd -6` makes one"
    )]
    InvalidPasswordHash {
        /// The rule the value breaks.
        why: crate::crypthash::CryptHashError,
    },

    /// A first-boot password length given for a point whose password is supplied. No
    /// password is drawn there, so the length would change nothing, and a setting that
    /// changes nothing misleads whoever reads it.
    #[error(
        "first_boot_password_length (or --password-length) is set, and this point's \
         first_boot_password is \"supplied\" — a supplied password has no generated \
         length; drop the length or set first_boot_password = \"generated\""
    )]
    PasswordLengthNotApplicable,
}

impl ConfigError {
    /// The [`Unsupported`](Self::Unsupported) for `value`, which the `kind` layer `name`
    /// does not list among the `supported` values of its `what` axis.
    pub(crate) fn unsupported<T: std::fmt::Display>(
        (kind, name): (&'static str, &str),
        (what, value): (&'static str, &dyn std::fmt::Display),
        supported: &[T],
    ) -> ConfigError {
        ConfigError::Unsupported {
            kind,
            name: name.to_string(),
            what,
            value: value.to_string(),
            supported: join(supported),
        }
    }
}

/// `items`, comma-separated, as a message lists them.
pub(crate) fn join<T: std::fmt::Display>(items: &[T]) -> String {
    let items: Vec<String> = items.iter().map(T::to_string).collect();
    items.join(", ")
}

/// `value` truncated to `max` characters with a trailing `…`, for an error message that
/// must name a long authored value without being swamped by it. Character-, not
/// byte-indexed, so a multi-byte comment cannot split a `char`.
///
/// Control characters are escaped, because one of the values this quotes back is
/// rejected *for* containing a newline — and a diagnostic that printed it raw would
/// break its own explanation across two lines.
fn elide(value: &str, max: usize) -> String {
    let mut out = String::with_capacity(max);
    for c in value.chars().take(max) {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    if value.chars().count() > max {
        out.push('…');
    }
    out
}

/// The trailing hint on a [`ConfigError::NotFound`]: the near-miss names, or the
/// command that lists what does exist.
///
/// The two halves answer different questions. Near misses answer "did I typo this?",
/// which is the common case for a name a user typed. When nothing is near, the useful
/// answer is where to look — and that only exists for the kinds the CLI can enumerate,
/// so the rest get no hint rather than a pointer to a command that does not exist.
fn not_found_hint(kind: &str, similar: &[String]) -> String {
    if !similar.is_empty() {
        let names: Vec<String> = similar.iter().map(|n| format!("'{n}'")).collect();
        return format!(" — did you mean {}?", names.join(" or "));
    }
    match kind {
        "device" => " — `boot2deb list-devices` shows what is available".into(),
        "recipe" | "lock" => " — `boot2deb list-recipes` shows what is available".into(),
        "kernel" => " — `boot2deb list-kernels` shows what is available".into(),
        "feature" => " — `boot2deb list-features` shows what is available".into(),
        "kmod" => " — `boot2deb list-kmods` shows what is available".into(),
        _ => String::new(),
    }
}

/// The trailing hint on [`ConfigError::MissingCapability`], naming the features that
/// would satisfy the requirement.
///
/// An empty `providers` is a different failure from a forgotten one — the capability
/// is misspelled, or no provider has been authored — so it points at the listing
/// rather than suggesting an addition that does not exist.
fn providers_hint(providers: &[String]) -> String {
    if providers.is_empty() {
        return " — no feature in this config tree provides it; \
                `boot2deb list-features` shows what is available"
            .into();
    }
    let names: Vec<String> = providers.iter().map(|n| format!("'{n}'")).collect();
    format!(" — add one of {}", names.join(", "))
}

/// Names from `candidates` close enough to `name` to be worth suggesting, best first.
///
/// Two rules, both cheap and both aimed at the mistakes people actually make:
/// a candidate that *contains* `name` (or vice versa) is a truncation or an extra
/// qualifier, and a candidate within a small edit distance is a typo. The distance
/// budget scales with length — one edit in a short name is a different word, three in
/// a long one is still recognisably the same one.
///
/// At most three, because a list long enough to scan is not a suggestion.
pub(crate) fn similar_names(name: &str, candidates: &[String]) -> Vec<String> {
    let budget = match name.chars().count() {
        0..=4 => 1,
        5..=9 => 2,
        _ => 3,
    };
    let mut scored: Vec<(usize, &String)> = candidates
        .iter()
        .filter(|c| c.as_str() != name)
        .filter_map(|c| {
            // A containment match ranks ahead of any edit-distance one: `turing-rk1`
            // against `turing-rk1/forky` is not a typo, it is an under-specified name.
            if c.contains(name) || name.contains(c.as_str()) {
                return Some((0, c));
            }
            let d = edit_distance(name, c);
            (d <= budget).then_some((d, c))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    scored.into_iter().take(3).map(|(_, c)| c.clone()).collect()
}

/// Levenshtein distance between `a` and `b`, over characters.
///
/// The two-row form: only the previous row is needed, so the cost is O(len(a)) memory
/// for candidate lists that are at most a few dozen names.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=a.len()).collect();
    let mut cur = vec![0usize; a.len() + 1];
    for (j, bc) in b.iter().enumerate() {
        cur[0] = j + 1;
        for (i, ac) in a.iter().enumerate() {
            let cost = usize::from(ac != bc);
            cur[i + 1] = (prev[i + 1] + 1).min(cur[i] + 1).min(prev[i] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[a.len()]
}

impl ConfigError {
    /// A path that exists and could not be read. `path` is what the message reports.
    pub fn io(path: impl std::fmt::Display, source: std::io::Error) -> Self {
        ConfigError::Io {
            path: path.to_string(),
            source,
        }
    }

    /// A document that is not valid TOML for its type. `path` is what the message reports.
    pub fn parse(path: impl std::fmt::Display, source: toml::de::Error) -> Self {
        ConfigError::Parse {
            path: path.to_string(),
            source,
        }
    }
}

/// Parse a TOML document. `path` is the file to report in the error, and is not read from.
///
/// # Errors
///
/// [`ConfigError::Parse`] when the text is not a `T`.
pub fn parse_toml<T: serde::de::DeserializeOwned>(
    text: &str,
    path: impl std::fmt::Display,
) -> Result<T, ConfigError> {
    toml::from_str(text).map_err(|source| ConfigError::parse(path, source))
}

/// Render a generated document: `banner`, then `value` as a TOML body. `what` is the kind
/// of document, for the error.
///
/// # Errors
///
/// [`ConfigError::Serialize`] when the value cannot be written as TOML.
pub fn render_toml<T: serde::Serialize>(
    what: &'static str,
    value: &T,
    banner: &str,
) -> Result<String, ConfigError> {
    let body = toml::to_string(value).map_err(|source| ConfigError::Serialize { what, source })?;
    Ok(format!("{banner}{body}"))
}

impl From<cros_kpart::AttributeError> for ConfigError {
    /// Names the config key the value was authored in.
    fn from(e: cros_kpart::AttributeError) -> Self {
        use cros_kpart::AttributeError;
        let (field, value) = match e {
            AttributeError::Priority(value) => ("kpart_priority", value),
            AttributeError::Tries(value) => ("kpart_tries", value),
        };
        ConfigError::InvalidKpartAttr { field, value }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A generated document is its banner and its body, and reads back; a document of the
    /// wrong shape is reported under the path it came from.
    #[test]
    fn a_document_renders_under_its_banner_and_parses_back() {
        let value = std::collections::BTreeMap::from([("a".to_string(), 1)]);
        let text = render_toml("sample", &value, "# banner\n").unwrap();
        assert_eq!(text, "# banner\na = 1\n");
        let back: std::collections::BTreeMap<String, i32> = parse_toml(&text, "x.toml").unwrap();
        assert_eq!(back, value);
        let err = parse_toml::<std::collections::BTreeMap<String, i32>>("a = 'b'", "x.toml");
        assert!(err.unwrap_err().to_string().contains("x.toml"));
    }

    #[test]
    fn a_typo_suggests_the_name_it_is_one_edit_from() {
        let names: Vec<String> = ["turing-rk1", "h96-max-m9", "asus-c201"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(similar_names("turing-rk", &names), vec!["turing-rk1"]);
        assert_eq!(similar_names("asus-c202", &names), vec!["asus-c201"]);
        // Nothing near: no suggestion rather than the least-bad of a bad set.
        assert!(similar_names("nope", &names).is_empty());
        // An exact match is not a suggestion — it would not be an error.
        assert!(similar_names("turing-rk1", &names).is_empty());
    }

    #[test]
    fn an_under_specified_name_suggests_what_extends_it() {
        let recipes: Vec<String> = ["turing-rk1/forky", "turing-rk1/trixie", "asus-c201/forky"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let hits = similar_names("turing-rk1", &recipes);
        assert!(hits.contains(&"turing-rk1/forky".to_string()), "{hits:?}");
        assert!(hits.contains(&"turing-rk1/trixie".to_string()), "{hits:?}");
        assert!(!hits.contains(&"asus-c201/forky".to_string()), "{hits:?}");
    }

    #[test]
    fn the_hint_falls_back_to_the_command_that_lists_the_kind() {
        assert!(not_found_hint("device", &[]).contains("list-devices"));
        assert!(not_found_hint("recipe", &[]).contains("list-recipes"));
        // A kind with no listing command gets no pointer rather than a wrong one.
        assert_eq!(not_found_hint("series", &[]), "");
        // Near misses win over the fallback: they are the more specific answer.
        let hint = not_found_hint("device", &["turing-rk1".to_string()]);
        assert_eq!(hint, " — did you mean 'turing-rk1'?");
    }

    /// A slot attribute out of range is reported under the key an author wrote it in.
    #[test]
    fn a_slot_attribute_out_of_range_names_its_config_key() {
        for (priority, tries, key) in [(16, 5, "kpart_priority"), (10, 16, "kpart_tries")] {
            let e = ConfigError::from(
                cros_kpart::SlotAttributes::new(priority, tries, true).unwrap_err(),
            );
            assert_eq!(
                e.to_string(),
                format!("{key} = 16 does not fit its 4-bit GPT attribute field (0-15)")
            );
        }
    }
}
