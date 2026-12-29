//! Patch-series model: a version-scoped manifest — `series/<name>.toml` in the
//! `patches` repo — declaring the range a series targets plus ordered per-tree patch
//! lists.
//!
//! Most series belong to a kernel and are scoped by the kernel version. A series an
//! application applies (its `app` and `app_packaging` scopes) is scoped by the
//! application's version instead, through `applies_to_app`.
//!
//! A series belongs to a *kernel definition*, not a device. A series that applies to
//! one kernel version will not apply to another, so the series lives with the kernel
//! it belongs to. Supporting a new kernel version means authoring a new series. Old
//! series stay so old kernels keep building.
//!
//! A pin lists one or more series and [`SeriesSet`] composes them. It loads each one,
//! gates it against the version under test, and concatenates the patches it selects.
//! Every command that applies or measures a series goes through it.
//!
//! Pure: parsing plus version-range matching only. Fetching the patches repo and
//! running `git am` are engine side effects. The version match here is the
//! *declared intent* (`applies_to_kernel`). The engine's verify-applies gate is
//! the *enforcement*.

use crate::error::ConfigError;
use semver::{Version, VersionReq};
use serde::Deserialize;
use std::path::Path;
use std::str::FromStr;

/// The `uboot_series` value that selects u-boot without patches on a board whose
/// `supported_uboot_series` lists some. Such a build's lock records no
/// `[uboot_patches]` table. A kernel definition needs no such value: its `patch_series`
/// is a list, and an empty one applies nothing.
///
/// The spelling is config-facing. [`patch_series`] maps it to the `None` the rest of
/// the code reasons about, so no other module compares against this string.
pub const NO_PATCH_SERIES: &str = "none";

/// Interpret an authored u-boot series: `None` for the [`NO_PATCH_SERIES`] sentinel,
/// `Some(name)` for a real series in the `patches` repo.
///
/// Resolution calls this, so an absent series flows through
/// [`ResolvedRkbinBoot`](crate::model::ResolvedRkbinBoot) and the lock as a typed absence
/// rather than a magic string.
pub fn patch_series(authored: &str) -> Option<&str> {
    (authored != NO_PATCH_SERIES).then_some(authored)
}

/// How a kernel version is matched against a declared range.
///
/// The distinction exists only for prereleases. By semver's rule a prerelease never
/// satisfies a range whose bounds contain none, so `7.2.0-rc3` does not match
/// `">=7.0, <7.2"`. It separately does not match `">=7.2"` either, which leaves an RC
/// matched by nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeMatch {
    /// Release-strict: a prerelease matches only a range that includes one explicitly.
    /// This is what a **build** uses. A series' declared envelope is a claim about
    /// released kernels, and quietly building an RC against it would overstate it.
    Release,
    /// Candidate: a prerelease is matched as its base release (`7.2.0-rc3` is read
    /// as `7.2.0`). This is what **candidate verification** uses, where an RC is
    /// precisely the tree the question is about.
    Candidate,
}

/// One entry in a series' ordered scope list.
///
/// Bare string or table. The version-insensitive majority therefore stay one-liners,
/// and only the volatile few contain a range:
///
/// ```toml
/// kernel = [
///   "media-accel/kernel/040-vdpu381-multicore-v1-curated.patch",
///   { path = "rocket/084-rocket-drv-fix-bo-mm-uaf.patch", kernels = "<7.3" },
/// ]
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchEntry {
    /// A bare path: applies to every kernel the series' envelope allows.
    Always(String),
    /// A path narrowed to its own kernel range, intersected with the envelope.
    Ranged(RangedPatch),
}

// Manual `Deserialize` rather than `#[serde(untagged)]`, as for `KernelSource` and
// `Keymap`: an untagged enum ignores unknown fields regardless of
// `deny_unknown_fields`, and a table that matches no variant gives an opaque "did not
// match any variant" rather than naming the offending key. `series.toml` lives in the
// `patches` repo and is hand-authored, so it is exactly the file that earns a precise
// error. Dispatching on the TOML value kind — string → `Always`, table → the
// `deny_unknown_fields` `RangedPatch` — makes a typo (`{ path, kernel }`) say so.
impl<'de> Deserialize<'de> for PatchEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct EntryVisitor;

        impl<'de> serde::de::Visitor<'de> for EntryVisitor {
            type Value = PatchEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a patch entry: a path string or a { path, kernels } table")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<PatchEntry, E> {
                Ok(PatchEntry::Always(v.to_string()))
            }

            fn visit_map<A>(self, map: A) -> Result<PatchEntry, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                RangedPatch::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(PatchEntry::Ranged)
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

/// A [`PatchEntry`] containing its own kernel range.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangedPatch {
    /// Patches-repo-relative path, as a bare entry would spell it.
    pub path: String,
    /// Semver requirement narrowing this patch within the series' envelope
    /// (e.g. `"<7.3"` for one upstreamed at 7.3, `">=7.2"` for a successor).
    pub kernels: String,
}

impl PatchEntry {
    /// The patches-repo-relative path, whichever form the entry was written in.
    pub fn path(&self) -> &str {
        match self {
            PatchEntry::Always(p) => p,
            PatchEntry::Ranged(r) => &r.path,
        }
    }

    /// This entry's own kernel range, or `None` for a bare path ("always").
    pub fn kernels(&self) -> Option<&str> {
        match self {
            PatchEntry::Always(_) => None,
            PatchEntry::Ranged(r) => Some(&r.kernels),
        }
    }

    /// True when this entry is selected for `kernel_version`. A bare entry always is.
    /// A ranged one is selected when its range matches under `mode`.
    ///
    /// `series` is the owner to report in the error message, and has no other use.
    pub fn selected(
        &self,
        series: &str,
        kernel_version: &str,
        mode: RangeMatch,
    ) -> Result<bool, ConfigError> {
        match self.kernels() {
            None => Ok(true),
            Some(range) => matches_range(series, range, kernel_version, mode),
        }
    }
}

