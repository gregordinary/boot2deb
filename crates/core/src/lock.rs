//! Lock format — the *resolved exact pins* for a recipe. Populated from
//! upstream by `boot2deb update`. `build` reads only the lock and never resolves
//! "latest".

use crate::model::ExtraDeb;
use crate::pins::{BlobPin, BlobRole, PinKind, SourcePin};
use serde::{Deserialize, Serialize};

/// Deserialize a lock commit id, enforcing the full-40-hex-sha shape at the parse
/// boundary. `build` feeds these values straight into option-sensitive `git`
/// argv positions — the detached checkout and `fetch <commit>` — where a leading `-`
/// or other malformed value could be reinterpreted; pinning the shape at the lock
/// boundary means a hand-edited or corrupt lock cannot smuggle one that far. The
/// value is lowercased to git's canonical output form so a later `HEAD == commit`
/// byte comparison works regardless of the case a hand-editor typed.
fn de_commit<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    if crate::sources::is_full_sha(&s) {
        Ok(s.to_ascii_lowercase())
    } else {
        Err(serde::de::Error::custom(format!(
            "commit '{s}' is not a full 40-character hex sha"
        )))
    }
}

/// Shape-check one `"<filename>@sha256:<hex64>"` blob pin: a file name that is a
/// [`bare_token`](crate::names::bare_token), the rule resolution applies to the name in
/// config, and a 64-char lowercase-hex digest — the exact form `update`'s pin generator emits.
/// Returns the failure reason for a deserializer to wrap.
fn check_blob_pin(pin: &str) -> Result<(), String> {
    let Some((file, hex)) = split_blob_pin(pin) else {
        return Err("is not '<file>@sha256:<hex>'".into());
    };
    crate::names::bare_token(file).map_err(|why| format!("names a file that {why}"))?;
    if !crate::sources::is_sha256_hex(hex) {
        return Err("digest is not 64 lowercase hex characters".into());
    }
    Ok(())
}

/// [`de_opt_blob_pin`] for a non-empty list of pins naming distinct files (the GPU
/// firmware).
fn de_blob_pins<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let pins = Vec::<String>::deserialize(d)?;
    if pins.is_empty() {
        return Err(serde::de::Error::custom("pins no file"));
    }
    for (i, pin) in pins.iter().enumerate() {
        check_blob_pin(pin)
            .map_err(|why| serde::de::Error::custom(format!("blob pin '{pin}' {why}")))?;
        let file = blob_pin_file(pin);
        if pins[..i].iter().any(|p| blob_pin_file(p) == file) {
            return Err(serde::de::Error::custom(format!(
                "blob pin '{pin}' names a file already pinned"
            )));
        }
    }
    Ok(pins)
}

/// The file name and the digest of a `"<filename>@sha256:<hex64>"` blob pin, or `None` for
/// a string that is missing either.
///
/// The one place a pin is taken apart. A file name can contain an `@` of its own, so the
/// split is at the last `@sha256:`.
pub fn split_blob_pin(pin: &str) -> Option<(&str, &str)> {
    pin.rsplit_once("@sha256:")
        .filter(|(file, hex)| !file.is_empty() && !hex.is_empty())
}

/// The file name of a blob pin ([`split_blob_pin`]), or the whole string where it is not
/// one.
pub fn blob_pin_file(pin: &str) -> &str {
    split_blob_pin(pin).map_or(pin, |(file, _)| file)
}

/// Deserialize an optional blob pin (the rkbin BL31, the DDR TPL, the BL32), enforcing the
/// `"<filename>@sha256:<hex64>"` shape at the parse boundary (the [`de_commit`]
/// discipline): the filename is later joined into blob-dir paths and the digest compared as
/// bytes, so a hand-edited or corrupt lock must fail here, attributably, not downstream.
fn de_opt_blob_pin<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(d)? {
        Some(s) => {
            check_blob_pin(&s)
                .map_err(|why| serde::de::Error::custom(format!("blob pin '{s}' {why}")))?;
            Ok(Some(s))
        }
        None => Ok(None),
    }
}

/// Deserialize the manifest filename as a
/// [`bare_file_name`](crate::names::bare_file_name): it is joined into `recipes/<manifest>` paths, so separators or dot-dirs must fail at the
/// parse boundary rather than address a file outside `recipes/`.
fn de_bare_filename<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    match crate::names::bare_file_name(&s) {
        Ok(()) => Ok(s),
        Err(why) => Err(serde::de::Error::custom(format!(
            "manifest '{s}' is not a bare filename: it {why}"
        ))),
    }
}

/// Deserialize a list of series names, which is not empty: a source with no series has no
/// [`AppliedSeries`].
fn de_series<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let series = Vec::<String>::deserialize(d)?;
    if series.is_empty() {
        return Err(serde::de::Error::custom("lists no patch series"));
    }
    Ok(series)
}

/// Deserialize a required digest as 64 lowercase hex.
fn de_sha256<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    if crate::sources::is_sha256_hex(&s) {
        Ok(s)
    } else {
        Err(serde::de::Error::custom(format!(
            "sha256 '{s}' is not 64 lowercase hex characters"
        )))
    }
}

/// Deserialize the optional manifest digest as 64 lowercase hex.
fn de_opt_sha256<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(d)? {
        Some(s) if crate::sources::is_sha256_hex(&s) => Ok(Some(s)),
        Some(s) => Err(serde::de::Error::custom(format!(
            "sha256 '{s}' is not 64 lowercase hex characters"
        ))),
        None => Ok(None),
    }
}

/// Header prepended to a serialized lock, marking it generated.
const LOCK_BANNER: &str = "\
# Generated by `boot2deb update`; do not hand-edit.
# Exact resolved pins for the recipe. `boot2deb build` reads only this;
# re-run `boot2deb update` to re-resolve within the recipe's constraints.
";

/// The resolved exact pins for a recipe. `boot2deb build` reads only this.
/// `boot2deb update` is the sole writer, re-resolving upstream within the
/// recipe's constraints. Keeping old locks is what keeps old builds reproducible.
///
/// The default is a lock that pins nothing, which a caller fills with the tables it has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    /// Exact kernel pin. Present iff the build **compiles** a kernel. A
    /// distro-package kernel is installed from the mirror like any other package. Its
    /// exact version and hash live in the solved package manifest
    /// ([`RootfsPin::manifest_sha256`]), and there is no commit to pin here. The committed
    /// lock then omits the `[kernel]` table entirely, rather than recording a source
    /// dependency the build does not have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelPin>,
    /// The `patches` repository, the one ref and commit every series of the lock is read
    /// at. Present iff something the build compiles applies a series
    /// ([`check_shape`](Self::check_shape)). A build that applies none never reads the
    /// repository.
    ///
    /// The commit says where to fetch the patches from, and is no package's identity. What
    /// each package was patched with is its own [`AppliedSeries`]. A commit that changes
    /// only patches this build does not apply therefore changes nothing it builds.
    ///
    /// `update` takes the commit from a local checkout's HEAD rather than resolving it
    /// against a remote. It is thus the pin most likely to name a commit that exists
    /// nowhere else, which the durability checks look for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<GitPin>,
    /// Exact u-boot pin. Present iff the build's boot method **compiles u-boot**
    /// (`rockchip-rkbin`). A depthcharge board's firmware is its own, coreboot in an
    /// SPI chip. Nothing bootloader-shaped is fetched or built, and the committed
    /// lock omits the `[uboot]` table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uboot: Option<UbootPin>,
    /// Exact Trusted Firmware-A pin. Present iff the build compiles u-boot **and** its
    /// BL31 provider is `tfa`. The rkbin provider's BL31 is a blob, pinned in
    /// [`BlobsPin::atf`] instead, and a lock pins exactly one of the two
    /// ([`check_shape`](Self::check_shape)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tfa: Option<GitPin>,
    /// Exact media-accel userspace source pins, one `[[userspace]]` entry per tree the
    /// build compiles, in the SoC's declared order. Non-empty iff the recipe builds the
    /// HW transcode stack (a `requires_media_accel` feature is selected). The committed
    /// lock omits the array entirely for a base build, which resolves and builds no
    /// userspace or ffmpeg node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub userspace: Vec<PackagePin>,
    /// Exact ffmpeg source pins (V4L2 base + Rockchip rkmpp/rkrga). Present in
    /// lockstep with [`userspace`](Self::userspace) — the media-accel stack pins
    /// as a unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<FfmpegPins>,
    /// Exact out-of-tree kernel-module source pins — one per device `device_kmods`
    /// entry, in declared order. Present iff the resolved board declares any. The
    /// committed lock omits the `[[kmods]]` array entirely when empty, like
    /// [`extra_debs`](Self::extra_debs). Each is a git pin the `kmod` build node fetches,
    /// patches, and builds against the kernel tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kmods: Vec<PackagePin>,
    /// Exact application source pins — one per resolved
    /// [`App`](crate::model::App), in the order the selected features declare them.
    /// Present iff a selected feature declares one. The committed lock omits the
    /// `[[apps]]` array entirely when empty, like [`kmods`](Self::kmods).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<AppPin>,
    /// Rootfs suite + content-pinned package manifest. Present iff the build
    /// produces an image. A u-boot-only build resolves no rootfs, so the committed
    /// lock omits the `[rootfs]` table (as it already omits `[kernel]` for a build
    /// that compiles no kernel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<RootfsPin>,
    /// The rkbin commit and blob hashes. Present iff the build's boot method consumes
    /// rkbin blobs (`rockchip-rkbin`, whose u-boot build takes the DDR TPL, the rkbin
    /// BL31 and the BL32 as make inputs, each where the build point uses it). Omitted
    /// from the committed lock otherwise, and for a board whose TPL and BL31 are both
    /// built from source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blobs: Option<BlobsPin>,
    /// The GPU firmware commit and file hashes. Present iff the build's boot method is
    /// `rpi-firmware`, whose image node places the files on the boot volume. Omitted
    /// from the committed lock otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_firmware: Option<GpuFirmwarePin>,
    /// Pre-built `.deb`s pulled from outside the Debian mirror,
    /// content-pinned by sha256 — the resolved [`ExtraDeb`] set recorded verbatim
    /// (the sha256 is already exact, so there is nothing to resolve). `update`
    /// fetches + verifies + stores each. `build` materializes from the store into
    /// the local apt repo. Empty (and omitted from the committed file) when no layer
    /// or feature adds one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_debs: Vec<ExtraDeb>,
    /// The moment at which the distribution's snapshot archive has every package a build
    /// used, once `build --save-snapshot` has captured one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotPin>,
}

impl Lock {
    /// Serialize to the canonical committed form: the generated-file banner
    /// followed by the TOML body. This is the exact text `boot2deb update`
    /// writes to `recipes/<name>.lock`.
    pub fn to_toml_string(&self) -> Result<String, crate::ConfigError> {
        crate::error::render_toml("lock", self, LOCK_BANNER)
    }

    /// Parse a lock from text — the form for a lock given by *path* rather than by
    /// recipe. That is how a comparison reads an older one out of a checkout or an
    /// artifact directory. [`ConfigRoot::lock`](crate::ConfigRoot::lock) is the form
    /// for a lock given by recipe, and is the one a build uses.
    ///
    /// The banner is a TOML comment, so the canonical committed text parses as-is.
    /// Every field's parse-boundary check still applies: a hand-edited commit or blob
    /// pin fails here rather than downstream.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Parse`](crate::ConfigError::Parse) when the text is not a lock.
    /// `path` identifies the file in that error and is not read from.
    pub fn from_toml_str(text: &str, path: &str) -> Result<Self, crate::ConfigError> {
        let lock: Self = crate::error::parse_toml(text, path)?;
        lock.check_shape(path)?;
        Ok(lock)
    }

    /// Check what the per-field deserializers cannot: that the tables agree with each other.
    ///
    /// `[patches]` is there exactly where a package applies a series. An out-of-tree module
    /// applies none. Its patches are files of the config tree.
    ///
    /// The rest is the boot firmware. A u-boot build pins its tree in `[uboot]` and exactly one BL31, the
    /// `[blobs].atf` blob or the `[tfa]` table. `[blobs]` lists at least one file. Its
    /// `tpl` is absent where u-boot builds its own DDR init, which
    /// is a fact of the configuration that the drift gate compares. A lock with no `[uboot]`
    /// pins no BL31 and no `[blobs]`. A lock with `[gpu_firmware]` boots through the
    /// GPU firmware and builds no u-boot.
    ///
    /// Every path that parses a lock runs this. A hand-edited lock that breaks one of
    /// these then fails at load rather than in a build node.
    ///
    /// # Errors
    ///
    /// [`ConfigError::LockShape`](crate::ConfigError::LockShape), naming `path`.
    pub fn check_shape(&self, path: &str) -> Result<(), crate::ConfigError> {
        let why = match (&self.blobs, &self.tfa) {
            (Some(b), Some(_)) if b.atf.is_some() => {
                Some("it pins both an rkbin BL31 ([blobs].atf) and a [tfa] BL31")
            }
            (Some(b), None) if b.atf.is_none() => {
                Some("[blobs] pins no BL31 ([blobs].atf) and there is no [tfa] table")
            }
            (Some(b), _) if b.file_pins().is_empty() => Some("[blobs] pins no file"),
            (None, Some(_)) if self.uboot.is_none() => {
                Some("it pins a [tfa] BL31 but no [uboot] tree to pack it with")
            }
            _ if self.gpu_firmware.is_some() && (self.blobs.is_some() || self.uboot.is_some()) => {
                Some("it pins both [gpu_firmware] and a u-boot build")
            }
            (None, None) if self.uboot.is_some() => {
                Some("it pins [uboot] but no BL31 to pack with it")
            }
            (Some(_), _) if self.uboot.is_none() => {
                Some("it pins [blobs] but no [uboot] tree to pack them with")
            }
            _ => None,
        };
        let applies = self.source_pins().iter().any(|p| p.patches.is_some());
        let why = why.or(match (&self.patches, applies) {
            (Some(_), false) => Some("it pins [patches] but nothing that applies a series"),
            (None, true) => Some("it applies a patch series but pins no [patches] to read it from"),
            _ if self.kmods.iter().any(|k| k.patches.is_some()) => {
                Some("a [[kmods]] entry applies a patch series, which no module build does")
            }
            _ => None,
        });
        match why {
            Some(why) => Err(crate::ConfigError::LockShape {
                path: path.to_string(),
                why: why.to_string(),
            }),
            None => Ok(()),
        }
    }

