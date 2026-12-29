//! Selftest expectations — the `[[expect]]` array a config layer declares and
//! the on-image `.checks` grammar it compiles to.
//!
//! Pure: parsing, validation, and rendering only. An expectation states what a
//! *booted* image must have. That is a firmware file the driver asks for, a device
//! node, or a driver bound to a DT address. Each is a property of the layer that
//! knows it. The SoC's GPU firmware sits on the SoC layer, a board's Wi-Fi module on
//! its kmod, and a capability's render node on the feature.
//!
//! Resolution collects them into
//! [`ResolvedImage::expectations`](crate::model::ResolvedImage::expectations),
//! and the rootfs stage flattens each group into
//! `/etc/boot2deb/selftest.d/<scope>-<name>.checks`, one line per check, which
//! `boot2deb-selftest` (POSIX sh, shipped in the base overlay) runs on the
//! device. The TOML is parsed here on the build host so the shell never parses
//! anything richer than a line.
//!
//! The `.checks` line grammar is deliberately parser-free. It is `<kind>` then the
//! argument text to end of line, split on whitespace only where the kind takes
//! two arguments (`driver-bound`). Blank lines and full-line `#` comments are
//! skipped. There are no inline comments and no quoting, so a pattern or a card
//! name is kept verbatim.
//!
//! Five check kinds exist only in the generated stream and cannot be authored: the
//! [`DerivedCheck`]s.
//! `kernel-release` and `kernel-flavor` are derived from the image identity by
//! the build (see the rootfs stage). A layer restating the pinned kernel would
//! drift from the lock that pins it.
//!
//! `single-kernel` and `unique-partuuid` take no argument at all and are not properties
//! of any layer. The first states that the image contains one kernel. That is true of
//! every image this builder produces, and is a claim only the build is in a position to
//! make. The second states that every PARTUUID the running system mounts by belongs to
//! one attached partition. That is true until a second disk written from the same image
//! is attached.
//!
//! `initramfs-module` is derived, one line per name, from the resolved
//! [`initramfs_modules`](crate::model::ResolvedImage::initramfs_modules). The list
//! puts a module into the initramfs, and the build checks the initramfs against it. The
//! on-image check is that same list, re-checked after an on-device regeneration. A
//! module a layer needs at early boot therefore goes in its `[initramfs] modules`,
//! which a hand-written check could only restate.

use serde::{Deserialize, Serialize};

/// Image-relative directory the generated `.checks` files land in.
///
/// Beside `etc/boot2deb/image.toml` because the two are the same kind of thing:
/// the image's own account of itself, written at build time, read on the device.
pub const CHECKS_DIR: &str = "etc/boot2deb/selftest.d";