/// A patch series manifest (`series/<name>.toml`).
///
/// Each scope list is an ordered sequence of [`PatchEntry`], and the list — not the
/// filename prefixes — is the authoritative apply order. A single tree's list can
/// span scopes. The `kernel` list interleaves `media-accel/kernel/*` and `rocket/*`
/// patches in one apply sequence, so a `rocket` patch can fall between two
/// `media-accel` patches. The engine applies each list to its corresponding source
/// tree via `git am --3way`.
///
/// Two ranges gate a build. [`applies_to_kernel`](Self::applies_to_kernel) is the
/// series' overall envelope, and each entry can narrow itself further within it.
/// Both express *declared intent*. The engine's `git am` pass is the enforcement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchSeries {
    /// Version range the kernel-family scopes (`kernel`/`ffmpeg`/`userspace`) target,
    /// as a semver requirement (e.g. `">=7.0, <7.2"`), matched against the resolved
    /// kernel's release version. `None` (omitted) means those scopes apply to any
    /// kernel. That is the shape a series which patches only u-boot takes, since it
    /// makes no kernel claim. Gated per build by
    /// [`ensure_applies`](Self::ensure_applies), as are the two ranges below.
    #[serde(default)]
    pub applies_to_kernel: Option<String>,
    /// Version range the `uboot` scope targets, matched against the resolved u-boot's
    /// version (the boot method's `uboot_ref`, e.g. `v2026.04`) rather than the
    /// kernel's, since u-boot is its own axis. `None` means the u-boot series applies
    /// to any u-boot this series is built against.
    #[serde(default)]
    pub applies_to_uboot: Option<String>,
    /// Version range the `app` and `app_packaging` scopes target, matched against the
    /// application's own pinned ref (`v12.1`). An application is its own axis, just as
    /// u-boot is. `None` means those scopes apply to any version of the app that lists
    /// the series.
    #[serde(default)]
    pub applies_to_app: Option<String>,
    /// Kernel-tree patches, in apply order (can span the `media-accel` and
    /// `rocket` scopes).
    #[serde(default)]
    pub kernel: Vec<PatchEntry>,
    /// ffmpeg-tree patches, in apply order.
    #[serde(default)]
    pub ffmpeg: Vec<PatchEntry>,
    /// Userspace-tree (MPP/RGA) patches, in apply order.
    #[serde(default)]
    pub userspace: Vec<PatchEntry>,
    /// u-boot-tree patches, in apply order (empty for a series that makes no
    /// u-boot claim, such as a kernel-only fixes series).
    #[serde(default)]
    pub uboot: Vec<PatchEntry>,
    /// Application-tree patches, in apply order: the tree an app's own ref pins.
    #[serde(default)]
    pub app: Vec<PatchEntry>,
    /// Patches to the tree holding an application's Debian packaging, in apply order.
    #[serde(default)]
    pub app_packaging: Vec<PatchEntry>,
}

impl PatchSeries {
    /// The version-range envelope gating `scope`, if the series declares one.
    ///
    /// That is [`applies_to_kernel`](Self::applies_to_kernel) for the kernel-family
    /// scopes and [`applies_to_uboot`](Self::applies_to_uboot) for `uboot`. The two app
    /// scopes read [`applies_to_app`](Self::applies_to_app).
    ///
    /// `None` means the scope claims every version, so a report that prints the
    /// declared range writes that as `*`.
    pub fn envelope(&self, scope: Scope) -> Option<&str> {
        match scope {
            Scope::Uboot => self.applies_to_uboot.as_deref(),
            Scope::App | Scope::AppPackaging => self.applies_to_app.as_deref(),
            Scope::Kernel | Scope::Ffmpeg | Scope::Userspace => self.applies_to_kernel.as_deref(),
        }
    }

    /// Parse `scope`'s declared envelope into a [`VersionReq`], or `None` when the
    /// series declares none for it (that scope then applies to any version).
    ///
    /// Normalizes the range like every other read of one, so a zero-padded u-boot
    /// envelope parses the same here as it does in a match. Otherwise the
    /// unreachable-entry lint would reject a range the gate accepts.
    ///
    /// `series` is the owner to report in the error message, and has no other use.
    fn version_req(&self, series: &str, scope: Scope) -> Result<Option<VersionReq>, ConfigError> {
        self.envelope(scope)
            .map(|req| parse_req(series, req))
            .transpose()
    }

    /// True when `version` falls in the [envelope](Self::envelope) gating `scope`.
    /// Always true when that scope declares none.
    ///
    /// `version` is a kernel tag for the kernel-family scopes, a u-boot tag for `uboot`,
    /// and an app's pinned ref for the app scopes. It can
    /// be `v`-prefixed (`v7.1.1`) and can omit the patch component (`7.1` is read as
    /// `7.1.0`).
    pub fn applies_to_scope(
        &self,
        series: &str,
        scope: Scope,
        version: &str,
        mode: RangeMatch,
    ) -> Result<bool, ConfigError> {
        match self.envelope(scope) {
            None => Ok(true),
            Some(req) => matches_range(series, req, version, mode),
        }
    }

    /// The ordered paths of one [`Scope`] that apply to `kernel_version` — the
    /// series the engine actually feeds to `git am`.
    ///
    /// Entries whose own range excludes this kernel are filtered out. Order among
    /// the survivors is preserved. The envelope is *not* checked here, so this is purely
    /// the per-entry narrowing. [`SeriesSet::compose`] is the gated form.
    pub fn series_for(
        &self,
        scope: Scope,
        series: &str,
        kernel_version: &str,
        mode: RangeMatch,
    ) -> Result<Vec<&str>, ConfigError> {
        self.scope(scope)
            .iter()
            .filter_map(|e| match e.selected(series, kernel_version, mode) {
                Ok(true) => Some(Ok(e.path())),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Entries the series can never select, as `(scope, entry)` pairs.
    ///
    /// An entry is unreachable when its own range shares no version with its scope's
    /// envelope. No version the series allows for that scope can select it, so it is
    /// dead by construction rather than by judgment.
    ///
    /// Envelope `">=7.8, <8.0"` with an entry pinned `"<7.2"` is the shape this
    /// catches. That is typically a patch upstreamed long enough ago that the envelope
    /// has moved past its cap. A scope with no declared envelope allows every version,
    /// so none of its entries is unreachable.
    ///
    /// Deleting a reported entry (and its file) is safe for the same reason the commit
    /// pin exists. An old lock pins an old `patches` commit whose tree still contains
    /// both.
    ///
    /// Conservative: an entry whose range or envelope this cannot bound is never
    /// reported, so a finding is always a real one. That covers an operator outside
    /// `=`/`>`/`>=`/`<`/`<=`, and a comparator naming a prerelease. A partial
    /// comparator is bounded by the component it omits (`=7.1` spans all of 7.1.x),
    /// which is what keeps a live entry from being called dead.
    pub fn unreachable(&self, series: &str) -> Result<Vec<(Scope, &PatchEntry)>, ConfigError> {
        let mut dead = Vec::new();
        for scope in Scope::ALL {
            let Some(envelope) = self.version_req(series, scope)? else {
                continue;
            };
            let Some(env) = Interval::of(&envelope) else {
                continue;
            };
            for entry in self.scope(scope) {
                let Some(range) = entry.kernels() else {
                    continue;
                };
                let req = parse_req(series, range)?;
                if Interval::of(&req).is_some_and(|i| !env.intersects(&i)) {
                    dead.push((scope, entry));
                }
            }
        }
        Ok(dead)
    }

    /// The declared-intent gate for `scope`: an error when `version` is outside the
    /// [envelope](Self::envelope) that scope declares. A mismatched pair therefore fails
    /// before a patch is read. A no-op when the scope declares no envelope.
    ///
    /// Release-strict ([`RangeMatch::Release`]), because a build and a lock make claims
    /// about released versions. The error is the one of the scope's own axis:
    /// [`ConfigError::KernelOutsideSeriesRange`],
    /// [`ConfigError::UbootOutsideSeriesRange`] or
    /// [`ConfigError::AppOutsideSeriesRange`].
    pub fn ensure_applies(
        &self,
        series: &str,
        scope: Scope,
        version: &str,
    ) -> Result<(), ConfigError> {
        let Some(range) = self.envelope(scope) else {
            return Ok(());
        };
        if self.applies_to_scope(series, scope, version, RangeMatch::Release)? {
            return Ok(());
        }
        let (series, version, applies_to) =
            (series.to_string(), version.to_string(), range.to_string());
        Err(match scope {
            Scope::Kernel | Scope::Ffmpeg | Scope::Userspace => {
                ConfigError::KernelOutsideSeriesRange {
                    series,
                    kernel_version: version,
                    applies_to,
                }
            }
            Scope::Uboot => ConfigError::UbootOutsideSeriesRange {
                series,
                uboot_version: version,
                applies_to,
            },
            Scope::App | Scope::AppPackaging => ConfigError::AppOutsideSeriesRange {
                series,
                app_version: version,
                applies_to,
            },
        })
    }

    /// The ordered entry list for one [`Scope`], unfiltered — the tree
    /// `patch import` slots a new patch into. Use
    /// [`series_for`](Self::series_for) to get the paths a given kernel selects.
    pub fn scope(&self, scope: Scope) -> &[PatchEntry] {
        match scope {
            Scope::Kernel => &self.kernel,
            Scope::Ffmpeg => &self.ffmpeg,
            Scope::Userspace => &self.userspace,
            Scope::Uboot => &self.uboot,
            Scope::App => &self.app,
            Scope::AppPackaging => &self.app_packaging,
        }
    }
}

/// One of the source trees a series orders independently. The variant name matches
/// the series' TOML array key, so it doubles as the key to edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The kernel tree (spans the `media-accel` and `rocket` scopes).
    Kernel,
    /// The ffmpeg tree.
    Ffmpeg,
    /// The userspace (MPP/RGA) tree.
    Userspace,
    /// The u-boot tree.
    Uboot,
    /// An application's own tree.
    App,
    /// The tree holding an application's Debian packaging.
    AppPackaging,
}

impl Scope {
    /// Every scope, in series-declaration order — so a check that must cover the
    /// whole manifest cannot silently miss one when a scope is added.
    pub const ALL: [Scope; 6] = [
        Scope::Kernel,
        Scope::Ffmpeg,
        Scope::Userspace,
        Scope::Uboot,
        Scope::App,
        Scope::AppPackaging,
    ];

    /// The series TOML array key for this scope (`"kernel"`, `"ffmpeg"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Kernel => "kernel",
            Scope::Ffmpeg => "ffmpeg",
            Scope::Userspace => "userspace",
            Scope::Uboot => "uboot",
            Scope::App => "app",
            Scope::AppPackaging => "app_packaging",
        }
    }
}