    /// The BL31 this lock's u-boot is packed with, or `None` for a lock that builds no
    /// u-boot. Meaningful on a lock that passed [`check_shape`](Self::check_shape).
    pub fn bl31(&self) -> Option<Bl31<'_>> {
        match (&self.tfa, &self.blobs) {
            (Some(tfa), _) => Some(Bl31::Tfa(tfa)),
            (None, Some(blobs)) => blobs.atf.as_deref().map(Bl31::Rkbin),
            (None, None) => None,
        }
    }

    /// Take over from `prev`, the lock this one replaces: the package revisions, then the
    /// rootfs epoch.
    ///
    /// The order matters. The epoch is kept when no pin moved, and a revision is one of
    /// the pins compared. A freshly resolved lock is at revision 1 until
    /// [`carry_kernel_revision`](Self::carry_kernel_revision),
    /// [`carry_uboot_revision`](Self::carry_uboot_revision) and
    /// [`carry_package_revisions`](Self::carry_package_revisions) run.
    pub fn follow(&mut self, prev: &Lock) {
        self.carry_kernel_revision(prev);
        self.carry_uboot_revision(prev);
        self.carry_package_revisions(prev);
        self.keep_source_date_epoch(prev);
    }

    /// Keep `prev`'s rootfs [`source_date_epoch`](RootfsPin::source_date_epoch) when nothing
    /// the image is made of moved between the two locks.
    ///
    /// `update` stamps a new lock with the time it ran, and [`follow`](Self::follow) calls
    /// this with the lock it replaces. An update that moves nothing
    /// [`pin_changes`](crate::support::pin_changes) lists therefore keeps the epoch. So does
    /// one that moves only the `[patches]` commit, where no applied patch changed.
    /// The rootfs cache stays warm, and a rebuild stamps the same times. Where either
    /// lock contains no `[rootfs]`, there is no epoch to keep and this does nothing.
    fn keep_source_date_epoch(&mut self, prev: &Lock) {
        if !crate::support::pin_changes(prev, self).is_empty() {
            return;
        }
        if let (Some(next), Some(before)) = (self.rootfs.as_mut(), prev.rootfs.as_ref()) {
            next.source_date_epoch = before.source_date_epoch;
        }
    }

    /// What a `build` captured in `prev` that this lock, its replacement, does not
    /// contain: the snapshot timestamp and the committed package manifest's digest.
    ///
    /// `update` writes neither, since both describe a build of the pins in the old lock.
    /// Each item gives the flag that captures it again. An operator who pinned a release
    /// therefore learns that the next build is not checked against it.
    pub fn captures_dropped_from(&self, prev: &Lock) -> Vec<String> {
        let mut dropped = Vec::new();
        if let (Some(snapshot), None) = (&prev.snapshot, &self.snapshot) {
            dropped.push(format!(
                "snapshot {} (capture one again with `build --save-snapshot`)",
                snapshot.timestamp
            ));
        }
        let digest = |lock: &Lock| lock.rootfs.as_ref()?.manifest_sha256.clone();
        if let (Some(_), None) = (digest(prev), digest(self)) {
            dropped.push(
                "package manifest (commit one again with `build --save-manifest`)".to_string(),
            );
        }
        dropped
    }

    /// Give this lock's kernel the revision that `prev`, the lock it replaces, implies.
    ///
    /// `update` writes a fresh lock at revision 1 and then calls this. The revision stays
    /// `prev`'s while the kernel is the same kernel. Under the same definition and ref, it
    /// moves to the one after `prev`'s when any input of the kernel moved. That
    /// is the commit, the applied patches or the configuration digest.
    /// Another ref or another kernel definition is another version, which starts again
    /// at 1. Where either lock pins no kernel this does nothing.
    pub fn carry_kernel_revision(&mut self, prev: &Lock) {
        let (Some(next), Some(before)) = (self.kernel.as_mut(), prev.kernel.as_ref()) else {
            return;
        };
        if next.id != before.id || next.reference != before.reference {
            return;
        }
        let unchanged = next.commit == before.commit
            && next.config_sha256 == before.config_sha256
            && applied_sha256(&next.patches) == applied_sha256(&before.patches);
        next.revision = next_revision(before.revision, !unchanged);
    }

    /// The upstream half of the `u-boot-<device>` package's Debian version, or `None`
    /// for a lock that pins no u-boot or no BL31.
    ///
    /// It is the u-boot ref without its `v`, then `+` and the BL31's own version
    /// (`2026.10+rkbin1.56`, `2026.10+tfa2.16.0`), written as a legal Debian version
    /// ([`sanitize_deb_version`](crate::version::sanitize_deb_version)). The rkbin
    /// BL31 contributes `rkbin` and the version in the blob's file name
    /// (`rk3588_bl31_v1.56.elf` gives `rkbin1.56`), or the name's stem where it states
    /// none. TF-A contributes `tfa` and its ref. A ref's `-` is written `~`, so a
    /// prerelease sorts before its release (`v2026.10-rc1` gives `2026.10~rc1`).
    ///
    /// The BL31 is part of it because it is part of the package's contents. One u-boot
    /// ref with two BL31s is two different packages, and a version derived from the
    /// u-boot ref alone would give them the same name.
    pub fn uboot_deb_upstream(&self) -> Option<String> {
        let uboot = self.uboot.as_ref()?;
        let bl31 = match self.bl31()? {
            Bl31::Tfa(tfa) => format!("tfa{}", crate::version::ref_version(&tfa.reference)),
            Bl31::Rkbin(atf) => format!("rkbin{}", rkbin_blob_version(atf)),
        };
        Some(crate::version::sanitize_deb_version(&format!(
            "{}+{bl31}",
            crate::version::ref_version(&uboot.reference)
        )))
    }

    /// The `u-boot-<device>` package's Debian version, `<upstream>-<revision>`
    /// (`2026.10+rkbin1.56-1`), or `None` where
    /// [`uboot_deb_upstream`](Self::uboot_deb_upstream) is.
    ///
    /// The kernel's packages are versioned the same way, `<version>-<revision>`. dpkg
    /// orders the upstream half first, so a new u-boot ref or BL31 sorts by its own
    /// version. A package rebuilt from moved pins under the same one sorts after the
    /// last by its [`revision`](UbootPin::revision).
    pub fn uboot_deb_version(&self) -> Option<String> {
        let upstream = self.uboot_deb_upstream()?;
        Some(format!("{upstream}-{}", self.uboot.as_ref()?.revision))
    }

    /// Set this lock's u-boot package revision from `prev`, the lock it replaces.
    ///
    /// `update` calls this on the lock it has just resolved, whose revision is 1, beside
    /// [`carry_kernel_revision`](Self::carry_kernel_revision). The revision stays
    /// `prev`'s while the package is built from the same inputs. Under the same
    /// [upstream version](Self::uboot_deb_upstream) it moves to the one after `prev`'s
    /// when any of them moved:
    ///
    /// - The u-boot pin, including the commit a branch ref resolves to and the
    ///   [configuration digest](UbootPin::config_sha256).
    /// - The applied patches.
    /// - The DDR TPL, rkbin BL31 or BL32 blob.
    /// - The TF-A pin, including a new commit under the same ref.
    ///
    /// The rkbin commit is not one of them. The blobs' hashes decide the bytes, and a
    /// commit that moved with every hash unchanged ships the same package. Another
    /// upstream version starts again at 1. Where either lock builds no u-boot this does
    /// nothing.
    pub fn carry_uboot_revision(&mut self, prev: &Lock) {
        let (Some(upstream), Some(before_upstream)) =
            (self.uboot_deb_upstream(), prev.uboot_deb_upstream())
        else {
            return;
        };
        if upstream != before_upstream {
            return;
        }
        let unchanged = uboot_package_inputs(self) == uboot_package_inputs(prev);
        let (Some(next), Some(before)) = (self.uboot.as_mut(), prev.uboot.as_ref()) else {
            return;
        };
        next.revision = next_revision(before.revision, !unchanged);
    }

    /// Set the revision of this lock's userspace, FFmpeg, out-of-tree module and app
    /// packages from `prev`, the lock it replaces.
    ///
    /// [`follow`](Self::follow) calls this on a lock just resolved, whose revisions are 1,
    /// beside [`carry_kernel_revision`](Self::carry_kernel_revision). Each pin is
    /// compared with `prev`'s of the same name, by the digest of what its packages are
    /// built from. An equal digest keeps the revision, and another moves it to the one
    /// after `prev`'s.
    ///
    /// The upstream half of an FFmpeg, module or app version is the ref
    /// ([`source_deb_version`](crate::version::source_deb_version)). A ref that states
    /// another version starts again at 1. A userspace tree's packages take that half from
    /// the tree's own changelog, which the lock does not record. Their revision therefore
    /// never starts again. A pin `prev` does not have keeps its 1.
    pub fn carry_package_revisions(&mut self, prev: &Lock) {
        let same_version = |a: &str, b: &str| {
            crate::version::release_version(a) == crate::version::release_version(b)
        };
        for pin in &mut self.userspace {
            if let Some(before) = prev.userspace.iter().find(|p| p.name == pin.name) {
                let moved = pin.inputs_sha256 != before.inputs_sha256;
                pin.revision = next_revision(before.revision, moved);
            }
        }
        if let (Some(pin), Some(before)) = (self.ffmpeg.as_mut(), prev.ffmpeg.as_ref()) {
            if same_version(&pin.base.reference, &before.base.reference) {
                let moved = pin.inputs_sha256 != before.inputs_sha256;
                pin.revision = next_revision(before.revision, moved);
            }
        }
        for pin in &mut self.kmods {
            if let Some(before) = prev
                .kmods
                .iter()
                .find(|p| p.name == pin.name && same_version(&p.reference, &pin.reference))
            {
                let moved = pin.inputs_sha256 != before.inputs_sha256;
                pin.revision = next_revision(before.revision, moved);
            }
        }
        for pin in &mut self.apps {
            if let Some(before) = prev
                .apps
                .iter()
                .find(|p| p.name == pin.name && same_version(&p.reference, &pin.reference))
            {
                let moved = pin.inputs_sha256 != before.inputs_sha256;
                pin.revision = next_revision(before.revision, moved);
            }
        }
    }

    /// Every source this lock pins, one row each. The kernel and the firmware come first,
    /// then the userspace trees, FFmpeg, the modules and the applications.
    ///
    /// This is the one enumeration of a lock's sources, and every other one is a filter
    /// over it. The body takes the lock apart field by field. A new table therefore does
    /// not compile until it has a row here, or a reason to have none.
    pub fn source_pins(&self) -> Vec<SourcePin> {
        let Lock {
            kernel,
            patches,
            uboot,
            tfa,
            userspace,
            ffmpeg,
            kmods,
            apps,
            // The solved package set, which has a manifest of its own.
            rootfs: _,
            blobs,
            gpu_firmware,
            // Files rather than trees, pinned by sha256 and compared as themselves.
            extra_debs: _,
            // A way to fetch the packages, not an input of its own.
            snapshot: _,
        } = self;
        let mut rows = Vec::new();
        rows.extend(kernel.iter().map(SourcePin::kernel));
        rows.extend(
            patches
                .iter()
                .map(|p| SourcePin::git_pin(PinKind::Patches, p)),
        );
        rows.extend(uboot.iter().map(SourcePin::uboot));
        rows.extend(tfa.iter().map(|p| SourcePin::git_pin(PinKind::Tfa, p)));
        rows.extend(blobs.iter().map(SourcePin::rkbin));
        rows.extend(gpu_firmware.iter().map(SourcePin::gpu_firmware));
        rows.extend(
            userspace
                .iter()
                .map(|p| SourcePin::package_pin(PinKind::Userspace, p)),
        );
        rows.extend(ffmpeg.iter().flat_map(SourcePin::ffmpeg));
        rows.extend(
            kmods
                .iter()
                .map(|p| SourcePin::package_pin(PinKind::Kmod, p)),
        );
        rows.extend(apps.iter().flat_map(SourcePin::app));
        rows
    }

    /// Every prebuilt firmware file this lock pins, one row each: the rkbin BL31, DDR init
    /// and BL32, then the GPU firmware in the lock's order. The commit each is fetched at
    /// is a row of [`source_pins`](Self::source_pins).
    pub fn blob_pins(&self) -> Vec<BlobPin> {
        let mut rows = Vec::new();
        if let Some(BlobsPin {
            // The commit is a source, not a file.
            source: _,
            reference: _,
            commit: _,
            atf,
            tpl,
            bl32,
        }) = &self.blobs
        {
            for (role, pin) in [
                (BlobRole::Atf, atf),
                (BlobRole::Tpl, tpl),
                (BlobRole::Bl32, bl32),
            ] {
                rows.extend(pin.iter().map(|pin| BlobPin::new(role, pin)));
            }
        }
        if let Some(gpu) = &self.gpu_firmware {
            rows.extend(
                gpu.files
                    .iter()
                    .map(|pin| BlobPin::new(BlobRole::GpuFirmware, pin)),
            );
        }
        rows
    }

    /// The patches the lock records for `kind`, or `None` for a source that applies none.
    pub fn applied(&self, kind: &PinKind) -> Option<&AppliedSeries> {
        match kind {
            PinKind::Kernel => self.kernel.as_ref()?.patches.as_ref(),
            PinKind::Uboot => self.uboot.as_ref()?.patches.as_ref(),
            PinKind::FfmpegBase => self.ffmpeg.as_ref()?.patches.as_ref(),
            PinKind::Userspace(name) => {
                let pin = self.userspace.iter().find(|p| p.name == *name)?;
                pin.patches.as_ref()
            }
            PinKind::App(name) => {
                let pin = self.apps.iter().find(|a| a.name == *name)?;
                pin.patches.as_ref()
            }
            _ => None,
        }
    }

    /// The version the patches of `kind` are selected by, or `None` where the lock pins no
    /// such source or it applies no series.
    ///
    /// It is the ref of the source the series is written against
    /// ([`PinKind::patched_with`]).
    pub fn series_version(&self, kind: &PinKind) -> Option<&str> {
        match kind.patched_with() {
            PinKind::Kernel => self.kernel.as_ref().map(|k| k.reference.as_str()),
            PinKind::Uboot => self.uboot.as_ref().map(|u| u.reference.as_str()),
            PinKind::App(name) => self
                .apps
                .iter()
                .find(|a| a.name == *name)
                .map(|a| a.reference.as_str()),
            _ => None,
        }
    }

    /// Every upstream commit this lock pins: the commit of each row of
    /// [`source_pins`](Self::source_pins) that has one.
    ///
    /// This is the *liveness* set a commit-addressed cache is swept against. A checkout
    /// keyed on a commit that is in no lock can be re-fetched, so it is dead. Every axis
    /// is in it, whether or not a gate fetches that axis today. Over-reporting keeps a live
    /// tree, and under-reporting deletes one.
    pub fn pinned_commits(&self) -> std::collections::BTreeSet<String> {
        self.source_pins()
            .into_iter()
            .filter_map(|pin| pin.commit)
            .collect()
    }
}