/// One runtime check a config layer expects a booted image to pass, as authored
/// in a layer's `[[expect]]` array.
///
/// Every entry is a table with a `check` key naming the kind and the kind's own
/// argument fields. An unknown kind, a missing argument, or an argument that
/// belongs to a different kind is a parse error naming the field. A typo therefore
/// fails at config load rather than on the board. The kinds split along what the
/// selftest runner can observe:
///
/// - **Disk content** (checkable on any boot of the rootfs, including under
///   `boot2deb try`): [`File`](Self::File), [`Dtb`](Self::Dtb),
///   [`Firmware`](Self::Firmware).
/// - **Boot-partition content** (checkable where the EFI system partition is
///   mounted, which is on the board): [`EspFile`](Self::EspFile). It is reported
///   not-applicable under `try`, whose UEFI boot reads the partition through the
///   firmware instead.
/// - **Hardware state** (meaningful only on the board, reported not-applicable
///   under emulation): [`DriverBound`](Self::DriverBound),
///   [`Devnode`](Self::Devnode), [`SoundCard`](Self::SoundCard),
///   [`NoDmesgMatch`](Self::NoDmesgMatch).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "kebab-case", try_from = "ExpectRaw")]
pub enum Expectation {
    /// A path that must exist on the booted image. `path` is absolute and can
    /// glob (`/boot/vmlinuz-*`). The check passes when the glob matches at least
    /// one entry.
    File {
        /// Absolute path, `*` allowed (e.g. `/boot/initrd.img-*`).
        path: String,
    },
    /// A path that must exist on the EFI system partition, relative to its root
    /// (`/EFI/BOOT/BOOTAA64.EFI`). The runner reads it under the partition's mount
    /// point, [`ESP_MOUNT_POINT`](crate::model::ESP_MOUNT_POINT). `*` globs as in
    /// [`File`](Self::File).
    ///
    /// The partition contains what the firmware reads before Linux exists: the loader
    /// and the DTB. A file missing there is a board that does not boot, or one that
    /// boots on the firmware's own device tree without saying so.
    EspFile {
        /// Path from the partition's root, `*` allowed.
        path: String,
    },
    /// The board's device-tree blob must be installed where its boot path reads
    /// it. `path` is DT-dir-relative (`rockchip/rk3588-turing-rk1.dtb`), matching
    /// [`DeviceLayer::kernel_dtb`](crate::model::DeviceLayer::kernel_dtb). The
    /// runner accepts any of the layouts the shipped kernels install
    /// (`/boot/<name>-<kver>`, a `bindeb-pkg` `/usr/lib/linux-image-<ver>/`, or
    /// Debian's flat `/usr/lib/modules/<ver>/dtb/`). Authored only for a *second*
    /// DTB an overlay ships — the build emits the resolved `kernel_dtb` check
    /// itself, so a board never restates its own.
    Dtb {
        /// DT-dir-relative blob path ending in `.dtb`.
        path: String,
    },
    /// A firmware file a driver on this hardware requests must be present under
    /// `/lib/firmware`. This is the check that catches a blob package that
    /// stopped shipping the path the kernel asks for. That failure otherwise
    /// surfaces as a GPU (or radio) that is silently absent.
    Firmware {
        /// Path relative to `/lib/firmware` (e.g.
        /// `arm/mali/arch10.8/mali_csffw.bin`).
        path: String,
    },
    /// A driver must be bound to a specific device. This check catches a probe
    /// that deferred forever, or a power domain that never acked. Passes
    /// when `/sys/bus/*/drivers/<driver>/<device>` exists.
    DriverBound {
        /// Kernel device name, usually `<unit-address>.<node-name>` for a
        /// platform device (e.g. `fb000000.gpu`).
        device: String,
        /// Driver name as it appears under `/sys/bus/*/drivers/` (e.g.
        /// `panthor`).
        driver: String,
    },
    /// A device node that must exist under `/dev` — the userspace-visible proof
    /// that a subsystem came up (`/dev/dri/renderD128`, `/dev/video0`,
    /// `/dev/rga`).
    Devnode {
        /// Absolute path under `/dev`, `*` allowed (e.g. `/dev/dri/renderD*`).
        path: String,
    },
    /// An ALSA card that must be registered, by the name the DT gives it
    /// (`/proc/asound/cards` substring match). Spaces are part of the name
    /// (`H96 Analog`).
    SoundCard {
        /// Card name as registered (the DT `simple-audio-card,name` /
        /// `rockchip,model` string).
        name: String,
    },
    /// A pattern that must **not** appear in the kernel log. This check turns
    /// "the boot looked fine" into "nothing SError'd on the way up". The
    /// pattern is a POSIX extended regular expression, matched with `grep -E`
    /// against `dmesg`.
    ///
    /// Author these narrowly: a pattern that matches a benign line on some boot
    /// makes every selftest run red. Known-cosmetic lines belong outside the
    /// pattern, not allow-listed after the fact.
    NoDmesgMatch {
        /// POSIX ERE the kernel log must not match.
        pattern: String,
    },
}

/// The authored shape of one `[[expect]]` table, before kind dispatch.
///
/// A flat optional-field struct rather than a serde enum so `deny_unknown_fields`
/// applies (an internally tagged enum would forfeit it) and so the conversion can
/// say *which* field a kind is missing or refusing — serde's own "did not match
/// any variant" says neither.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectRaw {
    /// The check kind, kebab-case (`driver-bound`).
    check: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
}

/// The kinds an `[[expect]]` can author, as `check` spells them, each with the fields it
/// takes.
const AUTHORED_KINDS: [(&str, &[&str]); 8] = [
    ("file", &["path"]),
    ("esp-file", &["path"]),
    ("dtb", &["path"]),
    ("firmware", &["path"]),
    ("driver-bound", &["device", "driver"]),
    ("devnode", &["path"]),
    ("sound-card", &["name"]),
    ("no-dmesg-match", &["pattern"]),
];

impl TryFrom<ExpectRaw> for Expectation {
    type Error = String;