impl FromStr for Scope {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "kernel" => Ok(Scope::Kernel),
            "ffmpeg" => Ok(Scope::Ffmpeg),
            "userspace" => Ok(Scope::Userspace),
            "uboot" => Ok(Scope::Uboot),
            "app" => Ok(Scope::App),
            "app_packaging" => Ok(Scope::AppPackaging),
            other => Err(format!(
                "unknown scope '{other}' (expected kernel|ffmpeg|userspace|uboot|app|app_packaging)"
            )),
        }
    }
}

/// The leading numeric prefix of a patch label's filename, e.g.
/// `"media-accel/kernel/045-fix-foo.patch"` → `Some(45)`. `None` when the basename
/// does not begin with digits.
fn patch_prefix(label: &str) -> Option<u32> {
    let base = label.rsplit('/').next().unwrap_or(label);
    let digits: String = base.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Choose a zero-padded filename prefix that sorts a new patch at list index
/// `index` among the series scope's ordered entries.
///
/// The prefix mirrors the list order — a reading aid that nothing depends on (the list
/// is authoritative). It is the integer midpoint between the numeric prefixes of
/// the neighbors on either side of `index` (`before + 10` when appending, half the
/// first when prepending, `010` into an empty list). Padding width matches the
/// widest existing prefix (minimum 3).
///
/// When two integer neighbors leave no whole-number gap (`070`/`071`), the import
/// does not dead-end. It appends the next free lowercase-letter suffix to the lower
/// neighbor (`070` → `070a` → `070b` → …), which lexically sorts after `070` and
/// before `071`. A patch therefore slots between consecutive entries without
/// renumbering the committed series. The list — not the filename — is the
/// authoritative order, so the suffix only needs to read *near* its neighbors. It
/// need not fall exactly between them.
///
/// The one case with no automatic room is prepending before a `000`-prefixed first
/// entry, since nothing sorts below it. That is [`ConfigError::PatchPrefixNoGap`], so
/// the caller supplies an explicit `--as` label.
pub fn derive_prefix(list: &[&str], index: usize) -> Result<String, ConfigError> {
    let before = index
        .checked_sub(1)
        .and_then(|i| list.get(i))
        .and_then(|l| patch_prefix(l));
    let after = list.get(index).and_then(|l| patch_prefix(l));
    let width = prefix_width(list);

    let value = match (before, after) {
        (Some(b), Some(a)) if a > b + 1 => b + (a - b) / 2,
        // Consecutive (or duplicate) integer neighbors: no whole-number gap, so fall
        // back to a lettered sub-prefix on the lower neighbor.
        (Some(b), Some(_)) => {
            let suffix = next_suffix(list, b);
            return Ok(format!("{b:0width$}{suffix}"));
        }
        (Some(b), None) => b + 10,
        (None, Some(a)) if a >= 1 => a / 2,
        // Prepending before a `000` first entry: nothing sorts below it.
        (None, Some(a)) => return Err(ConfigError::PatchPrefixNoGap { after: a }),
        (None, None) => 10,
    };

    Ok(format!("{value:0width$}"))
}

/// The zero-padding width for a derived prefix: the widest numeric prefix among the
/// scope's existing filenames, floored at 3, so a new prefix lines up with them.
fn prefix_width(list: &[&str]) -> usize {
    list.iter()
        .filter_map(|l| l.rsplit('/').next())
        .map(|b| b.chars().take_while(|c| c.is_ascii_digit()).count())
        .max()
        .unwrap_or(0)
        .max(3)
}

/// The next free lowercase-letter suffix at numeric prefix `value` — `a` when none
/// is taken, else the letter after the highest one already used by an entry whose
/// numeric prefix is `value` (so `070` + existing `070a` yields `b`). Falls back to
/// `z` in the absurd case that all 26 are taken; the prefix is advisory, so a
/// collision there only affects display ordering.
fn next_suffix(list: &[&str], value: u32) -> char {
    let used: std::collections::BTreeSet<char> = list
        .iter()
        .filter_map(|l| l.rsplit('/').next())
        .filter_map(|base| {
            let digits: String = base.chars().take_while(|c| c.is_ascii_digit()).collect();
            (digits.parse::<u32>().ok() == Some(value))
                .then(|| base.chars().nth(digits.len()))
                .flatten()
                .filter(|c| c.is_ascii_lowercase())
        })
        .collect();
    ('a'..='z').find(|c| !used.contains(c)).unwrap_or('z')
}

/// Load `series/<name>.toml` from a patches-repo root.
///
/// `patches_root` is a checkout of the `patches` repo (fetched at the
/// lock-pinned commit, or a `--patches-path` dev override). A missing file is
/// [`ConfigError::NotFound`] with `kind = "series"`, and a name that is not a
/// [bare token](crate::names::bare_token) is [`ConfigError::InvalidName`], since a command
/// line can give one.
pub fn load_series(patches_root: &Path, name: &str) -> Result<PatchSeries, ConfigError> {
    crate::names::bare_token(name).map_err(|_| ConfigError::InvalidName {
        kind: "series",
        name: name.to_string(),
    })?;
    let path = patches_root.join("series").join(format!("{name}.toml"));
    let text = std::fs::read_to_string(&path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            ConfigError::NotFound {
                kind: "series",
                name: name.to_string(),
                path: path.display().to_string(),
                // The `patches` repo is not the config root, so there is no `list-*`
                // over it and no inventory to compare against here. A series name
                // comes from a kernel definition rather than a command line, so the
                // path it was sought at is the actionable half.
                similar: Vec::new(),
            }
        } else {
            ConfigError::io(path.display(), source)
        }
    })?;
    crate::error::parse_toml(&text, path.display())
}