/// The BL31 a lock's u-boot is packed with ([`Lock::bl31`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bl31<'a> {
    /// Built from Trusted Firmware-A at this pin.
    Tfa(&'a GitPin),
    /// The rkbin blob of this pin, `<file>@sha256:<hex>`.
    Rkbin(&'a str),
}

/// The revision of a package whose last was `before`: the next one where any input moved.
fn next_revision(before: u32, moved: bool) -> u32 {
    if moved {
        before + 1
    } else {
        before
    }
}

/// The pins a lock builds its u-boot package from, the package's own revision aside:
/// the u-boot pin with its configuration digest, the applied patches, the TF-A pin,
/// and the rkbin blob pins without the commit they are fetched at. Two locks whose
/// inputs are equal build the same package, which is what
/// [`Lock::carry_uboot_revision`] compares.
type UbootPackageInputs<'a> = (
    Option<(&'a str, &'a str, &'a str, &'a str, Option<&'a str>)>,
    Option<&'a GitPin>,
    Option<(Option<&'a str>, Option<&'a str>, Option<&'a str>)>,
);

/// [`UbootPackageInputs`] read out of `lock`.
fn uboot_package_inputs(lock: &Lock) -> UbootPackageInputs<'_> {
    (
        lock.uboot.as_ref().map(|u| {
            (
                u.source.as_str(),
                u.reference.as_str(),
                u.commit.as_str(),
                u.config_sha256.as_str(),
                applied_sha256(&u.patches),
            )
        }),
        lock.tfa.as_ref(),
        lock.blobs
            .as_ref()
            .map(|b| (b.atf.as_deref(), b.tpl.as_deref(), b.bl32.as_deref())),
    )
}

/// The identity of the patches a package was built with, which is their content and not the
/// names of the series that list them.
fn applied_sha256(applied: &Option<AppliedSeries>) -> Option<&str> {
    applied.as_ref().map(|a| a.sha256.as_str())
}

/// The version an rkbin blob pin's file name states, the `1.56` of
/// `rk3588_bl31_v1.56.elf@sha256:<hex>`, or the name's stem where it states none.
fn rkbin_blob_version(pin: &str) -> &str {
    let file = blob_pin_file(pin);
    match crate::version::file_version(file) {
        Some(version) => version.text,
        None => file.rsplit_once('.').map_or(file, |(stem, _)| stem),
    }
}

/// Pinned kernel: which definition, from which repo, at which ref, resolved to
/// which commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelPin {
    /// Kernel definition id.
    pub id: String,
    /// Clone URL the commit was pinned from (the definition's resolved source).
    /// A commit id is meaningful only within its repo, so every commit pin
    /// records its source. The drift gate compares it against a fresh resolve,
    /// catching a config edit that would reinterpret the pin in a different
    /// repo.
    pub source: String,
    /// The tag/branch that was resolved (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit the ref pointed at. Deserialization enforces the full-hex-sha
    /// shape.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// The kernel's package revision: the `N` of the release `<version>-<N>-<arch>` that
    /// `uname -r` reports, and of the deb version `<version>-<N>`.
    ///
    /// The kernel's packages have the release in their names. A kernel at a new
    /// revision therefore installs beside the previous one rather than replacing it, as
    /// a Debian ABI bump does. Each out-of-tree module deb is built for one release, by
    /// name. `update` starts it at 1 for a new ref, and moves it on when any input of
    /// the kernel moved under the same ref ([`Lock::carry_kernel_revision`]).
    pub revision: u32,
    /// The digest of the kernel's configuration inputs in the config tree, as 64
    /// lowercase hex. The inputs are:
    ///
    /// - The base defconfig, and each config fragment's contents in merge order.
    /// - The kernel architecture and image target.
    /// - The board's device-tree sources, and the directory they are installed into.
    /// - The build dependencies of the root it compiles in.
    ///
    /// Everything else a kernel is built from is a pin above or the
    /// [`patches`](Self::patches) below. This is the input that lives in the config tree, so
    /// `build` recomputes it and refuses a tree that does not match. A different
    /// configuration under the same revision would be a different kernel that apt
    /// cannot tell from this one.
    #[serde(deserialize_with = "de_sha256")]
    pub config_sha256: String,
    /// The series the kernel tree is patched with (`[kernel.patches]`). Absent for a kernel
    /// that applies none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
}

/// The patch series one package's source is patched with, and the digest of the patches
/// they select. The commit they are read at is the lock's [`patches`](Lock::patches).
///
/// The two fields answer different questions. [`series`](Self::series) is the
/// configuration's choice, which `build` compares with the recipe's.
/// [`sha256`](Self::sha256) is what that choice came to, and is the only part any identity
/// uses: a cache key, a package digest or a [revision](Lock::follow). Two builds whose
/// digests are equal compile the same patched source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedSeries {
    /// The series' names, applied in this order.
    #[serde(deserialize_with = "de_series")]
    pub series: Vec<String>,
    /// The digest of the patches applied, as 64 lowercase hex.
    ///
    /// It covers the path and the contents of each patch the series select for this
    /// source's scopes at its [version](Lock::series_version), in apply order. A patch the
    /// series list and the version does not select is not in it. `update` computes it from
    /// the pinned checkout, and `build` refuses a checkout with another.
    #[serde(deserialize_with = "de_sha256")]
    pub sha256: String,
}

/// Pinned u-boot: source repo, ref, and exact commit, and the revision and configuration
/// digest of the `u-boot-<device>` package built from them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UbootPin {
    /// Clone URL the commit was pinned from (the resolved boot method's
    /// `uboot_source`). The drift gate compares it against a fresh resolve, so
    /// a boot-method flip to a different repo cannot silently reinterpret the
    /// commit there.
    pub source: String,
    /// The tag that was resolved (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit the ref pointed at. Deserialization enforces the full-hex-sha
    /// shape.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// The u-boot package's Debian revision: the `N` of its version `<upstream>-<N>`
    /// ([`Lock::uboot_deb_version`]).
    ///
    /// The upstream half gives the u-boot ref and the BL31 and nothing else. A package
    /// rebuilt with another DDR TPL, BL32 or patch, or from a moved branch ref,
    /// differs from the last only here. It is what apt orders the two by. `update`
    /// starts it at 1 for a new upstream version. Under the same one, it moves on when
    /// any input of the package moved ([`Lock::carry_uboot_revision`]).
    pub revision: u32,
    /// The digest of the u-boot package's configuration inputs in the config tree, as
    /// 64 lowercase hex. The inputs are the resolved values the u-boot node builds the
    /// package from that no pin records. They are the board defconfig and raw-gap
    /// offsets, the device's name, description, SoC, boot method and architecture, and the
    /// build dependencies. Under TF-A they include its platform and submodules.
    ///
    /// Everything else the package is built from is a pin. `build` recomputes this
    /// digest from the config tree and refuses a lock it does not match, as it does the
    /// kernel's [`config_sha256`](KernelPin::config_sha256). A changed defconfig
    /// therefore never ships under the version of the package it replaces.
    #[serde(deserialize_with = "de_sha256")]
    pub config_sha256: String,
    /// The series the u-boot tree is patched with (`[uboot.patches]`). Absent for a u-boot
    /// built as its tag has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
}

/// A resolved git pin: the source repo, the ref that was requested, and the
/// exact commit it resolved to. It pins the `patches` repository, Trusted Firmware-A, both
/// FFmpeg trees and an app's packaging tree. What is built from each, such as the `plat` of a TF-A build, is config
/// that every build resolves again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitPin {
    /// Clone URL the commit was pinned from (the resolved SoC-layer source).
    /// Compared against a fresh resolve by the drift gate.
    pub source: String,
    /// The branch/tag/commit that was requested (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit the ref pointed at. Deserialization enforces the full-hex-sha
    /// shape.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
}

/// A pinned source tree that is built into packages: a media userspace tree
/// ([`Lock::userspace`]) or an out-of-tree kernel module ([`Lock::kmods`]).
///
/// Each list has one entry per tree the configuration declares and this build uses, keyed
/// by [`name`](Self::name). The settings that shape the build are config, which the lock
/// records as a digest ([`inputs_sha256`](Self::inputs_sha256)). All the packages one tree
/// builds share its revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagePin {
    /// The entry's name in the config tree. The drift gate compares the two.
    pub name: String,
    /// Clone URL the commit was pinned from. Compared against a fresh resolve by the
    /// drift gate. A re-pointed fork then re-pins rather than fetching an old commit
    /// from a repository that need not contain it.
    pub source: String,
    /// The branch, tag or commit that was requested (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit the ref pointed at. Deserialization enforces the full-hex-sha
    /// shape.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// The revision of the packages this source is built into, from 1. `update` moves it
    /// on when [`inputs_sha256`](Self::inputs_sha256) moved
    /// ([`Lock::carry_package_revisions`]).
    pub revision: u32,
    /// The digest of everything those packages are built from, as 64 lowercase hex. That
    /// is this pin, the lock's other pins that reach it, and its settings in the config
    /// tree. `build` recomputes it and refuses a tree that does not match.
    #[serde(deserialize_with = "de_sha256")]
    pub inputs_sha256: String,
    /// The series the tree is patched with. Absent for a tree the config does not mark as
    /// patched, and for every module, whose patches are files of the config tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
}

/// Pinned application — one per resolved [`App`](crate::model::App), in the order
/// the selected features declare them.
///
/// At its core it is a git pin with a name, the same shape as [`PackagePin`]. It
/// records the same fact: which commit of which tree did this build compile. Around it
/// sit the other inputs the app's build depends on, each pinned as exactly.
///
/// The `deb`, `source_dir` and `project` that shape the build are config, which the lock
/// records as a digest ([`inputs_sha256`](Self::inputs_sha256)). They say what to do with
/// the trees, not which trees they are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppPin {
    /// Matches the feature's `[[apps]]` entry name. The drift gate compares the two.
    pub name: String,
    /// Clone URL the commit was pinned from, compared against a fresh resolve by the
    /// drift gate. A re-pointed upstream then re-pins, rather than fetching an old
    /// commit from a repository that need not contain it.
    pub source: String,
    /// The human-readable ref this pin came from (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The exact commit the ref pointed at.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// The revision of the packages this source is built into, from 1. `update` moves it
    /// on when [`inputs_sha256`](Self::inputs_sha256) moved
    /// ([`Lock::carry_package_revisions`]).
    pub revision: u32,
    /// The digest of everything those packages are built from, as 64 lowercase hex. That
    /// is this pin, the lock's other pins that reach it, and its settings in the config
    /// tree. `build` recomputes it and refuses a tree that does not match.
    #[serde(deserialize_with = "de_sha256")]
    pub inputs_sha256: String,
    /// The series the app's two trees are patched with (`[apps.patches]`), present iff the
    /// app lists one. One digest covers both trees, since one package is built from them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
    /// What a `dotnet-deb` build pins beyond the app's tree (`[apps.dotnet]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dotnet: Option<DotnetPins>,
}