    /// Dispatch on `check` and validate the argument shape, so an `[[expect]]`
    /// typo is a load-time error naming the kind and the field.
    fn try_from(raw: ExpectRaw) -> Result<Self, Self::Error> {
        let check = raw.check;
        if DerivedCheck::KINDS.contains(&check.as_str()) {
            return Err(format!(
                "check kind '{check}' is derived by the build and cannot be authored"
            ));
        }
        let Some((_, takes)) = AUTHORED_KINDS.iter().find(|(kind, _)| *kind == check) else {
            let known = AUTHORED_KINDS.map(|(kind, _)| kind).join(", ");
            return Err(format!("unknown check kind '{check}' (known: {known})"));
        };
        let mut fields = [
            ("path", raw.path),
            ("device", raw.device),
            ("driver", raw.driver),
            ("name", raw.name),
            ("pattern", raw.pattern),
        ];
        let extra = fields
            .iter()
            .find(|(field, value)| value.is_some() && !takes.contains(field));
        if let Some((extra, _)) = extra {
            return Err(format!(
                "check = \"{check}\" does not take `{extra}` (it takes {})",
                takes.join(", ")
            ));
        }
        let mut take = |wanted: &str| {
            fields
                .iter_mut()
                .find(|(field, _)| *field == wanted)
                .and_then(|(_, value)| value.take())
                .ok_or_else(|| format!("check = \"{check}\" requires `{wanted}`"))
        };
        let expect = match check.as_str() {
            "file" => Expectation::File {
                path: take("path")?,
            },
            "esp-file" => Expectation::EspFile {
                path: take("path")?,
            },
            "dtb" => Expectation::Dtb {
                path: take("path")?,
            },
            "firmware" => Expectation::Firmware {
                path: take("path")?,
            },
            "driver-bound" => Expectation::DriverBound {
                device: take("device")?,
                driver: take("driver")?,
            },
            "devnode" => Expectation::Devnode {
                path: take("path")?,
            },
            "sound-card" => Expectation::SoundCard {
                name: take("name")?,
            },
            "no-dmesg-match" => Expectation::NoDmesgMatch {
                pattern: take("pattern")?,
            },
            _ => unreachable!("every kind of AUTHORED_KINDS is matched above"),
        };
        expect.validate()?;
        Ok(expect)
    }
}

/// A check the build derives from what it resolved, which no layer can author.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedCheck<'a> {
    /// `kernel-release`: `uname -r` starts with this release.
    KernelRelease(&'a str),
    /// `kernel-flavor`: `uname -r` ends with this flavor.
    KernelFlavor(&'a str),
    /// `single-kernel`: the image contains one kernel.
    SingleKernel,
    /// `unique-partuuid`: every PARTUUID the system mounts by belongs to one attached
    /// partition.
    UniquePartuuid,
    /// `initramfs-module`: the initramfs contains this module.
    InitramfsModule(&'a str),
}

impl DerivedCheck<'_> {
    /// Every derived kind, as [`kind`](Self::kind) returns it.
    pub const KINDS: [&'static str; 5] = [
        "kernel-release",
        "kernel-flavor",
        "single-kernel",
        "unique-partuuid",
        "initramfs-module",
    ];

    /// The check kind, as the `.checks` grammar writes it.
    pub fn kind(&self) -> &'static str {
        match self {
            DerivedCheck::KernelRelease(_) => "kernel-release",
            DerivedCheck::KernelFlavor(_) => "kernel-flavor",
            DerivedCheck::SingleKernel => "single-kernel",
            DerivedCheck::UniquePartuuid => "unique-partuuid",
            DerivedCheck::InitramfsModule(_) => "initramfs-module",
        }
    }

    /// One rendered `.checks` line, in the columns an authored check has.
    ///
    /// ```
    /// use boot2deb_core::expect::DerivedCheck;
    /// let check = DerivedCheck::KernelFlavor("arm64");
    /// assert_eq!(check.render(), "kernel-flavor     arm64");
    /// assert_eq!(DerivedCheck::SingleKernel.render(), "single-kernel");
    /// ```
    pub fn render(&self) -> String {
        let argument = match self {
            DerivedCheck::KernelRelease(arg)
            | DerivedCheck::KernelFlavor(arg)
            | DerivedCheck::InitramfsModule(arg) => arg,
            DerivedCheck::SingleKernel | DerivedCheck::UniquePartuuid => "",
        };
        render_line(self.kind(), argument)
    }
}