/// The series one pin lists, loaded from one `patches` checkout, in compose order.
///
/// A kernel, a u-boot or an app has a *list* of series. A tree gets their scope lists
/// concatenated in that order. That composition is done only here, so a build, a
/// config gate and a patch gate cannot disagree about the patches a version selects.
#[derive(Debug, Clone, Default)]
pub struct SeriesSet(Vec<(String, PatchSeries)>);

impl SeriesSet {
    /// Load every series `names` lists from the checkout at `patches_root`, keeping
    /// their order. An empty list is an empty set, which composes to no patches.
    pub fn load(patches_root: &Path, names: &[String]) -> Result<Self, ConfigError> {
        names
            .iter()
            .map(|name| Ok((name.clone(), load_series(patches_root, name)?)))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// Each series with the name it was loaded under, in compose order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &PatchSeries)> {
        self.0.iter().map(|(name, series)| (name.as_str(), series))
    }

    /// The patches `scope` applies to `version`, in apply order: every series is
    /// [gated](PatchSeries::ensure_applies) first, then the lists are concatenated.
    ///
    /// This is what a build applies. One series that does not claim `version` refuses
    /// the whole set, because the others were written to sit beside it.
    pub fn compose(&self, scope: Scope, version: &str) -> Result<Vec<&str>, ConfigError> {
        for (name, series) in self.iter() {
            series.ensure_applies(name, scope, version)?;
        }
        self.select(scope, version, RangeMatch::Release)
    }

    /// The patches `scope` selects for `version` under `mode`, without the envelope
    /// gate.
    ///
    /// For a caller that measures a version the series does not claim yet. Anything that
    /// builds uses [`compose`](Self::compose).
    pub fn select(
        &self,
        scope: Scope,
        version: &str,
        mode: RangeMatch,
    ) -> Result<Vec<&str>, ConfigError> {
        let mut out = Vec::new();
        for (name, series) in self.iter() {
            out.extend(series.series_for(scope, name, version, mode)?);
        }
        Ok(out)
    }

    /// The series whose envelope for `scope` does not admit `version`, as `(series
    /// name, declared range)` in compose order. Empty when every series claims it.
    pub fn outside(
        &self,
        scope: Scope,
        version: &str,
        mode: RangeMatch,
    ) -> Result<Vec<(&str, &str)>, ConfigError> {
        let mut out = Vec::new();
        for (name, series) in self.iter() {
            if let Some(range) = series.envelope(scope) {
                if !series.applies_to_scope(name, scope, version, mode)? {
                    out.push((name, range));
                }
            }
        }
        Ok(out)
    }
}

/// Parse `range` and test `version` against it under `mode`.
///
/// `version` is a kernel tag for the kernel-family scopes and a u-boot tag for the
/// `uboot` scope, so nothing here is kernel-specific.
///
/// Under [`RangeMatch::Candidate`] the version's prerelease is dropped before
/// matching, which is what makes an `-rc` tree answerable: semver would otherwise
/// exclude it from every range whose bounds name no prerelease.
fn matches_range(
    series: &str,
    range: &str,
    version: &str,
    mode: RangeMatch,
) -> Result<bool, ConfigError> {
    let req = parse_req(series, range)?;
    let mut ver = crate::version::parse_tag(version)?;
    if mode == RangeMatch::Candidate {
        ver.pre = semver::Prerelease::EMPTY;
    }
    Ok(req.matches(&ver))
}

/// Parse a semver requirement, attributing a failure to `series`.
///
/// Each comparator's version core is normalized first, so a range may be written
/// with the same zero padding as the tags it bounds (`">=2026.04, <2027.01"`) —
/// see [`crate::version::parse_tag`].
fn parse_req(series: &str, range: &str) -> Result<VersionReq, ConfigError> {
    VersionReq::parse(&crate::version::normalize_req(range)).map_err(|source| {
        ConfigError::InvalidVersionReq {
            series: series.to_string(),
            value: range.to_string(),
            source,
        }
    })
}

/// The half-open version span a [`VersionReq`] accepts, used to decide whether two
/// ranges can share a version.
///
/// Only the bounding operators (`=`, `>`, `>=`, `<`, `<=`) over release versions are
/// modelled; [`of`](Interval::of) returns `None` for `^`, `~`, `*`, or a comparator
/// naming a prerelease rather than guess. That keeps the unreachable lint one-sided:
/// it may miss a dead entry, but it never reports a live one.
#[derive(Debug)]
struct Interval {
    /// Inclusive lower bound; `None` is unbounded below.
    lo: Option<Version>,
    /// Exclusive upper bound; `None` is unbounded above.
    hi: Option<Version>,
}

impl Interval {
    /// Derive the interval, or `None` if any comparator is one this does not model.
    ///
    /// A partial comparator constrains only the components it states, so the span it
    /// accepts is bounded by the **omitted** one: `=7.1` is every 7.1.x, not 7.1.0
    /// alone, and `<=7.1` extends to the end of 7.1 rather than stopping at 7.1.1.
    /// [`bumped`](Self::bumped) supplies that bound — the first version past
    /// everything the comparator covers — so `>`/`<=`/`=` all widen by whichever
    /// component was left off, exactly as `semver` evaluates them. Getting this wrong
    /// in the narrow direction would report a live entry as dead, which is the one
    /// answer the lint must never give.
    ///
    /// A comparator containing a prerelease (`>=7.2.0-rc1`) is declined: its bounds
    /// order below the release core this models, so treating it as the core would
    /// again narrow the span.
    fn of(req: &VersionReq) -> Option<Self> {
        use semver::Op;
        let mut lo: Option<Version> = None;
        let mut hi: Option<Version> = None;
        for c in &req.comparators {
            if !c.pre.is_empty() {
                return None;
            }
            let at = Version::new(c.major, c.minor.unwrap_or(0), c.patch.unwrap_or(0));
            let next = Self::bumped(c);
            let (l, h) = match c.op {
                Op::GreaterEq => (Some(at), None),
                Op::Greater => (Some(next), None),
                Op::Less => (None, Some(at)),
                Op::LessEq => (None, Some(next)),
                Op::Exact => (Some(at.clone()), Some(next)),
                _ => return None,
            };
            // Several comparators in one requirement conjoin: keep the tightest.
            if let Some(l) = l {
                lo = Some(lo.map_or(l.clone(), |cur| cur.max(l)));
            }
            if let Some(h) = h {
                hi = Some(hi.map_or(h.clone(), |cur| cur.min(h)));
            }
        }
        Some(Interval { lo, hi })
    }