/// The pins a [`DotnetDeb`](crate::model::AppBuild::DotnetDeb) app's build depends on
/// beyond its own tree: the packaging tree, the SDK, and the NuGet packages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DotnetPins {
    /// The tree whose `debian/` builds the deb.
    pub packaging: GitPin,
    /// The SDK, recorded verbatim from config: the version and each host
    /// architecture's tarball sha512 are already exact, so there is nothing to
    /// resolve. Recorded because the SDK decides the runtime packs the restore
    /// takes, which is what [`nuget`](Self::nuget) pins.
    pub sdk: crate::model::DotnetSdk,
    /// The NuGet package set the build restores, pinned as a sidecar file.
    pub nuget: NugetPin,
}

/// Where the NuGet package pins of one app live, and the digest of that file.
///
/// The set is a hundred-odd packages, too many to list in the lock itself. It is a
/// [`NugetManifest`](crate::nuget::NugetManifest) committed beside the lock instead,
/// the way the rootfs package manifest is. `update` writes both the file and this pin,
/// so the digest is always present. A sidecar that drifts from the lock fails the
/// build before anything is fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NugetPin {
    /// Filename of the sidecar, committed beside the lock
    /// (`recipes/<device>/<manifest>`). Deserialization enforces a bare filename.
    #[serde(deserialize_with = "de_bare_filename")]
    pub manifest: String,
    /// sha256 of the sidecar, as 64 lowercase hex characters.
    #[serde(deserialize_with = "de_sha256")]
    pub manifest_sha256: String,
}

/// Pinned ffmpeg sources — the V4L2 base plus the Rockchip provenance tree the
/// graft patch series was derived from. `build` fetches `base` and applies
/// the series' ffmpeg `git am` series. The graft is not re-derived from
/// `rockchip`, which is recorded purely as provenance and is not an input of the package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FfmpegPins {
    /// The revision of the packages this source is built into, from 1. `update` moves it
    /// on when [`inputs_sha256`](Self::inputs_sha256) moved
    /// ([`Lock::carry_package_revisions`]).
    pub revision: u32,
    /// The digest of everything those packages are built from, as 64 lowercase hex. That
    /// is this pin, the lock's other pins that reach it, and its settings in the config
    /// tree. `build` recomputes it and refuses a tree that does not match.
    #[serde(deserialize_with = "de_sha256")]
    pub inputs_sha256: String,
    /// The series the base tree is patched with (`[ffmpeg.patches]`), which are the
    /// kernel's. Absent where the kernel applies none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patches: Option<AppliedSeries>,
    /// Base tree pin (V4L2-request decode).
    pub base: GitPin,
    /// Rockchip rkmpp/rkrga provenance-tree pin the graft series was derived from.
    /// Absent when the SoC applies no graft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rockchip: Option<GitPin>,
}

/// Pinned rootfs: the suite, and the digest of the solved package manifest that
/// content-pins every package (name → version → sha256) — the reproducibility
/// guarantee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootfsPin {
    /// The [distro layer](crate::distro::DistroLayer) the suite resolved to, by stem.
    ///
    /// Recorded although the suite determines it, because the solved manifest beside
    /// the lock was resolved against that distribution's archive. A config change could
    /// move the suite to another layer. Every pin here would then describe the wrong
    /// archive, and the drift check reports that rather than building from them.
    pub distro: String,
    /// The suite, as the distribution's archive calls it.
    pub suite: String,
    /// The sha256 of the solved package manifest committed beside the lock, or `None` where
    /// there is none. The file's name is the lock's with another suffix
    /// ([`beside_lock`](crate::manifest::beside_lock)).
    ///
    /// `build --save-manifest` commits the file and records this. A committed manifest that
    /// is not the one recorded is refused. An `update` writes a lock without it, since the
    /// manifest describes a build of the pins it replaces. Deserialization enforces the
    /// 64-lowercase-hex shape.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_sha256"
    )]
    pub manifest_sha256: Option<String>,
    /// The rootfs build's `SOURCE_DATE_EPOCH`, in Unix seconds: the time of the
    /// `update` that last moved one of the image's inputs.
    ///
    /// Every time the rootfs stage stamps derives from it. It caps each rootfs
    /// member's mtime, and the target-side customize step runs under it, so
    /// `mkinitramfs` and `useradd` write it rather than the wall clock. The image's
    /// filesystem takes its format time from the newest mtime, so the image inherits
    /// it too.
    ///
    /// It lives in the lock rather than being read from a source tree. A board that
    /// installs Debian's kernel compiles nothing, and a build that restores its kernel
    /// from the artifact cache clones no tree to read. The compile stages keep their own
    /// epochs, read from the tree each one builds.
    ///
    /// It is kept while none of the image's inputs moves ([`Lock::follow`]). So it joins
    /// the rootfs cache key without costing a cache hit, and `reproduce` replays it with
    /// the lock.
    pub source_date_epoch: u64,
}

/// Pinned rkbin blobs: the commit of the rkbin repository they are fetched from, and
/// each file as `"<filename>@sha256:<hex>"`.
///
/// The commit says where the bytes come from and the sha256 says what they are. The
/// u-boot stage fetches each listed file at `commit` and refuses one whose hash
/// differs, so a re-pushed or tampered upstream cannot change the bootloader. A
/// `--blobs-dir` build reads the files from a local directory instead and checks them
/// against the same hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobsPin {
    /// Clone URL the commit was pinned from (the resolved `[rkbin.upstream].git`).
    /// The drift gate compares it against a fresh resolve.
    pub source: String,
    /// The branch `update` resolved the commit from (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The rkbin commit every file below is fetched at. Deserialization enforces the
    /// full-hex-sha shape. `update` keeps it while it still contains every listed file,
    /// since rkbin deletes a blob's older versions when it publishes a newer one.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// rkbin BL31 blob pin, present iff the BL31 provider is `rkbin`. A `tfa` build
    /// pins its BL31 as [`Lock::tfa`] and serializes without the field.
    /// Deserialization enforces the `"<filename>@sha256:<hex64>"` shape.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_blob_pin"
    )]
    pub atf: Option<String>,
    /// DDR TPL blob pin, present iff the board's DDR init is rkbin's. A board whose u-boot
    /// builds its own TPL serializes without the field. Shape-enforced like
    /// [`atf`](Self::atf) when present.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_blob_pin"
    )]
    pub tpl: Option<String>,
    /// OP-TEE BL32 blob pin, present only when the build has one. Absent on
    /// BL31-only boots (RK3588/RK1), so those locks serialize without the field.
    /// Shape-enforced like [`atf`](Self::atf) when present.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_blob_pin"
    )]
    pub bl32: Option<String>,
}

impl BlobsPin {
    /// Every file pin this table contains, in the order the u-boot build reads them. That
    /// is the rkbin BL31, then the DDR TPL, then the BL32, each where there is one.
    pub fn file_pins(&self) -> Vec<&str> {
        [
            self.atf.as_deref(),
            self.tpl.as_deref(),
            self.bl32.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The GPU firmware a Raspberry Pi boots from, pinned. The table gives the repository,
/// the ref `update` resolved and the commit. It pins each file as
/// `"<filename>@sha256:<hex>"`, in the SoC layer's order.
///
/// The commit says where the bytes come from and the sha256 says what they are. The
/// build fetches each listed file at `commit` into the commit-addressed cache the rkbin
/// blobs share, and refuses one whose hash differs. The rootfs stage places the files
/// on the boot volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuFirmwarePin {
    /// Clone URL the commit was pinned from (the resolved `[gpu_firmware.upstream].git`).
    /// The drift gate compares it against a fresh resolve.
    pub source: String,
    /// The ref `update` resolved the commit from (TOML key `ref`).
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit every file below is fetched at. Deserialization enforces the
    /// full-hex-sha shape. `update` keeps it while the ref is unchanged and it still
    /// contains every listed file.
    #[serde(deserialize_with = "de_commit")]
    pub commit: String,
    /// One pin per file. Deserialization enforces the `"<filename>@sha256:<hex64>"`
    /// shape, a non-empty list, and distinct file names.
    #[serde(deserialize_with = "de_blob_pins")]
    pub files: Vec<String>,
}

/// How a captured snapshot participates in a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotMode {
    /// Provenance only. Builds use the live mirror.
    Off,
    /// Live mirror first, snapshot fills anything that 404s.
    Fallback,
    /// Build exclusively against the snapshot.
    Pin,
}

impl SnapshotMode {
    /// The mode's lowercase name — matches the serialized TOML form and the
    /// `--snapshot` CLI value, so error messages and the flag agree.
    pub fn as_str(self) -> &'static str {
        match self {
            SnapshotMode::Off => "off",
            SnapshotMode::Fallback => "fallback",
            SnapshotMode::Pin => "pin",
        }
    }
}

/// The reverse of [`SnapshotMode::as_str`], for the `--snapshot` flag.
impl std::str::FromStr for SnapshotMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [Self::Off, Self::Fallback, Self::Pin]
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| format!("unknown snapshot mode '{s}' (expected off, fallback or pin)"))
    }
}