impl Expectation {
    /// The check kind as the `.checks` grammar and the error messages spell it.
    pub fn kind(&self) -> &'static str {
        match self {
            Expectation::File { .. } => "file",
            Expectation::EspFile { .. } => "esp-file",
            Expectation::Dtb { .. } => "dtb",
            Expectation::Firmware { .. } => "firmware",
            Expectation::DriverBound { .. } => "driver-bound",
            Expectation::Devnode { .. } => "devnode",
            Expectation::SoundCard { .. } => "sound-card",
            Expectation::NoDmesgMatch { .. } => "no-dmesg-match",
        }
    }

    /// The check's argument text as one `.checks` line contains it — the fields
    /// joined with single spaces, in field order. The inverse of nothing: the
    /// runner never reconstructs the TOML, it splits `driver-bound`'s two words
    /// and takes every other kind's text whole.
    pub fn args(&self) -> String {
        match self {
            Expectation::File { path }
            | Expectation::EspFile { path }
            | Expectation::Dtb { path }
            | Expectation::Firmware { path }
            | Expectation::Devnode { path } => path.clone(),
            Expectation::DriverBound { device, driver } => format!("{device} {driver}"),
            Expectation::SoundCard { name } => name.clone(),
            Expectation::NoDmesgMatch { pattern } => pattern.clone(),
        }
    }

    /// One rendered `.checks` line, kind column padded so a generated file reads
    /// as the table it is.
    pub fn render(&self) -> String {
        render_line(self.kind(), &self.args())
    }

    /// Shape rules per kind, enforced at parse so no malformed argument gets into
    /// the flat `.checks` grammar (which has no quoting to hide in).
    fn validate(&self) -> Result<(), String> {
        match self {
            Expectation::File { path }
            | Expectation::EspFile { path }
            | Expectation::Devnode { path } => {
                absolute_path(self.kind(), path)?;
                if matches!(self, Expectation::Devnode { .. }) && !path.starts_with("/dev/") {
                    return Err(format!("devnode path '{path}' must start with /dev/"));
                }
                Ok(())
            }
            Expectation::Dtb { path } => {
                relative_path(self.kind(), path)?;
                if !path.ends_with(".dtb") {
                    return Err(format!("dtb path '{path}' must end in .dtb"));
                }
                Ok(())
            }
            Expectation::Firmware { path } => relative_path(self.kind(), path),
            Expectation::DriverBound { device, driver } => {
                word("driver-bound device", device)?;
                word("driver-bound driver", driver)
            }
            Expectation::SoundCard { name } => line("sound-card name", name),
            Expectation::NoDmesgMatch { pattern } => line("no-dmesg-match pattern", pattern),
        }
    }
}

/// Format one `.checks` line: the kind padded to a fixed column, then the argument text.
///
/// Trailing whitespace is trimmed, so a kind that takes no argument at all renders as the
/// bare word.
fn render_line(kind: &str, args: &str) -> String {
    format!("{kind:<17} {args}").trim_end().to_string()
}

/// An absolute single-token path of plain components. Globs are
/// accepted — the runner expands them — but whitespace is not, because the
/// grammar splits on it.
fn absolute_path(kind: &str, path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("{kind} path '{path}' must be absolute"));
    }
    relative_path(kind, &path[1..])
}

/// A single-token [plain relative path](crate::names::plain_relative).
fn relative_path(kind: &str, path: &str) -> Result<(), String> {
    word(&format!("{kind} path"), path)?;
    crate::names::plain_relative(path).map_err(|why| format!("{kind} path '{path}' {why}"))
}

/// One whitespace-free word — the shape the space-split grammar fields need.
fn word(what: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace()) {
        return Err(format!(
            "{what} '{value}' must be a single non-empty word (no whitespace)"
        ));
    }
    Ok(())
}

/// One trimmed single-line value — spaces inside are fine (a card name, an ERE
/// with alternation), but a newline would break the line grammar and edge
/// whitespace would be invisible in review.
fn line(what: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.contains('\n') || value != value.trim() {
        return Err(format!(
            "{what} '{value}' must be a single trimmed non-empty line"
        ));
    }
    Ok(())
}