    /// The first version above everything `c` covers — its least-significant *stated*
    /// component incremented, the rest zeroed: `7.1.5` → `7.1.6`, `7.1` → `7.2.0`,
    /// `7` → `8.0.0`.
    ///
    /// `patch` without `minor` is unrepresentable in a parsed comparator, so an absent
    /// minor bumps the major whatever the patch is.
    fn bumped(c: &semver::Comparator) -> Version {
        match (c.minor, c.patch) {
            (Some(minor), Some(patch)) => Version::new(c.major, minor, patch + 1),
            (Some(minor), None) => Version::new(c.major, minor + 1, 0),
            (None, _) => Version::new(c.major + 1, 0, 0),
        }
    }

    /// True when the two spans share at least one version.
    fn intersects(&self, other: &Interval) -> bool {
        let below = |lo: &Option<Version>, hi: &Option<Version>| match (lo, hi) {
            (Some(lo), Some(hi)) => lo < hi,
            // An unbounded side cannot close the gap on its own.
            _ => true,
        };
        below(&self.lo, &other.hi) && below(&other.lo, &self.hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare (always-applies) entry, for tests that do not exercise ranges.
    fn always(path: &str) -> PatchEntry {
        PatchEntry::Always(path.into())
    }

    /// A range-narrowed entry.
    fn ranged(path: &str, kernels: &str) -> PatchEntry {
        PatchEntry::Ranged(RangedPatch {
            path: path.into(),
            kernels: kernels.into(),
        })
    }

    fn series() -> PatchSeries {
        PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.0, <7.2".into()),
            applies_to_uboot: None,
            kernel: vec![
                always("media-accel/kernel/040-vdpu381-multicore-v1-curated.patch"),
                always("rocket/081-rocket-drv-npu-clk.patch"),
            ],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        }
    }

    #[test]
    fn parses_manifest_toml() {
        let text = r#"
            applies_to_kernel = ">=7.0, <7.2"
            kernel    = ["media-accel/kernel/040-x.patch", "rocket/081-y.patch"]
            ffmpeg    = ["media-accel/ffmpeg/0001-z.patch"]
            userspace = ["media-accel/userspace/001-w.patch"]
        "#;
        let p: PatchSeries = toml::from_str(text).unwrap();
        assert_eq!(p.kernel.len(), 2);
        assert_eq!(p.ffmpeg, vec![always("media-accel/ffmpeg/0001-z.patch")]);
        assert!(p.uboot.is_empty());
    }

    #[test]
    fn parses_bare_and_ranged_entries_in_one_list() {
        // The volatile few contain a range; the rest stay one-liners.
        let text = r#"
            applies_to_kernel = ">=7.0, <7.4"
            kernel = [
              "media-accel/kernel/040-x.patch",
              { path = "media-accel/kernel/050-av1-v14.patch", kernels = "<7.2" },
              { path = "media-accel/kernel/050-av1-v15.patch", kernels = ">=7.2" },
            ]
        "#;
        let p: PatchSeries = toml::from_str(text).unwrap();
        assert_eq!(p.kernel[0], always("media-accel/kernel/040-x.patch"));
        assert_eq!(p.kernel[1].path(), "media-accel/kernel/050-av1-v14.patch");
        assert_eq!(p.kernel[1].kernels(), Some("<7.2"));
        assert_eq!(p.kernel[0].kernels(), None);
    }

    #[test]
    fn a_ranged_entry_with_an_unknown_key_is_rejected_by_name() {
        // A typo must not silently fall through to another shape — and the message must
        // name the offending key. `series.toml` is hand-authored in the `patches` repo,
        // and an untagged enum's "data did not match any variant" says nothing about
        // which key is wrong or what the right one is.
        let text = r#"
            applies_to_kernel = ">=7.0"
            kernel = [{ path = "k/010-x.patch", kernel = "<7.2" }]
        "#;
        let err = toml::from_str::<PatchSeries>(text).unwrap_err().to_string();
        assert!(err.contains("kernel"), "{err}");
        assert!(err.contains("unknown field"), "{err}");
        // A table missing `kernels` entirely is likewise named, not silently read as
        // some other variant.
        let missing = r#"
            applies_to_kernel = ">=7.0"
            kernel = [{ path = "k/010-x.patch" }]
        "#;
        let err = toml::from_str::<PatchSeries>(missing)
            .unwrap_err()
            .to_string();
        assert!(err.contains("kernels"), "{err}");
        // And a value that is neither a string nor a table says what was expected.
        let wrong_kind = r#"
            applies_to_kernel = ">=7.0"
            kernel = [42]
        "#;
        let err = toml::from_str::<PatchSeries>(wrong_kind)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a path string or a { path, kernels } table"),
            "{err}"
        );
    }

    #[test]
    fn series_for_selects_the_entries_the_kernel_admits() {
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.0, <7.4".into()),
            applies_to_uboot: None,
            kernel: vec![
                always("k/040-always.patch"),
                ranged("k/050-v14.patch", "<7.2"),
                ranged("k/050-v15.patch", ">=7.2"),
                ranged("k/084-upstreamed.patch", "<7.3"),
            ],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        };
        let at = |v| {
            p.series_for(Scope::Kernel, "t", v, RangeMatch::Release)
                .unwrap()
        };