/// A captured timestamp in the distribution's snapshot archive, and its activation mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotPin {
    /// Snapshot timestamp (e.g. `20260628T083000Z`).
    pub timestamp: String,
    /// Whether/how the snapshot is used.
    pub mode: SnapshotMode,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::applied;

    #[test]
    fn a_blob_pin_splits_at_its_last_marker() {
        assert_eq!(split_blob_pin("a.elf@sha256:dead"), Some(("a.elf", "dead")));
        assert_eq!(
            split_blob_pin("weird@sha256:name@sha256:beef"),
            Some(("weird@sha256:name", "beef"))
        );
        for bad in ["no-marker", "@sha256:beef", "file@sha256:"] {
            assert_eq!(split_blob_pin(bad), None, "{bad}");
            assert_eq!(blob_pin_file(bad), bad);
        }
    }

    #[test]
    fn lock_roundtrips_through_toml() {
        let lock = Lock {
            kernel: Some(KernelPin {
                id: "rk3588-mainline-7.1".into(),
                source: "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux-stable.git".into(),
                reference: "v7.1.1".into(),
                commit: "c9acdc466e9aa96352f658b9276aa8a45b8e817d".into(),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: Some(applied(&["rk3588-accel"], &"a".repeat(64))),
            }),
            patches: Some(GitPin {
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "f78b240894a29a4c3976ad22935b1c2e16b3c6ad".into(),
            }),
            uboot: Some(UbootPin {
                source: "https://git.u-boot-project.org/u-boot/u-boot.git".into(),
                reference: "v2026.04".into(),
                commit: "88dc2788777babfd6322fa655df549a019aa1e69".into(),
                revision: 1,
                config_sha256: "9".repeat(64),
                patches: Some(applied(&["rk3576-display"], &"b".repeat(64))),
            }),
            userspace: vec![
                    PackagePin {
                        name: "mpp".into(),
                    source: "https://github.com/example/mpp.git".into(),
                    reference: "mainline-cma-fix".into(),
                    commit: "750e76ec2d9287babfaf08c8bf395ebc5e8778ea".into(),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                    },
                    PackagePin {
                        name: "librga".into(),
                    source: "https://github.com/example/librga.git".into(),
                    reference: "master".into(),
                    commit: "2cffdf6f332c3ddb93eb087841d78e8b487db2a3".into(),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                    },
                    PackagePin {
                        name: "libmali".into(),
                    source: "https://github.com/example/libmali.git".into(),
                    reference: "master".into(),
                    commit: "bd33ee262f47fd936b831afccaa0759b3ecc2482".into(),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                    },
                ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                patches: None,
                base: GitPin {
                    source: "https://github.com/example/ffmpeg.git".into(),
                    reference: "v4l2-request-n8.1".into(),
                    commit: "b57fbbe50c9b2656fad86a1a7eeabfd2b2a50935".into(),
                },
                rockchip: Some(GitPin {
                    source: "https://github.com/example/ffmpeg-rockchip.git".into(),
                    reference: "8.1".into(),
                    commit: "f66f2f804627e4464c2d1b10181772b5437bb991".into(),
                }),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest_sha256: Some("dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".into()),
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some("rk3588_bl31_v1.51.elf@sha256:0000000000000000000000000000000000000000000000000000000000000000".into()),
                tpl: Some("rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.19.bin@sha256:1111111111111111111111111111111111111111111111111111111111111111".into()),
                bl32: None,
            }),
            extra_debs: vec![
                ExtraDeb {
                    url: Some("https://vendor.example/foo_1.2_arm64.deb".into()),
                    path: None,
                    sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    targets: vec![crate::model::ExtraDebTarget::Image],
                },
                ExtraDeb {
                    url: None,
                    path: Some("vendor/bar_3.4_arm64.deb".into()),
                    sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                    targets: vec![crate::model::ExtraDebTarget::Image],
                },
            ],
            snapshot: Some(SnapshotPin {
                timestamp: "20260628T083000Z".into(),
                mode: SnapshotMode::Off,
            }),
            ..Default::default()
        };
        let text = lock.to_toml_string().unwrap();
        assert!(text.starts_with("# Generated by `boot2deb update`"));
        let back: Lock = toml::from_str(&text).unwrap();
        assert_eq!(lock, back);
    }

    #[test]
    fn a_snapshot_mode_parses_from_the_name_it_prints() {
        for mode in [SnapshotMode::Off, SnapshotMode::Fallback, SnapshotMode::Pin] {
            assert_eq!(mode.as_str().parse(), Ok(mode));
        }
        let err = "on".parse::<SnapshotMode>().unwrap_err();
        assert!(err.contains("'on'") && err.contains("fallback"), "{err}");
    }

    #[test]
    fn a_re_pin_reports_the_captures_it_drops() {
        let next = base_lock();
        let mut prev = base_lock();
        assert!(next.captures_dropped_from(&prev).is_empty());

        prev.snapshot = Some(SnapshotPin {
            timestamp: "20260628T083000Z".into(),
            mode: SnapshotMode::Pin,
        });
        prev.rootfs.as_mut().unwrap().manifest_sha256 = Some("e".repeat(64));
        let dropped = next.captures_dropped_from(&prev);
        assert_eq!(dropped.len(), 2, "{dropped:?}");
        assert!(dropped[0].contains("20260628T083000Z") && dropped[0].contains("--save-snapshot"));
        assert!(dropped[1].contains("--save-manifest"));

        // A lock that still has both dropped nothing.
        assert!(prev.captures_dropped_from(&prev).is_empty());
    }

    /// A lock with no captured snapshot, as `update` writes one.
    fn base_lock() -> Lock {
        Lock {
            kernel: Some(KernelPin {
                id: "k".into(),
                source: "https://k.example/k.git".into(),
                reference: "v1".into(),
                commit: "a".repeat(40),
                revision: 1,
                config_sha256: "d".repeat(64),
                patches: Some(applied(&["rk3588-accel"], &"a".repeat(64))),
            }),
            patches: Some(GitPin {
                source: "https://example.invalid/patches.git".into(),
                reference: "main".into(),
                commit: "b".repeat(40),
            }),
            uboot: Some(UbootPin {
                source: "https://u.example/u.git".into(),
                reference: "v2".into(),
                commit: "c".repeat(40),
                revision: 1,
                config_sha256: "9".repeat(64),
                patches: None,
            }),
            userspace: vec![
                PackagePin {
                    name: "mpp".into(),
                    source: "m://s".into(),
                    reference: "m".into(),
                    commit: "1".repeat(40),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                },
                PackagePin {
                    name: "librga".into(),
                    source: "r://s".into(),
                    reference: "r".into(),
                    commit: "2".repeat(40),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                },
                PackagePin {
                    name: "libmali".into(),
                    source: "l://s".into(),
                    reference: "l".into(),
                    commit: "3".repeat(40),
                    revision: 1,
                    inputs_sha256: "0".repeat(64),
                    patches: None,
                },
            ],
            ffmpeg: Some(FfmpegPins {
                revision: 1,
                inputs_sha256: "0".repeat(64),
                patches: None,
                base: GitPin {
                    source: "b://s".into(),
                    reference: "b".into(),
                    commit: "4".repeat(40),
                },
                rockchip: Some(GitPin {
                    source: "rk://s".into(),
                    reference: "rk".into(),
                    commit: "5".repeat(40),
                }),
            }),
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            blobs: Some(BlobsPin {
                source: "https://example.invalid/rkbin.git".into(),
                reference: "master".into(),
                commit: "c".repeat(40),
                atf: Some(
                    "atf@sha256:0000000000000000000000000000000000000000000000000000000000000000"
                        .into(),
                ),
                tpl: Some(
                    "tpl@sha256:1111111111111111111111111111111111111111111111111111111111111111"
                        .into(),
                ),
                bl32: None,
            }),
            ..Default::default()
        }
    }

    fn tfa_pin() -> GitPin {
        GitPin {
            source: "https://example.invalid/trusted-firmware-a.git".into(),
            reference: "v2.16.0".into(),
            commit: "e".repeat(40),
        }
    }

    #[test]
    fn a_tfa_lock_round_trips_without_an_rkbin_bl31() {
        let mut lock = base_lock();
        lock.blobs.as_mut().unwrap().atf = None;
        lock.tfa = Some(tfa_pin());
        let text = lock.to_toml_string().unwrap();
        assert!(text.contains("[tfa]\n"), "{text}");
        assert!(
            !text.contains("atf ="),
            "the rkbin BL31 is not pinned: {text}"
        );
        assert_eq!(Lock::from_toml_str(&text, "t").unwrap(), lock);
        assert_eq!(lock.bl31(), lock.tfa.as_ref().map(Bl31::Tfa));
        assert_eq!(
            base_lock().bl31(),
            base_lock()
                .blobs
                .as_ref()
                .and_then(|b| b.atf.as_deref())
                .map(Bl31::Rkbin)
        );
        // The TF-A commit is checked for the full-sha shape like every other.
        let short = text.replace(&"e".repeat(40), "eeee");
        assert!(Lock::from_toml_str(&short, "t").is_err());
    }

    #[test]
    fn a_lock_pins_exactly_one_bl31_where_it_builds_u_boot() {
        let shape = |lock: &Lock| {
            let text = lock.to_toml_string().unwrap();
            match Lock::from_toml_str(&text, "t.lock") {
                Err(crate::ConfigError::LockShape { path, .. }) => {
                    assert_eq!(path, "t.lock");
                    false
                }
                Err(other) => panic!("expected LockShape, got {other:?}"),
                Ok(_) => true,
            }
        };
        assert!(shape(&base_lock()), "rkbin BL31 alone");
        let mut both = base_lock();
        both.tfa = Some(tfa_pin());
        assert!(!shape(&both), "rkbin and TF-A at once");
        let mut neither = base_lock();
        neither.blobs.as_mut().unwrap().atf = None;
        assert!(!shape(&neither), "no BL31 at all");
        let mut orphan = base_lock();
        orphan.blobs = None;
        orphan.tfa = Some(tfa_pin());
        assert!(shape(&orphan), "TF-A and u-boot's own TPL: no blob at all");
        orphan.uboot = None;
        assert!(!shape(&orphan), "a TF-A BL31 with no [uboot]");
        // u-boot's own TPL beside the rkbin BL31.
        let mut own_tpl = base_lock();
        own_tpl.blobs.as_mut().unwrap().tpl = None;
        assert!(shape(&own_tpl));
        assert!(!own_tpl.to_toml_string().unwrap().contains("tpl ="));
        // A table that lists nothing is not the same as no table.
        let mut empty = own_tpl.clone();
        empty.blobs.as_mut().unwrap().atf = None;
        empty.tfa = Some(tfa_pin());
        assert!(!shape(&empty), "[blobs] with no file");
        // No u-boot, no BL31: a depthcharge lock pins neither and is well formed.
        let mut none = base_lock();
        none.blobs = None;
        none.uboot = None;
        assert!(shape(&none));
        assert_eq!(none.bl31(), None);
        // A u-boot tree is pinned with its BL31, and blobs with their tree.
        let mut no_bl31 = base_lock();
        no_bl31.blobs = None;
        assert!(!shape(&no_bl31), "[uboot] with neither [blobs] nor [tfa]");
        let mut no_tree = base_lock();
        no_tree.uboot = None;
        assert!(!shape(&no_tree), "[blobs] with no [uboot]");
    }

    /// The patches repository is pinned where a package applies a series, and only there.
    #[test]
    fn a_lock_pins_the_patches_repository_where_something_is_patched() {
        let refused = |edit: &dyn Fn(&mut Lock)| {
            let mut lock = base_lock();
            edit(&mut lock);
            match Lock::from_toml_str(&lock.to_toml_string().unwrap(), "t.lock") {
                Err(crate::ConfigError::LockShape { why, .. }) => Some(why),
                Err(other) => panic!("expected LockShape, got {other:?}"),
                Ok(_) => None,
            }
        };
        assert_eq!(refused(&|_| {}), None);
        let orphan = refused(&|l| l.kernel.as_mut().unwrap().patches = None).unwrap();
        assert!(orphan.contains("[patches]"), "{orphan}");
        let unread = refused(&|l| l.patches = None).unwrap();
        assert!(unread.contains("[patches]"), "{unread}");
        // One patched package is enough, whichever it is.
        assert_eq!(
            refused(&|l| {
                let patches = l.kernel.as_mut().unwrap().patches.take();
                l.uboot.as_mut().unwrap().patches = patches;
            }),
            None
        );
        let module = refused(&|l| {
            let mut kmod = l.userspace.remove(0);
            kmod.patches = Some(applied(&["s"], &"a".repeat(64)));
            l.kmods = vec![kmod];
        });
        assert!(module.unwrap().contains("[[kmods]]"));
        // A series list that is empty is no list.
        let text = base_lock().to_toml_string().unwrap();
        let empty = text.replace("series = [\"rk3588-accel\"]", "series = []");
        assert_ne!(text, empty);
        assert!(Lock::from_toml_str(&empty, "t").is_err());
    }

    /// The kernel revision: kept while nothing reaching the kernel moved, moved on by one
    /// when the commit, the configuration or the patch series moved under the same ref,
    /// and back to 1 for a new ref, which is a new version.
    #[test]
    fn the_kernel_revision_moves_with_what_reaches_the_kernel() {
        let mut prev = base_lock();
        prev.kernel.as_mut().unwrap().revision = 3;
        let carried = |edit: &dyn Fn(&mut Lock)| {
            let mut next = base_lock();
            edit(&mut next);
            next.carry_kernel_revision(&prev);
            next.kernel.unwrap().revision
        };

        assert_eq!(carried(&|_| {}), 3);
        assert_eq!(
            carried(&|l| l.kernel.as_mut().unwrap().config_sha256 = "e".repeat(64)),
            4
        );
        assert_eq!(
            carried(&|l| l.kernel.as_mut().unwrap().commit = "b".repeat(40)),
            4
        );
        assert_eq!(
            carried(
                &|l| l.kernel.as_mut().unwrap().patches.as_mut().unwrap().sha256 = "c".repeat(64)
            ),
            4
        );
        // Neither the commit the patches are read at nor the name of a series is in the
        // package, whose patches are the same.
        assert_eq!(
            carried(&|l| l.patches.as_mut().unwrap().commit = "c".repeat(40)),
            3
        );
        assert_eq!(
            carried(&|l| {
                let patches = l.kernel.as_mut().unwrap().patches.as_mut().unwrap();
                patches.series = vec!["renamed".into()];
            }),
            3
        );
        // Moving a pin that does not reach the kernel keeps the revision.
        assert_eq!(
            carried(&|l| l.rootfs.as_mut().unwrap().suite = "sid".into()),
            3
        );
        // A new ref is a new version, and so is another kernel definition.
        assert_eq!(
            carried(&|l| l.kernel.as_mut().unwrap().reference = "v7.1.6".into()),
            1
        );
        assert_eq!(
            carried(&|l| l.kernel.as_mut().unwrap().id = "other".into()),
            1
        );
        // A lock that compiles no kernel has no revision to keep.
        let mut none = base_lock();
        none.kernel = None;
        none.carry_kernel_revision(&prev);
        assert!(none.kernel.is_none());
    }

    /// A blob pin as `update` writes it: the file name and a digest of one repeated
    /// hex digit.
    fn blob(file: &str, digit: char) -> String {
        format!("{file}@sha256:{}", digit.to_string().repeat(64))
    }

    /// [`base_lock`] with the u-boot pins written as a shipped RK3588 lock has them:
    /// a release ref and versioned rkbin blobs.
    fn uboot_lock() -> Lock {
        let mut lock = base_lock();
        lock.uboot.as_mut().unwrap().reference = "v2026.10".into();
        let blobs = lock.blobs.as_mut().unwrap();
        blobs.atf = Some(blob("rk3588_bl31_v1.56.elf", '0'));
        blobs.tpl = Some(blob("rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.24.bin", '1'));
        lock
    }

    /// [`uboot_lock`] with TF-A in place of the rkbin BL31.
    fn uboot_tfa_lock() -> Lock {
        let mut lock = uboot_lock();
        lock.blobs.as_mut().unwrap().atf = None;
        lock.tfa = Some(tfa_pin());
        lock
    }

    /// The u-boot package's revision: kept while nothing the package is built from
    /// moved, moved on by one when an input outside its upstream version moved, and
    /// back to 1 for a new upstream version.
    #[test]
    fn the_uboot_revision_moves_with_what_reaches_the_package() {
        let carried = |prev: &Lock, edit: &dyn Fn(&mut Lock)| {
            let mut prev = prev.clone();
            prev.uboot.as_mut().unwrap().revision = 3;
            let mut next = prev.clone();
            next.uboot.as_mut().unwrap().revision = 1;
            edit(&mut next);
            next.carry_uboot_revision(&prev);
            next.uboot.unwrap().revision
        };
        let rkbin = uboot_lock();

        assert_eq!(carried(&rkbin, &|_| {}), 3);
        // Under the same u-boot ref and BL31, every other input of the package moves it
        // on: the DDR TPL, whether its bytes or its file moved, and the BL32.
        let ddr = |l: &mut Lock| {
            l.blobs.as_mut().unwrap().tpl =
                Some(blob("rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.24.bin", '2'))
        };
        assert_eq!(carried(&rkbin, &ddr), 4);
        assert_eq!(
            carried(&rkbin, &|l| l.blobs.as_mut().unwrap().tpl =
                Some(blob("rk3588_ddr_lp4_2112MHz_lp5_2736MHz_v1.25.bin", '1'))),
            4
        );
        assert_eq!(
            carried(&rkbin, &|l| l.blobs.as_mut().unwrap().bl32 =
                Some(blob("rk3588_bl32_v1.20.bin", '3'))),
            4
        );
        // An rkbin BL31 whose bytes moved under the same file name.
        assert_eq!(
            carried(&rkbin, &|l| l.blobs.as_mut().unwrap().atf =
                Some(blob("rk3588_bl31_v1.56.elf", '4'))),
            4
        );
        // The u-boot tree: its commit, and the patches it applies.
        assert_eq!(
            carried(&rkbin, &|l| l.uboot.as_mut().unwrap().commit =
                "d".repeat(40)),
            4
        );
        let patches =
            |sha256: char| Some(applied(&["rk3588-uboot"], &sha256.to_string().repeat(64)));
        assert_eq!(
            carried(&rkbin, &|l| l.uboot.as_mut().unwrap().patches =
                patches('6')),
            4
        );
        let mut patched = rkbin.clone();
        patched.uboot.as_mut().unwrap().patches = patches('6');
        assert_eq!(
            carried(&patched, &|l| l.uboot.as_mut().unwrap().patches =
                patches('7')),
            4
        );
        // A `patches` commit that changes nothing u-boot applies.
        assert_eq!(
            carried(&patched, &|l| l.patches.as_mut().unwrap().commit =
                "7".repeat(40)),
            3
        );
        // The configuration digest stands for the config-tree inputs.
        assert_eq!(
            carried(&rkbin, &|l| l.uboot.as_mut().unwrap().config_sha256 =
                "8".repeat(64)),
            4
        );
        // A commit that moved under a branch ref is a new package under one version.
        let mut branch = rkbin.clone();
        branch.uboot.as_mut().unwrap().reference = "master".into();
        assert_eq!(
            carried(&branch, &|l| l.uboot.as_mut().unwrap().commit =
                "d".repeat(40)),
            4
        );
        // What does not reach the package keeps the revision: the rkbin commit the
        // blobs are fetched at, whose hashes decide the bytes, and any other axis.
        assert_eq!(
            carried(&rkbin, &|l| l.blobs.as_mut().unwrap().commit =
                "f".repeat(40)),
            3
        );
        assert_eq!(
            carried(&rkbin, &|l| l.kernel.as_mut().unwrap().commit =
                "b".repeat(40)),
            3
        );
        // A new u-boot ref or a new rkbin BL31 version is a new upstream version.
        assert_eq!(
            carried(&rkbin, &|l| l.uboot.as_mut().unwrap().reference =
                "v2027.01".into()),
            1
        );
        assert_eq!(
            carried(&rkbin, &|l| l.blobs.as_mut().unwrap().atf =
                Some(blob("rk3588_bl31_v1.57.elf", '0'))),
            1
        );

        // Under TF-A, a new commit under the same TF-A ref moves the revision on, and a
        // new TF-A ref is a new upstream version, as is a move between providers.
        let tfa = uboot_tfa_lock();
        assert_eq!(carried(&tfa, &|_| {}), 3);
        assert_eq!(
            carried(&tfa, &|l| l.tfa.as_mut().unwrap().commit = "f".repeat(40)),
            4
        );
        assert_eq!(carried(&tfa, &ddr), 4);
        assert_eq!(
            carried(&tfa, &|l| l.tfa.as_mut().unwrap().reference =
                "v2.17.0".into()),
            1
        );
        assert_eq!(
            carried(&tfa, &|l| {
                l.tfa = None;
                l.blobs.as_mut().unwrap().atf = Some(blob("rk3588_bl31_v1.56.elf", '0'));
            }),
            1
        );

        // A lock that builds no u-boot has no revision to keep, and a lock that gains
        // a u-boot starts it at 1.
        let mut none = rkbin.clone();
        none.uboot = None;
        none.carry_uboot_revision(&rkbin);
        assert!(none.uboot.is_none());
        let mut gained = rkbin.clone();
        gained.carry_uboot_revision(&none);
        assert_eq!(gained.uboot.unwrap().revision, 1);
    }

    /// The package version: the u-boot ref and the BL31's own version, then the
    /// revision, written as a legal Debian version.
    #[test]
    fn the_uboot_deb_version_names_the_ref_the_bl31_and_the_revision() {
        let version = |edit: &dyn Fn(&mut Lock)| {
            let mut lock = uboot_lock();
            edit(&mut lock);
            lock.uboot_deb_version()
        };
        assert_eq!(version(&|_| {}).as_deref(), Some("2026.10+rkbin1.56-1"));
        assert_eq!(
            version(&|l| l.uboot.as_mut().unwrap().revision = 12).as_deref(),
            Some("2026.10+rkbin1.56-12")
        );
        // A prerelease ref's `-` is a `~`, so the revision's `-` is the only one.
        assert_eq!(
            version(&|l| l.uboot.as_mut().unwrap().reference = "v2026.10-rc1".into()).as_deref(),
            Some("2026.10~rc1+rkbin1.56-1")
        );
        assert_eq!(
            version(&|l| l.uboot.as_mut().unwrap().reference = "master".into()).as_deref(),
            Some("0master+rkbin1.56-1")
        );
        // A blob whose name states no version contributes its stem.
        assert_eq!(
            version(&|l| l.blobs.as_mut().unwrap().atf = Some(blob("bl31.elf", '0'))).as_deref(),
            Some("2026.10+rkbinbl31-1")
        );
        // Text after the version is no part of it.
        assert_eq!(
            version(&|l| {
                l.blobs.as_mut().unwrap().atf = Some(blob("rk3588_bl31_v1.56_fix.elf", '0'))
            })
            .as_deref(),
            Some("2026.10+rkbin1.56-1")
        );
        let mut tfa = uboot_tfa_lock();
        assert_eq!(
            tfa.uboot_deb_version().as_deref(),
            Some("2026.10+tfa2.16.0-1")
        );
        tfa.tfa.as_mut().unwrap().reference = "v2.17-rc0".into();
        assert_eq!(
            tfa.uboot_deb_version().as_deref(),
            Some("2026.10+tfa2.17~rc0-1")
        );
        // No u-boot, or no BL31 to name, is no version.
        assert_eq!(version(&|l| l.uboot = None), None);
        assert_eq!(version(&|l| l.blobs.as_mut().unwrap().atf = None), None);
    }

    /// A lock with one pin of each kind [`Lock::carry_package_revisions`] sets.
    fn package_lock() -> Lock {
        let mut lock = base_lock();
        lock.ffmpeg.as_mut().unwrap().base.reference = "n9.1".into();
        lock.kmods = vec![PackagePin {
            name: "aic8800".into(),
            source: "https://example.invalid/aic8800.git".into(),
            reference: "main".into(),
            commit: "7".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: None,
        }];
        lock.apps = vec![dotnet_app_pin()];
        lock
    }

    /// Each package's revision: kept while its digest is the same, moved on by one when
    /// the digest moved, whether or not the commit did, and independent of the others.
    #[test]
    fn a_package_revision_moves_with_its_own_inputs() {
        let mut prev = package_lock();
        prev.userspace[0].revision = 2;
        prev.userspace[1].revision = 3;
        prev.ffmpeg.as_mut().unwrap().revision = 4;
        prev.kmods[0].revision = 5;
        prev.apps[0].revision = 6;
        let carried = |edit: &dyn Fn(&mut Lock)| {
            let mut next = package_lock();
            edit(&mut next);
            next.carry_package_revisions(&prev);
            [
                next.userspace[0].revision,
                next.userspace[1].revision,
                next.ffmpeg.unwrap().revision,
                next.kmods[0].revision,
                next.apps[0].revision,
            ]
        };
        let moved = "1".repeat(64);
        assert_eq!(carried(&|_| {}), [2, 3, 4, 5, 6]);
        assert_eq!(
            carried(&|l| l.userspace[1].inputs_sha256 = moved.clone()),
            [2, 4, 4, 5, 6]
        );
        assert_eq!(
            carried(&|l| l.ffmpeg.as_mut().unwrap().inputs_sha256 = moved.clone()),
            [2, 3, 5, 5, 6]
        );
        assert_eq!(
            carried(&|l| l.kmods[0].inputs_sha256 = moved.clone()),
            [2, 3, 4, 6, 6]
        );
        assert_eq!(
            carried(&|l| l.apps[0].inputs_sha256 = moved.clone()),
            [2, 3, 4, 5, 7]
        );
        // The trees are matched by name, so their order in the lock says nothing.
        assert_eq!(carried(&|l| l.userspace.swap(0, 1)), [3, 2, 4, 5, 6]);
    }

    /// A replaced lock's package revisions are taken over before its epoch, so an update
    /// that moved nothing keeps both, whatever revision the packages had reached.
    #[test]
    fn following_a_lock_keeps_its_package_revisions_and_its_epoch() {
        let mut prev = package_lock();
        prev.ffmpeg.as_mut().unwrap().revision = 4;
        prev.kmods[0].revision = 5;
        let mut next = package_lock();
        next.rootfs.as_mut().unwrap().source_date_epoch = 1_800_000_000;
        next.follow(&prev);
        assert_eq!(next, prev);

        let mut moved = package_lock();
        moved.kmods[0].inputs_sha256 = "1".repeat(64);
        moved.rootfs.as_mut().unwrap().source_date_epoch = 1_800_000_000;
        moved.follow(&prev);
        assert_eq!(moved.kmods[0].revision, 6);
        let epoch = moved.rootfs.unwrap().source_date_epoch;
        assert_eq!(epoch, 1_800_000_000);
    }

    /// A ref that states another release starts again at 1, since the release orders the
    /// two versions. A userspace tree's version does not come from its ref, so its
    /// revision goes on. A pin the last lock does not have starts at 1.
    #[test]
    fn a_new_release_starts_the_revision_again_where_the_ref_is_the_version() {
        let mut prev = package_lock();
        for pin in &mut prev.userspace {
            pin.revision = 9;
        }
        prev.ffmpeg.as_mut().unwrap().revision = 9;
        prev.kmods[0].revision = 9;
        prev.apps[0].revision = 9;
        let mut next = package_lock();
        let moved = "1".repeat(64);
        next.userspace[0].reference = "v2.0".into();
        next.userspace[0].inputs_sha256 = moved.clone();
        next.userspace[1].name = "other".into();
        let ffmpeg = next.ffmpeg.as_mut().unwrap();
        ffmpeg.base.reference = "n9.2".into();
        ffmpeg.inputs_sha256 = moved.clone();
        // Neither ref states a release, so both versions start with `0`.
        next.kmods[0].reference = "a".repeat(40);
        next.kmods[0].inputs_sha256 = moved.clone();
        next.apps[0].reference = "v12.2".into();
        next.apps[0].inputs_sha256 = moved;
        next.carry_package_revisions(&prev);
        assert_eq!(next.userspace[0].revision, 10);
        assert_eq!(next.userspace[1].revision, 1);
        assert_eq!(next.ffmpeg.unwrap().revision, 1);
        assert_eq!(next.kmods[0].revision, 10);
        assert_eq!(next.apps[0].revision, 1);
    }

    /// Each package a re-pin produces sorts after the one it replaces, by dpkg's own
    /// ordering. The steps are a setting that moved with no pin, a branch that moved to
    /// a commit whose hash sorts lower, a commit in place of a branch, and a release over
    /// its prerelease, with the revision past 9 on the way.
    #[test]
    fn each_re_pinned_package_sorts_after_the_last() {
        use crate::debdep::compare_versions;
        use crate::version::source_deb_version;
        let version = |l: &Lock| {
            let pin = &l.kmods[0];
            source_deb_version(&pin.reference, &pin.commit, pin.revision)
        };
        let mut prev = package_lock();
        prev.kmods[0].commit = "f".repeat(40);
        prev.kmods[0].revision = 8;
        let bare = "0".repeat(40);
        let steps: [(&str, &str); 6] = [
            ("main", &"f".repeat(40)),
            ("main", &"1".repeat(40)),
            (&bare, &bare),
            ("v1.0-rc1", &"e".repeat(40)),
            ("v1.0", &"d".repeat(40)),
            ("v1.0", &"c".repeat(40)),
        ];
        for (n, (reference, commit)) in steps.into_iter().enumerate() {
            let mut next = package_lock();
            let pin = &mut next.kmods[0];
            pin.reference = reference.into();
            pin.commit = commit.into();
            pin.inputs_sha256 = format!("{:064x}", n + 1);
            next.carry_package_revisions(&prev);
            let (was, now) = (version(&prev), version(&next));
            assert_eq!(
                compare_versions(&was, &now),
                std::cmp::Ordering::Less,
                "{was} -> {now}"
            );
            prev = next;
        }
        assert_eq!(version(&prev), "1.0-2");
    }

    /// The revision and digest are required in every table that has them: a lock without
    /// one describes a package whose version nothing fixes.
    #[test]
    fn a_package_pin_without_its_revision_or_digest_is_refused() {
        let text = package_lock().to_toml_string().unwrap();
        for table in ["[[userspace]]", "[ffmpeg]", "[[kmods]]", "[[apps]]"] {
            let start = text
                .find(table)
                .unwrap_or_else(|| panic!("{table}: {text}"));
            let digest = format!("inputs_sha256 = \"{}\"\n", "0".repeat(64));
            for (line, field) in [("revision = 1\n", "revision"), (&digest, "inputs_sha256")] {
                let at = start + text[start..].find(line).unwrap();
                let without = format!("{}{}", &text[..at], &text[at + line.len()..]);
                let err = Lock::from_toml_str(&without, "t").unwrap_err().to_string();
                assert!(err.contains(field), "{table} {field}: {err}");
            }
        }
        let short = text.replacen(&"0".repeat(64), "short", 1);
        assert!(Lock::from_toml_str(&short, "t").is_err());
    }

    /// Each package a re-pin produces sorts after the one it replaces, by dpkg's own
    /// ordering: a new revision under one upstream version, past revision 9, a
    /// prerelease to its release, a new BL31 and a new u-boot release, under either
    /// provider. A re-pin that reset to revision 1 under one upstream version would be
    /// read by apt as a downgrade, and one that kept the revision as the same package.
    #[test]
    fn each_re_pinned_uboot_package_sorts_after_the_last() {
        use crate::debdep::compare_versions;
        use std::cmp::Ordering;
        let chain = |mut prev: Lock, steps: &[&dyn Fn(&mut Lock)]| {
            for step in steps {
                let mut next = prev.clone();
                next.uboot.as_mut().unwrap().revision = 1;
                step(&mut next);
                next.carry_uboot_revision(&prev);
                let (was, now) = (
                    prev.uboot_deb_version().unwrap(),
                    next.uboot_deb_version().unwrap(),
                );
                assert_eq!(
                    compare_versions(&was, &now),
                    Ordering::Less,
                    "{was} -> {now}"
                );
                prev = next;
            }
        };
        let ddr = |l: &mut Lock| {
            l.blobs.as_mut().unwrap().tpl =
                Some(blob("rk3588_ddr_lp4_2112MHz_lp5_2400MHz_v1.25.bin", '2'))
        };
        let mut rc = uboot_lock();
        rc.uboot.as_mut().unwrap().reference = "v2026.10-rc1".into();
        chain(
            rc,
            &[
                &ddr,
                &|l| l.uboot.as_mut().unwrap().reference = "v2026.10".into(),
                &|l| l.blobs.as_mut().unwrap().atf = Some(blob("rk3588_bl31_v1.57.elf", '0')),
                &|l| l.uboot.as_mut().unwrap().commit = "d".repeat(40),
                &|l| l.uboot.as_mut().unwrap().reference = "v2027.01".into(),
            ],
        );
        let mut tfa_rc = uboot_tfa_lock();
        tfa_rc.tfa.as_mut().unwrap().reference = "v2.16-rc0".into();
        chain(
            tfa_rc,
            &[
                &|l| l.tfa.as_mut().unwrap().commit = "f".repeat(40),
                &|l| l.tfa.as_mut().unwrap().reference = "v2.16.0".into(),
                &ddr,
                &|l| l.uboot.as_mut().unwrap().reference = "v2027.01".into(),
            ],
        );
        // Revisions order numerically, not as text.
        let mut nine = uboot_lock();
        nine.uboot.as_mut().unwrap().revision = 9;
        chain(nine, &[&ddr]);
    }

    /// The revision and digest are required: a `[uboot]` table without them describes
    /// a package whose version nothing fixes, so it is refused at parse.
    #[test]
    fn a_uboot_pin_without_its_revision_or_digest_is_refused() {
        let text = base_lock().to_toml_string().unwrap();
        let digest = format!("config_sha256 = \"{}\"\n", "9".repeat(64));
        assert!(text.contains(&digest), "{text}");
        for (from, to) in [
            (digest.as_str(), ""),
            (digest.as_str(), "config_sha256 = \"short\"\n"),
        ] {
            let bad = text.replacen(from, to, 1);
            assert!(Lock::from_toml_str(&bad, "t").is_err(), "{bad}");
        }
        let uboot_table = text.find("[uboot]").unwrap();
        let revision = uboot_table + text[uboot_table..].find("revision = 1\n").unwrap();
        let without = format!(
            "{}{}",
            &text[..revision],
            &text[revision + "revision = 1\n".len()..]
        );
        let err = Lock::from_toml_str(&without, "t").unwrap_err().to_string();
        assert!(err.contains("revision"), "{err}");
    }

    /// An update that moves no pin keeps the epoch, and one that moves any pin takes
    /// the new update's time. The epoch is not itself a pin, so two locks differing
    /// only in it count as unmoved.
    #[test]
    fn the_rootfs_epoch_is_kept_until_a_pin_moves() {
        let prev = base_lock();
        let mut next = base_lock();
        next.rootfs.as_mut().unwrap().source_date_epoch = 1_800_000_000;
        next.keep_source_date_epoch(&prev);
        assert_eq!(
            next.rootfs.as_ref().unwrap().source_date_epoch,
            1_790_347_034
        );

        // The `patches` repository moved, and nothing the build applies did.
        let mut unrelated = base_lock();
        unrelated.patches.as_mut().unwrap().commit = "e".repeat(40);
        unrelated.rootfs.as_mut().unwrap().source_date_epoch = 1_800_000_000;
        unrelated.keep_source_date_epoch(&prev);
        assert_eq!(
            unrelated.rootfs.as_ref().unwrap().source_date_epoch,
            1_790_347_034
        );

        let mut moved = base_lock();
        moved.kernel.as_mut().unwrap().commit = "e".repeat(40);
        moved.rootfs.as_mut().unwrap().source_date_epoch = 1_800_000_000;
        moved.keep_source_date_epoch(&prev);
        assert_eq!(
            moved.rootfs.as_ref().unwrap().source_date_epoch,
            1_800_000_000
        );
    }

    /// The epoch is required: a lock without it describes a rootfs whose times nothing
    /// fixes, so it is refused at parse rather than built.
    /// A lock at revision 2 that is resolved again to the same pins stays at revision 2
    /// and keeps its epoch. A fragment edit moves the revision and the epoch with it.
    #[test]
    fn a_lock_resolved_again_to_the_same_pins_is_the_same_lock() {
        let mut prev = crate::testsupport::full_lock();
        prev.kernel.as_mut().unwrap().revision = 2;
        prev.uboot.as_mut().unwrap().revision = 3;
        let mut next = crate::testsupport::full_lock();
        next.rootfs.as_mut().unwrap().source_date_epoch += 60;
        let resolved = next.clone();
        next.follow(&prev);
        assert_eq!(next, prev);

        let mut edited = resolved.clone();
        edited.kernel.as_mut().unwrap().config_sha256 = "0".repeat(64);
        edited.follow(&prev);
        assert_eq!(edited.kernel.as_ref().unwrap().revision, 3);
        assert_eq!(
            edited.rootfs.as_ref().unwrap().source_date_epoch,
            resolved.rootfs.as_ref().unwrap().source_date_epoch
        );
    }

    #[test]
    fn a_rootfs_pin_without_an_epoch_is_refused() {
        let text = base_lock().to_toml_string().unwrap();
        assert!(text.contains("source_date_epoch = 1790347034"), "{text}");
        let without = text.replace("source_date_epoch = 1790347034\n", "");
        let err = toml::from_str::<Lock>(&without).unwrap_err().to_string();
        assert!(err.contains("source_date_epoch"), "{err}");
    }

    /// A `dotnet-deb` app pin with every table filled: the patches it applies and
    /// the packaging, SDK and NuGet pins.
    fn dotnet_app_pin() -> AppPin {
        AppPin {
            name: "jellyfin".into(),
            source: "https://example.invalid/jellyfin.git".into(),
            reference: "v12.1".into(),
            commit: "8".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: Some(applied(&["jellyfin"], &"9".repeat(64))),
            dotnet: Some(DotnetPins {
                packaging: GitPin {
                    source: "https://example.invalid/jellyfin-packaging.git".into(),
                    reference: "v12.1-202609142034".into(),
                    commit: "d".repeat(40),
                },
                sdk: crate::model::DotnetSdk {
                    version: "10.0.401".into(),
                    sha512: [("amd64".to_string(), "e".repeat(128))]
                        .into_iter()
                        .collect(),
                },
                nuget: NugetPin {
                    manifest: "forky+jellyfin.jellyfin.nuget.lock".into(),
                    manifest_sha256: "f".repeat(64),
                },
            }),
        }
    }

    /// An app's pins survive the committed form intact, table by table, and a
    /// malformed sidecar digest or filename fails at the parse boundary.
    #[test]
    fn an_app_pin_round_trips_and_its_sidecar_pin_is_shape_checked() {
        let mut lock = base_lock();
        lock.apps = vec![dotnet_app_pin()];
        let text = lock.to_toml_string().unwrap();
        for table in [
            "[[apps]]",
            "[apps.patches]",
            "[apps.dotnet.packaging]",
            "[apps.dotnet.sdk.sha512]",
            "[apps.dotnet.nuget]",
        ] {
            assert!(text.contains(table), "missing {table} in:\n{text}");
        }
        assert_eq!(Lock::from_toml_str(&text, "t").unwrap(), lock);

        let bad_digest = text.replace(&"f".repeat(64), "not-a-digest");
        assert!(Lock::from_toml_str(&bad_digest, "t").is_err());
        let bad_name = text.replace(
            "forky+jellyfin.jellyfin.nuget.lock",
            "../elsewhere.nuget.lock",
        );
        assert!(Lock::from_toml_str(&bad_name, "t").is_err());
    }

    #[test]
    fn pinned_commits_covers_every_source_axis() {
        // The liveness set a commit-addressed cache is swept against, so an axis
        // missing here is a live checkout deleted. Asserted against the full fixture
        // rather than a hand-listed subset: every axis that contains a commit must
        // appear, whichever gate happens to fetch it today.
        let mut lock = base_lock();
        lock.kmods = vec![PackagePin {
            name: "aic8800".into(),
            source: "https://example.invalid/aic8800.git".into(),
            reference: "main".into(),
            commit: "7".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: None,
        }];
        lock.apps = vec![dotnet_app_pin()];
        // A TF-A BL31 in place of the rkbin one, so the TF-A tree is a commit too.
        lock.blobs.as_mut().unwrap().atf = None;
        lock.tfa = Some(tfa_pin());
        lock.blobs.as_mut().unwrap().commit = "f".repeat(40);
        let pinned = lock.pinned_commits();
        let expected: std::collections::BTreeSet<String> = [
            "a", // kernel
            "b", // patches
            "c", // u-boot
            "e", // TF-A
            "f", // rkbin
            "1", "2", "3", // userspace
            "4", // ffmpeg base
            "5", // ffmpeg rockchip provenance
            "7", // kmod
            "8", // app
            "d", // app packaging
        ]
        .iter()
        .map(|c| c.repeat(40))
        .collect();
        let got: std::collections::BTreeSet<String> =
            pinned.iter().map(|c| (*c).to_string()).collect();
        assert_eq!(got, expected);
    }

    /// Over every shipped lock, the liveness set is every `commit` its text states. The
    /// text is read as plain TOML, so an axis the enumeration misses is a difference here.
    /// Each row of a git tree also has the clone URL its commit means something in.
    #[test]
    fn every_commit_a_shipped_lock_states_is_pinned() {
        fn commits(value: &toml::Value, out: &mut std::collections::BTreeSet<String>) {
            match value {
                toml::Value::Table(table) => {
                    for (key, value) in table {
                        match value.as_str().filter(|_| key == "commit") {
                            Some(commit) => drop(out.insert(commit.to_string())),
                            None => commits(value, out),
                        }
                    }
                }
                toml::Value::Array(items) => items.iter().for_each(|v| commits(v, out)),
                _ => {}
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes");
        let mut checked = 0;
        for device in std::fs::read_dir(root).unwrap() {
            let device = device.unwrap().path();
            for entry in std::fs::read_dir(device).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if !name.ends_with(".lock")
                    || name.ends_with(".pkgs.lock")
                    || crate::nuget::is_sidecar_name(&name)
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lock = Lock::from_toml_str(&text, &name).unwrap();
                let mut stated = std::collections::BTreeSet::new();
                commits(&toml::from_str(&text).unwrap(), &mut stated);
                assert_eq!(lock.pinned_commits(), stated, "{}", path.display());
                for pin in lock.source_pins() {
                    assert_eq!(
                        pin.git().is_some(),
                        !matches!(pin.kind, PinKind::AppSdk(_) | PinKind::AppNuget(_)),
                        "{name}: {}",
                        pin.kind
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 20, "only {checked} locks were found to check");
    }

    /// The GPU firmware's commit addresses the same blob cache the rkbin one does.
    #[test]
    fn the_gpu_firmware_commit_is_pinned() {
        let mut lock = base_lock();
        lock.blobs = None;
        lock.uboot = None;
        lock.gpu_firmware = Some(gpu_firmware_pin());
        assert!(lock.pinned_commits().contains("9".repeat(40).as_str()));
    }

    /// A GPU firmware pin as `update` writes one.
    fn gpu_firmware_pin() -> GpuFirmwarePin {
        GpuFirmwarePin {
            source: "https://github.com/raspberrypi/firmware.git".into(),
            reference: "1.20260915".into(),
            commit: "9".repeat(40),
            files: vec![
                format!("bootcode.bin@sha256:{}", "1".repeat(64)),
                format!("start.elf@sha256:{}", "2".repeat(64)),
            ],
        }
    }

    /// The table round-trips through the committed form, and a hand-edited one that
    /// pins no file, a file twice, or a malformed pin fails at the parse; so does a
    /// lock that pins both boot firmwares.
    #[test]
    fn a_gpu_firmware_pin_round_trips_and_its_shape_is_enforced() {
        let mut lock = base_lock();
        lock.blobs = None;
        lock.uboot = None;
        lock.tfa = None;
        lock.gpu_firmware = Some(gpu_firmware_pin());
        let text = lock.to_toml_string().unwrap();
        assert!(text.contains("[gpu_firmware]"), "{text}");
        assert_eq!(Lock::from_toml_str(&text, "x").unwrap(), lock);

        let pin = |files: &str| {
            let mut t = text.clone();
            let start = t.find("files = [").unwrap();
            let end = start + t[start..].find(']').unwrap() + 1;
            t.replace_range(start..end, files);
            Lock::from_toml_str(&t, "x")
        };
        let ok = format!("files = [\"start.elf@sha256:{}\"]", "2".repeat(64));
        assert!(pin(&ok).is_ok());
        for bad in [
            "files = []".to_string(),
            format!(
                "files = [\"start.elf@sha256:{h}\", \"start.elf@sha256:{h}\"]",
                h = "2".repeat(64)
            ),
            "files = [\"start.elf\"]".to_string(),
            format!("files = [\"boot/start.elf@sha256:{}\"]", "2".repeat(64)),
        ] {
            assert!(pin(&bad).is_err(), "{bad}");
        }

        let mut both = lock.clone();
        both.blobs = base_lock().blobs;
        both.tfa = base_lock().tfa;
        let text = both.to_toml_string().unwrap();
        assert!(matches!(
            Lock::from_toml_str(&text, "x"),
            Err(crate::ConfigError::LockShape { .. })
        ));
    }

    #[test]
    fn a_lock_that_fetches_nothing_pins_no_commits() {
        // The C201 shape (distro kernel, depthcharge, no blobs): the rootfs pin is a
        // content hash, not a commit, so the sweep must not read it as liveness for a
        // checkout directory that happens to share its hex shape.
        let lock = Lock {
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            ..Default::default()
        };
        assert!(lock.pinned_commits().is_empty());
    }

    #[test]
    fn a_distro_kernel_depthcharge_lock_pins_only_the_rootfs() {
        // The C201 shape: Debian's own kernel package, a boot method that compiles no
        // u-boot, and no rkbin blobs. Nothing is fetched from git and nothing is
        // compiled, so the only thing there *is* to pin is the package set — and the
        // committed lock says exactly that, rather than containing three tables of
        // provenance for dependencies the build does not have.
        let lock = Lock {
            rootfs: Some(RootfsPin {
                distro: "debian".into(),
                suite: "forky".into(),
                manifest_sha256: None,
                source_date_epoch: 1_790_347_034,
            }),
            ..Default::default()
        };
        let text = lock.to_toml_string().unwrap();
        for absent in [
            "[kernel]",
            "[patches]",
            "[uboot]",
            "[blobs]",
            "[userspace",
            "[ffmpeg",
        ] {
            assert!(
                !text.contains(absent),
                "a distro-kernel depthcharge lock must omit {absent}:\n{text}"
            );
        }
        assert!(text.contains("[rootfs]"));
        // And it round-trips: every omitted table reads back as an absence, not a
        // default-constructed pin.
        assert_eq!(toml::from_str::<Lock>(&text).unwrap(), lock);
    }

    #[test]
    fn a_no_patch_kernels_lock_omits_the_patches_table() {
        // A build that applies no series pins no `patches` commit: the committed
        // lock has no `[patches]` table at all, and round-trips back to `None` rather
        // than to a placeholder pin.
        let mut lock = base_lock();
        lock.patches = None;
        lock.kernel.as_mut().unwrap().patches = None;
        lock.uboot.as_mut().unwrap().patches = None;
        let text = lock.to_toml_string().unwrap();
        assert!(
            !text.contains("patches"),
            "no-patch lock must omit the table entirely:\n{text}"
        );
        assert_eq!(toml::from_str::<Lock>(&text).unwrap(), lock);
        // A lock that does pin a series still writes the table.
        let with = base_lock().to_toml_string().unwrap();
        assert!(with.contains("[patches]"));
        assert!(with.contains("series = [\"rk3588-accel\"]"));
    }

    #[test]
    fn kmods_roundtrip_and_omit_the_table_when_empty() {
        // An empty `kmods` writes no `[[kmods]]` array (skip_serializing_if) and reads
        // back as an empty vec, not a placeholder.
        let empty = base_lock().to_toml_string().unwrap();
        assert!(
            !empty.contains("[[kmods]]"),
            "empty kmods must omit the array:\n{empty}"
        );
        assert!(toml::from_str::<Lock>(&empty).unwrap().kmods.is_empty());

        // A pinned module writes a `[[kmods]]` entry that round-trips exactly, including
        // the TOML `ref` key mapping onto `reference`.
        let mut lock = base_lock();
        lock.kmods = vec![PackagePin {
            name: "aic8800".into(),
            source: "https://github.com/radxa-pkg/aic8800.git".into(),
            reference: "main".into(),
            commit: "6".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: None,
        }];
        let text = lock.to_toml_string().unwrap();
        assert!(text.contains("[[kmods]]"));
        assert!(text.contains("name = \"aic8800\""));
        assert!(text.contains("ref = \"main\""));
        assert_eq!(toml::from_str::<Lock>(&text).unwrap(), lock);
    }

    #[test]
    fn a_kmod_pin_with_a_non_sha_commit_is_rejected() {
        // A `[[kmods]]` commit is shape-checked at parse like every other pin, so a
        // hand-edited value never gets into the git argv.
        let mut lock = base_lock();
        lock.kmods = vec![PackagePin {
            name: "aic8800".into(),
            source: "https://github.com/radxa-pkg/aic8800.git".into(),
            reference: "main".into(),
            commit: "6".repeat(40),
            revision: 1,
            inputs_sha256: "0".repeat(64),
            patches: None,
        }];
        let text = lock.to_toml_string().unwrap();
        let bad = text.replacen(
            &format!("commit = \"{}\"", "6".repeat(40)),
            "commit = \"nope\"",
            1,
        );
        assert_ne!(text, bad, "fixture must contain the kmod commit");
        assert!(
            toml::from_str::<Lock>(&bad).is_err(),
            "a non-sha kmod commit must be rejected"
        );
    }

    #[test]
    fn deserialize_rejects_a_non_sha_commit() {
        // A lock whose kernel commit is not a full 40-hex sha is refused at parse
        // time, so a malformed/hand-edited value never gets into the git argv.
        let text = base_lock().to_toml_string().unwrap();
        let tampered = text.replacen(
            &format!("commit = \"{}\"", "a".repeat(40)),
            "commit = \"-o=evil\"",
            1,
        );
        assert!(
            toml::from_str::<Lock>(&tampered).is_err(),
            "a non-sha commit must be rejected at deserialize"
        );
        // An uppercase sha is accepted but canonicalized to git's lowercase form.
        let upper = text.replacen(
            &format!("commit = \"{}\"", "a".repeat(40)),
            &format!("commit = \"{}\"", "A".repeat(40)),
            1,
        );
        let back: Lock = toml::from_str(&upper).unwrap();
        assert_eq!(back.kernel.unwrap().commit, "a".repeat(40));
    }

    #[test]
    fn deserialize_rejects_malformed_blob_and_manifest_shapes() {
        // Every content-pin field is shape-checked at the parse boundary, so a
        // hand-edited lock fails here, naming the field, rather than misbehaving
        // downstream where the value is joined into paths or compared against
        // hashes.
        let good = base_lock().to_toml_string().unwrap();
        let atf = format!("atf@sha256:{}", "0".repeat(64));
        assert!(good.contains(&atf), "fixture must contain the expected pin");
        for (from, to, why) in [
            // No separator at all.
            (atf.clone(), "atf-no-separator".to_string(), "separator"),
            // Digest too short / wrong case.
            (
                atf.clone(),
                format!("atf@sha256:{}", "0".repeat(63)),
                "64 lowercase hex",
            ),
            (
                atf.clone(),
                format!("atf@sha256:{}", "A".repeat(64)),
                "64 lowercase hex",
            ),
            // Filename with a path separator.
            (
                atf.clone(),
                format!("../atf@sha256:{}", "0".repeat(64)),
                "names a file that",
            ),
            // The rule config names a blob by, so a pin can hold nothing else.
            (
                atf.clone(),
                format!("..@sha256:{}", "0".repeat(64)),
                "names a file that",
            ),
            // What a series comes to is a digest too.
            (
                format!("sha256 = \"{}\"", "a".repeat(64)),
                format!("sha256 = \"{}\"", "a".repeat(63)),
                "64 lowercase hex",
            ),
        ] {
            let bad = good.replacen(&from, &to, 1);
            assert_ne!(good, bad, "case failed to modify the fixture: {to}");
            let err = toml::from_str::<Lock>(&bad).unwrap_err().to_string();
            assert!(err.contains(why), "expected '{why}' in: {err}");
        }
        // manifest_sha256, when present, must be 64 lowercase hex too.
        let with_digest = good.replacen(
            "suite = \"forky\"",
            "suite = \"forky\"\nmanifest_sha256 = \"DEADBEEF\"",
            1,
        );
        let err = toml::from_str::<Lock>(&with_digest)
            .unwrap_err()
            .to_string();
        assert!(err.contains("64 lowercase hex"), "{err}");
    }

    #[test]
    fn lock_without_snapshot_omits_the_table() {
        let lock = base_lock();
        let text = lock.to_toml_string().unwrap();
        // The reserved/optional fields collapse out of the committed form when
        // unset, so the shipped lock stays minimal until a mechanism populates them.
        assert!(
            !text.contains("[snapshot]") && !text.contains("snapshot ="),
            "committed lock must not emit a snapshot table when None:\n{text}"
        );
        assert!(
            !text.contains("extra_debs"),
            "empty extra_debs must be omitted:\n{text}"
        );
        assert!(
            !text.contains("manifest_sha256"),
            "unset manifest_sha256 must be omitted:\n{text}"
        );
        let back: Lock = toml::from_str(&text).unwrap();
        assert_eq!(back.snapshot, None);
        assert!(back.extra_debs.is_empty());
        assert_eq!(back.rootfs.as_ref().unwrap().manifest_sha256, None);
        assert_eq!(lock, back);
    }

    #[test]
    fn base_build_lock_omits_the_media_accel_tables() {
        // A recipe with no `requires_media_accel` feature builds no userspace/ffmpeg
        // nodes, so `update` writes no pins for them. The committed lock must omit
        // both tables entirely (not empty tables) and round-trip back to `None`.
        let mut lock = base_lock();
        lock.userspace = Vec::new();
        lock.ffmpeg = None;
        let text = lock.to_toml_string().unwrap();
        assert!(
            !text.contains("[userspace") && !text.contains("[ffmpeg"),
            "base-build lock must not emit media-accel tables:\n{text}"
        );
        let back: Lock = toml::from_str(&text).unwrap();
        assert!(back.userspace.is_empty());
        assert_eq!(back.ffmpeg, None);
        assert_eq!(lock, back);
    }

    #[test]
    fn bl32_blob_pin_round_trips_and_is_omitted_when_absent() {
        // BL31-only build (RK3588/RK1): no bl32 key in the committed form, parses
        // back to None, and an older lock written without the key still loads.
        let lock = base_lock();
        assert_eq!(lock.blobs.as_ref().unwrap().bl32, None);
        let text = lock.to_toml_string().unwrap();
        assert!(
            !text.contains("bl32"),
            "absent bl32 must be omitted:\n{text}"
        );
        assert_eq!(
            toml::from_str::<Lock>(&text).unwrap().blobs.unwrap().bl32,
            None
        );

        // OP-TEE build (RK3576): the pin is present and survives the round-trip.
        let mut with = base_lock();
        with.blobs.as_mut().unwrap().bl32 = Some("rk3576_bl32_v1.08.bin@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
        let text = with.to_toml_string().unwrap();
        assert!(text.contains("bl32 = \"rk3576_bl32_v1.08.bin@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\""));
        assert_eq!(toml::from_str::<Lock>(&text).unwrap(), with);
    }
}