/// Which config layer declared a group of expectations.
///
/// Recorded for the same reason [`CaveatScope`](crate::model::CaveatScope) is.
/// "The SoC expects this" and "one feature expects this" answer different
/// questions when a check fails. The scope plus the layer name is also the
/// generated file's identity: `<scope>-<name>.checks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpectScope {
    /// From the architecture layer: true of every board with that kind of CPU.
    Arch,
    /// From the SoC layer: true of every board on the part.
    Soc,
    /// From the boot-method layer: the boot artifacts that method installs.
    BootMethod,
    /// From the loader layer: what the selected loader's hooks keep current.
    Loader,
    /// From the device layer (the resolved device's or an ancestor's).
    Device,
    /// From the kernel definition.
    Kernel,
    /// From a selected feature.
    Feature,
    /// From an out-of-tree kernel module the device selected.
    Kmod,
}

impl ExpectScope {
    /// The scope as the generated filename and renderings spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            ExpectScope::Arch => "arch",
            ExpectScope::Soc => "soc",
            ExpectScope::BootMethod => "boot-method",
            ExpectScope::Loader => "loader",
            ExpectScope::Device => "device",
            ExpectScope::Kernel => "kernel",
            ExpectScope::Feature => "feature",
            ExpectScope::Kmod => "kmod",
        }
    }
}

/// One layer's expectations, resolved: the scope, the layer's name, and its
/// checks in authored order.
///
/// Groups are kept per layer rather than flattened, because the layer is the unit of
/// authorship and of the generated file. A failing check reports the layer that
/// expected it, which is where the fix (or the stale expectation) lives. Identical
/// checks declared by two layers run twice by design. Each layer's file states that
/// layer's contract, and de-duplicating across files would make one layer's edit
/// silently change another's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpectationGroup {
    /// The declaring layer kind.
    pub scope: ExpectScope,
    /// The declaring layer's name (SoC slug, device slug, kernel id, feature or
    /// kmod name, boot-method name).
    pub name: String,
    /// The layer's checks, in authored order.
    pub expect: Vec<Expectation>,
}

impl ExpectationGroup {
    /// The generated file's basename: `<scope>-<name>.checks`.
    ///
    /// Every name component is already a config-tree filename stem (device slug,
    /// kernel id, …), so the result is filename-safe by construction.
    pub fn file_name(&self) -> String {
        format!("{}-{}.checks", self.scope.as_str(), self.name)
    }