        // 7.1: the pre-rework AV1 patch and the not-yet-upstreamed fix.
        assert_eq!(
            at("7.1.1"),
            [
                "k/040-always.patch",
                "k/050-v14.patch",
                "k/084-upstreamed.patch"
            ]
        );
        // 7.2: the AV1 successor takes over; the fix is still needed.
        assert_eq!(
            at("7.2.0"),
            [
                "k/040-always.patch",
                "k/050-v15.patch",
                "k/084-upstreamed.patch"
            ]
        );
        // 7.3: mainline absorbed 084, so it drops out by its own upper bound.
        assert_eq!(at("7.3.0"), ["k/040-always.patch", "k/050-v15.patch"]);
    }

    #[test]
    fn a_release_candidate_is_answerable_only_on_the_candidate_path() {
        let p = series(); // envelope ">=7.0, <7.2"

        // Release-strict: semver excludes a prerelease from a release-only range,
        // which is correct for a build -- the envelope claims released kernels.
        assert!(!p
            .applies_to_scope("t", Scope::Kernel, "v7.1.0-rc3", RangeMatch::Release)
            .unwrap());

        // Candidate: the RC is read as its base release, so the gate can answer
        // "would this series survive 7.1?" against the actual RC tree.
        assert!(p
            .applies_to_scope("t", Scope::Kernel, "v7.1.0-rc3", RangeMatch::Candidate)
            .unwrap());
        // Still bounded -- an RC past the envelope stays out.
        assert!(!p
            .applies_to_scope("t", Scope::Kernel, "v7.2.0-rc1", RangeMatch::Candidate)
            .unwrap());
    }

    #[test]
    fn unreachable_reports_only_entries_the_envelope_cannot_select() {
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.8, <8.0".into()),
            applies_to_uboot: None,
            kernel: vec![
                always("k/040-always.patch"),          // bare: never unreachable
                ranged("k/084-old.patch", "<7.2"),     // dead: caps below the envelope
                ranged("k/090-live.patch", ">=7.9"),   // overlaps 7.9..8.0
                ranged("k/091-future.patch", ">=8.2"), // dead: starts above the envelope
            ],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        };
        let dead: Vec<&str> = p
            .unreachable("t")
            .unwrap()
            .iter()
            .map(|(_, e)| e.path())
            .collect();
        assert_eq!(dead, ["k/084-old.patch", "k/091-future.patch"]);
    }

    #[test]
    fn unreachable_declines_to_judge_an_unmodelled_operator() {
        // `^` is not bounded by Interval::of, so the lint stays silent rather than
        // report a live entry. One-sided by design.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.8, <8.0".into()),
            applies_to_uboot: None,
            kernel: vec![ranged("k/010-x.patch", "^6.1")],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        };
        assert!(p.unreachable("t").unwrap().is_empty());
    }

    #[test]
    fn unreachable_declines_to_judge_a_prerelease_comparator() {
        // A prerelease bound orders below its release core, so modelling it as the
        // core would narrow the span and could call a live entry dead. Declined.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.2.0-rc1, <7.3".into()),
            applies_to_uboot: None,
            kernel: vec![ranged("k/010-x.patch", "<7.0")],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        };
        assert!(p.unreachable("t").unwrap().is_empty());
    }

    #[test]
    fn a_partial_comparator_spans_the_component_it_omits() {
        // The whole point of the lint is that it never calls a live entry dead, and a
        // partial comparator is where that is easiest to get wrong: `=7.1` selects
        // every 7.1.x, `<=7.1` extends to the end of 7.1, and `=7`/`<=7` to the end of
        // 7 — so each of these overlaps an envelope opening at 7.1.5 and none is dead.
        for range in ["=7.1", "<=7.1", "=7", "<=7", ">7.0"] {
            let p = PatchSeries {
                applies_to_app: None,
                app: vec![],
                app_packaging: vec![],
                applies_to_kernel: Some(">=7.1.5, <7.2".into()),
                applies_to_uboot: None,
                kernel: vec![ranged("k/010-live.patch", range)],
                ffmpeg: vec![],
                userspace: vec![],
                uboot: vec![],
            };
            // The series selects the entry at a kernel the envelope accepts...
            assert!(
                p.series_for(Scope::Kernel, "t", "v7.1.5", RangeMatch::Release)
                    .unwrap()
                    .contains(&"k/010-live.patch"),
                "'{range}' does not select at v7.1.5"
            );
            // ...so the lint must not simultaneously call it unselectable.
            assert!(
                p.unreachable("t").unwrap().is_empty(),
                "'{range}' reported unreachable while it selects"
            );
        }
    }

    #[test]
    fn a_partial_comparator_that_really_is_dead_is_still_reported() {
        // Widening by the omitted component must not blunt the lint: these bounds all
        // fall clear of an envelope spanning 7.8 to 8.0, so every one is genuinely
        // dead — including `>7`, which starts at 8.0.0 and so sits *above* it.
        for range in ["=7.1", "<=7.1", "<7", ">7"] {
            let p = PatchSeries {
                applies_to_app: None,
                app: vec![],
                app_packaging: vec![],
                applies_to_kernel: Some(">=7.8, <8.0".into()),
                applies_to_uboot: None,
                kernel: vec![ranged("k/010-dead.patch", range)],
                ffmpeg: vec![],
                userspace: vec![],
                uboot: vec![],
            };
            let dead: Vec<&str> = p
                .unreachable("t")
                .unwrap()
                .iter()
                .map(|(_, e)| e.path())
                .collect();
            assert_eq!(dead, ["k/010-dead.patch"], "'{range}' was not reported");
        }
    }

    #[test]
    fn a_partial_envelope_bounds_by_its_omitted_component_too() {
        // The envelope goes through the same modelling, so a series declaring `=7.1`
        // accepts all of 7.1.x: an entry pinned into 7.1 is live, one capped below it
        // is dead.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some("=7.1".into()),
            applies_to_uboot: None,
            kernel: vec![
                ranged("k/010-live.patch", ">=7.1.5"),
                ranged("k/020-dead.patch", "<7.0"),
            ],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![],
        };
        let dead: Vec<&str> = p
            .unreachable("t")
            .unwrap()
            .iter()
            .map(|(_, e)| e.path())
            .collect();
        assert_eq!(dead, ["k/020-dead.patch"]);
    }

    #[test]
    fn unreachable_covers_every_scope() {
        // Scope::ALL is what keeps a newly added scope from escaping the lint. Each
        // scope is judged against its own envelope, so the u-boot scope gets one too.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: Some(">=7.8, <8.0".into()),
            applies_to_uboot: Some(">=2026, <2027".into()),
            kernel: vec![],
            ffmpeg: vec![ranged("f/010-x.patch", "<7.0")],
            userspace: vec![ranged("u/010-y.patch", "<7.0")],
            uboot: vec![ranged("b/010-z.patch", "<2020")],
        };
        assert_eq!(p.unreachable("t").unwrap().len(), 3);
    }

    #[test]
    fn unknown_field_is_rejected() {
        let text = "applies_to_kernel = \">=7.0\"\nbogus = []\n";
        assert!(toml::from_str::<PatchSeries>(text).is_err());
    }

    #[test]
    fn version_in_range_applies() {
        let p = series();
        // The RK1's kernel version.
        assert!(p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "v7.1.1", RangeMatch::Release)
            .unwrap());
        assert!(p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "7.1.1", RangeMatch::Release)
            .unwrap());
        // Lower bound inclusive; a bare MAJOR.MINOR reads as .0.
        assert!(p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "7.0", RangeMatch::Release)
            .unwrap());
    }

    #[test]
    fn version_out_of_range_does_not_apply() {
        let p = series();
        assert!(!p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "6.12.0", RangeMatch::Release)
            .unwrap());
        // Upper bound exclusive.
        assert!(!p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "7.2.0", RangeMatch::Release)
            .unwrap());
    }

    #[test]
    fn linux_libre_tags_range_match_as_the_release_they_deblob() {
        // GNU Linux-libre publishes `refs/tags/sources/v7.1.6-gnu`, and that whole ref
        // is what the lock pins and git resolves. Two things about it are not a plain
        // kernel tag: the namespace, which semver cannot parse at all, and the `-gnu`
        // suffix, which semver would read as a *prerelease* of 7.1.6 and so exclude
        // from `>=7.0, <7.2` — declining a tree the series applies to perfectly well.
        let p = series();
        for inside in [
            "sources/v7.1.6-gnu",
            "v7.1.6-gnu",
            "7.1.6-gnu",
            "sources/v7.1.6",
        ] {
            assert!(
                p.applies_to_scope("rk3588-accel", Scope::Kernel, inside, RangeMatch::Release)
                    .unwrap(),
                "{inside} should be inside >=7.0, <7.2"
            );
        }
        // The envelope still bounds a deblobbed tree, and a real prerelease of one is
        // still a prerelease: `-gnu` is stripped, `-rc1` is not.
        assert!(!p
            .applies_to_scope(
                "rk3588-accel",
                Scope::Kernel,
                "sources/v7.2-gnu",
                RangeMatch::Release
            )
            .unwrap());
        assert!(!p
            .applies_to_scope(
                "rk3588-accel",
                Scope::Kernel,
                "sources/v7.2-rc1-gnu",
                RangeMatch::Release
            )
            .unwrap());
        assert!(p
            .applies_to_scope(
                "rk3588-accel",
                Scope::Kernel,
                "sources/v7.1-rc1-gnu",
                RangeMatch::Candidate
            )
            .unwrap());
    }

    #[test]
    fn ensure_applies_hard_errors_out_of_range() {
        let p = series();
        let err = p
            .ensure_applies("rk3588-accel", Scope::Kernel, "6.12.0")
            .unwrap_err();
        assert!(matches!(err, ConfigError::KernelOutsideSeriesRange { .. }));
    }

    #[test]
    fn uboot_tags_range_match_despite_their_zero_padded_month() {
        // u-boot releases as `vYYYY.MM` with a zero-padded month, which semver rejects
        // outright ("invalid leading zero in minor version number"). Without
        // normalization on both sides, a series could be range-matched against u-boot
        // only by writing versions in a spelling no tag uses — so the envelope gate
        // would hard-error on the first series that used it rather than gate.
        let mut p = series();
        p.applies_to_uboot = Some(">=2026.01, <2027.01".into());
        for inside in ["v2026.04", "2026.04", "v2026.4", "v2026.12"] {
            assert!(
                p.applies_to_scope("t", Scope::Uboot, inside, RangeMatch::Release)
                    .unwrap(),
                "{inside} should be inside >=2026.01, <2027.01"
            );
        }
        for outside in ["v2025.10", "v2027.01", "v2027.04"] {
            assert!(
                !p.applies_to_scope("t", Scope::Uboot, outside, RangeMatch::Release)
                    .unwrap(),
                "{outside} should be outside >=2026.01, <2027.01"
            );
        }
    }

    #[test]
    fn the_uboot_envelope_gates_the_uboot_version_and_ignores_the_kernel_one() {
        // The gate the u-boot node runs. It has to read `applies_to_uboot` and nothing
        // else: the kernel envelope here accepts neither version, and letting it leak in
        // would refuse a u-boot the series does claim.
        let mut p = series();
        assert_eq!(p.applies_to_kernel.as_deref(), Some(">=7.0, <7.2"));
        p.applies_to_uboot = Some(">=2026.01, <2027.01".into());
        p.ensure_applies("t", Scope::Uboot, "v2026.04").unwrap();
        let err = p.ensure_applies("t", Scope::Uboot, "v2027.04").unwrap_err();
        let ConfigError::UbootOutsideSeriesRange {
            series,
            uboot_version,
            applies_to,
        } = err
        else {
            panic!("expected UbootOutsideSeriesRange, got {err:?}");
        };
        assert_eq!(series, "t");
        assert_eq!(uboot_version, "v2027.04");
        // The declared range is reported as authored, not as normalized.
        assert_eq!(applies_to, ">=2026.01, <2027.01");
    }

    #[test]
    fn the_unreachable_lint_reads_a_uboot_envelope_the_gate_accepts() {
        // Both sides must parse a range the same way. When only the match normalized
        // zero padding, a series with `applies_to_uboot = ">=2026.01"` gated fine and
        // then made `verify-patches` hard-error in its unreachable lint instead.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: None,
            applies_to_uboot: Some(">=2026.01, <2027.01".into()),
            kernel: vec![],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![
                always("rk3576/loader/0001-live.patch"),
                // Capped below the envelope's lower bound: nothing the series accepts
                // selects it.
                ranged("rk3576/loader/0002-dead.patch", "<2025.01"),
            ],
        };
        assert!(p.version_req("t", Scope::Uboot).unwrap().is_some());
        let dead = p.unreachable("t").unwrap();
        assert_eq!(dead.len(), 1, "{dead:?}");
        assert_eq!(dead[0].0, Scope::Uboot);
        assert_eq!(dead[0].1.path(), "rk3576/loader/0002-dead.patch");
    }

    #[test]
    fn a_series_declaring_no_uboot_envelope_claims_every_uboot() {
        // Every shipped u-boot series takes this shape — one series per board, written
        // for the one u-boot generation it runs — so the gate must be a no-op for them
        // rather than defaulting to the kernel envelope, which they also do not declare.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: None,
            applies_to_uboot: None,
            kernel: vec![],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![always("rk3576/loader/0001-a.patch")],
        };
        p.ensure_applies("rk3576-loader", Scope::Uboot, "v2026.04")
            .unwrap();
        p.ensure_applies("rk3576-loader", Scope::Uboot, "v1999.01")
            .unwrap();
        assert_eq!(p.envelope(Scope::Uboot), None);
    }

    #[test]
    fn a_uboot_entry_range_narrows_on_the_uboot_version() {
        // The per-entry half of the same axis: a patch that a later u-boot absorbed
        // drops out at that version instead of failing to apply.
        let p = PatchSeries {
            applies_to_app: None,
            app: vec![],
            app_packaging: vec![],
            applies_to_kernel: None,
            applies_to_uboot: None,
            kernel: vec![],
            ffmpeg: vec![],
            userspace: vec![],
            uboot: vec![
                always("rk3576/loader/0001-always.patch"),
                ranged("rk3576/loader/0002-old.patch", "<2026.07"),
            ],
        };
        assert_eq!(
            p.series_for(Scope::Uboot, "t", "v2026.04", RangeMatch::Release)
                .unwrap(),
            [
                "rk3576/loader/0001-always.patch",
                "rk3576/loader/0002-old.patch"
            ]
        );
        assert_eq!(
            p.series_for(Scope::Uboot, "t", "v2026.10", RangeMatch::Release)
                .unwrap(),
            ["rk3576/loader/0001-always.patch"]
        );
    }

    #[test]
    fn a_version_that_is_not_semver_is_a_typed_error_naming_no_axis() {
        // Raised for either axis, so the message must not claim the value was a kernel
        // version — a u-boot tag goes through the same parser.
        let mut p = series();
        p.applies_to_uboot = Some(">=2026.01".into());
        let err = p
            .ensure_applies("t", Scope::Uboot, "not-a-version")
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidVersion { .. }));
        assert!(!err.to_string().contains("kernel"), "{err}");
    }

    #[test]
    fn invalid_range_is_typed_error() {
        let mut p = series();
        p.applies_to_kernel = Some("not a range".into());
        let err = p
            .applies_to_scope("rk3588-accel", Scope::Kernel, "7.1.1", RangeMatch::Release)
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidVersionReq { .. }));
    }

    /// An application's series is scoped by the app's own version, not the kernel's:
    /// the two app scopes read `applies_to_app`, and a kernel envelope in the same file
    /// has no say over them.
    #[test]
    fn app_scopes_are_gated_by_the_apps_own_version() {
        let text = r#"
applies_to_kernel = ">=7.0, <7.2"
applies_to_app = ">=12.1, <12.2"
app = ["jellyfin/0001-a.patch", { path = "jellyfin/0002-b.patch", kernels = ">=12.1.1" }]
app_packaging = ["jellyfin/packaging/0001-c.patch"]
"#;
        let p: PatchSeries = toml::from_str(text).unwrap();
        assert_eq!(p.envelope(Scope::App), Some(">=12.1, <12.2"));
        assert_eq!(p.envelope(Scope::AppPackaging), Some(">=12.1, <12.2"));
        assert_eq!(p.envelope(Scope::Kernel), Some(">=7.0, <7.2"));
        p.ensure_applies("jellyfin", Scope::App, "v12.1").unwrap();
        assert!(matches!(
            p.ensure_applies("jellyfin", Scope::App, "v12.2"),
            Err(ConfigError::AppOutsideSeriesRange { .. })
        ));
        assert_eq!(
            p.series_for(Scope::App, "jellyfin", "v12.1", RangeMatch::Release)
                .unwrap(),
            ["jellyfin/0001-a.patch"],
            "the per-entry range narrows against the app version"
        );
        assert_eq!(p.scope(Scope::AppPackaging).len(), 1);
        assert_eq!(
            "app_packaging".parse::<Scope>().unwrap(),
            Scope::AppPackaging
        );
        assert_eq!(Scope::App.as_str(), "app");
    }

    #[test]
    fn scope_parses_and_indexes_the_right_list() {
        assert_eq!("kernel".parse::<Scope>().unwrap(), Scope::Kernel);
        assert_eq!("uboot".parse::<Scope>().unwrap(), Scope::Uboot);
        assert!("bogus".parse::<Scope>().is_err());
        let p = series();
        assert_eq!(p.scope(Scope::Kernel).len(), 2);
        assert!(p.scope(Scope::Ffmpeg).is_empty());
        assert_eq!(Scope::Userspace.as_str(), "userspace");
    }

    #[test]
    fn a_series_name_cannot_leave_the_series_directory() {
        let patches = tempfile::tempdir().unwrap();
        std::fs::create_dir(patches.path().join("series")).unwrap();
        std::fs::write(patches.path().join("other.toml"), "kernel = []\n").unwrap();
        for name in ["../other", "/etc/other", "a/b", ""] {
            assert!(
                matches!(
                    load_series(patches.path(), name),
                    Err(ConfigError::InvalidName { kind: "series", .. })
                ),
                "{name:?}"
            );
        }
    }

    #[test]
    fn patch_prefix_reads_basename_digits() {
        assert_eq!(patch_prefix("media-accel/kernel/045-fix.patch"), Some(45));
        assert_eq!(patch_prefix("rocket/081-npu.patch"), Some(81));
        assert_eq!(patch_prefix("no-number.patch"), None);
    }

    #[test]
    fn derive_prefix_appends_midpoints_and_pads() {
        let list = [
            "media-accel/kernel/040-a.patch",
            "media-accel/kernel/050-b.patch",
            "rocket/081-c.patch",
        ];
        // Append past the end: last + 10.
        assert_eq!(derive_prefix(&list, 3).unwrap(), "091");
        // Insert between 040 and 050: midpoint 045.
        assert_eq!(derive_prefix(&list, 1).unwrap(), "045");
        // Insert between 050 and 081: midpoint 065.
        assert_eq!(derive_prefix(&list, 2).unwrap(), "065");
        // Prepend before 040: half.
        assert_eq!(derive_prefix(&list, 0).unwrap(), "020");
        // Empty list starts at 010.
        assert_eq!(derive_prefix(&[], 0).unwrap(), "010");
    }

    #[test]
    fn derive_prefix_suffixes_when_no_integer_gap() {
        let list = ["k/070-a.patch", "k/071-b.patch"];
        // Consecutive 070/071 leave no whole-number gap: fall back to a lettered
        // sub-prefix on the lower neighbor, which sorts between them.
        assert_eq!(derive_prefix(&list, 1).unwrap(), "070a");
        assert!("070-a.patch" < "070a-x.patch" && "070a-x.patch" < "071-b.patch");
    }

    #[test]
    fn derive_prefix_advances_the_suffix_letter() {
        // A second insert at the same slot skips the taken `a` and uses `b`.
        let list = ["k/070-a.patch", "k/070a-x.patch", "k/071-b.patch"];
        assert_eq!(derive_prefix(&list, 1).unwrap(), "070b");
    }

    #[test]
    fn derive_prefix_prepends_before_a_low_first_entry() {
        // Before `001` there is integer room (`000`); before `000` there is none.
        assert_eq!(derive_prefix(&["k/001-a.patch"], 0).unwrap(), "000");
        let err = derive_prefix(&["k/000-a.patch"], 0).unwrap_err();
        assert!(matches!(err, ConfigError::PatchPrefixNoGap { after: 0 }));
    }

    /// Write `series/<name>.toml` files and load them as one set.
    fn series_set(manifests: &[(&str, &str)]) -> SeriesSet {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("series")).unwrap();
        for (name, text) in manifests {
            std::fs::write(dir.path().join(format!("series/{name}.toml")), text).unwrap();
        }
        let names: Vec<String> = manifests.iter().map(|(n, _)| n.to_string()).collect();
        SeriesSet::load(dir.path(), &names).unwrap()
    }

    #[test]
    fn a_set_composes_in_order_and_narrows_each_entry() {
        let set = series_set(&[
            (
                "b",
                "applies_to_kernel = \">=7.0\"\n\
                 kernel = [\"b/1.patch\", { path = \"b/2.patch\", kernels = \"<7.2\" }]\n",
            ),
            ("a", "kernel = [\"a/1.patch\"]\nffmpeg = [\"a/f.patch\"]\n"),
        ]);
        // The pin's order, not the names'.
        assert_eq!(
            set.compose(Scope::Kernel, "v7.4").unwrap(),
            ["b/1.patch", "a/1.patch"]
        );
        assert_eq!(
            set.compose(Scope::Kernel, "v7.1").unwrap(),
            ["b/1.patch", "b/2.patch", "a/1.patch"]
        );
        assert_eq!(set.compose(Scope::Ffmpeg, "v7.4").unwrap(), ["a/f.patch"]);
    }

    #[test]
    fn one_series_outside_its_envelope_refuses_the_set_and_select_measures_it() {
        let set = series_set(&[
            ("wide", "kernel = [\"w.patch\"]\n"),
            (
                "narrow",
                "applies_to_kernel = \"<7.2\"\nkernel = [\"n.patch\"]\n",
            ),
        ]);
        assert!(matches!(
            set.compose(Scope::Kernel, "v7.4"),
            Err(ConfigError::KernelOutsideSeriesRange { series, .. }) if series == "narrow"
        ));
        // An FFmpeg patch is gated by the kernel envelope as well.
        assert!(set.compose(Scope::Ffmpeg, "v7.4").is_err());
        assert_eq!(
            set.outside(Scope::Kernel, "v7.4", RangeMatch::Release)
                .unwrap(),
            [("narrow", "<7.2")]
        );
        assert_eq!(
            set.select(Scope::Kernel, "v7.4", RangeMatch::Release)
                .unwrap(),
            ["w.patch", "n.patch"]
        );
        // The kernel's envelope says nothing about u-boot.
        assert!(set.compose(Scope::Uboot, "v2026.10").unwrap().is_empty());
    }
}