    /// The generated file's content: a provenance header naming the declaring
    /// layer, then one line per check.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# Expectations declared by the {} layer '{}'.\n",
            self.scope.as_str(),
            self.name
        ));
        out.push_str(
            "# Run by boot2deb-selftest; see the boot2deb manual (reference/self-test).\n",
        );
        for check in &self.expect {
            out.push_str(&check.render());
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Result<Expectation, String> {
        toml::from_str::<Expectation>(toml).map_err(|e| e.to_string())
    }

    #[test]
    fn every_kind_parses_and_round_trips_its_line() {
        let cases = [
            (
                r#"check = "file"
path = "/boot/vmlinuz-*""#,
                "file              /boot/vmlinuz-*",
            ),
            (
                r#"check = "esp-file"
path = "/EFI/BOOT/BOOTAA64.EFI""#,
                "esp-file          /EFI/BOOT/BOOTAA64.EFI",
            ),
            (
                r#"check = "dtb"
path = "rockchip/rk3588-turing-rk1.dtb""#,
                "dtb               rockchip/rk3588-turing-rk1.dtb",
            ),
            (
                r#"check = "firmware"
path = "arm/mali/arch10.8/mali_csffw.bin""#,
                "firmware          arm/mali/arch10.8/mali_csffw.bin",
            ),
            (
                r#"check = "driver-bound"
device = "fb000000.gpu"
driver = "panthor""#,
                "driver-bound      fb000000.gpu panthor",
            ),
            (
                r#"check = "devnode"
path = "/dev/dri/renderD128""#,
                "devnode           /dev/dri/renderD128",
            ),
            (
                r#"check = "sound-card"
name = "H96 Analog""#,
                "sound-card        H96 Analog",
            ),
            (
                r#"check = "no-dmesg-match"
pattern = "SError|Synchronous External Abort""#,
                "no-dmesg-match    SError|Synchronous External Abort",
            ),
        ];
        for (toml, line) in cases {
            let expect = parse(toml).expect(toml);
            assert_eq!(expect.render(), line);
            // The spelling a layer writes is the one the serialized form and the
            // generated line have.
            let written = serde_json::to_value(&expect).unwrap();
            assert_eq!(written["check"], expect.kind());
        }
        let parsed = cases.map(|(toml, _)| parse(toml).unwrap().kind());
        assert_eq!(parsed, AUTHORED_KINDS.map(|(kind, _)| kind));
    }

    #[test]
    fn every_derived_kind_is_listed() {
        let all = [
            DerivedCheck::KernelRelease("7.4.0"),
            DerivedCheck::KernelFlavor("arm64"),
            DerivedCheck::SingleKernel,
            DerivedCheck::UniquePartuuid,
            DerivedCheck::InitramfsModule("dwc3"),
        ];
        assert_eq!(all.map(|check| check.kind()), DerivedCheck::KINDS);
        assert_eq!(all[0].render(), "kernel-release    7.4.0");
    }

    #[test]
    fn an_unknown_kind_is_named_in_the_error() {
        let err = parse(r#"check = "device-node""#).unwrap_err();
        assert!(err.contains("unknown check kind 'device-node'"), "{err}");
        // The known set is part of the message so the fix needs no manual lookup.
        assert!(err.contains("devnode"), "{err}");
    }

    /// A derived kind is refused by name rather than as unknown, so the message says
    /// the check exists and where it comes from, instead of suggesting a typo.
    #[test]
    fn a_derived_kind_cannot_be_authored() {
        for kind in DerivedCheck::KINDS {
            let err = parse(&format!("check = \"{kind}\"")).unwrap_err();
            assert!(err.contains("derived by the build"), "{kind}: {err}");
        }
    }

    #[test]
    fn a_field_from_another_kind_is_refused_by_name() {
        let err = parse(
            r#"check = "firmware"
path = "arm/mali/arch10.8/mali_csffw.bin"
driver = "panthor""#,
        )
        .unwrap_err();
        assert!(err.contains("does not take `driver`"), "{err}");
    }

    #[test]
    fn a_missing_argument_is_named() {
        let err = parse(r#"check = "driver-bound""#).unwrap_err();
        assert!(err.contains("requires `device`"), "{err}");
    }

    #[test]
    fn an_unknown_field_is_a_parse_error() {
        // deny_unknown_fields on the raw shape: a typo'd field name fails even
        // when every real field is well-formed.
        let err = parse(
            r#"check = "devnode"
path = "/dev/rga"
node = "extra""#,
        )
        .unwrap_err();
        assert!(err.contains("node"), "{err}");
    }

    #[test]
    fn shape_rules_reject_what_the_line_grammar_cannot_express() {
        // Space in a path: the grammar splits on whitespace.
        assert!(parse(
            r#"check = "file"
path = "/boot/my kernel""#
        )
        .is_err());
        // Relative file path: the runner roots at /.
        assert!(parse(
            r#"check = "file"
path = "boot/vmlinuz""#
        )
        .is_err());
        // Parent escape in a firmware path.
        assert!(parse(
            r#"check = "firmware"
path = "../etc/shadow""#
        )
        .is_err());
        // A devnode outside /dev.
        assert!(parse(
            r#"check = "devnode"
path = "/sys/class/drm""#
        )
        .is_err());
        // A dtb that is not a .dtb.
        assert!(parse(
            r#"check = "dtb"
path = "rockchip/rk3588-turing-rk1.dts""#
        )
        .is_err());
        // A multi-word driver name.
        assert!(parse(
            r#"check = "driver-bound"
device = "fb000000.gpu"
driver = "pan thor""#
        )
        .is_err());
        // A newline in a dmesg pattern breaks the one-check-per-line grammar.
        assert!(parse("check = \"no-dmesg-match\"\npattern = \"\"\"SError\nAbort\"\"\"").is_err());
    }

    #[test]
    fn a_group_renders_a_provenance_header_and_its_checks() {
        let group = ExpectationGroup {
            scope: ExpectScope::Soc,
            name: "rk3588".to_string(),
            expect: vec![
                Expectation::Firmware {
                    path: "arm/mali/arch10.8/mali_csffw.bin".to_string(),
                },
                Expectation::DriverBound {
                    device: "fb000000.gpu".to_string(),
                    driver: "panthor".to_string(),
                },
            ],
        };
        assert_eq!(group.file_name(), "soc-rk3588.checks");
        let rendered = group.render();
        assert!(rendered.starts_with("# Expectations declared by the soc layer 'rk3588'.\n"));
        assert!(rendered.contains("\nfirmware          arm/mali/arch10.8/mali_csffw.bin\n"));
        assert!(rendered.ends_with("driver-bound      fb000000.gpu panthor\n"));
    }
}
