//! Typed config model — hardware layers, kernel definitions, recipes, and the
//! resolved build.
//!
//! Every type here is deserialized from a TOML config layer and validated at
//! load. A malformed or incomplete config is therefore a typed error *before* any
//! build work starts. The axis enums ([`Arch`], [`Soc`], [`BootMethod`]) are
//! Rust enums rather than strings, so the compiler enforces completeness as new
//! targets are added.

use crate::error::ConfigError;
use crate::pins::PinKind;
use crate::shorthand::{shorthand_deserialize, Shorthand};
use crate::size::{ImageSize, Size};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Console log level every build boots with: show `KERN_ERR` and worse, keep the
/// rest in the kernel ring buffer.
///
/// A console at the kernel's default level shows everything down to `KERN_INFO`. That
/// lets a single chatty driver print faster than a login can be typed. The console
/// becomes unusable exactly when a first boot needs it.
///
/// Out-of-tree vendor drivers are the usual source. A bare `printk()` has no
/// severity, so it is logged at `CONFIG_MESSAGE_LOGLEVEL_DEFAULT` (`KERN_WARNING`) no
/// matter how trivial the message. Such calls are often ungated by any of the driver's
/// own debug options.
///
/// Gating the *console* bounds that noise for every driver at once, including the
/// ones whose verbosity nothing else can reach.
///
/// Nothing is lost. Suppressed lines still reach the ring buffer and the journal, so
/// `dmesg` and `journalctl -k` show the full boot.
///
/// A board that needs a louder console appends its own `loglevel=` to
/// [`kernel_cmdline`](DeviceLayer::kernel_cmdline). Device arguments are appended
/// after this one, and the kernel takes the last value.
pub const CONSOLE_LOGLEVEL_ARG: &str = "loglevel=4";

/// The [`supported_suites`](DeviceLayer::supported_suites) entry meaning "any
/// well-formed Debian codename".
///
/// A wildcard rather than a codename, deliberately. Debian codenames are drawn from
/// `[A-Za-z0-9._-]`, so `*` can never name a real suite, and a device can never mean
/// this by accident.
///
/// It is the whole list or none of it. A device that accepts everything has nothing
/// more to say, and `["*", "forky"]` would state two incompatible claims at once.
pub const ANY_SUITE: &str = "*";

/// Instruction-set architecture of a target.
///
/// Serialized in kebab-case (`arm64`, `armv7`, `armv6`, `riscv64`), which is also the
/// stem of the file under `arches/`. New architectures are added as variants so
/// the compiler flags every match that must handle them.
///
/// The variant is the ISA a target's binaries must run on, not the archive that
/// serves them. Two variants can share a Debian architecture name: [`Armv6`](Arch::Armv6)
/// and [`Armv7`](Arch::Armv7) are both `armhf`, at different baselines. A distro layer
/// states which of them its archive serves
/// ([`DistroLayer::arches`](crate::distro::DistroLayer::arches)), and that is what keeps an
/// ARMv6 board off an archive built for ARMv7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Arch {
    /// 64-bit Arm (AArch64) — the RK35xx family.
    Arm64,
    /// 32-bit Arm v7 — e.g. RK3288.
    Armv7,
    /// 32-bit Arm v6 with VFPv2, hard-float, such as the BCM2835's ARM1176JZF-S. Raspbian's
    /// `armhf` is built at this baseline. Debian's `armhf` requires ARMv7 and does not run
    /// here.
    Armv6,
    /// 64-bit RISC-V — e.g. Milk-V Mars.
    Riscv64,
}

impl Arch {
    /// The Debian architecture name for this ISA — what `dpkg`, the archive, and
    /// deb `Architecture:` fields expect.
    ///
    /// This differs from [`as_str`](Arch::as_str) for 32-bit Arm. Its Debian
    /// architecture is `armhf` (hard-float), not the `armv7` or `armv6` ISA spelling used
    /// for the config file stem. Both 32-bit variants map to `armhf`, because the name
    /// says the ABI and the archive's baseline says the ISA. A distro layer therefore
    /// lists the variants it serves rather than the Debian names.
    pub fn debian_arch(&self) -> &'static str {
        match self {
            Arch::Arm64 => "arm64",
            Arch::Armv7 | Arch::Armv6 => "armhf",
            Arch::Riscv64 => "riscv64",
        }
    }

    /// The `qemu-user` token for this ISA — the `<token>` in `qemu-<token>`, naming
    /// both the interpreter binary and its `binfmt_misc` handler.
    ///
    /// A property of the ISA rather than of any layer, hence here and not in config.
    /// qemu calls 32-bit Arm `arm` and 64-bit Arm `aarch64`. That matches neither
    /// [`as_str`](Arch::as_str) nor [`debian_arch`](Arch::debian_arch).
    ///
    /// On a cross host this interpreter executes every target binary a package build
    /// runs. It is therefore a build input as much as the compiler is.
    pub fn qemu_arch(&self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64",
            Arch::Armv7 | Arch::Armv6 => "arm",
            Arch::Riscv64 => "riscv64",
        }
    }

    /// Where the kernel installs the DTB it builds at `kernel_dtb`, a path under the DT
    /// output directory such as `broadcom/bcm2835-rpi-zero-w.dtb`. The result is
    /// relative to the install directory, which a kernel's Debian package makes
    /// `/usr/lib/linux-image-<release>/`.
    ///
    /// 32-bit Arm selects `ARCH_WANT_FLAT_DTB_INSTALL` unconditionally, so its DTBs
    /// install flat under their file names. Every other architecture keeps the vendor
    /// directory. The layout is the kernel architecture's, so no board states it.
    pub fn installed_dtb<'a>(&self, kernel_dtb: &'a str) -> &'a str {
        match self {
            Arch::Armv7 | Arch::Armv6 => kernel_dtb.rsplit('/').next().unwrap_or(kernel_dtb),
            Arch::Arm64 | Arch::Riscv64 => kernel_dtb,
        }
    }

    /// What this ISA fixes about booting it through UEFI with GRUB, for the
    /// [`Efi`](Loader::Efi) loader.
    ///
    /// A specification or GRUB's own platform naming sets every value, and no board
    /// does. It therefore lives here rather than in a layer.
    pub fn efi(&self) -> EfiArch {
        match self {
            Arch::Arm64 => EfiArch {
                removable_file: "BOOTAA64.EFI",
                grub_platform: "arm64-efi",
                grub_file: "grubaa64.efi",
                grub_package: "grub-efi-arm64",
            },
            // The UEFI specification gives one removable file for 32-bit Arm, whatever
            // the ISA version, and GRUB has one platform.
            Arch::Armv7 | Arch::Armv6 => EfiArch {
                removable_file: "BOOTARM.EFI",
                grub_platform: "arm-efi",
                grub_file: "grubarm.efi",
                grub_package: "grub-efi-arm",
            },
            Arch::Riscv64 => EfiArch {
                removable_file: "BOOTRISCV64.EFI",
                grub_platform: "riscv64-efi",
                grub_file: "grubriscv64.efi",
                grub_package: "grub-efi-riscv64",
            },
        }
    }
}

/// What an ISA fixes about booting it through UEFI with GRUB ([`Arch::efi`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EfiArch {
    /// The file the UEFI specification gives for this ISA under `\EFI\BOOT\` on
    /// removable media (`BOOTAA64.EFI`). Firmware with no boot entry of its own loads
    /// it. Every firmware these images boot under is one, since none keeps a variable a
    /// running Linux wrote.
    pub removable_file: &'static str,
    /// GRUB's platform name (`arm64-efi`): its module directory under
    /// `/usr/lib/grub/`, the directory `grub-install` copies those modules to under
    /// `/boot/grub/`, and the format `grub-mkimage` writes.
    pub grub_platform: &'static str,
    /// The name `grub-install` gives the loader under `\EFI\<distributor>\`
    /// (`grubaa64.efi`).
    pub grub_file: &'static str,
    /// The package that installs GRUB for this platform, with the maintainer scripts
    /// that reinstall the loader when GRUB is upgraded on the board (`grub-efi-arm64`).
    pub grub_package: &'static str,
}

/// System-on-chip. Selects the shared SoC layer (`socs/<soc>.toml`) that in turn
/// gives the [`Arch`], device-tree directory, and accel module list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Soc {
    /// Rockchip RK3588 (RK1's SoC).
    Rk3588,
    /// Rockchip RK3576.
    Rk3576,
    /// Rockchip RK3566.
    Rk3566,
    /// Rockchip RK3328, and the RK3228H, which Linux, u-boot and TF-A treat as the same
    /// SoC.
    Rk3328,
    /// Rockchip RK3288 (armv7).
    Rk3288,
    /// Broadcom BCM2835 (armv6): the original Raspberry Pi and the Pi Zero family's
    /// ARM1176JZF-S with a VideoCore IV GPU.
    Bcm2835,
    /// Broadcom BCM2711 (arm64): the Raspberry Pi 4 family's four Cortex-A72 cores with a
    /// VideoCore VI GPU.
    Bcm2711,
}

/// How a board boots: what the boot payload is, where it is written, and what the
/// firmware expects to find. A device selects one from its
/// `supported_boot_methods`, and the method's [`BootMethodLayer`] variant defines the
/// details.
///
/// This is the closed set of *implemented* methods. Every variant has a layer
/// struct and an engine path. Adding a board is therefore adding config, and adding a
/// boot method is a variant plus its struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BootMethod {
    /// Rockchip idbloader + `u-boot.itb` in the raw gap, with the device's [`DdrInit`]
    /// TPL and the selected [`Bl31Provider`]'s BL31.
    RockchipRkbin,
    /// ChromeOS depthcharge: a vboot-signed kernel FIT in a ChromeOS kernel
    /// partition, selected by GPT attribute bits. The firmware is the board's own
    /// (coreboot in SPI flash), so nothing bootloader-shaped is built or written.
    Depthcharge,
    /// Raspberry Pi VideoCore firmware: the SoC's boot ROM, or the bootloader it starts,
    /// loads the GPU firmware from a FAT partition. That firmware loads the kernel, the
    /// initramfs and the device tree its `config.txt` lists. The medium has an MBR, the
    /// one partition table every Raspberry Pi reads. Nothing is compiled: the firmware
    /// is fetched at a pinned commit.
    RpiFirmware,
}

/// Image packaging topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    /// One image: bootloader in the raw gap ahead of the rootfs partition.
    Combined,
    /// Two artifacts: a bootloader-only image plus a bootloader-agnostic rootfs
    /// image for a separate disk.
    Split,
}

/// What finds the kernel on the image and starts it, on a boot method whose firmware
/// leaves that to the image.
///
/// A boot method lists the loaders it supports
/// ([`RockchipRkbinLayer::loaders`]), and a recipe or `--loader` selects one. Each
/// loader is a config layer of its own (`loaders/<loader>.toml`, [`LoaderLayer`]). Its
/// overlay installs the kernel hooks that keep the loader's configuration current
/// when a kernel is installed on the running board.
///
/// `depthcharge` has no loader: its firmware loads the signed kernel itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Loader {
    /// u-boot's distro boot reads `/boot/extlinux/extlinux.conf` off the rootfs and
    /// starts the kernel it lists, with the board DTB beside it on `/boot`.
    Extlinux,
    /// UEFI. The firmware starts GRUB from an EFI system partition, at the
    /// removable-media path, and GRUB reads `/boot/grub/grub.cfg` off the rootfs. The
    /// firmware supplies the device tree, read from the same partition.
    Efi,
}

/// What `sudo` asks of the image's default account.
///
/// The account is in `sudo`'s group either way, so this decides only whether reaching
/// root through it costs a password.
///
/// It is the multiplier on the first-boot credential. Under
/// [`Nopasswd`](Self::Nopasswd) anything that can log in can then become root without
/// proving anything further. That includes a login with an authorized key, which never
/// needed the password at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SudoPolicy {
    /// `NOPASSWD: ALL` — root with no further prompt. Suits a single-operator board
    /// that runs nothing reachable beyond a trusted network, or a first-boot script
    /// that has to reach root unattended.
    Nopasswd,
    /// `ALL` — `sudo` prompts for the account's own password. The default, because root
    /// then costs one more proof than a login. An open session at the console is not
    /// root on its own, and neither is a key-based login or a process running as the
    /// account.
    #[default]
    Password,
}

impl SudoPolicy {
    /// The `sudoers` right-hand side this policy grants, for the drop-in the rootfs
    /// customize step writes as `<user> ALL=(ALL) <this>`.
    pub fn sudoers_spec(&self) -> &'static str {
        match self {
            SudoPolicy::Nopasswd => "NOPASSWD: ALL",
            SudoPolicy::Password => "ALL",
        }
    }
}

/// Where an image's first-boot password comes from: the `first_boot_password` key.
///
/// A selector rather than "a hash present means supplied". A recipe can then return to
/// [`Generated`](Self::Generated) beneath an overlay that supplies a hash.
/// [`Supplied`](Self::Supplied) with no hash anywhere is an error that reports the
/// missing key, never a quiet fallback to a generated password.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordSourceKind {
    /// The build draws a password of its own for every image it assembles, and writes it
    /// to the image's private credential document ([`crate::credential`]). The default.
    #[default]
    Generated,
    /// The config gives the password's crypt hash (`first_boot_password_hash`), and the
    /// build splices it in as given. The build never sees the plaintext and writes no
    /// credential document, so an image built by another account (a service account, CI)
    /// has nothing to hand over.
    Supplied,
}

/// An image's resolved first-boot password: where it comes from, and whether the image
/// ships it expired.
///
/// Resolution guarantees the source is complete. A generated length is within
/// [`MIN_PASSWORD_LENGTH`]`..=`[`MAX_PASSWORD_LENGTH`], and a supplied hash passed
/// [`CryptHash::parse`](crate::crypthash::CryptHash::parse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FirstBootPassword {
    /// Where the password comes from.
    pub source: PasswordSource,
    /// Whether the image ships the password expired (`lstchg` 0 in `/etc/shadow`), so the
    /// first login must set a new one. Unset, the password stands until the account
    /// changes it, and password aging is off for the account.
    ///
    /// Resolution guarantees it is unset when the image authorizes an SSH key, since an
    /// expired password stops a login by key until it is changed. Otherwise it is the
    /// configured `first_boot_password_expire`, for a generated and a supplied password
    /// alike.
    pub expire: bool,
}

/// Where a resolved first-boot password comes from, with what that source needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PasswordSource {
    /// A password drawn per assembled image.
    Generated {
        /// Its length in characters.
        length: u8,
    },
    /// The operator's own, known by its hash. Serialized as the hash's scheme and
    /// fingerprint only ([`CryptHash`](crate::crypthash::CryptHash)).
    Supplied {
        /// The hash spliced into `/etc/shadow`.
        hash: crate::crypthash::CryptHash,
    },
}

impl PasswordSource {
    /// Which source this is, without what it contains.
    pub fn kind(&self) -> PasswordSourceKind {
        match self {
            PasswordSource::Generated { .. } => PasswordSourceKind::Generated,
            PasswordSource::Supplied { .. } => PasswordSourceKind::Supplied,
        }
    }
}

impl FirstBootPassword {
    /// What a record states about this password without holding it.
    pub fn record(&self) -> PasswordRecord {
        PasswordRecord {
            source: self.source.kind(),
            expires: self.expire,
            hash_fingerprint: match &self.source {
                PasswordSource::Generated { .. } => None,
                PasswordSource::Supplied { hash } => Some(hash.fingerprint()),
            },
        }
    }
}

/// An image's first-boot password as a record states it: where it came from, whether it
/// expires, and for a supplied hash, the hash's
/// [fingerprint](crate::crypthash::CryptHash::fingerprint). Never the password or the
/// hash.
///
/// The image stage's inventory entry contains it. That is how `try` and `press` tell that
/// the image does not have the password the recipe resolves to now. The provenance
/// manifest's `[credentials]` records the same three facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordRecord {
    /// Where the password came from.
    pub source: PasswordSourceKind,
    /// Whether the image ships it expired.
    pub expires: bool,
    /// The supplied hash's fingerprint. Absent for a generated password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_fingerprint: Option<String>,
}

impl PasswordRecord {
    /// The record in a phrase: `supplied (sha256:1a2b...), expires at first login`.
    pub fn describe(&self) -> String {
        let source = match &self.hash_fingerprint {
            Some(fp) => format!("{} ({fp})", self.source),
            None => self.source.to_string(),
        };
        format!("{source}, {}", expiry_phrase(self.expires))
    }

    /// Why an image whose password this record describes is not the image `now`
    /// describes, or `None` when they agree. The message describes both sides, so a stale
    /// image reads as such rather than as a login that fails for no stated reason.
    pub fn mismatch(&self, now: &PasswordRecord) -> Option<String> {
        (self != now).then(|| {
            format!(
                "the image's first-boot password is {}, and the recipe now resolves {}",
                self.describe(),
                now.describe()
            )
        })
    }
}

/// How a first-boot password's expiry reads in a status line.
pub fn expiry_phrase(expires: bool) -> &'static str {
    if expires {
        "expires at first login"
    } else {
        "does not expire"
    }
}

/// Generated first-boot password length a config root that says nothing gets.
///
/// 12 symbols over the builder's 56-symbol unambiguous alphabet is ~70 bits. That is
/// far past what an attacker guessing at the login could reach.
///
/// It also stays out of reach of an *offline* attack on the password hash, which is
/// the reason it is not lower. The hash travels inside any image that is copied or
/// published before its first login replaces it.
pub const DEFAULT_PASSWORD_LENGTH: u8 = 12;

/// Shortest generated first-boot password a config root can ask for.
///
/// 8 symbols is ~46 bits, still far beyond reach at the tens-of-guesses-per-second an
/// `sshd` on one of these boards will service. That is what makes it a minimum rather
/// than a recommendation.
///
/// It gives up the offline margin [`DEFAULT_PASSWORD_LENGTH`] keeps. It therefore
/// suits an image that is flashed and booted by one operator, rather than one that is
/// distributed.
pub const MIN_PASSWORD_LENGTH: u8 = 8;

/// Longest generated first-boot password a config root can ask for. A bound on typos
/// rather than on security. Nothing above this is more secure in any way that can be
/// measured. A `120` where `12` was meant fails, rather than producing a credential
/// nobody can transcribe at a console.
pub const MAX_PASSWORD_LENGTH: u8 = 64;

/// Provenance of a kernel — and, since two of these are compiled from source and
/// one is not, which shape its definition takes ([`KernelDef`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KernelFlavor {
    /// Upstream/mainline (or `linux-stable`). Compiled from source, patched by a
    /// series.
    Mainline,
    /// Vendor / out-of-tree BSP tree. Compiled from source, typically shipped
    /// pre-patched.
    Vendor,
    /// The distribution's own kernel package (`linux-image-armmp`), installed from
    /// the Debian mirror like any other package. Nothing is compiled, patched, or
    /// configured. There is no source ref, no defconfig, no fragments, and no patch
    /// series. The exact version is pinned by name, version and sha256 in the rootfs
    /// package manifest, rather than by a commit in the lock.
    DistroPackage,
}

/// Where the BL31 a `rockchip-rkbin` u-boot packs into `u-boot.itb` comes from.
///
/// BL31 is the EL3 runtime firmware: it brings up the secondary cores, implements PSCI, and
/// serves the SCMI clocks Linux asks for. The DDR init TPL is a separate program, chosen
/// by the board's [`DdrInit`] whichever provider is selected.
///
/// The provider is a build-point axis. The SoC layer states which providers exist for
/// the part, a device states which ones it supports
/// ([`supported_bl31`](DeviceLayer::supported_bl31)), and a recipe or `--bl31` selects
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bl31Provider {
    /// Rockchip's prebuilt BL31, fetched from the rkbin repository at a pinned commit
    /// and verified by sha256 ([`RkbinLayer::atf`]).
    Rkbin,
    /// Trusted Firmware-A built from source at a pinned commit ([`TfaSource`]).
    Tfa,
}

/// Where the DDR init TPL at the head of `idbloader.img` comes from.
///
/// The TPL is the first code the boot ROM runs. It brings up the DRAM at one fixed clock,
/// and nothing later in a mainline boot changes that clock. Which TPL works depends on the
/// memory parts a board has. So this is a fact of the device ([`DeviceLayer::ddr_init`]),
/// and a recipe cannot select it.
///
/// u-boot's Kconfig decides which one the build packs (`CONFIG_ROCKCHIP_EXTERNAL_TPL`),
/// and the u-boot stage refuses a configured tree that disagrees with this value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DdrInit {
    /// Rockchip's prebuilt DDR init, fetched from the rkbin repository at a pinned commit
    /// and verified by sha256 ([`RkbinLayer::tpl`]).
    #[default]
    Rkbin,
    /// The TPL u-boot compiles from its own source, with the memory timings its
    /// defconfig's device tree names. u-boot has one for older SoCs, the RK3328 among
    /// them.
    UBoot,
}

/// Implements `as_str` / [`Display`](fmt::Display) / [`FromStr`] for a config
/// enum, keeping the wire string, the file stem, and error/parsing text in a
/// single source of truth alongside the serde `rename_all`.
macro_rules! kebab_enum {
    ($ty:ty { $($variant:ident => $s:literal),+ $(,)? }) => {
        impl $ty {
            /// The canonical kebab-case string — matches the serialized TOML
            /// value and the config file stem (e.g. `arches/arm64.toml`).
            pub fn as_str(&self) -> &'static str {
                match self { $(<$ty>::$variant => $s),+ }
            }
            /// Every variant, in declaration order — the closed set of valid
            /// values for this axis. Drives discovery (listing) and the
            /// `new-device` scaffold's menus, which offer exactly these.
            pub fn all() -> &'static [$ty] {
                &[$(<$ty>::$variant),+]
            }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $ty {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s { $($s => Ok(<$ty>::$variant),)+
                    other => Err(format!("unknown {}: '{}'", stringify!($ty), other)) }
            }
        }
    };
}

kebab_enum!(Arch { Arm64 => "arm64", Armv7 => "armv7", Armv6 => "armv6", Riscv64 => "riscv64" });
kebab_enum!(Soc {
    Rk3588 => "rk3588", Rk3576 => "rk3576", Rk3566 => "rk3566", Rk3328 => "rk3328",
    Rk3288 => "rk3288", Bcm2835 => "bcm2835", Bcm2711 => "bcm2711" });
kebab_enum!(BootMethod {
    RockchipRkbin => "rockchip-rkbin", Depthcharge => "depthcharge", RpiFirmware => "rpi-firmware" });
kebab_enum!(DdrInit { Rkbin => "rkbin", UBoot => "u-boot" });
kebab_enum!(Layout { Combined => "combined", Split => "split" });
kebab_enum!(Loader { Extlinux => "extlinux", Efi => "efi" });
kebab_enum!(SudoPolicy { Nopasswd => "nopasswd", Password => "password" });
kebab_enum!(PasswordSourceKind { Generated => "generated", Supplied => "supplied" });
kebab_enum!(KernelFlavor {
    Mainline => "mainline", Vendor => "vendor", DistroPackage => "distro-package" });
kebab_enum!(Bl31Provider { Rkbin => "rkbin", Tfa => "tfa" });
kebab_enum!(Deliverable { Image => "image", Uboot => "uboot" });

/// Implements the accessors of the fields every variant's struct has, for a layer enum
/// whose variants differ in the rest.
macro_rules! shared_fields {
    ($ty:ident $variants:tt $($(#[$doc:meta])* $field:ident: $ret:ty;)+) => {
        impl $ty {
            $(
                $(#[$doc])*
                pub fn $field(&self) -> &$ret {
                    shared_fields!(@read self.$field, $ty $variants)
                }
            )+
        }
    };
    (@read $this:ident.$field:ident, $ty:ident { $($variant:ident),+ }) => {
        match $this { $($ty::$variant(layer) => &layer.$field),+ }
    };
}

// ---------------------------------------------------------------------------
// Hardware layers
// ---------------------------------------------------------------------------

/// Invariants shared by every target of one [`Arch`] (`arches/<arch>.toml`).
///
/// These are toolchain/kbuild facts that never vary within an architecture, so
/// they live once at the arch layer rather than being repeated per device.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchLayer {
    /// `ARCH=` passed to kbuild (e.g. `arm64`).
    pub kernel_arch: String,
    /// `KBUILD_IMAGE` — the built kernel image path within the tree.
    pub kbuild_image: String,
    /// `CROSS_COMPILE` prefix, used only when the host arch differs from the
    /// target. Ignored on native builds.
    pub cross_compile: String,
    /// Runtime checks every board of this architecture must pass on the booted image
    /// (`[[expect]]`), such as the spelling its kernel gives a bus fault.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// An explicit git source: a clone URL plus a default ref (branch/tag/commit),
/// resolved to an exact commit in the lock. Used for the media-accel userspace
/// and ffmpeg trees, which are always concrete forks. A kernel differs, and can
/// use a named-tree indirection — see [`KernelSource`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitSource {
    /// Clone URL.
    pub git: String,
    /// Default branch/tag/commit constraint. The exact commit is pinned in the
    /// lock (`ref` in TOML).
    #[serde(rename = "ref")]
    pub git_ref: String,
}

/// One media-accel userspace source tree, as the SoC layer authors it. It contains a
/// pinned fork, the `.deb`s its packaging produces, and how the ffmpeg build relates
/// to it.
///
/// **A tree is a value, not a field.** The set lives at the SoC layer because *which*
/// trees exist is a property of the part. An RK3588 has a vendor `mpp_service` for
/// `librockchip-mpp` to bind, and a CSF GPU with no mainline driver. An RK3576 has
/// neither, and pins `librga` alone.
///
/// Declaring them as a list rather than as three named fields is what makes a fourth
/// tree a file edit rather than a schema change. So is a different family's stack
/// entirely. The stage, the lock, the plan nodes and the CLI all loop over whatever is
/// here. This is the shape `kmods/<name>.toml` already has for out-of-tree drivers,
/// for the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserspaceTree {
    /// The tree's name. It is its directory under `<work>/userspace/`, its
    /// `userspace:<name>` artifact-cache node, and its label in logs. It is also the key
    /// `--userspace-ref` and the lock address it by. Resolution requires a bare
    /// identifier (lowercase letters, digits, `-` and `_`) that no other tree of the SoC
    /// has, since it becomes a path component and a cache key.
    pub name: String,
    /// Clone URL of the fork.
    pub git: String,
    /// Default branch/tag/commit constraint. The exact commit is pinned in the lock
    /// (`ref` in TOML).
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Every `.deb` this tree's `dpkg-buildpackage` produces, in install order.
    ///
    /// The stage collects by these names and its **resume check requires every one**: a
    /// crash between a multi-binary package's outputs must not look finished. Naming
    /// them here rather than deriving them from the tree keeps the check possible
    /// without a checkout.
    pub debs: Vec<String>,
    /// The runtime library and its `-dev`, in that order — what a *consumer* of this
    /// tree links against, and a subset of [`debs`](Self::debs).
    ///
    /// A separate list because the vendor packaging does not relate the two.
    /// `librockchip-mpp-dev` declares `Depends: librockchip-mpp1`, but `librga-dev`
    /// declares nothing at all.
    ///
    /// A build root given only the `-dev` packages therefore has librga's headers and
    /// its `.pc` file but no `librga.so`, and ffmpeg's link probe fails.
    ///
    /// The runtime library is also what contains the `shlibs` `dpkg-shlibdeps` reads,
    /// which is what makes the produced deb's `Depends` resolvable.
    ///
    /// Empty for a tree nothing links against — libmali, which ships a GPU blob no
    /// other package in this build build-depends on.
    #[serde(default)]
    pub links: Vec<String>,
    /// The `./configure` flag ffmpeg passes when it is built against this tree, e.g.
    /// `--enable-rkmpp`. Absent for a tree ffmpeg does not know about.
    #[serde(default)]
    pub ffmpeg_flag: Option<String>,
    /// Other trees this one's *ffmpeg support* needs, by name. When any is absent from
    /// the SoC's set, this tree is still built and shipped — it is simply not one
    /// ffmpeg is configured against.
    ///
    /// The live case is rkrga. Its filters allocate `AVRKMPPFramesContext` frames, and
    /// ffmpeg's own `./configure` rejects `--enable-rkrga` without `--enable-rkmpp`.
    ///
    /// On a SoC that pins `librga` and no `mpp`, the produced ffmpeg therefore contains
    /// no librga `NEEDED` entry at all. `librga2` still ships, for programs that speak
    /// the API directly.
    #[serde(default)]
    pub ffmpeg_requires: Vec<String>,
    /// This tree takes the patch series' `userspace` scope. Exactly one tree per SoC
    /// does, which is the MPP CMA fix. The flag is here rather than a name comparison
    /// in the stage, so a second family's patched tree needs no code.
    #[serde(default)]
    pub patched: bool,
    /// Built only when a build asks for it by name (`--userspace <name>`). `false` — the
    /// default — is built whenever the SoC declares it.
    ///
    /// The live case is libmali. The transcode pipeline runs on the VPU and the RGA
    /// rather than the GPU, so a headless box never needs the blob. Compiling its
    /// variant matrix is minutes for nothing.
    #[serde(default)]
    pub optional: bool,
    /// Extra Debian build-dependencies this tree's own `./configure` or `meson` probes
    /// need, over the stage's shared set.
    ///
    /// Layered for the **whole stage**, not per package. One build root serves every
    /// tree, so these `.pc` files are present in the root the other trees' probes run
    /// in too. That is why enabling an optional tree moves every tree's cache key.
    #[serde(default)]
    pub build_deps: Vec<String>,
    /// Restrict this tree's `debian/targets` to one variant, skipping the rest of a
    /// vendor variant matrix.
    ///
    /// libmali's is ~140 GPU variants, of which one board needs one. Absent leaves the
    /// packaging's own target list alone.
    #[serde(default)]
    pub targets_filter: Option<String>,
}

/// Default in-repo directory a [`KmodLayer`]'s quilt patches live in.
fn default_kmod_patch_dir() -> String {
    "debian/patches".to_string()
}

/// One out-of-tree kernel-module set, as authored in `kmods/<name>.toml`. It contains a
/// pinned git repo, the in-repo subdirectory the `make M=` build runs in, the patches
/// to apply first, and the module objects to ship.
///
/// Its own config layer rather than a block on the device. Every field here is a
/// property of the *driver* rather than of the board. Two boards having the same
/// chip name the same kmod, instead of copying its declaration.
///
/// A device selects one by name ([`device_kmods`](DeviceLayer::device_kmods)) and
/// cannot override any field. The deb is `<name>-modules-<kver>` and the
/// artifact-cache node is `kmod:<name>`, so two boards tuning one name differently
/// would put different content behind the same key. A board needing different
/// `make_args` authors its own `kmods/<name>.toml`.
///
/// The kmod build node fetches the repo at the locked commit, then applies
/// [`repo_patches`](Self::repo_patches) (from the repo's own quilt) and
/// [`local_patches`](Self::local_patches) (boot2deb-authored, e.g. a per-kernel compat
/// shim). It builds the module against the freshly built kernel tree, and stages the
/// resulting `.ko`s into `/lib/modules/<kver>/updates/`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KmodLayer {
    /// One-line description, shown by `list-kmods` — what chip or subsystem the driver
    /// serves, since the name alone is usually a part number.
    pub description: String,
    /// Clone URL. The exact commit is pinned in the lock like a [`GitSource`].
    pub git: String,
    /// Default branch/tag/commit. The exact commit is pinned in the lock (`ref` in
    /// TOML).
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// `make M=<subdir>` path, repo-root-relative (e.g.
    /// `src/SDIO/driver_fw/driver/aic8800`). Resolution guarantees it is relative and
    /// `..`-free.
    pub subdir: String,
    /// In-repo directory holding [`repo_patches`](Self::repo_patches) (default
    /// `debian/patches`).
    #[serde(default = "default_kmod_patch_dir")]
    pub patch_dir: String,
    /// Ordered subset of the *fetched repo's own* quilt under
    /// [`patch_dir`](Self::patch_dir) to `git apply -p1`, in apply order. Each is a bare
    /// filename (no path separator). Empty builds the repo as fetched.
    #[serde(default)]
    pub repo_patches: Vec<String>,
    /// Ordered boot2deb-authored patches applied *after* the repo's own, each a bare
    /// filename under `kmods/<name>/patches/` (resolved along the overlay search path
    /// like a fragment, so an out-of-tree overlay can replace a shim without forking the
    /// kmod). This is where a per-kernel compat shim boot2deb maintains — and intends to
    /// upstream — lives until the tracked fork includes it.
    #[serde(default)]
    pub local_patches: Vec<String>,
    /// Extra `make` variables for the module build, each a bare `KEY=VALUE`
    /// (e.g. `CONFIG_FDRV_NO_REG_SDIO=y` to select the direct-probe SDIO path, or
    /// `CONFIG_AIC8800_BTLPM_SUPPORT=n` to drop a module that needs no build). No
    /// whitespace or shell metacharacters — they are passed as argv, not a shell line.
    #[serde(default)]
    pub make_args: Vec<String>,
    /// `.ko` basenames to collect and ship (with or without the `.ko` suffix). Empty
    /// ships every `.ko` the build produces under [`subdir`](Self::subdir).
    #[serde(default)]
    pub modules: Vec<String>,
    /// Firmware shipped alongside the module, taken from the *same* pinned repo. A
    /// driver and the exact firmware it expects therefore move together on one pin.
    /// `None` for a module that needs no firmware. Packaged as a separate
    /// `<name>-firmware` deb (see [`KmodFirmware`]), never vendored into the config tree.
    #[serde(default)]
    pub firmware: Option<KmodFirmware>,
    /// Runtime checks this driver must pass on the booted image (`[[expect]]`) —
    /// its firmware present where the compiled-in path looks, its device node up.
    /// Declared with the driver rather than per board so every board naming this
    /// kmod inherits its contract.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// A [`KmodLayer`] with the name resolution took it from — the `kmods/<name>.toml` stem,
/// which is the whole identity of a kmod (the deb is `<name>-modules-<kver>`, the cache
/// node `kmod:<name>`, the lock pin keyed on it). Recording the name only here, and not in
/// the authored layer, keeps a file and the thing it declares from disagreeing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedKmod {
    /// The `kmods/<name>.toml` stem. Resolution guarantees it is dpkg-package-name-safe
    /// (lowercase alphanumeric plus `-`/`+`/`.`, starting alphanumeric).
    pub name: String,
    /// One-line description of the driver, recorded so a resolved build reads as what it
    /// builds rather than a list of part numbers.
    pub description: String,
    /// Clone URL. The exact commit is pinned in the lock.
    pub git: String,
    /// Default branch/tag/commit the lock pins a commit from.
    pub git_ref: String,
    /// `make M=<subdir>` path. Resolution guarantees it is relative and `..`-free.
    pub subdir: String,
    /// In-repo directory holding [`repo_patches`](Self::repo_patches). Resolution
    /// guarantees it is relative and `..`-free.
    pub patch_dir: String,
    /// The fetched repo's own quilt entries to apply, in order. Each a bare filename.
    pub repo_patches: Vec<String>,
    /// boot2deb-authored patches applied after the repo's own, in order. Each a bare
    /// filename the CLI resolves to `kmods/<name>/patches/<file>` along the search path.
    pub local_patches: Vec<String>,
    /// Extra `make` variables. Resolution guarantees each is a bare `KEY=VALUE` with no
    /// whitespace or shell metacharacters.
    pub make_args: Vec<String>,
    /// `.ko` basenames to ship. Each a bare name. Empty ships everything built.
    pub modules: Vec<String>,
    /// Firmware from the same pin, or `None`. Resolution guarantees both its paths are
    /// relative and `..`-free.
    pub firmware: Option<KmodFirmware>,
}

/// Firmware a [`KmodLayer`] ships from its own pinned repo, kept out of the per-kernel
/// modules deb deliberately.
///
/// Firmware is not kernel-version-specific, and two coexisting kernels (A/B slots, an
/// in-progress upgrade) would each own the same firmware path and collide in dpkg. So
/// it becomes its own `Architecture: all` `<name>-firmware` deb with no kernel
/// dependency, versioned by the driver commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KmodFirmware {
    /// Repo-root-relative directory whose files are shipped (e.g. a vendor `fw/`
    /// directory). Resolution guarantees it is relative and `..`-free. All regular files
    /// directly under it are staged. Subdirectories are not descended.
    pub subdir: String,
    /// Rootfs-relative install directory the files land in (e.g.
    /// `usr/lib/firmware/aic8800_fw/SDIO/aic8800D80`) — the path the driver's compiled-in
    /// loader reads. Resolution guarantees it is relative and `..`-free.
    pub install: String,
}

/// The ffmpeg source pair: a mainline V4L2-stateless decode base with the
/// Rockchip rkmpp-encode / rkrga-filter graft applied on top.
///
/// The graft is intentional. Decode stays on the mainline V4L2 path from `base`,
/// while only the encode and scale commits are taken from `rockchip`. `rockchip`'s
/// own (vendor-MPP) decode path is *not* wanted, as mainline lacks its HAL.
///
/// The graft is materialized as an ordered `git am` series in the series' `ffmpeg`
/// scope. One graft commit (the RKMPP hwcontext) needs a 3-way conflict resolution
/// that a plain cherry-pick cannot reproduce, so the resolved commits are shipped as
/// patches.
///
/// `rockchip` records the provenance tree those patches were derived from. The build
/// fetches only `base` and applies the series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FfmpegSources {
    /// Base tree containing mainline V4L2-request stateless decode.
    pub base: GitSource,
    /// Rockchip rkmpp encoder + rkrga filter tree the graft patches were derived
    /// from — provenance, pinned in the lock. Not fetched at build time. `None` on a
    /// SoC whose ffmpeg is the base tree unmodified, which has no graft to attribute.
    #[serde(default)]
    pub rockchip: Option<GitSource>,
}

/// The initramfs a layer asks for (`[initramfs]` at the SoC and device layers).
///
/// A layer lists the modules its hardware needs before the root filesystem mounts.
/// Those are the drivers between the kernel and the root device, plus whatever a rescue
/// shell needs to be usable. Each entry's reason is a TOML comment beside it, because
/// the reason is what a later editor needs before removing one.
///
/// ```toml
/// [initramfs]
/// modules = [
///     # The SD slot's power rails are RK808 LDOs, a device-tree dependency.
///     "rk808-regulator",
///     "dw_mmc-rockchip",
/// ]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitramfsLayer {
    /// Kernel modules the initramfs must contain, as written in `modules.order`.
    ///
    /// Unioned across the SoC and device layers into
    /// [`ResolvedImage::initramfs_modules`]. The rootfs stage writes the union into a
    /// generated `modules.d` drop-in. It fails the build when a name is neither in the
    /// built initrd nor built into the kernel. Each name is also derived into an
    /// `initramfs-module` selftest check. Empty, the default, adds nothing to what
    /// `initramfs-tools` selects on its own.
    #[serde(default)]
    pub modules: Vec<String>,
}

/// SoC-level invariants shared across every board using one [`Soc`]
/// (`socs/<soc>.toml`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocLayer {
    /// Human-readable SoC name.
    pub description: String,
    /// The architecture this SoC implements.
    pub arch: Arch,
    /// Device-tree subdirectory under `arch/<arch>/boot/dts/` (e.g. `rockchip`).
    pub dt_dir: String,
    /// rkbin blob defaults shared by boards on this SoC: the SoC-generic BL31 and a
    /// common-memory DDR TPL, plus BL32 where the boot chain needs OP-TEE. A device
    /// inherits these and overrides per field (typically just the TPL for different
    /// DRAM). Resolution requires the merged `tpl`, and the merged `atf` when the
    /// selected [`Bl31Provider`] is `rkbin`.
    #[serde(default)]
    pub rkbin: RkbinLayer,
    /// The Trusted Firmware-A source for this SoC (`[tfa]`), which makes the `tfa`
    /// [`Bl31Provider`] available to boards on it. The boot method supplies what the SoCs
    /// share ([`RockchipRkbinLayer::tfa`]). Absent on a SoC upstream TF-A has
    /// no platform for. It is a SoC fact because TF-A's platform port is per SoC. A
    /// board states whether it supports it through
    /// [`supported_bl31`](DeviceLayer::supported_bl31).
    #[serde(default)]
    pub tfa: Option<TfaLayer>,
    /// The GPU firmware a Raspberry Pi SoC starts through (`[gpu_firmware]`): the files
    /// its boot ROM and bootloader load, and the `config.txt` lines its firmware needs.
    /// Which files a SoC needs is a fact of its boot ROM (a BCM2835 reads `bootcode.bin`,
    /// a BCM2711 does not), hence here. The boot method's own
    /// [`gpu_firmware`](RpiFirmwareLayer::gpu_firmware) supplies what the SoCs share. The
    /// `rpi-firmware` boot method requires the files, and no other method reads the table.
    #[serde(default)]
    pub gpu_firmware: GpuFirmwareLayer,
    /// The modules every board on this SoC needs in its initramfs. Reaching a root
    /// filesystem is usually the same problem on every board in a family. The boards
    /// share the PMIC, the MMC controller and the USB controllers. A board adds its own
    /// through [`DeviceLayer::initramfs`].
    #[serde(default)]
    pub initramfs: InitramfsLayer,
    /// The features every image for this SoC has, such as `wifi` for a family whose boards
    /// all have a radio. They come before the device's and then the build's own selection,
    /// and are not part of a [reference](crate::buildpoint::BuildPoint::reference), so they
    /// do not name a lock. A device or a build that lists one again is
    /// [`ConfigError::HardwareFeature`].
    #[serde(default)]
    pub features: Vec<String>,
    /// SoC-specific rootfs packages added to the base set. Empty for the
    /// RK1, whose accel userspace ships via features, not the SoC layer.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Supplementary groups this SoC adds to the default account, unioned onto the
    /// base set and every other layer's.
    ///
    /// Additive rather than an override, because a group is a capability the silicon
    /// gives every board on it. `audio` belongs here on a SoC whose layer also ships
    /// the sound stack, so a board added later inherits it instead of restating it.
    /// Only a recipe replaces the resolved set outright.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Packages containing **nonfree firmware** this SoC's hardware loads at runtime,
    /// separated from [`packages`](Self::packages) so a
    /// [`libre`](CompiledKernelDef::libre) build can drop exactly them and nothing
    /// else. Merged into the rootfs set on any other build, in the same position.
    ///
    /// Nonfree firmware is declared by the two *hardware* layers, this one and
    /// [`DeviceLayer::nonfree_firmware_packages`]. Which blobs a build needs is a fact
    /// about the silicon and the board. It is not a fact about the distro substrate,
    /// the bootloader, or a userspace add-in.
    ///
    /// It sits at the SoC layer when it identifies a part every board on that SoC
    /// has. It moves down to a device when boards differ.
    #[serde(default)]
    pub nonfree_firmware_packages: Vec<PackageEntry>,
    /// Packages this SoC layer drops from the merged rootfs set — the
    /// scoped subtraction a pure package union cannot express. Unioned with every
    /// other layer's `exclude`. Any name in that union is removed from the include
    /// set (exclude wins). Empty for the RK1.
    ///
    /// Plain names, where every *include* list is a [`PackageEntry`] that can list the
    /// suites it applies to. The difference is not an oversight.
    ///
    /// An include has to be a package the archive contains, so which suite is being
    /// built decides whether the name is right. An exclude is something that must not
    /// be installed, and is satisfied just as well by a suite that never had it.
    ///
    /// Excluding a name a suite does not include is already a no-op, so there is nothing
    /// for a condition to express.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Limitations of this **silicon** that no build lifts, in sentences an operator
    /// reads. See [`Support::caveats`] for what belongs in one and
    /// [`DeviceLayer::caveats`] for the board-level half.
    ///
    /// Here when the limitation is a property of the part every board on it has. A
    /// display controller that cannot reach 4K60 constrains every board built on it.
    /// At the device layer when boards differ.
    #[serde(default, deserialize_with = "de_caveats")]
    pub caveats: Vec<String>,
    /// Pre-built `.deb`s this SoC layer pulls from outside the Debian mirror. Empty
    /// for the RK1, whose accel userspace builds from source.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// Media-accel userspace source trees, one `[[userspace]]` entry per tree this
    /// part has. Empty on a SoC that never builds the HW transcode stack, and
    /// resolution then rejects a build selecting a `requires_media_accel` feature
    /// (e.g. `media-accel-rockchip`) on it. Non-empty exactly alongside
    /// [`ffmpeg`](Self::ffmpeg) — the media-accel stack is built as a unit.
    ///
    /// A list rather than named fields: see [`UserspaceTree`].
    #[serde(default)]
    pub userspace: Vec<UserspaceTree>,
    /// ffmpeg source pair (V4L2 base + Rockchip rkmpp/rkrga), common to RK35xx.
    /// Optional under the same contract as [`userspace`](Self::userspace).
    #[serde(default)]
    pub ffmpeg: Option<FfmpegSources>,
    /// Runtime checks every board on this SoC must pass on the booted image
    /// (`[[expect]]`), compiled into `/etc/boot2deb/selftest.d/` for
    /// `boot2deb-selftest`. Here when the expectation is a property of the part. Examples
    /// are the GPU firmware the SoC's driver requests, and the codec nodes its VPUs
    /// present. At the device layer when boards differ.
    ///
    /// The mechanically checkable counterpart of [`caveats`](Self::caveats): a caveat
    /// informs, and an expectation fails.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// Bootloader-method invariants (`boot-methods/<method>.toml`), tagged per method.
///
/// Boot methods describe genuinely different things. One board's bootloader is a
/// pair of blobs boot2deb compiles and writes into a raw gap. Another's is firmware in
/// an SPI chip that loads a signed kernel out of a GPT partition.
///
/// The layer is therefore a variant per [`BootMethod`], rather than one struct whose
/// fields half apply.
///
/// The variant is chosen by the *filename*: [`ConfigRoot::boot_method`] is handed
/// the [`BootMethod`] and deserializes `boot-methods/<method>.toml` into that
/// method's struct. So each variant keeps `deny_unknown_fields` (a serde
/// internally-tagged enum would forfeit it) and an impossible layer — rkbin
/// offsets on a depthcharge board — cannot be authored at all.
///
/// [`ConfigRoot::boot_method`]: crate::loader::ConfigRoot::boot_method
#[derive(Debug, Clone)]
pub enum BootMethodLayer {
    /// Rockchip idbloader + `u-boot.itb` written into the raw gap, with an rkbin
    /// DDR TPL and the selected [`Bl31Provider`]'s BL31.
    RockchipRkbin(Box<RockchipRkbinLayer>),
    /// ChromeOS depthcharge: a vboot-signed FIT in a ChromeOS kernel partition.
    Depthcharge(DepthchargeLayer),
    /// Raspberry Pi GPU firmware reading kernel, initramfs and DTB from a FAT boot
    /// volume.
    RpiFirmware(RpiFirmwareLayer),
}

impl BootMethodLayer {
    /// Which method this layer describes.
    pub fn method(&self) -> BootMethod {
        match self {
            BootMethodLayer::RockchipRkbin(_) => BootMethod::RockchipRkbin,
            BootMethodLayer::Depthcharge(_) => BootMethod::Depthcharge,
            BootMethodLayer::RpiFirmware(_) => BootMethod::RpiFirmware,
        }
    }
}

shared_fields!(BootMethodLayer { RockchipRkbin, Depthcharge, RpiFirmware }
    /// Human-readable description.
    description: str;

    /// The SoCs whose boards can boot this way, the boot-method counterpart of
    /// [`KernelDef::supported_socs`].
    ///
    /// How a part starts is fixed by its boot ROM and by the firmware that exists for it.
    /// The pairing is therefore a fact about the method and not a choice of the board's.
    /// Resolution refuses a device whose SoC is not listed. `new-device` offers only the
    /// methods that list the chosen SoC.
    supported_socs: [Soc];

    /// Rootfs packages this boot method's wiring needs (`depthcharge-tools` for
    /// the ChromeOS method. None for `rockchip-rkbin` or `rpi-firmware`, whose boot
    /// wiring is overlay files rather than packages).
    packages: [PackageEntry];

    /// Supplementary groups this boot method adds to the default account, unioned
    /// with every other layer's.
    groups: [String];

    /// Packages this boot method drops from the merged rootfs set, unioned with
    /// every other layer's `exclude` (exclude wins).
    exclude: [String];

    /// Pre-built `.deb`s this boot method pulls from outside the Debian mirror.
    extra_debs: [ExtraDeb];

    /// Runtime checks this boot method's install must pass on the booted image
    /// (`[[expect]]`). The boot artifacts live here because their layout is the
    /// method's. It is extlinux and an on-`/boot` kernel for `rockchip-rkbin`, and a
    /// signed kernel partition (so no such files) for `depthcharge`. For `rpi-firmware`
    /// it is the firmware's boot volume.
    expect: [crate::expect::Expectation];
);

/// The `rockchip-rkbin` boot method: where the u-boot source comes from and the
/// raw offsets its payloads are written to.
///
/// The bootloader lives *outside* any filesystem, in the gap ahead of the rootfs
/// partition. The offsets are therefore the whole contract between the u-boot build
/// and the image node.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RockchipRkbinLayer {
    /// Human-readable description.
    pub description: String,
    /// SoCs whose boards can boot this way. See [`BootMethodLayer::supported_socs`].
    pub supported_socs: Vec<Soc>,
    /// Upstream u-boot git URL.
    pub uboot_source: String,
    /// Default u-boot ref, which is a constraint. The exact commit is pinned in the
    /// lock.
    pub uboot_ref: String,
    /// rkbin defaults for every SoC on this method, under the SoC layer's own `[rkbin]`.
    /// What the SoCs share is the repository and its ref
    /// ([`upstream`](RkbinLayer::upstream)).
    #[serde(default)]
    pub rkbin: RkbinLayer,
    /// Trusted Firmware-A defaults for every SoC on this method, under the SoC layer's own
    /// `[tfa]`: the repository, the release and the submodules. They make the `tfa` BL31
    /// available to no board by themselves. Only a SoC with a `[tfa]` table has it.
    #[serde(default)]
    pub tfa: TfaLayer,
    /// Clone URL of the `patches` repo the u-boot series is fetched from and pinned
    /// against, where that is not [`BaseLayer::patches_url`]. The counterpart of a kernel
    /// definition's [`patches_url`](CompiledKernelDef::patches_url).
    #[serde(default)]
    pub patches_url: Option<String>,
    /// The `patches` ref the u-boot series is pinned at, defaulting to
    /// [`DEFAULT_PATCHES_REF`] when a series is
    /// selected and this is omitted.
    #[serde(default)]
    pub patches_ref: Option<String>,
    /// Byte offset of `idbloader.img` in the raw gap (e.g.
    /// `32KiB`).
    pub idbloader_offset: Size,
    /// Byte offset of `u-boot.itb` in the raw gap (e.g. `8MiB`).
    pub uboot_itb_offset: Size,
    /// Where the image's partitions begin, at the end of the raw gap (e.g. `16MiB`).
    /// The EFI system partition starts here under the [`Efi`](Loader::Efi) loader and
    /// the rootfs follows it. Under [`Extlinux`](Loader::Extlinux) the rootfs starts
    /// here. The 1 MiB seed partition sits directly below this offset, at the tail of
    /// the `u-boot.itb` slot, under either loader.
    pub partition_offset: Size,
    /// The loaders this method's u-boot can start a kernel through. u-boot is both an
    /// extlinux reader and a UEFI implementation, so a board on this method can boot
    /// either way.
    pub loaders: Vec<Loader>,
    /// The loader a build gets when its recipe selects none. Must be one of
    /// [`loaders`](Self::loaders).
    pub default_loader: Loader,
    /// Boot-method-specific rootfs packages added to the base set. Empty here,
    /// since the boot wiring is the loader's.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Supplementary groups this boot method adds to the default account. Empty on
    /// both methods: the account opens no device for the boot wiring. Present so
    /// the merge has one shape across every layer that can have packages.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Packages this boot method drops from the merged rootfs set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Pre-built `.deb`s this boot method pulls from outside the Debian mirror.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// Runtime checks this method's boot install must pass (`[[expect]]`): the
    /// on-`/boot` kernel and initrd that either loader starts. What each loader adds
    /// is checked by its own layer.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// A loader layer (`loaders/<loader>.toml`): the packages and checks one [`Loader`]
/// brings to an image, beside the overlay tree that installs its kernel hooks.
///
/// Like [`BootMethodLayer`], the variant is chosen by the *filename*.
/// [`ConfigRoot::loader`](crate::loader::ConfigRoot::loader) is handed the [`Loader`]
/// and deserializes the file into that loader's struct, so each keeps
/// `deny_unknown_fields`.
#[derive(Debug, Clone)]
pub enum LoaderLayer {
    /// u-boot's extlinux reader.
    Extlinux(ExtlinuxLayer),
    /// UEFI, with GRUB on an EFI system partition.
    Efi(EfiLayer),
}

impl LoaderLayer {
    /// Which loader this layer describes.
    pub fn loader(&self) -> Loader {
        match self {
            LoaderLayer::Extlinux(_) => Loader::Extlinux,
            LoaderLayer::Efi(_) => Loader::Efi,
        }
    }
}

shared_fields!(LoaderLayer { Extlinux, Efi }
    /// Human-readable description.
    description: str;

    /// Rootfs packages this loader needs beyond the one the architecture gives
    /// ([`EfiArch::grub_package`], which resolution adds itself).
    packages: [PackageEntry];

    /// Packages this loader drops from the merged rootfs set, unioned with every other
    /// layer's `exclude` (exclude wins).
    exclude: [String];

    /// Runtime checks this loader's install must pass on the booted image
    /// (`[[expect]]`).
    expect: [crate::expect::Expectation];
);

/// The `extlinux` loader (`loaders/extlinux.toml`). Its wiring is overlay files: the
/// kernel hooks that copy the board DTB to `/boot` and regenerate `extlinux.conf`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtlinuxLayer {
    /// Human-readable description.
    pub description: String,
    /// Rootfs packages this loader adds to the base set.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Packages this loader drops from the merged rootfs set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Runtime checks the loader's install must pass (`[[expect]]`): the menu u-boot
    /// reads.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// The `efi` loader (`loaders/efi.toml`): GRUB on an EFI system partition, started by
/// the firmware from the removable-media path.
///
/// The partition is FAT32 and contains three things. The first is GRUB's EFI binary at
/// the removable path. The second is the same binary under the distribution's own
/// directory, where `grub-install` keeps it. The third is the board DTB under `\dtb\`,
/// where u-boot's UEFI boot reads it ([`ResolvedEfi::dtb`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EfiLayer {
    /// Human-readable description.
    pub description: String,
    /// Size of the EFI system partition (e.g. `256MiB`). Resolution
    /// requires a whole number of MiB, so the rootfs behind it stays aligned. The image
    /// node requires it to hold a conformant FAT32 volume.
    pub esp_size: Size,
    /// Rootfs packages this loader adds to the base set, beyond the architecture's
    /// GRUB package ([`EfiArch::grub_package`]).
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Packages this loader drops from the merged rootfs set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Runtime checks the loader's install must pass (`[[expect]]`).
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// The `depthcharge` boot method, which is a vboot-signed FIT written into a
/// **ChromeOS kernel partition**. The board's firmware finds it by GPT type GUID and
/// selects it by the partition's attribute bits. That firmware is coreboot plus
/// depthcharge, in an SPI chip boot2deb does not build.
///
/// Nothing here is a bootloader boot2deb produces — the payload *is* the kernel. It is built
/// by `depthchargectl` **inside the rootfs**. The same packaged hooks therefore re-sign
/// and re-flash it when the kernel is upgraded on the running board. The image node only
/// has to place the blob it produced.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthchargeLayer {
    /// Human-readable description.
    pub description: String,
    /// SoCs whose boards can boot this way. See [`BootMethodLayer::supported_socs`].
    pub supported_socs: Vec<Soc>,
    /// Byte offset of the **first** ChromeOS kernel slot (e.g.
    /// `12MiB`). The firmware scans every medium's GPT for the type GUID, and never
    /// looks at a partition's number or start, so this is a free choice.
    ///
    /// It must still clear the 8 MiB region a Veyron eMMC reserves at its head, which
    /// `12MiB` does on eMMC and costs nothing on SD/USB.
    pub kpart_offset: Size,
    /// Size of **each** ChromeOS kernel slot (e.g. `16MiB`), for a device that does
    /// not state its own. It bounds the signed payload the image can contain.
    ///
    /// The *firmware's* own limit is a property of the board profile, and is enforced
    /// by `depthchargectl`. A device built for a profile with a larger buffer overrides
    /// it with [`DeviceDepthcharge::kpart_size`].
    pub kpart_size: Size,
    /// How many kernel slots the image lays down, back to back from
    /// [`kpart_offset`](Self::kpart_offset). Range
    /// 1..=[`MAX_KPART_SLOTS`].
    ///
    /// **Two is what makes a kernel upgrade survivable.** The first slot contains the
    /// signed payload. The rest ship empty, with
    /// [`SlotAttributes::EMPTY`](cros_kpart::SlotAttributes::EMPTY).
    ///
    /// An on-device upgrade then writes the *spare*, and leaves the running kernel
    /// intact. The firmware returns to that fallback on its own if the new one does not
    /// boot.
    ///
    /// At one slot there is no spare, so `depthchargectl` overwrites the running kernel
    /// in place, and a bad upgrade needs external media to recover. See
    /// [`SlotAttributes`](cros_kpart::SlotAttributes) for the protocol.
    pub kpart_slots: u8,
    /// GPT attribute bits 51:48 — boot priority of the slot that ships the payload.
    /// 15 is highest, and 0 means never boot. Range 0-15. Spare slots are not authored:
    /// they take [`SlotAttributes::EMPTY`](cros_kpart::SlotAttributes::EMPTY).
    pub kpart_priority: u8,
    /// GPT attribute bits 55:52 — remaining boot attempts for the slot that ships
    /// the payload. The firmware decrements them on each attempt, unless
    /// [`kpart_successful`](Self::kpart_successful) is set. Range 0-15.
    pub kpart_tries: u8,
    /// GPT attribute bit 56 — mark the shipped slot known-good, so the firmware
    /// stops decrementing `tries` and never gives up on it.
    pub kpart_successful: bool,
    /// Kernel command line baked into the signed FIT — **without** `root=`, which
    /// `depthchargectl` derives from the image's `/etc/fstab` and appends itself
    /// (it strips any `root=` that disagrees with fstab, and re-derives it on every
    /// on-device kernel upgrade).
    ///
    /// It must contain **no `%`**: `depthchargectl` round-trips the computed
    /// cmdline through a `ConfigParser` whose interpolation rejects a raw `%`. The
    /// `kern_guid=%U` the firmware substitutes is prepended later, by
    /// `mkdepthcharge`, past that round-trip.
    pub cmdline: String,
    /// Rootfs packages this boot method needs, meaning `depthcharge-tools`. It both
    /// builds the signed payload at image time and re-signs it on the running board,
    /// through its `/etc/kernel/postinst.d` hook.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Supplementary groups this boot method adds to the default account. Empty on
    /// both methods: the account opens no device for the boot wiring. Present so
    /// the merge has one shape across every layer that can have packages.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Packages this boot method drops from the merged rootfs set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Pre-built `.deb`s this boot method pulls from outside the Debian mirror.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// Runtime checks this method's boot install must pass (`[[expect]]`) — the
    /// signed kernel partition's on-image half (the `depthchargectl` hook state),
    /// not `/boot` files this method never writes.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// The `rpi-firmware` boot method: a Raspberry Pi's boot ROM and GPU firmware start the
/// kernel from a FAT boot volume.
///
/// The boot ROM, or the bootloader in a later board's EEPROM, reads the first partition
/// of an MBR partition table. It loads the SoC's GPU firmware from there
/// ([`GpuFirmware`]), and the firmware reads `config.txt` beside it.
/// That file lists the kernel, the initramfs and the DTB, all on the same volume, and
/// `cmdline.txt` contains the kernel's arguments. Nothing here is compiled: the
/// firmware is fetched at a pinned commit. A kernel hook in the rootfs writes the
/// kernel's files and both text files. It runs at image time and on every kernel upgrade
/// on the running board.
///
/// A BCM2835's boot ROM reads no GPT, so an image on this method has an MBR partition
/// table ([`PartitionTable::Mbr`]). The later boards' bootloaders read one as well.
/// Its entries are the boot volume, then the seed partition, then the rootfs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpiFirmwareLayer {
    /// Human-readable description.
    pub description: String,
    /// SoCs whose boards can boot this way. See [`BootMethodLayer::supported_socs`].
    pub supported_socs: Vec<Soc>,
    /// Where the boot volume starts (e.g. `4MiB`). The region ahead of
    /// it contains only the partition table. Resolution requires a whole number of MiB.
    pub partition_offset: Size,
    /// Size of the FAT32 boot volume (e.g. `512MiB`). It contains the GPU firmware and
    /// every installed kernel's image, initramfs and DTB, so it bounds how many kernels
    /// the board can keep. Resolution requires a whole number of MiB, and the image node
    /// requires it to hold a conformant FAT32 volume.
    pub boot_size: Size,
    /// What every SoC on this method shares of its GPU firmware (`[gpu_firmware]`). That
    /// is the repository the files are fetched from, the files every boot volume
    /// contains, and the `config.txt` lines every board takes. The SoC layer's
    /// [`gpu_firmware`](SocLayer::gpu_firmware) adds its own files and lines.
    #[serde(default)]
    pub gpu_firmware: GpuFirmwareLayer,
    /// Boot-method-specific rootfs packages added to the base set.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Supplementary groups this boot method adds to the default account.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Packages this boot method drops from the merged rootfs set.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Pre-built `.deb`s this boot method pulls from outside the Debian mirror.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// Runtime checks this method's boot install must pass (`[[expect]]`): the files
    /// on the boot volume the firmware reads.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

/// A third-party (non-Debian-mirror) apt repository a feature adds to the rootfs
/// solve. An application whose package is not in Debian — Jellyfin, Plex,
/// Docker — ships from its own signed apt repo. A feature declares that repo here so
/// apt can *resolve* the app and its dependencies during the bootstrap solve. The
/// alternative is a post-install `dpkg -i` that resolves nothing.
///
/// Fields mirror a deb822 `.sources` stanza. `signed_by` is the repository's
/// signing keyring, as a filename resolved against the build host's vendored keyring
/// set. That is the same convention as the Debian archive keyring.
///
/// An unsigned third-party repo is not accepted, since the local repo the engine
/// assembles is the trust boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AptSource {
    /// Stable identifier for this source (the `.sources` file stem and the dedup
    /// key when features are unioned). Two features naming the same `name` with
    /// differing definitions is a resolution error.
    ///
    /// A portable file-name stem — `[A-Za-z0-9._-]`, non-empty, not `.` or `..` —
    /// enforced at resolution. The dedup key and the file the rootfs writes it as are
    /// the same string.
    pub name: String,
    /// Repository base URL (deb822 `URIs`), e.g. `https://repo.jellyfin.org/debian`.
    pub uri: String,
    /// Distribution/suite (deb822 `Suites`), e.g. the Debian codename the vendor
    /// keys their pockets on.
    pub suite: String,
    /// Components (deb822 `Components`), e.g. `["main"]`.
    pub components: Vec<String>,
    /// Signing keyring filename (deb822 `Signed-By`), resolved against the build
    /// host's vendored keyrings. Mandatory — the repo is verified, not trusted
    /// blindly.
    ///
    /// A bare file name in the same portable set as [`name`](Self::name), enforced at
    /// resolution. The value is joined onto `blobs/keyrings/`, so a separator or dot
    /// segment would pick this repo's trust anchor from outside the vetted set.
    pub signed_by: String,
}

/// One entry of a layer's or feature's `packages` list: a name, and optionally the
/// suites or the distributions it applies to.
///
/// Most packages are the same in every suite and are written as a bare string. A few
/// are not. Debian splits, renames and drops binary packages between releases. A layer
/// that lists one unconditionally is wrong on every suite but the ones it was written
/// against.
///
/// `nmtui` is the worked example. It left `network-manager` for a
/// `network-manager-tui` of its own at 1.56.0-4. The name a layer must ask for
/// therefore depends on which suite the recipe picked.
///
/// The suites are **enumerated rather than bounded**. A range (`since = "forky"`)
/// would read closer to the intent, and would need no edit when a suite is added.
/// That is the hazard rather than the convenience. It silently extends the claim to
/// every future suite, and whether a package still exists in one is a fact only that
/// archive can answer.
///
/// Enumerating forces the claim to be restated when a suite is added, and
/// `boot2deb verify-packages` then checks each claim against the archive it is about.
/// It also means this type needs no ordering over suite names. There is no release
/// sequence to maintain here, and no special case for `sid`.
///
/// A package that differs between distributions rather than between releases lists
/// the [distro layers](crate::distro::DistroLayer) instead. The Debian firmware
/// packages and Ubuntu's are the case. Each name is right for every release of its own
/// distribution, and listing suites would restate every codename for no information.
///
/// A conditional entry that matches no suite in the config tree is almost certainly a
/// typo. `boot2deb verify-packages` reports one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PackageEntry {
    /// Installed on every suite. The common case, and the only one most layers use.
    Plain(String),
    /// Installed only if its condition is true.
    Conditional(ConditionalPackage),
}

/// A package entry with a condition: `{ name, suites = [...] }` or
/// `{ name, distros = [...] }`.
///
/// Exactly one of the two lists is set, and it is non-empty. Resolution refuses any
/// other shape as [`ConfigError::PackageCondition`]. An empty list can never take
/// effect. An entry with both would leave a reader to guess whether they combine as
/// "and" or "or".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalPackage {
    /// The package name, as written in the archive.
    pub name: String,
    /// The suites that include this package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suites: Option<Vec<String>>,
    /// The distro layers whose archives contain this package, by layer stem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distros: Option<Vec<String>>,
}

impl Shorthand for PackageEntry {
    type Table = ConditionalPackage;
    const EXPECTING: &'static str =
        "a package name, or a table of `name` with `suites` or `distros`";

    fn from_shorthand(name: &str) -> Self {
        name.into()
    }
}

impl From<ConditionalPackage> for PackageEntry {
    /// An entry with the condition the table states.
    fn from(table: ConditionalPackage) -> PackageEntry {
        PackageEntry::Conditional(table)
    }
}

impl PackageEntry {
    /// The package name, whichever form the entry takes.
    pub fn name(&self) -> &str {
        match self {
            PackageEntry::Plain(name) => name,
            PackageEntry::Conditional(c) => &c.name,
        }
    }

    /// The suites this entry is restricted to, or `None` if it lists none.
    pub fn suites(&self) -> Option<&[String]> {
        match self {
            PackageEntry::Plain(_) => None,
            PackageEntry::Conditional(c) => c.suites.as_deref(),
        }
    }

    /// The distro layers this entry is restricted to, or `None` if it lists none.
    pub fn distros(&self) -> Option<&[String]> {
        match self {
            PackageEntry::Plain(_) => None,
            PackageEntry::Conditional(c) => c.distros.as_deref(),
        }
    }

    /// Whether this entry contributes its package to a build of `suite`, served by the
    /// distro layer `distro`.
    ///
    /// An unconditional entry applies everywhere. A conditional one applies where its
    /// list says so, compared verbatim. A suite is an archive's own name for itself, and
    /// a distro is a layer's stem.
    pub fn applies_to(&self, distro: &str, suite: &str) -> bool {
        match self {
            PackageEntry::Plain(_) => true,
            PackageEntry::Conditional(c) => match (&c.suites, &c.distros) {
                (Some(suites), _) => suites.iter().any(|s| s == suite),
                (None, Some(distros)) => distros.iter().any(|d| d == distro),
                (None, None) => false,
            },
        }
    }

    /// Refuses an entry whose condition is malformed: neither list, both, or an empty
    /// one. `layer` is the file the entry came from, so the failure points at what to
    /// edit.
    ///
    /// Whether a `distros` entry is a layer that exists is checked at resolution,
    /// which knows the tree's layers. This check is the shape alone.
    pub fn validate(&self, layer: &str) -> Result<(), ConfigError> {
        let PackageEntry::Conditional(c) = self else {
            return Ok(());
        };
        let problem = match (&c.suites, &c.distros) {
            (Some(_), Some(_)) => Some("sets both `suites` and `distros`"),
            (None, None) => Some("is a table with neither `suites` nor `distros`"),
            (Some(list), None) | (None, Some(list)) if list.is_empty() => {
                Some("names an empty list, so it is installed nowhere")
            }
            _ => None,
        };
        match problem {
            Some(problem) => Err(ConfigError::PackageCondition {
                package: c.name.clone(),
                layer: layer.to_string(),
                problem,
            }),
            None => Ok(()),
        }
    }
}

impl From<&str> for PackageEntry {
    /// A bare name is an unconditional entry — the form most of the config uses, and
    /// the one a caller building a list from names wants.
    fn from(name: &str) -> PackageEntry {
        PackageEntry::Plain(name.to_string())
    }
}

impl From<String> for PackageEntry {
    /// As for `&str`: a name alone has no condition.
    fn from(name: String) -> PackageEntry {
        PackageEntry::Plain(name)
    }
}

impl std::fmt::Display for PackageEntry {
    /// The name alone. What a reader wants from a package entry in a message is which
    /// package it is. The condition is context that the message around it contains.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A pre-built `.deb` a layer or feature pulls in from outside the Debian mirror,
/// content-pinned by its mandatory sha256. It is a vendor download or a file on disk.
///
/// Exactly one locator is set: `url` (fetched over HTTP(S)) or `path` (a file
/// relative to the config root). The **sha256, not the locator, is the identity**
/// the build and the [signature](crate) key on. Moving byte-identical bytes is not a
/// rebuild, while a URL that later serves different bytes is a verification failure
/// rather than a silent swap.
///
/// The pin gives *integrity*, not *authenticity*. An arbitrary-HTTP deb has no
/// signed `Release` chain. It gets into the image only through the local apt repo the
/// engine assembles, which is its trust boundary. Never through a `dpkg -i`.
///
/// Declared on any hardware layer or feature. The union across all of them is
/// de-duplicated by sha256 at resolution ([`ResolvedImage::extra_debs`]). The lock
/// records the same shape verbatim, since the sha256 is already exact and there is
/// nothing to resolve.
///
/// `update` fetches every entry, verifies its bytes hash to `sha256`, and copies them
/// into the content store. `build` materializes from that store, trusting only the
/// locked hash and re-fetching only to fill a miss. It then drops the deb into the
/// local apt repo before the rootfs solve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraDeb {
    /// HTTP(S) source URL. Mutually exclusive with [`path`](Self::path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// On-disk source path, resolved along the config search path (an overlay can
    /// ship the file). Mutually exclusive with [`url`](Self::url).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Mandatory content hash (lowercase hex sha256) — the pin the build trusts and
    /// the signature keys on. The shape is enforced by [`validate`](Self::validate)
    /// at resolution (and re-checked in the engine), not at the parse boundary, so
    /// the failure is a [`ConfigError::InvalidExtraDeb`].
    pub sha256: String,
    /// Where these bytes are wanted. Defaults to [`ExtraDebTarget::Image`] alone —
    /// the local apt repo the rootfs solves against.
    ///
    /// A deb a compile stage build-depends on lists that stage instead of, or as
    /// well as, the image: a `-dev` package belongs in the ffmpeg build root and
    /// nowhere near the rootfs, while the runtime library it depends on belongs in
    /// both. Listing the destinations rather than inferring them from the package
    /// name keeps the two decisions separate, since a runtime library that is only
    /// a build dependency is a real case too.
    #[serde(
        default = "ExtraDeb::default_targets",
        skip_serializing_if = "ExtraDeb::targets_are_default"
    )]
    pub targets: Vec<ExtraDebTarget>,
}

/// A destination an [`ExtraDeb`]'s bytes are staged into.
///
/// Not a build stage in general. Each variant is a place that resolves packages, and
/// adding one means teaching that place to take a pinned deb.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtraDebTarget {
    /// The image's local apt repo, which the rootfs solve resolves against.
    Image,
    /// The ffmpeg stage's build pool, which its build root resolves against
    /// alongside the suite mirrors.
    Ffmpeg,
}

/// One library the ffmpeg build links that Debian does not include, supplied as
/// pinned [`ExtraDeb`]s targeting [`ExtraDebTarget::Ffmpeg`].
///
/// The prebuilt counterpart of a [`UserspaceTree`] ffmpeg is configured against, and
/// deliberately the same shape. That is a `./configure` flag, and the runtime library
/// plus its `-dev`, in that order.
///
/// The ffmpeg stage reads both through the same helpers. A library compiled here and
/// one that arrives as bytes therefore reach `./configure`, the build root and the
/// produced deb's `Depends` by one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FfmpegLib {
    /// The `./configure` flag that compiles ffmpeg against this library, e.g.
    /// `--enable-libdavs2`.
    pub flag: String,
    /// The runtime library package and its `-dev`, in that order — the same contract
    /// as [`UserspaceTree::links`], and read by the same helpers.
    ///
    /// The first entry is what the produced `ffmpeg-rk` deb must end up depending on,
    /// which is checked rather than assumed. A `-dev` alone gives the build root
    /// headers and a `.pc` file with no `shlibs`. The dependency is then dropped
    /// silently instead of failing.
    pub links: Vec<String>,
}

/// An application this build compiles from source, rather than installing the
/// archive's build of it, because the archive's build lacks patches this build
/// applies.
///
/// Jellyfin's own `jellyfin-server` has no acceleration type that uses a V4L2
/// request-API decoder. The patched server is built here from Jellyfin's source and
/// Jellyfin's own packaging, and replaces the archive's package.
///
/// Declared by a *feature*, never by a hardware layer. Which silicon is present
/// decides what the accelerated FFmpeg can do. Whether an image contains an
/// application is a capability someone asked for. The feature declares what it needs
/// through [`requires_capability`](crate::feature::Feature::requires_capability), so
/// it composes with any provider of it without naming one.
///
/// What is declared here is what the build depends on: the source pin, the patch
/// series, the packaging tree and the toolchain. How each kind of build drives its
/// tools is engine knowledge, keyed on [`AppBuild`]'s kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    /// The application's name. It is its directory under `<work>/app/`, its
    /// `app:<name>` artifact-cache node, and its key in the lock. Resolution requires it
    /// to be a bare identifier, since it becomes a path component and a cache key.
    pub name: String,
    /// Clone URL of the upstream tree.
    pub git: String,
    /// The branch or tag constraint. The exact commit is pinned in the lock
    /// (TOML key `ref`). Also the version the series' `applies_to_app` range is
    /// matched against, so a release tag (`v12.1`) is what an app pins.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The `.deb` this app's build produces. Resolution adds it to the image's
    /// package set, so a feature need not name it twice.
    ///
    /// It takes the archive's package name on purpose (`jellyfin-server`), and the
    /// build replaces the archive's package. See
    /// [`DotnetDeb`](AppBuild::DotnetDeb) for how the version keeps it preferred.
    pub deb: String,
    /// Patch series this app applies, by name, from the `patches` repo, in apply
    /// order. Each series' `app` scope patches the app's tree and its `app_packaging`
    /// scope patches the packaging tree. Empty builds the trees as pinned.
    ///
    /// The lock records them in the app's own `[apps.patches]`, with a digest of what they
    /// apply. A change to an app's patches moves only the app's node, never the kernel's.
    #[serde(default)]
    pub patch_series: Vec<String>,
    /// Clone URL of the `patches` repo the series come from, where that is not
    /// [`BaseLayer::patches_url`]. Resolution fills it in when
    /// [`patch_series`](Self::patch_series) lists any and clears it otherwise.
    #[serde(default)]
    pub patches_url: Option<String>,
    /// The `patches` ref the series are pinned at. Defaults to
    /// [`DEFAULT_PATCHES_REF`].
    #[serde(default)]
    pub patches_ref: Option<String>,
    /// How the tree becomes the [`deb`](Self::deb), and what that needs beyond the
    /// source (TOML table `[apps.build]`, keyed by `kind`).
    pub build: AppBuild,
}

/// How an [`App`] is built, tagged by `kind` in TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum AppBuild {
    /// A .NET application whose Debian packaging lives in a tree of its own
    /// (`kind = "dotnet-deb"`).
    ///
    /// The app's tree is laid inside the packaging tree at
    /// [`source_dir`](DotnetDebBuild::source_dir), and the packaging's own
    /// `debian/` builds the deb with `dpkg-buildpackage -B`. The compile runs
    /// offline. The engine fetches the SDK and every NuGet package the restore needs,
    /// verifies each against its pin, and hands them to the build.
    ///
    /// The produced deb has an epoch in its version. The rootfs solve takes the
    /// highest version across its repositories, and a device's `apt upgrade` does
    /// the same. The epoch makes both prefer this build over any release the archive
    /// publishes later. Without it, that release would replace this build with one
    /// that lacks its patches.
    DotnetDeb(DotnetDebBuild),
}

/// The inputs of an [`AppBuild::DotnetDeb`] build beyond the app's own tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DotnetDebBuild {
    /// The tree whose `debian/` directory builds the deb, pinned like any git
    /// source. Its ref is the packaging release that matches the app's ref.
    pub packaging: GitSource,
    /// Where the app's tree sits inside the packaging tree, as a relative path. It
    /// is the directory the packaging's `debian/rules` changes into to publish the
    /// app. Resolution refuses an absolute path or a parent reference.
    pub source_dir: String,
    /// The project the packaging publishes, as a path relative to
    /// [`source_dir`](Self::source_dir). The NuGet restore at `update` time gives it
    /// identically, so the pinned package set is the one the build needs.
    pub project: String,
    /// The .NET SDK the restore and the build run.
    pub sdk: DotnetSdk,
}

/// A .NET SDK, pinned to one release and to the bytes of that release's tarball for
/// each build-host architecture.
///
/// Debian does not package .NET, so the SDK is Microsoft's tarball, fetched and
/// verified by the engine. The SDK runs on the build host and publishes for the
/// target, so it is the *host* architecture that selects a tarball. The SDK version
/// also decides which runtime packs a self-contained publish restores, which is why
/// changing it moves the pinned NuGet package set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DotnetSdk {
    /// The SDK release, e.g. `10.0.401`. It decides the tarball
    /// ([`dotnet_sdk_url`]).
    pub version: String,
    /// The sha512 of each host architecture's tarball, keyed by the Debian
    /// architecture name of the build host (`amd64`, `arm64`), as 128 lowercase hex
    /// characters. The values are Microsoft's published hashes. A host with no entry
    /// cannot build the app.
    pub sha512: std::collections::BTreeMap<String, String>,
}

/// The .NET runtime identifier for a Debian architecture: the platform a .NET SDK
/// runs on, or a self-contained publish targets. `None` for an architecture .NET
/// does not publish for.
pub fn dotnet_rid(debian_arch: &str) -> Option<&'static str> {
    match debian_arch {
        "amd64" => Some("linux-x64"),
        "arm64" => Some("linux-arm64"),
        "armhf" => Some("linux-arm"),
        _ => None,
    }
}

/// Where Microsoft publishes the SDK tarball for `version` on a `host_arch` build host.
/// `None` for a Debian architecture .NET publishes no SDK for.
pub fn dotnet_sdk_url(version: &str, host_arch: &str) -> Option<String> {
    let rid = dotnet_rid(host_arch)?;
    Some(format!(
        "https://builds.dotnet.microsoft.com/dotnet/Sdk/{version}/dotnet-sdk-{version}-{rid}.tar.gz"
    ))
}

/// Where an [`ExtraDeb`]'s bytes come from — the validated single locator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraDebLocator<'a> {
    /// Fetched over HTTP(S) from this URL.
    Url(&'a str),
    /// Read from this path, resolved along the config search path.
    Path(&'a str),
}

impl ExtraDeb {
    /// The default destination set: the image alone.
    fn default_targets() -> Vec<ExtraDebTarget> {
        vec![ExtraDebTarget::Image]
    }

    /// Whether [`targets`](Self::targets) is the default, so serialization omits it.
    fn targets_are_default(targets: &[ExtraDebTarget]) -> bool {
        targets == Self::default_targets()
    }

    /// Whether these bytes are wanted at `target`.
    pub fn wanted_at(&self, target: ExtraDebTarget) -> bool {
        self.targets.contains(&target)
    }

    /// The single locator, or [`ConfigError::InvalidExtraDeb`] if not exactly one of
    /// `url`/`path` is set.
    pub fn locator(&self) -> Result<ExtraDebLocator<'_>, ConfigError> {
        match (self.url.as_deref(), self.path.as_deref()) {
            (Some(u), None) => Ok(ExtraDebLocator::Url(u)),
            (None, Some(p)) => Ok(ExtraDebLocator::Path(p)),
            _ => Err(self.invalid("must set exactly one of `url` or `path`")),
        }
    }

    /// Validate the entry: exactly one locator, a `path` locator that stays within
    /// the config root, and a 64-char lowercase-hex sha256 (the canonical form the
    /// content hash is compared against — an uppercase digit would spuriously
    /// mismatch). Called at resolution so a malformed pin fails before any
    /// build, and re-checked in the engine since a lock is hand-editable.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let ExtraDebLocator::Path(rel) = self.locator()? {
            crate::names::plain_relative(rel).map_err(|why| {
                self.invalid(&format!("{why} (expected a path within the config root)"))
            })?;
        }
        if self.targets.is_empty() {
            return Err(self.invalid("lists no `targets`; name at least one of `image`, `ffmpeg`"));
        }
        if !crate::sources::is_sha256_hex(&self.sha256) {
            return Err(self.invalid(&format!(
                "has sha256 {:?}, which is not 64 lowercase hex characters",
                self.sha256
            )));
        }
        Ok(())
    }

    /// The error that says `why` this entry cannot be used.
    fn invalid(&self, why: &str) -> ConfigError {
        ConfigError::InvalidExtraDeb {
            entry: self.locator_label(),
            why: why.to_string(),
        }
    }

    /// A short human label (the locator string) for build output and errors.
    pub fn locator_label(&self) -> String {
        match (&self.url, &self.path) {
            (Some(u), _) => u.clone(),
            (_, Some(p)) => p.clone(),
            _ => format!("sha256 {}", self.sha256),
        }
    }
}

/// rkbin blob references as authored at a config layer (boot method, SoC or device).
/// Every field is optional so a layer states only its deltas. The boot method supplies
/// the repository, the SoC its blob defaults, and a device overrides per field.
/// Resolution merges boot method `(+)` SoC `(+)` device (the later wins per field) into a
/// resolved [`Rkbin`] and, for the `rkbin` BL31 provider, a [`Bl31::Rkbin`]. `tpl` is required when the device's [`DdrInit`] is
/// `rkbin`, `atf` is required when the `rkbin` provider is selected, and `bl32` stays
/// optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RkbinLayer {
    /// The `rkbin` [`Bl31Provider`]'s BL31 ELF filename. SoC-generic, so it is
    /// normally set once at the SoC layer. Read only when that provider is selected.
    #[serde(default)]
    pub atf: Option<String>,
    /// DDR init TPL filename. Board-memory-specific: the SoC layer supplies a
    /// common-memory default and a board with different DRAM overrides it here. Read only
    /// when the device's [`DdrInit`] is `rkbin`.
    #[serde(default)]
    pub tpl: Option<String>,
    /// OP-TEE secure-payload (BL32) filename. Set on SoCs whose u-boot expects
    /// OP-TEE (e.g. RK3576, which hangs after "Starting kernel" without it).
    /// Omitted on BL31-only boots (RK3588/RK1).
    #[serde(default)]
    pub bl32: Option<String>,
    /// The repository the blobs are fetched from (`[rkbin.upstream]`), merged per field
    /// like the rest. The boot method sets `git` and `ref`, and the SoC layer `dir`, since
    /// a SoC family's blobs share one directory. Resolution requires all three.
    #[serde(default)]
    pub upstream: BlobUpstreamLayer,
}

/// A [`BlobUpstream`] as one config layer authors it: each field the layer leaves out
/// comes from the layer below.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobUpstreamLayer {
    /// See [`BlobUpstream::git`].
    #[serde(default)]
    pub git: Option<String>,
    /// See [`BlobUpstream::git_ref`] (`ref` in TOML).
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// See [`BlobUpstream::dir`].
    #[serde(default)]
    pub dir: Option<String>,
}

/// A git repository prebuilt firmware blobs are fetched from: its URL, the ref
/// `update` pins a commit from, and the directory of the files. The rkbin blobs a
/// Rockchip u-boot consumes come from one (`[rkbin.upstream]`), and so does a
/// Raspberry Pi's GPU firmware (`[gpu_firmware.upstream]`).
///
/// ```toml
/// [rkbin.upstream]
/// git = "https://github.com/rockchip-linux/rkbin.git"
/// ref = "master"
/// dir = "bin/rk35"
/// ```
///
/// The build fetches every blob from here. The lock pins a commit of this repository
/// and each listed file's sha256 ([`BlobsPin`](crate::lock::BlobsPin),
/// [`GpuFirmwarePin`](crate::lock::GpuFirmwarePin)), and the build fetches exactly
/// those files at that commit. `outdated` lists the directory at `ref` for a newer file
/// with a name like each pinned rkbin one's. A firmware release upstream is then as
/// visible as a kernel tag.
///
/// Resolution guarantees a non-empty `git` and `ref`, neither option-like. It also
/// guarantees a `dir` relative to the repository root that never steps through `.` or
/// `..`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlobUpstream {
    /// The repository's clone URL.
    pub git: String,
    /// The branch or tag `update` resolves to a commit when the locked one lacks a listed
    /// file (TOML key `ref`). rkbin publishes on `master` and has no tags, while
    /// Raspberry Pi tags each firmware release.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The directory that contains the blobs, relative to the repository root
    /// (`bin/rk35`, `boot`).
    pub dir: String,
}

/// A Raspberry Pi's GPU firmware as one config layer authors it (`[gpu_firmware]`), on
/// the `rpi-firmware` boot method and on a SoC. Every field is optional, so a layer
/// states only its own part. The boot method supplies what every Raspberry Pi shares:
///
/// ```toml
/// [gpu_firmware]
/// files      = ["LICENCE.broadcom"]
/// config_txt = ["enable_uart=1", "upstream_kernel=1"]
///
/// [gpu_firmware.upstream]
/// git = "https://github.com/raspberrypi/firmware.git"
/// ref = "1.20260915"
/// dir = "boot"
/// ```
///
/// A SoC supplies what its boot ROM and its firmware need:
///
/// ```toml
/// [gpu_firmware]
/// files      = ["start4.elf", "fixup4.dat"]
/// config_txt = ["arm_64bit=1"]
/// ```
///
/// Resolution merges the two into a [`GpuFirmware`] and the build's `config.txt` lines
/// ([`ResolvedRpiBoot::config_txt`]). Each list is the SoC's entries followed by the
/// boot method's, and each `upstream` field is the SoC's where it states one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuFirmwareLayer {
    /// Files the boot volume contains, by name under [`BlobUpstream::dir`]. Resolution
    /// requires the SoC to list at least one, since the files a boot ROM loads differ
    /// from SoC to SoC. It also requires bare file names, with none repeated across the
    /// two layers.
    #[serde(default)]
    pub files: Vec<String>,
    /// Lines the kernel hook writes into `config.txt` ahead of the ones it derives
    /// (`kernel=`, `initramfs`, `device_tree=`), e.g. `enable_uart=1`. Each is one
    /// `key=value` directive. Resolution refuses a line that sets one of the keys the
    /// hook derives, or a key the other layer sets as well. It also refuses any
    /// character that cannot sit in a double-quoted shell assignment.
    #[serde(default)]
    pub config_txt: Vec<String>,
    /// The repository the files are fetched from (`[gpu_firmware.upstream]`), merged per
    /// field. Resolution requires all three fields.
    #[serde(default)]
    pub upstream: BlobUpstreamLayer,
}

/// The resolved GPU firmware of an `rpi-firmware` build: the files its boot volume
/// contains and the repository they are fetched from. Resolution merges it from the
/// SoC's and the boot method's [`GpuFirmwareLayer`].
///
/// Every file sits at the root of the boot volume, where the boot ROM and the firmware
/// look for them. The lock's [`GpuFirmwarePin`](crate::lock::GpuFirmwarePin) pins a
/// commit of the repository and each file's sha256.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GpuFirmware {
    /// The files the boot volume contains, by name under
    /// [`upstream.dir`](BlobUpstream::dir): the SoC's, then the boot method's. Resolution
    /// guarantees a non-empty list of bare file names, none repeated.
    pub files: Vec<String>,
    /// The repository the files are fetched from.
    pub upstream: BlobUpstream,
}

/// The resolved rkbin blob set a Rockchip u-boot build consumes under either BL31.
/// That is the DDR TPL, unless u-boot builds its own, an optional OP-TEE BL32,
/// and the repository both are fetched from. Each file is referenced by name here and
/// verified by sha256 against the lock. The rkbin BL31, when selected, is
/// [`Bl31::Rkbin`] beside it, fetched from the same repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rkbin {
    /// DDR init TPL filename (board-memory-specific — a SoC default the device
    /// layer can override). `None` exactly when the device's [`DdrInit`] is `u-boot`,
    /// and then omitted from the serialized form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpl: Option<String>,
    /// OP-TEE secure-payload (BL32) filename when the boot chain needs one.
    /// `None` on BL31-only SoCs (RK3588/RK1), and then omitted from the serialized
    /// form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bl32: Option<String>,
    /// The repository the blobs are fetched from. `update` pins a commit of it, the
    /// u-boot stage fetches the listed files at that commit, and `outdated` lists it
    /// for newer files.
    pub upstream: BlobUpstream,
}

/// A [`TfaSource`] as one config layer authors it (`[tfa]`): each field the layer leaves
/// out comes from the layer below. The `rockchip-rkbin` boot method states what every SoC
/// shares, so a TF-A release is one line, and a SoC states its platform:
///
/// ```toml
/// # boot-methods/rockchip-rkbin.toml
/// [tfa]
/// git        = "https://git.trustedfirmware.org/TF-A/trusted-firmware-a.git"
/// ref        = "v2.16.0"
/// submodules = ["contrib/dtc"]
///
/// # socs/rk3588.toml
/// [tfa]
/// plat = "rk3588"
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TfaLayer {
    /// See [`TfaSource::git`].
    #[serde(default)]
    pub git: Option<String>,
    /// See [`TfaSource::git_ref`] (`ref` in TOML).
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// See [`TfaSource::plat`].
    #[serde(default)]
    pub plat: Option<String>,
    /// See [`TfaSource::submodules`]. A list replaces the lower layer's.
    #[serde(default)]
    pub submodules: Option<Vec<String>>,
}

/// A resolved Trusted Firmware-A source: the repository, the ref constraint, and TF-A's
/// platform name for the SoC. Merged from the boot method's and the SoC's [`TfaLayer`].
///
/// The ref is a constraint, and the exact commit is pinned in the lock's `[tfa]`
/// table. Where the `tfa` provider is selected, resolution guarantees a non-empty
/// `git` and a non-empty `ref` that is not option-like. It also guarantees `plat` is
/// a bare `[a-z0-9_]` platform name, since it is passed to `make PLAT=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TfaSource {
    /// The TF-A repository's clone URL.
    pub git: String,
    /// The tag or branch to pin. A feature-release tag (`v2.16.0`)
    /// does not move, so a lock re-pins only when this constraint changes.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// TF-A's `PLAT=` name for the SoC (`rk3588`, `rk3576`), the directory under
    /// `plat/rockchip/` that contains its port.
    pub plat: String,
    /// The git submodules the build reads, by path in the TF-A tree
    /// (`contrib/dtc`, which contains libfdt). TF-A declares more than a BL31 build
    /// uses, so the build fetches only these, each at the commit the pinned TF-A tree
    /// records for it. Empty fetches none. Resolution requires each to be a relative path
    /// that does not step through `.` or `..`.
    pub submodules: Vec<String>,
}

/// The resolved BL31 of a `rockchip-rkbin` build: the selected [`Bl31Provider`] and
/// what that provider needs.
///
/// Exactly one shape exists per build, so the u-boot node never consults a BL31 the
/// build did not select. The lock pins exactly one: `[blobs].atf` for
/// [`Rkbin`](Self::Rkbin), the `[tfa]` table for [`Tfa`](Self::Tfa).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "provider", rename_all = "kebab-case")]
pub enum Bl31 {
    /// Rockchip's prebuilt BL31.
    Rkbin {
        /// The ELF's filename in the rkbin repository, from the merged
        /// [`RkbinLayer::atf`].
        file: String,
    },
    /// Trusted Firmware-A built from source by the `tfa` node. Boxed, so the common
    /// rkbin case does not pay for the source's size.
    Tfa(Box<TfaSource>),
}

impl Bl31 {
    /// The provider this BL31 comes from.
    pub fn provider(&self) -> Bl31Provider {
        match self {
            Bl31::Rkbin { .. } => Bl31Provider::Rkbin,
            Bl31::Tfa(_) => Bl31Provider::Tfa,
        }
    }

    /// The rkbin BL31 filename, or `None` under the `tfa` provider.
    pub fn rkbin_file(&self) -> Option<&str> {
        match self {
            Bl31::Rkbin { file } => Some(file),
            Bl31::Tfa(_) => None,
        }
    }

    /// The TF-A source, or `None` under the `rkbin` provider.
    pub fn tfa(&self) -> Option<&TfaSource> {
        match self {
            Bl31::Rkbin { .. } => None,
            Bl31::Tfa(src) => Some(src),
        }
    }
}

/// A device's depthcharge board-profile selection (`[depthcharge]` on the device
/// layer).
///
/// A *board profile* is `depthcharge-tools`' codename for a firmware behavior set.
/// That covers its payload limit, and whether the firmware loads a FIT ramdisk or
/// needs the initramfs address patched into every DTB's `/chosen`. It is a property of
/// the **firmware the unit runs**, not of the board model. That is why it is a
/// selectable axis rather than a constant. The same C201 has one profile on stock
/// firmware and another with libreboot installed.
///
/// The default is the *stock* profile, deliberately. A stock-profile image boots on
/// stock firmware **and** on a libreboot unit, while the reverse is not true.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDepthcharge {
    /// Board profile used when `--board` is not given.
    pub board: String,
    /// Board profiles this device can use. A `--board` override or a recipe's
    /// [`board`](Recipe::board) must be one of these. Each is passed verbatim to
    /// `depthchargectl`, which resolves it against its own board database. The payload
    /// limit and DTB-patching policy live there and are deliberately not duplicated
    /// here.
    pub supported_boards: Vec<String>,
    /// Size of each ChromeOS kernel slot, overriding the boot method's
    /// [`kpart_size`](DepthchargeLayer::kpart_size) (e.g. `32MiB`).
    ///
    /// The slot bounds the payload the *image* can contain. The firmware's own limit
    /// is a property of the board profile and lives in `depthchargectl`'s database.
    /// The two have to agree to be useful — a profile whose firmware buffers 32 MiB
    /// gains nothing while the partition holding the payload is 16 MiB. So a device built
    /// for such a profile states the matching slot size here. Every other board keeps the
    /// method's default rather than reserving headroom it cannot use. The slots sit ahead
    /// of the rootfs, so a larger one costs image space on every medium.
    ///
    /// Resolution derives the rootfs offset from this, so widening a slot moves the
    /// rootfs back on its own.
    #[serde(default)]
    pub kpart_size: Option<Size>,
}

/// A device: hardware invariants plus the defaults that let `boot2deb resolve
/// <device>` produce a complete build point with no other input. A device
/// states only its deltas. Everything else comes from its soc/arch/boot-method
/// layers.
///
/// Building that point needs a [`Recipe`] naming the device, because a build reads its
/// pins from the recipe's `.lock`. A device on its own has nothing pinned.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceLayer {
    /// Another device this one is a variant of, by name.
    ///
    /// A variant board states only its deltas, exactly as a device states only its deltas
    /// from its soc/arch/boot-method layers. It is the same hardware with one block
    /// enabled, a different DTB, or a different memory fitting.
    ///
    /// The parent's file is merged under this one with the same last-wins rules the
    /// overlay search path uses. Tables merge key-by-key, and a scalar or array is
    /// replaced wholesale. Chains are walked to the base-most device, and a cycle is
    /// [`crate::error::ConfigError::ExtendsCycle`].
    ///
    /// **Eight arrays accumulate instead of replacing**: [`caveats`](Self::caveats),
    /// [`expect`](Self::expect), [`features`](Self::features),
    /// [`nonfree_firmware_packages`](Self::nonfree_firmware_packages),
    /// [`packages`](Self::packages), [`exclude`](Self::exclude),
    /// [`groups`](Self::groups) and [`initramfs.modules`](InitramfsLayer::modules). Each
    /// level's entries are concatenated base-most first and de-duplicated. The line is between *describing
    /// or supplying the running system* and *selecting a build input*.
    ///
    /// A variant is the same hardware, so it is bound by everything its parent said about
    /// that hardware. A caveat cannot be un-said, a runtime check that applies to the
    /// parent applies here, and a radio that needed firmware still needs it. A root
    /// device the parent's initramfs had to reach is one this board's has to reach too.
    ///
    /// By contrast [`device_kmods`](Self::device_kmods),
    /// [`device_patch_series`](Self::device_patch_series),
    /// [`extra_debs`](Self::extra_debs) and every `supported_*` list *choose* among
    /// alternatives, and a variant makes its own choice. A value that is not an array at
    /// any level of the chain is
    /// [`InvalidDeviceField`](crate::error::ConfigError::InvalidDeviceField), reported
    /// against the file that contains it.
    ///
    /// The parent's *assets* come too. Its `overlay/` tree is laid in before this
    /// device's, so a variant inherits the parent's runtime config and can override any
    /// file of it.
    ///
    /// This is the half a hand-copied variant cannot express, and the reason a variant
    /// extends rather than duplicates. A board's driver tuning, services, and keymaps are
    /// as much a part of it as its TOML keys.
    #[serde(default)]
    pub extends: Option<String>,
    /// Human-readable board name.
    pub description: String,
    /// The SoC this board uses. Resolves arch, DT dir, and module list.
    pub soc: Soc,
    /// Default boot method (must appear in `supported_boot_methods` where that is set).
    pub boot_method: BootMethod,
    /// Boot methods this board can use. An override must be one of these. Empty, the
    /// default, is [`boot_method`](Self::boot_method) alone, so only a board with a
    /// choice states a list. Read it through [`boot_methods`](Self::boot_methods).
    #[serde(default)]
    pub supported_boot_methods: Vec<BootMethod>,
    /// u-boot defconfig for this board. Required by the `rockchip-rkbin` boot
    /// method, which compiles u-boot from source. Absent on a board whose firmware
    /// boot2deb does not build (a depthcharge Chromebook boots coreboot out of an SPI
    /// chip). Resolution enforces it per method, so an omission is a typed error
    /// only where it matters.
    #[serde(default)]
    pub uboot_defconfig: Option<String>,
    /// The device-tree name this board's u-boot loads by (its `fdtfile`), where that is
    /// not [`kernel_dtb`](Self::kernel_dtb). The RK3576 boards' u-boot boots a generic
    /// tree for the SoC, for one. Absent means `kernel_dtb`.
    ///
    /// Read under the [`Efi`](Loader::Efi) loader alone. u-boot's UEFI boot reads
    /// `dtb/<fdtfile>` from the EFI system partition and hands it to the kernel. The
    /// image therefore places the kernel's own DTB under this name there. A board booted
    /// any other way gives the loader its DTB's path directly. DT-output-dir-relative,
    /// ending in `.dtb`.
    #[serde(default)]
    pub uboot_fdtfile: Option<String>,
    /// Depthcharge board-profile selection. Required by the `depthcharge` boot
    /// method and absent otherwise.
    #[serde(default)]
    pub depthcharge: Option<DeviceDepthcharge>,
    /// Board device-tree blob path, relative to the DT output dir.
    pub kernel_dtb: String,
    /// Device-tree sources for a board whose `.dts` is not yet in the kernel. That is
    /// the board `.dts` plus any board-specific `.dtsi` it includes, as paths relative
    /// to the config root (e.g. `devices/h96-max-m9/dts/rk3576-h96-max-m9.dts`),
    /// resolved along the overlay search path like a fragment or blob. The kernel
    /// stage copies them into the in-tree DT dir and teaches that dir's Makefile to
    /// build the DTB. Empty for a board whose DTB is already upstream, which is the
    /// case a plain mainline build already covers. Resolution requires
    /// [`kernel_dtb`](Self::kernel_dtb) to name one of these sources.
    #[serde(default)]
    pub device_dts: Vec<String>,
    /// Extra kernel command-line arguments for this board, space-separated
    /// (e.g. a workaround that disables a broken output). They are appended to the boot
    /// path's generated command line. A loader's hooks read them from
    /// `/etc/boot2deb/board.conf` (`KERNEL_CMDLINE`), and the depthcharge path appends
    /// them to the boot method's signing cmdline. Base arguments stay generated —
    /// `root=` in particular is derived from `/etc/fstab` on device and is rejected
    /// here. Empty/absent means the generated command line stands alone.
    #[serde(default)]
    pub kernel_cmdline: Option<String>,
    /// Board-specific kconfig fragments, meaning board deltas only. SoC and accel
    /// fragments belong to the kernel definition. Empty, the default, for a board the SoC
    /// fragment covers.
    #[serde(default)]
    pub device_config_fragments: Vec<String>,
    /// Board-specific kernel patch series, applied *after* the kernel definition's
    /// own [`patch_series`](CompiledKernelDef::patch_series) — the patch-series
    /// analogue of [`device_config_fragments`](Self::device_config_fragments).
    ///
    /// A driver only one board has, an out-of-tree wireless part say, lives here
    /// rather than on the SoC-wide kernel. Sibling boards on the same kernel never patch
    /// it in.
    /// The series come from the kernel's `patches_url` checkout like the kernel's own.
    /// A distro-package kernel compiles nothing, so naming any here is a typed error.
    /// Empty/absent for a board that adds no series of its own.
    #[serde(default)]
    pub device_patch_series: Vec<String>,
    /// Names of the out-of-tree kernel-module sets this board builds against its own
    /// kernel and stages into `/lib/modules/<kver>/updates/`, each resolved from
    /// `kmods/<name>.toml` ([`KmodLayer`]). Board opt-in works like
    /// [`device_patch_series`](Self::device_patch_series), so a driver only one board
    /// has is never built for its siblings.
    ///
    /// The driver's own declaration is shared, so a second board with the same chip lists
    /// it rather than copying it. A distro-package kernel compiles nothing, so listing
    /// any here is a typed error. Empty/absent for a board that has no out-of-tree
    /// module.
    ///
    /// This array replaces wholesale across [`extends`](Self::extends), because it
    /// *selects* which drivers a kernel is built with rather than describing the board.
    /// A variant that wants its parent's drivers plus one more restates the whole list.
    #[serde(default)]
    pub device_kmods: Vec<String>,
    /// Kernel definitions valid for this board. An override must be one of these.
    pub supported_kernels: Vec<String>,
    /// Kernel used when none is specified.
    pub default_kernel: String,
    /// u-boot patch series valid for this board (e.g. `rk3576-display`,
    /// `rk3576-util`, `rk3576-loader`) — the u-boot analogue of
    /// [`supported_kernels`](Self::supported_kernels). Selecting one applies its
    /// `uboot`-scope series over the compiled u-boot. The kernel tree is untouched, so
    /// a u-boot variant costs a series here, not a whole kernel definition. Empty on a
    /// board whose u-boot ships pristine, or whose firmware boot2deb does not build (a
    /// depthcharge Chromebook). Only meaningful under `rockchip-rkbin`.
    #[serde(default)]
    pub supported_uboot_series: Vec<String>,
    /// u-boot series used when none is specified. Required when
    /// [`supported_uboot_series`](Self::supported_uboot_series) is non-empty, and
    /// must name one of them.
    #[serde(default)]
    pub default_uboot_series: Option<String>,
    /// The [`Bl31Provider`]s this board supports. A BL31 runs the board's power, clock
    /// and reset paths, so support is earned per board. That is why it lives here. The
    /// SoC only states which providers exist ([`SocLayer::tfa`]). Empty means `rkbin`
    /// alone. Only meaningful under `rockchip-rkbin`.
    #[serde(default)]
    pub supported_bl31: Vec<Bl31Provider>,
    /// BL31 provider used when none is specified. Required when
    /// [`supported_bl31`](Self::supported_bl31) is non-empty, and must name one of
    /// them. Absent with an empty list, the board uses `rkbin`.
    #[serde(default)]
    pub default_bl31: Option<Bl31Provider>,
    /// Debian suites valid for this board — the suite analogue of
    /// [`supported_kernels`](Self::supported_kernels), and the axis a `--suite`
    /// override or a recipe's `suite` is checked against.
    ///
    /// A suite is a claim about the *board*, not only about Debian. A board's DT, its
    /// firmware, and the driver its Wi-Fi part needs all have to exist in the suite's
    /// kernel. An RK3576 board on `bookworm` fails minutes into a bootstrap rather than
    /// at resolve. Listing the suites a board is actually built for turns that into a
    /// typed error naming the valid set.
    ///
    /// The single entry [`ANY_SUITE`] opts out — "any well-formed Debian codename" —
    /// for a board whose config is genuinely suite-agnostic. It is not a codename, so
    /// it can never collide with one. Mixing it into a longer list is a contradiction
    /// and rejected.
    ///
    /// [`default_suite`](Self::default_suite) is checked like any other selection, so
    /// a device whose default is missing from its own list fails at resolve.
    pub supported_suites: Vec<String>,
    /// Suite used when none is specified, in place of
    /// [`BaseLayer::default_suite`]. Must be allowed by
    /// [`supported_suites`](Self::supported_suites).
    #[serde(default)]
    pub default_suite: Option<String>,
    /// Image layout used when none is specified, in place of
    /// [`BaseLayer::default_layout`].
    #[serde(default)]
    pub default_layout: Option<Layout>,
    /// Image hostname, written to `/etc/hostname` and `/etc/hosts`. An RFC 1123 host
    /// name (`[A-Za-z0-9-]` labels joined by `.`, at most 64 characters), enforced at
    /// resolution.
    pub hostname: String,
    /// Default image size (e.g. `4G`), in place of [`BaseLayer::image_size`].
    #[serde(default)]
    pub image_size: Option<ImageSize>,
    /// Console keyboard layout, for a board that *has* a keyboard. Absent on a headless
    /// board: a server or a TV box has no console anyone types at. A layout declared for
    /// it would configure nothing. Overridable per recipe or with `--keymap`, since a
    /// board can always gain a USB keyboard on its HDMI console.
    #[serde(default)]
    pub keymap: Option<Keymap>,
    /// rkbin blob overrides for this board's memory configuration, merged over the
    /// SoC layer's defaults (device wins per field). A board on standard memory
    /// omits this block entirely and inherits the SoC's blobs. A board with
    /// different DRAM overrides `tpl`.
    #[serde(default)]
    pub rkbin: RkbinLayer,
    /// Which DDR init TPL the board's bootloader starts with. Absent means `rkbin`.
    /// Under `u-boot` the device sets no [`rkbin.tpl`](RkbinLayer::tpl), a SoC default
    /// is not used, and [`uboot_defconfig`](Self::uboot_defconfig) has to build a TPL.
    /// Only meaningful under `rockchip-rkbin`.
    #[serde(default)]
    pub ddr_init: Option<DdrInit>,
    /// The features every image for this board has, after the SoC's. See
    /// [`SocLayer::features`]. Accumulates across [`extends`](Self::extends).
    #[serde(default)]
    pub features: Vec<String>,
    /// Board-specific rootfs packages added to the base set. Empty for the
    /// RK1. Accumulates across [`extends`](Self::extends).
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Supplementary groups this board adds to the default account, unioned onto the
    /// base set and every other layer's.
    ///
    /// Where the SoC layer states what the silicon gives every board on it, this states
    /// what one board's own hardware adds. That is a capture card, or a codec the SoC does
    /// not have. Accumulates across [`extends`](Self::extends), since the variant has the
    /// device its parent's group opens. Only a recipe replaces the resolved set outright.
    #[serde(default)]
    pub groups: Vec<String>,
    /// The modules this board adds to its SoC's initramfs, unioned after the SoC's.
    ///
    /// Here when the need is one board's. That is a display stack only a board with a
    /// roomy kernel slot can afford, or a controller only this board wires. `modules`
    /// accumulates across [`extends`](Self::extends), since a variant is the same
    /// hardware and still needs what its parent's initramfs contained.
    #[serde(default)]
    pub initramfs: InitramfsLayer,
    /// Packages containing **nonfree firmware** this board's hardware loads at runtime,
    /// under the same contract as [`SocLayer::nonfree_firmware_packages`]. It is dropped
    /// on a [`libre`](CompiledKernelDef::libre) build, and merged in place on any other.
    ///
    /// This is where a blob belongs when boards on one SoC have different parts, two
    /// radios in the same family say. The SoC layer is where it belongs when they do not.
    /// Accumulates across [`extends`](Self::extends): the part a parent needed firmware
    /// for is on the variant's board too.
    #[serde(default)]
    pub nonfree_firmware_packages: Vec<PackageEntry>,
    /// Packages this board drops from the merged rootfs set, unioned with
    /// every other layer's `exclude` (exclude wins). Empty for the RK1.
    /// Accumulates across [`extends`](Self::extends).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Limitations of **this board** that no build lifts, in sentences an operator
    /// reads. See [`Support::caveats`] for what belongs in one and the shape it has.
    ///
    /// Here when the limitation is a property of the board: a port wired without a
    /// SuperSpeed pair, or a codec whose output is not routed. At the SoC layer
    /// ([`SocLayer::caveats`]) when it belongs to the silicon and so to every board on it.
    ///
    /// Accumulates across [`extends`](Self::extends), so a device that extends another
    /// inherits its caveats and adds its own. A variant that lifts one of its parent's has
    /// to be its own device rather than a variant, since a caveat cannot be un-said.
    #[serde(default, deserialize_with = "de_caveats")]
    pub caveats: Vec<String>,
    /// Pre-built `.deb`s this board pulls from outside the Debian mirror. Empty for
    /// the RK1. Replaces wholesale across [`extends`](Self::extends) — an
    /// entry pins exact bytes, and two pins of one package would be a conflict rather
    /// than a sum.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// Runtime checks **this board** must pass on the booted image (`[[expect]]`),
    /// compiled into `/etc/boot2deb/selftest.d/` for `boot2deb-selftest`. Here
    /// when the expectation is the board's, such as a sound card its DT describes or a
    /// node its radio presents. At the SoC layer ([`SocLayer::expect`]) when it is true
    /// of every board on the part. The mechanically checkable counterpart of
    /// [`caveats`](Self::caveats).
    ///
    /// Accumulates across [`extends`](Self::extends): a variant inherits its parent's
    /// checks and adds its own. The hardware a check describes is the hardware the variant
    /// has. A replaced list would leave a `boot2deb-selftest` that passes while testing
    /// less than the parent's.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
}

impl DeviceLayer {
    /// The boot methods this board can use:
    /// [`supported_boot_methods`](Self::supported_boot_methods), or its
    /// [`boot_method`](Self::boot_method) alone where that is empty.
    pub fn boot_methods(&self) -> &[BootMethod] {
        match self.supported_boot_methods.as_slice() {
            [] => std::slice::from_ref(&self.boot_method),
            listed => listed,
        }
    }
}

/// The distro-generic rootfs substrate (`base.toml`): the package set every image
/// installs whatever its distribution, plus packages excluded from the base system.
/// The [distro layer](crate::distro::DistroLayer) adds what differs between
/// distributions, and the hardware layers and features stack on top at resolution.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseLayer {
    /// The suite a build gets when neither its recipe nor its device has one. Absent,
    /// every device has to state its own.
    #[serde(default)]
    pub default_suite: Option<String>,
    /// Clone URL of the `patches` repo a kernel's, u-boot's or an app's patch series come
    /// from, for a layer that does not state its own. Resolution refuses a series that no
    /// layer gives a repository.
    #[serde(default)]
    pub patches_url: Option<String>,
    /// The image layout a build gets when neither its recipe nor its device has one.
    /// Defaults to [`Layout::Combined`].
    #[serde(default = "default_layout")]
    pub default_layout: Layout,
    /// The image size a build gets when neither its recipe nor its device has one. The
    /// first boot grows the rootfs over the whole medium, so this only has to hold the
    /// image's own content. Defaults to `2G`.
    #[serde(default = "default_image_size")]
    pub image_size: ImageSize,
    /// System locale — the `LANG=` an image boots with, written to
    /// `/etc/locale.conf`. Distro policy rather than a hardware property, so it lives
    /// here and not on a device. A recipe or `--locale` overrides it.
    ///
    /// Defaults to `C.UTF-8`, which glibc builds in. It is a complete UTF-8 locale that
    /// resolves on an image containing no locale data at all. A config root that omits this
    /// still yields a working system.
    #[serde(default = "default_locale")]
    pub locale: String,
    /// Locales generated into the image *in addition to* [`locale`](Self::locale),
    /// which resolution always generates — so this lists only the extras (see
    /// [`ResolvedImage::locales_generate`]).
    ///
    /// Each becomes a line in `/etc/locale.gen`, and `locale-gen` compiles it into the
    /// image at build time. That is what lets a *pre-built* image switch to one of them
    /// with no network: the locale data is already there.
    #[serde(default)]
    pub locales_generate: Vec<String>,
    /// System timezone, as a `tzdata` zone name (`UTC`, `America/New_York`). Sets the
    /// `/etc/localtime` symlink, which is the only interface `tzdata` and `systemd`
    /// still read — forky's `tzdata` deletes `/etc/timezone` outright.
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// NTP servers the image's time client tries first, as hostnames or IP
    /// addresses. Deployment policy rather than a hardware property, so it lives here.
    /// A recipe or `--ntp-server` overrides it.
    ///
    /// Empty — the default — writes no configuration at all, leaving the distribution's
    /// own servers: Debian's compiled-in `FallbackNTP` pool, or Ubuntu's NTS pools.
    /// Naming servers here *keeps* those as well. A LAN time source is tried first, and
    /// the distribution's servers still cover the image when it is unreachable.
    ///
    /// That is why this never replaces the distribution's list. An image configured for
    /// a network it is not currently on must still be able to find the time.
    ///
    /// Worth setting for a board that boots on an isolated network, which cannot reach the
    /// public servers at all. See [`ResolvedImage::ntp_servers`] for how each client is
    /// configured, and for what a board with no reachable time source does instead.
    #[serde(default)]
    pub ntp_servers: Vec<String>,
    /// Packages installed into every rootfs whatever its distribution, by the same
    /// name on each. Device- and feature-independent policy.
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    /// Packages excluded from the base system, e.g. `isc-dhcp-client` where a
    /// lighter DHCP client is used instead. Unioned at resolution with the
    /// soc/boot-method/device/feature `exclude` sets into the bootstrap
    /// `--exclude` set. A name in that union is also dropped from the include set
    /// (exclude wins).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Pre-built `.deb`s pulled from outside the Debian mirror, unioned
    /// across every layer + feature and de-duplicated by sha256. Empty for the
    /// distro-generic base.
    #[serde(default)]
    pub extra_debs: Vec<ExtraDeb>,
    /// What `sudo` asks of the default account. Distro policy rather than a hardware
    /// property, so it lives here and not on a device. A recipe or `--sudo` overrides
    /// it. Defaults to [`SudoPolicy::Password`].
    #[serde(default)]
    pub sudo: SudoPolicy,
    /// Where the first-boot password comes from. Defaults to
    /// [`PasswordSourceKind::Generated`]. boot2deb's own config tree never sets
    /// [`Supplied`](PasswordSourceKind::Supplied). An operator sets it in a private
    /// overlay, beside the hash.
    #[serde(default)]
    pub first_boot_password: PasswordSourceKind,
    /// Length of the unique first-boot password generated per built image. Read only
    /// when the password is generated.
    ///
    /// Bounded to [`MIN_PASSWORD_LENGTH`]`..=`[`MAX_PASSWORD_LENGTH`] at resolution,
    /// and [`DEFAULT_PASSWORD_LENGTH`] when unset. Shortening it is the one configuration
    /// change here whose effect cannot be observed on the finished image. That is why the
    /// range is enforced rather than advised.
    #[serde(default = "default_password_length")]
    pub first_boot_password_length: u8,
    /// The crypt hash of the operator's own first-boot password, read only when
    /// [`first_boot_password`](Self::first_boot_password) is
    /// [`Supplied`](PasswordSourceKind::Supplied), and then checked by
    /// [`CryptHash::parse`](crate::crypthash::CryptHash::parse).
    ///
    /// A hash, never the password. It belongs in a private overlay rather than a public
    /// config tree. A human-chosen password's hash is the one thing in such an image
    /// worth attacking offline, and a published tree hands it out without the image.
    #[serde(default)]
    pub first_boot_password_hash: Option<String>,
    /// Whether images ship the first-boot password expired, so the first login must set a
    /// new one. Defaults to `true`. Applies to a generated and a supplied password alike.
    /// It has no effect on an image that authorizes an SSH key
    /// ([`ssh_authorized_keys`](Self::ssh_authorized_keys)), whose password does not
    /// expire.
    #[serde(default = "default_password_expire")]
    pub first_boot_password_expire: bool,
    /// SSH public keys authorized for the default account, one `authorized_keys` line
    /// each, validated by [`check_authorized_key`](crate::authkeys::check_authorized_key).
    ///
    /// Public key material is not secret, so entries are the keys themselves rather than
    /// paths to them. A recipe that gave a path would resolve differently on another
    /// machine. The point of writing a key down is that every build of that recipe contains
    /// it. Empty by default, so an image authorizes nobody unless a config root says
    /// who.
    ///
    /// With a key here, the first-boot password is not needed to log in over SSH, and it
    /// does not expire. The console and `sudo` still ask for it.
    #[serde(default)]
    pub ssh_authorized_keys: Vec<String>,
    /// Supplementary groups the default account is added to, beyond the login group
    /// `useradd` derives.
    ///
    /// This is the account's standing hardware access, plus the log access it takes to
    /// diagnose the board. Group membership lives in `/etc/group`, which is why it is
    /// config here rather than something a feature's overlay could contribute. An
    /// overlay would replace the file the package install just wrote.
    ///
    /// Defaults to `video`, `render` and `adm`. A recipe overrides.
    ///
    /// Each name must exist on the target, and a name that does not fails the build rather
    /// than being created. Naming a group no package provides is a typo, not a request.
    /// Each is an [`account_name`](crate::names::account_name).
    #[serde(default = "default_groups")]
    pub groups: Vec<String>,
}

/// The supplementary groups a config root falls back to: `video` and `render`, the two
/// Debian groups the udev rules key their device permissions on, and `adm`.
/// Without the first two the account cannot open a decoder, a DRM render node, or a
/// DMA-BUF heap on any board here, so the default is the one that makes a booted image
/// usable rather than an empty set.
///
/// `adm` is what `journalctl` checks before showing anything outside the caller's own
/// unit. Without it the account on a single-user board asks why a unit failed and is
/// told "No entries", which reads as the unit never having run. `dmesg` is readable
/// either way, so this covers the half of the boot record that is not the kernel's.
///
/// `audio` is deliberately not here. It is a media-recipe concern, and a base image
/// that ships no sound stack has no reason to hand out the group.
fn default_groups() -> Vec<String> {
    vec!["video".to_string(), "render".to_string(), "adm".to_string()]
}

/// The image layout a config root falls back to.
fn default_layout() -> Layout {
    Layout::Combined
}

/// The image size a config root falls back to.
fn default_image_size() -> ImageSize {
    "2G".parse().expect("a valid image size")
}

// ---------------------------------------------------------------------------
// Localization
// ---------------------------------------------------------------------------

/// The system locale a config root falls back to: `C.UTF-8`, which glibc builds into
/// `libc-bin` — so it resolves even on an image containing no locale data at all.
fn default_locale() -> String {
    "C.UTF-8".to_string()
}

/// The system timezone a config root falls back to.
fn default_timezone() -> String {
    "UTC".to_string()
}

/// The generated first-boot password length a config root falls back to.
fn default_password_length() -> u8 {
    DEFAULT_PASSWORD_LENGTH
}

/// Whether a config root that says nothing ships the first-boot password expired: it
/// does, so the first login replaces a password that someone other than the board's
/// user may have read.
fn default_password_expire() -> bool {
    true
}

/// The XKB model `keyboard-configuration` assumes for a generic keyboard, and the
/// value it writes when nothing says otherwise.
const DEFAULT_XKB_MODEL: &str = "pc105";

/// The codeset half of a locale's `/etc/locale.gen` line: `en_US.UTF-8` → `UTF-8`,
/// `sr_RS.UTF-8@latin` → `UTF-8`.
///
/// `locale-gen` reads `<name> <codeset>` pairs, and the codeset is not free-standing
/// config. It is contained inside the locale name, after the `.` and before any
/// `@modifier`. Returns `None` for a name with no codeset (`de_DE`), which resolution
/// rejects: `locale-gen` could not act on it.
pub fn locale_codeset(locale: &str) -> Option<&str> {
    let (_, after_dot) = locale.rsplit_once('.')?;
    let codeset = after_dot.split('@').next().unwrap_or(after_dot);
    (!codeset.is_empty()).then_some(codeset)
}

/// Console keyboard layout — the four XKB variables Debian's
/// `keyboard-configuration` reads out of `/etc/default/keyboard`.
///
/// Authored as a bare layout code, which takes Debian's defaults for the rest:
///
/// ```toml
/// keymap = "us"
/// ```
///
/// or as a table, when the layout alone is not enough:
///
/// ```toml
/// keymap = { layout = "gb", variant = "extd", options = "ctrl:nocaps" }
/// ```
///
/// It sits at the **device** layer because whether a console keymap means anything is a
/// property of the hardware. A laptop has a keyboard under the user's hands, and a
/// headless server has none.
///
/// A board that omits it gets no generated `/etc/default/keyboard`. That leaves
/// `keyboard-configuration`'s own default (`pc105` / `us`) in place, which is the right
/// outcome for an image nobody types at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Keymap {
    /// `XKBLAYOUT` — the layout code (`us`, `gb`, `de`), or a comma-separated list of
    /// them. The one field a keymap cannot omit.
    pub layout: String,
    /// `XKBMODEL` — the physical keyboard model. Defaults to `pc105`, which is what
    /// Debian writes for a keyboard it was told nothing about.
    pub model: String,
    /// `XKBVARIANT` — the layout variant (`dvorak`, `nodeadkeys`). Empty for none.
    pub variant: String,
    /// `XKBOPTIONS` — comma-separated XKB options (`ctrl:nocaps`). Empty for none.
    pub options: String,
}

impl Keymap {
    /// A keymap from a bare layout code, with Debian's defaults for the other three.
    pub fn from_layout(layout: &str) -> Self {
        Self {
            layout: layout.to_string(),
            model: DEFAULT_XKB_MODEL.to_string(),
            variant: String::new(),
            options: String::new(),
        }
    }
}

/// `XKBMODEL`'s default, as a `serde` field default.
fn default_xkb_model() -> String {
    DEFAULT_XKB_MODEL.to_string()
}

/// The table form of a [`Keymap`], with Debian's defaults for what it omits.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeymapTable {
    layout: String,
    #[serde(default = "default_xkb_model")]
    model: String,
    #[serde(default)]
    variant: String,
    #[serde(default)]
    options: String,
}

impl From<KeymapTable> for Keymap {
    fn from(table: KeymapTable) -> Keymap {
        let KeymapTable {
            layout,
            model,
            variant,
            options,
        } = table;
        Keymap {
            layout,
            model,
            variant,
            options,
        }
    }
}

impl Shorthand for Keymap {
    type Table = KeymapTable;
    const EXPECTING: &'static str = "a layout code (\"us\") or a table with a `layout` key";

    fn from_shorthand(layout: &str) -> Self {
        Keymap::from_layout(layout)
    }
}

// ---------------------------------------------------------------------------
// Kernel layer
// ---------------------------------------------------------------------------

/// Where a kernel's source comes from.
///
/// A bare string is a well-known tree resolved to a URL by the engine (e.g.
/// `"linux-stable"`). A table is an explicit `{ git, ref }` for vendor /
/// out-of-tree trees. The TOML shape selects the variant (string → [`Named`],
/// table → [`Git`]).
///
/// [`Named`]: KernelSource::Named
/// [`Git`]: KernelSource::Git
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum KernelSource {
    /// A well-known tree name the engine maps to a URL.
    Named(String),
    /// An explicit git source for a vendor/out-of-tree kernel.
    Git {
        /// Git clone URL.
        git: String,
        /// Branch, tag, or commit.
        #[serde(rename = "ref")]
        git_ref: String,
    },
}

impl Shorthand for KernelSource {
    type Table = GitSource;
    const EXPECTING: &'static str = "a kernel source: a tree-name string or a { git, ref } table";

    fn from_shorthand(tree: &str) -> Self {
        KernelSource::Named(tree.to_string())
    }
}

impl From<GitSource> for KernelSource {
    /// An explicit source for a tree that has no well-known name.
    fn from(GitSource { git, git_ref }: GitSource) -> KernelSource {
        KernelSource::Git { git, git_ref }
    }
}

shorthand_deserialize!(PackageEntry, Keymap, KernelSource);

/// A kernel definition (`kernels/<id>.toml`), tagged by [`KernelFlavor`].
///
/// A kernel is a versioned entity that defines everything version-coupled, so bumping
/// one means authoring a *new* definition rather than editing a device. What it
/// defines depends on where it comes from: a compiled kernel defines a source ref, a base
/// defconfig, config fragments, and a patch series. A distribution kernel defines
/// only its package name, because Debian provides everything else.
///
/// The variant is chosen by the file's `flavor` key. [`ConfigRoot::kernel`] reads it and
/// deserializes into that variant's struct, so each keeps `deny_unknown_fields`. A
/// `config_fragments` on a distro kernel, or a missing `source` on a mainline one, is a
/// parse error naming the file.
///
/// [`ConfigRoot::kernel`]: crate::loader::ConfigRoot::kernel
#[derive(Debug, Clone)]
pub enum KernelDef {
    /// A kernel compiled from source (`mainline` or `vendor`).
    Compiled(CompiledKernelDef),
    /// The distribution's own kernel package (`distro-package`).
    Distro(DistroKernelDef),
}

shared_fields!(KernelDef { Compiled, Distro }
    /// SoCs this kernel supports. Resolution rejects a mismatched device.
    supported_socs: [Soc];

    /// Runtime checks images built on this kernel must pass (`[[expect]]`), meaning what
    /// the *kernel choice* guarantees. One example is a driver this definition's fragments
    /// compile that the distro package does not.
    expect: [crate::expect::Expectation];

    /// Known limitations of an image on this kernel, stated once here rather than by every
    /// recipe that selects it. One example is a radio whose firmware a deblobbed tree
    /// can't load.
    caveats: [String];
);

/// The distribution's own kernel package — no source, no defconfig, no fragments,
/// no patches. The build installs it from the mirror, and the rootfs package
/// manifest pins its exact version and hash, so the lock records no kernel commit.
///
/// One definition serves every suite: the *suite* decides the version (forky
/// resolves 7.1.x, trixie 6.12.x from the same `linux-image-armmp`), and that
/// resolution is already captured, per-recipe, in the solved package manifest.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistroKernelDef {
    /// Always [`KernelFlavor::DistroPackage`]. The key that selected this variant.
    pub flavor: KernelFlavor,
    /// The kernel package to install (e.g. `linux-image-armmp`). Resolution adds it
    /// to the rootfs package set, so it installs — and pins — like any other package.
    pub package: String,
    /// SoCs this kernel supports. Resolution rejects a mismatched device.
    pub supported_socs: Vec<Soc>,
    /// Runtime checks images on this kernel must pass (`[[expect]]`). See
    /// [`KernelDef::expect`].
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
    /// Known limitations of an image on this kernel, one line each. See
    /// [`KernelDef::caveats`].
    #[serde(default, deserialize_with = "de_caveats")]
    pub caveats: Vec<String>,
}

/// A kernel compiled from source: it defines its source ref, base defconfig, config
/// fragments, and patch series.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledKernelDef {
    /// Another compiled kernel definition this one is a variant of, by name, such as the
    /// same release from another tree.
    ///
    /// The parent's file is merged under this one. Every key this one states replaces the
    /// parent's, an array included. A definition whose tree lacks what its parent's
    /// [`expect`](Self::expect) checks for therefore states its own list, which can be
    /// empty.
    #[serde(default)]
    pub extends: Option<String>,
    /// Mainline vs. vendor provenance. The key that selected this variant.
    pub flavor: KernelFlavor,
    /// Where to fetch the tree.
    pub source: KernelSource,
    /// Branch/version track (e.g. `"7.1.y"`). Resolved to an exact tag in the
    /// lock. Absent for vendor trees pinned directly by git ref.
    #[serde(default)]
    pub track: Option<String>,
    /// In-tree base defconfig that fragments merge onto.
    pub base_defconfig: String,
    /// Version-coupled kconfig fragments (SoC drivers + accel enables), in merge
    /// order.
    pub config_fragments: Vec<String>,
    /// Patch series in the `patches` repo, applied to the kernel tree in listed
    /// order. An empty list for a kernel that applies no series — a fully-upstream
    /// SoC or a pre-patched vendor tree. Every series a kernel lists comes from the
    /// one [`patches_url`](Self::patches_url) checkout at one pinned commit, so
    /// composing them (e.g. a SoC-fix series plus an out-of-tree driver series) adds
    /// series *names*, not sources. A kernel with an empty list never reads the
    /// `patches` repo. Each listed series' declared kernel range is gated at build
    /// time. Authored explicitly (`patch_series = []` states "no series" on purpose,
    /// so it cannot be forgotten).
    pub patch_series: Vec<String>,
    /// Clone URL of the `patches` repo the series live in, where that is not
    /// [`BaseLayer::patches_url`]. Used to auto-fetch the series at the lock-pinned commit
    /// when no local checkout is present. It is also recorded in the lock, so the pin gives
    /// the repo its commit is meaningful in. An explicit `--patches-path`/`--patches-url` overrides
    /// it for a given run without changing what the lock records.
    #[serde(default)]
    pub patches_url: Option<String>,
    /// The `patches` ref to pin the series at: a release tag once the series has one,
    /// otherwise the default branch. Recorded in the lock beside the commit as the
    /// human-legible half of the pin.
    ///
    /// Defaults to [`DEFAULT_PATCHES_REF`].
    #[serde(default)]
    pub patches_ref: Option<String>,
    /// SoCs this kernel supports. Resolution rejects a mismatched device.
    pub supported_socs: Vec<Soc>,
    /// This tree is GNU Linux-libre: every nonfree-firmware loader in it is
    /// removed, so no driver it builds can load a blob.
    ///
    /// A property of the *source*, with a consequence for the whole image. That is why
    /// it is declared here and is copied to [`ResolvedImage::libre`], rather than being
    /// restated per device.
    ///
    /// Resolution drops the hardware layers'
    /// [`nonfree_firmware_packages`](SocLayer::nonfree_firmware_packages) and their
    /// `overlay-nonfree/` trees, and narrows the image's apt components to `main`.
    /// Firmware this kernel refuses to load is dead weight, and an image built to be free
    /// does not offer more of it. Default `false`, since every other kernel loads whatever
    /// the hardware asks for.
    #[serde(default)]
    pub libre: bool,
    /// Runtime checks images on this kernel must pass (`[[expect]]`). See
    /// [`KernelDef::expect`]. What the definition's own fragments and series guarantee
    /// belongs here. A driver a device gains only on this kernel is this layer's
    /// expectation, not the board's.
    #[serde(default)]
    pub expect: Vec<crate::expect::Expectation>,
    /// Known limitations of an image on this kernel, one line each. See
    /// [`KernelDef::caveats`].
    #[serde(default, deserialize_with = "de_caveats")]
    pub caveats: Vec<String>,
}

/// The `patches` ref recorded when a kernel definition gives none.
///
/// A patches release marks a validation event ("this series is validated against
/// kernel X on these boards"), not a commit, so tags are rare and there is a real
/// stretch with none. Naming the branch is the honest value for that stretch. It says
/// the pin was taken from the tip of development, rather than implying a release that
/// was never cut.
pub const DEFAULT_PATCHES_REF: &str = "main";

// ---------------------------------------------------------------------------
// Recipe
// ---------------------------------------------------------------------------

/// How far a recipe has been taken on real hardware.
///
/// The claim is per *recipe*, not per device, because it varies within a device. A
/// board can have one build point booted and another never built, where the second
/// differs by kernel, suite or feature set. Ordered from strongest to weakest claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SupportStatus {
    /// An image built from this recipe has booted on the hardware. The strongest
    /// claim the project makes, and the only one that required a physical board.
    Validated,
    /// Derived from a validated sibling, differing along an axis expected not to change
    /// the outcome such as a suite or an added feature. This exact point was never built,
    /// or was built and never booted. Honest for a configuration believed good on
    /// reasoning rather than evidence.
    Expected,
    /// Under active bring-up. It might not build, and no validated sibling backs it.
    Experimental,
}

kebab_enum!(SupportStatus {
    Validated => "validated", Expected => "expected", Experimental => "experimental" });

/// A recipe's support claim: what the maintainer asserts about this build point,
/// and when the assertion was last established.
///
/// This is the *declared* half of the project's support story. The generated
/// support matrix is the other half, joining this claim to the exact pins the
/// sibling lock records. The two agree by construction, because the matrix reads the
/// pins from the lock rather than restating them. `update` warns when it moves pins out
/// from under a [`Validated`](SupportStatus::Validated) claim, which is the only moment
/// the pair can be driven apart.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "SupportDoc")]
pub struct Support {
    /// How far this build point has been taken.
    pub status: SupportStatus,
    /// The boot2deb commit the image this claim rests on was built from: the
    /// `config_commit` its provenance manifest records. Present exactly when the status
    /// is [`Validated`](SupportStatus::Validated), since only a boot is evidence tied
    /// to one tree. Lowercase hex, 12 to 40 characters, so the provenance's short form
    /// is accepted as written.
    ///
    /// It is what lets `boot2deb affected --claims` find a validated claim whose build
    /// inputs have changed since. An edited fragment, layer or package list moves the
    /// image as surely as a re-pin does, and no lock records it.
    pub commit: Option<String>,
    /// `YYYY-MM-DD` the claim was last established: for
    /// [`Validated`](SupportStatus::Validated) the day the image booted, otherwise
    /// the day the claim was last assessed. Validated as a real calendar date at
    /// load, so a published claim cannot contain an impossible one.
    ///
    /// A date is unavoidably an assertion, since nothing mechanical knows when a board
    /// was booted. So it lives here, with the rest of the assertion, rather than in the
    /// lock, which records only what a build resolved.
    pub date: String,
    /// What this build point does **not** do, in sentences: limitations an operator
    /// meets on the running system and no amount of rebuilding lifts.
    ///
    /// A caveat is for what cannot be checked from the running system. Where a
    /// limitation *is* mechanically checkable it belongs in the selftest expectations
    /// instead, which fail rather than merely inform. A caveat that could have been an
    /// `[[expect]]` entry is a check nobody runs.
    ///
    /// Scoped to this build point. The board-wide and silicon-wide halves live at the
    /// layers that own them ([`DeviceLayer::caveats`], [`SocLayer::caveats`]), so a board
    /// with three recipes states its own limitations once. A capability's live on the
    /// feature ([`crate::feature::Feature::caveats`]).
    ///
    /// [`ResolvedBuild::caveats`] is all of them concatenated, which is what a reader is
    /// shown. Here belongs only what this *point* does not do: a feature whose userspace
    /// has a broken filter, or a suite whose package is too old.
    ///
    /// A caveat is a sentence, not a code. The only load-time rule is that it is one
    /// non-empty line with no leading or trailing whitespace. It is published into the
    /// support matrix and printed after a build. A blank entry or a ragged one is a defect
    /// a reader sees, and a second line could start a heading in the matrix. The rule is
    /// the same for the caveats of a SoC, a device and a feature.
    pub caveats: Vec<String>,
}

/// A `[support]` table as written, before the cross-field rule of [`Support`] is
/// checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SupportDoc {
    status: SupportStatus,
    #[serde(deserialize_with = "de_iso_date")]
    date: String,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default, deserialize_with = "de_caveats")]
    caveats: Vec<String>,
}

impl TryFrom<SupportDoc> for Support {
    type Error = String;

    /// A validated claim gives its commit and no other claim does, and the commit is
    /// checked against the shape a provenance record writes.
    fn try_from(doc: SupportDoc) -> Result<Self, Self::Error> {
        match (doc.status, &doc.commit) {
            (SupportStatus::Validated, None) => {
                return Err(
                    "a validated claim names the commit its image was built from \
                     (`commit`, the provenance manifest's config_commit)"
                        .into(),
                )
            }
            (SupportStatus::Validated, Some(c)) => {
                let hex = c
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !hex || !(12..=40).contains(&c.len()) {
                    return Err(format!(
                        "claim commit '{c}' is not 12 to 40 lowercase hex characters"
                    ));
                }
            }
            (status, Some(_)) => {
                return Err(format!(
                    "only a validated claim names a commit, and this one is {status}: the \
                     commit is the tree a booted image was built from"
                ))
            }
            (_, None) => {}
        }
        Ok(Support {
            status: doc.status,
            commit: doc.commit,
            date: doc.date,
            caveats: doc.caveats,
        })
    }
}

/// Deserialize a caveat list, holding each entry to the shape a published sentence
/// has to have: one non-empty line, with no leading or trailing whitespace. Every layer
/// with caveats reads them through this.
///
/// Enforced at the parse boundary rather than at render time because a caveat gets to
/// a reader through three renderers, and a rule applied by one of them is a rule the
/// other two do not have.
pub(crate) fn de_caveats<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let caveats = Vec::<String>::deserialize(d)?;
    for c in &caveats {
        if c.is_empty() {
            return Err(serde::de::Error::custom("a caveat may not be empty"));
        }
        if c.trim() != c {
            return Err(serde::de::Error::custom(format!(
                "caveat '{c}' has leading or trailing whitespace"
            )));
        }
        if c.chars().any(char::is_control) {
            return Err(serde::de::Error::custom(format!(
                "caveat {c:?} contains a line break or another control character; write it \
                 as one line"
            )));
        }
    }
    Ok(caveats)
}

/// Deserialize a support-claim date, enforcing `YYYY-MM-DD` *and* real-calendar
/// validity (month, day-in-month, leap years) at the parse boundary.
///
/// Shape alone would admit `2026-13-45`. A support claim is published — it renders
/// into the matrix and the docs — so an impossible date must fail attributably at
/// load rather than reach a reader.
fn de_iso_date<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    check_iso_date(&s)
        .map_err(|why| serde::de::Error::custom(format!("support date '{s}' {why}")))?;
    Ok(s)
}

/// Validate one `YYYY-MM-DD` calendar date, returning the failure reason for a
/// deserializer to wrap. Proleptic Gregorian: a leap year is divisible by 4,
/// except centuries, except those divisible by 400.
fn check_iso_date(s: &str) -> Result<(), String> {
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts[..] else {
        return Err("is not in YYYY-MM-DD form".into());
    };
    if (y.len(), m.len(), d.len()) != (4, 2, 2)
        || !s.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err("is not in YYYY-MM-DD form".into());
    }
    // Widths and digit-ness are established above, so these cannot fail.
    let (year, month, day) = (
        y.parse::<u32>().unwrap(),
        m.parse::<u32>().unwrap(),
        d.parse::<u32>().unwrap(),
    );
    if !(1..=12).contains(&month) {
        return Err(format!("has month {month}, which is not 1-12"));
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if leap => 29,
        _ => 28,
    };
    if !(1..=last).contains(&day) {
        return Err(format!(
            "has day {day}, but month {month} of {year} has {last}"
        ));
    }
    Ok(())
}

/// What a recipe produces.
///
/// Most recipes build a full device→Debian image. A u-boot-only recipe, a bring-up
/// loader or a recovery u-boot, builds just the bootloader. It resolves no suite and no
/// kernel, so there is no rootfs and no image node, and its deliverable is the
/// [`--stage uboot`](crate) artifacts.
///
/// The marker is what lets such a recipe drop the suite from its identity. A `loader`
/// is the same tool whatever Debian release it sits next to, so its `.toml` contains no
/// `suite`/`kernel`/`image_size`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Deliverable {
    /// A full image: a kernel (compiled or distro), a rootfs, and the assembled
    /// `.img`. The default when a recipe selects none.
    #[default]
    Image,
    /// The bootloader alone, meaning the u-boot node's artifacts. Such a recipe resolves
    /// no suite and no kernel, so there is no rootfs and no image node.
    Uboot,
}

/// Defines the axes a recipe and a command line can both select, once each: the
/// [`Recipe`] key, the [`Overrides`] field, and how the two combine.
///
/// An axis is `name: Type;`, or `name: Type, image "--flag";` for one that only an image
/// has. The literal is what an error calls the axis where a u-boot build sets it: the
/// flag, or the recipe key of an axis no flag sets.
macro_rules! build_axes {
    (
        $(#[$recipe_doc:meta])*
        pub struct Recipe { $($(#[$own_doc:meta])* pub $own:ident: $own_ty:ty,)+ }
        $(#[$overrides_doc:meta])*
        pub struct Overrides { $($(#[$extra_doc:meta])* pub $extra:ident: Option<$extra_ty:ty>,)+ }
        axes { $($(#[$doc:meta])* $axis:ident: $ty:ty $(, image $name:literal)?;)+ }
    ) => {
        $(#[$recipe_doc])*
        #[derive(Debug, Clone, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct Recipe {
            $($(#[$own_doc])* pub $own: $own_ty,)+
            $($(#[$doc])* #[serde(default)] pub $axis: Option<$ty>,)+
        }

        impl Recipe {
            /// The axes this recipe sets, as the overrides a resolution applies.
            pub fn axes(&self) -> Overrides {
                Overrides { $($axis: self.$axis.clone(),)+ ..Overrides::default() }
            }
        }

        $(#[$overrides_doc])*
        #[derive(Debug, Clone, Default)]
        pub struct Overrides {
            $($(#[$extra_doc])* pub $extra: Option<$extra_ty>,)+
            $($(#[$doc])* pub $axis: Option<$ty>,)+
        }

        impl Overrides {
            /// These overrides, with every axis they leave unset taken from `lower`.
            pub fn or(self, lower: Overrides) -> Overrides {
                Overrides {
                    $($extra: self.$extra.or(lower.$extra),)+
                    $($axis: self.$axis.or(lower.$axis),)+
                }
            }

            /// The first axis set here that only an image has, by the name a user set it
            /// with. `None` means a [`Deliverable::Uboot`] build can apply them all.
            pub fn first_image_axis(&self) -> Option<&'static str> {
                $($(if self.$axis.is_some() { return Some($name); })?)+
                None
            }
        }
    };
}

build_axes! {
    /// A recipe (`recipes/<name>.toml`): a named, buildable point across the
    /// device, kernel, suite, features, and image-option axes. Contains *constraints*, and
    /// the exact resolution is written to the sibling lock. Every axis but `device`
    /// is optional and falls back to the device default.
    pub struct Recipe {
        /// The device this recipe builds.
        pub device: String,
        /// Second disks this image mounts for data, kept whole across reimaging.
        ///
        /// Declared at the recipe rather than the device because populating a board's M.2 slot
        /// is a deployment choice, not a hardware invariant. Two recipes for the same board can
        /// disagree about whether a data disk exists. Requires the `data-volume` feature, which
        /// includes the first-boot hook that acts on these — see [`crate::datavolume`].
        #[serde(default)]
        pub data_volumes: Vec<crate::datavolume::DataVolume>,
        /// Run `boot2deb-selftest` automatically once per boot, after
        /// `multi-user.target`, logging to the journal (the shipped
        /// `boot2deb-selftest.service`, which every image contains disabled. This flag
        /// enables it). For a board validated over a serial console, where nobody is logged
        /// in to run the selftest by hand. The failed unit in `systemctl --failed` and the
        /// journal entry are the announcement.
        ///
        /// A recipe field rather than a device one because it is a deployment choice. The same
        /// board can have a bring-up recipe that wants the check every boot. It can also have a
        /// production recipe that does not want a red unit on a box whose operator cannot act
        /// on it. Default off.
        #[serde(default)]
        pub selftest_on_boot: bool,
        /// The maintainer's support claim for this build point.
        ///
        /// Optional because a claim is only meaningful from someone in a position to make it.
        /// Every *shipped* recipe declares one, enforced by a test, and the generated support
        /// matrix covers exactly those that do. A recipe authored locally against your own
        /// board asserts nothing until you say so. `None` is therefore "no claim made", not a
        /// fourth status.
        #[serde(default)]
        pub support: Option<Support>,
    }

    /// Per-axis overrides applied during resolution.
    ///
    /// Populated from CLI flags, over what a recipe sets ([`Recipe::axes`],
    /// [`or`](Self::or)). An axis left `None` defers to the layer below it. Several axes are
    /// set from a recipe alone, since they describe the image every build of a point
    /// produces and a flag describes one invocation.
    pub struct Overrides {
        /// The boot method (must be in the device's supported set). Not a recipe key, since
        /// how a board boots is a property of the hardware.
        pub boot_method: Option<BootMethod>,
    }

    axes {
        /// What the build produces. `None` is [`Deliverable::Image`]. A
        /// [`Deliverable::Uboot`] build sets none of the image axes, `suite`, `kernel` and
        /// `image_size` among them. Resolution refuses one that does, and the lock records no
        /// rootfs. Set from a recipe alone.
        deliverable: Deliverable;

        /// The kernel definition id. `None` → device `default_kernel`. Refused on a
        /// [`Deliverable::Uboot`] build, which resolves no kernel.
        kernel: String, image "--kernel";

        /// The u-boot patch series. `None` → device `default_uboot_series`. Must
        /// name one of the device's [`supported_uboot_series`](DeviceLayer::supported_uboot_series),
        /// or be [`NO_PATCH_SERIES`](crate::series::NO_PATCH_SERIES). Refused on a board whose
        /// boot method builds no u-boot.
        uboot_series: String;

        /// The BL31 provider. `None` → device `default_bl31`. Must name one of the
        /// device's [`supported_bl31`](DeviceLayer::supported_bl31). Refused on a board
        /// whose boot method builds no u-boot.
        bl31: Bl31Provider;

        /// The depthcharge board profile. `None` → the device's
        /// [`[depthcharge] board`](DeviceDepthcharge::board). Must name one of the
        /// device's [`supported_boards`](DeviceDepthcharge::supported_boards). Refused under
        /// a boot method with no board profile.
        ///
        /// A profile is a property of the *firmware a unit runs*, not of the board model. It
        /// decides what the signed kernel partition is built for. Like the localization
        /// axes, it is config an image is resolved from rather than an option applied to a
        /// finished lock. Selecting a non-default profile is therefore a recipe that pins it,
        /// not a `build` flag.
        board: String;

        /// The suite. `None` → device `default_suite`. Must be one of the device's
        /// [`supported_suites`](DeviceLayer::supported_suites). The distribution follows it,
        /// from the distro layer that lists it. Refused on a [`Deliverable::Uboot`] build,
        /// which resolves no suite.
        suite: String, image "--suite";

        /// The initramfs generator. `None` → the
        /// [`initramfs_generator`](crate::distro::DistroLayer::initramfs_generator) of the
        /// distro layer serving the suite. Refused on a [`Deliverable::Uboot`] build, which
        /// has no initramfs. Set from a recipe alone, since the generator decides what the
        /// image's own kernel upgrades run.
        initramfs_generator: crate::distro::InitramfsGenerator, image "initramfs_generator";

        /// Composable rootfs features — add-in module names, merged onto the layered
        /// substrate at resolution. `None` or empty means a plain base image. `Some`
        /// replaces the list of the layer below.
        features: Vec<String>, image "--feature";

        /// The image layout. `None` → device `default_layout`.
        layout: Layout;

        /// The loader. `None` → the boot method's
        /// [`default_loader`](RockchipRkbinLayer::default_loader). Must be one of the boot
        /// method's [`loaders`](RockchipRkbinLayer::loaders). Refused under a boot method
        /// whose firmware loads the kernel itself, and on a [`Deliverable::Uboot`] build,
        /// which has no image to put a loader in.
        loader: Loader, image "--loader";

        /// The image size. `None` → device `image_size`.
        image_size: ImageSize, image "--image-size";

        /// The system locale, the image's `LANG`. `None` → base `locale`.
        locale: String, image "--locale";

        /// The *extra* locales generated into the image. `None` → base
        /// `locales_generate`. `Some` **replaces** the base list rather than adding to it, so
        /// a recipe can drop a locale the base generates as well as add one. Resolution
        /// generates the system locale either way, so this never has to repeat it.
        locales_generate: Vec<String>, image "--locale-gen";

        /// The timezone. `None` → base `timezone`.
        timezone: String, image "--timezone";

        /// The NTP servers the image's time client prefers. `None` → base `ntp_servers`.
        /// `Some` **replaces** the base list rather than adding to it. `Some([])` is how a
        /// recipe drops servers the base lists and returns to the distribution's own servers.
        ntp_servers: Vec<String>, image "--ntp-server";

        /// The console keymap. `None` → device `keymap`. Accepted even for a device that
        /// declares none, since `console-setup` ships on every image and a keymap is always
        /// actionable. A headless board simply has no reason to *default* one.
        keymap: Keymap, image "--keymap";

        /// What `sudo` asks of the default account. `None` → base `sudo`.
        sudo: SudoPolicy, image "--sudo";

        /// The length of a generated first-boot password. `None` → base
        /// `first_boot_password_length`. Refused on a point whose password is supplied, where
        /// no length is drawn.
        first_boot_password_length: u8, image "--password-length";

        /// Where the first-boot password comes from. `None` keeps the base
        /// `first_boot_password`. Set from a recipe alone, like the hash it selects.
        first_boot_password: PasswordSourceKind, image "first_boot_password";

        /// The supplied password hash. `None` keeps the base `first_boot_password_hash`. A
        /// recipe that supplies one belongs in a private overlay, for the reason the base
        /// key's documentation gives. Set from a recipe alone. Other users can read a command
        /// line in `ps`, and a per-invocation value cannot say that every build of a point
        /// uses it.
        first_boot_password_hash: String, image "first_boot_password_hash";

        /// Whether the first-boot password ships expired. `None` keeps the base
        /// `first_boot_password_expire`. Has no effect on a point that authorizes an SSH key,
        /// whose password does not expire. Set from a recipe alone.
        first_boot_password_expire: bool, image "first_boot_password_expire";

        /// The SSH keys authorized for the default account. `None` → base
        /// `ssh_authorized_keys`. `Some` **replaces** the base list rather than adding to it,
        /// so a recipe can withhold a key the base authorizes as well as add one. That is the
        /// same contract as `locales_generate`. It is the one that lets a recipe for an image
        /// you intend to hand to someone else authorize nobody.
        ///
        /// Set from a recipe alone. A key is written down so that every build of a point
        /// contains it, which a per-invocation override cannot express.
        ssh_authorized_keys: Vec<String>, image "ssh_authorized_keys";

        /// The default account's supplementary groups. `None` → the union of the base and
        /// hardware layers' `groups`. `Some` **replaces** that union, so a recipe that wants
        /// it plus one lists all of them. That keeps the recipe a complete statement of what
        /// the account can reach, rather than a diff against a default that might move. Set
        /// from a recipe alone.
        groups: Vec<String>, image "groups";
    }
}

// ---------------------------------------------------------------------------
// Resolved build (output of resolution)
// ---------------------------------------------------------------------------

/// The kernel axis of a [`ResolvedBuild`]: a [`KernelDef`] resolved against the
/// device, tagged the same way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "flavor", rename_all = "kebab-case")]
pub enum ResolvedKernel {
    /// A kernel this build compiles, patches, and configures.
    Compiled(ResolvedCompiledKernel),
    /// A kernel this build installs from the Debian mirror.
    Distro(ResolvedDistroKernel),
}

impl ResolvedKernel {
    /// Kernel definition id (e.g. `rk3588-mainline`).
    pub fn id(&self) -> &str {
        match self {
            ResolvedKernel::Compiled(k) => &k.id,
            ResolvedKernel::Distro(k) => &k.id,
        }
    }

    /// Mainline / vendor / distro-package provenance.
    pub fn flavor(&self) -> KernelFlavor {
        match self {
            ResolvedKernel::Compiled(k) => k.flavor,
            ResolvedKernel::Distro(_) => KernelFlavor::DistroPackage,
        }
    }

    /// The compile inputs, or `None` for a distro-package kernel. `Some` is exactly
    /// the condition under which the kernel node builds, the patch series applies,
    /// and the lock pins a kernel commit.
    pub fn compiled(&self) -> Option<&ResolvedCompiledKernel> {
        match self {
            ResolvedKernel::Compiled(k) => Some(k),
            ResolvedKernel::Distro(_) => None,
        }
    }

    /// The package a distro-package kernel is installed as, `None` for a compiled one.
    pub fn package(&self) -> Option<&str> {
        match self {
            ResolvedKernel::Compiled(_) => None,
            ResolvedKernel::Distro(k) => Some(&k.package),
        }
    }

    /// Whether this kernel is GNU Linux-libre. Always `false` for a distro-package
    /// kernel: Debian's own `linux-image` is built from the blobbed tree.
    pub fn libre(&self) -> bool {
        self.compiled().is_some_and(|k| k.libre)
    }

    /// The patch series this kernel applies, in order. Empty when it applies no
    /// series — either an empty authored list, or a distro-package kernel, which never
    /// reads the `patches` repo at all.
    pub fn patch_series(&self) -> &[String] {
        self.compiled()
            .map(|k| k.patch_series.as_slice())
            .unwrap_or(&[])
    }
}

/// A resolved compiled kernel: the definition flattened with its merged fragment
/// list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedCompiledKernel {
    /// Kernel definition id (e.g. `rk3588-mainline`).
    pub id: String,
    /// Mainline vs. vendor.
    pub flavor: KernelFlavor,
    /// Source tree.
    pub source: KernelSource,
    /// Version track, if any.
    pub track: Option<String>,
    /// In-tree base defconfig.
    pub base_defconfig: String,
    /// Patch series names, applied to the kernel tree in listed order. Empty when
    /// this kernel applies no series. An empty list means the build never reads the
    /// `patches` repo. No checkout is resolved, no series is applied, and the lock
    /// records no `[patches]` table. All series share the one `patches` checkout
    /// ([`patches_url`](Self::patches_url)) at one pinned commit.
    pub patch_series: Vec<String>,
    /// Clone URL of the `patches` repo, for auto-fetching the series at the
    /// lock-pinned commit when no local checkout is present, and for the lock's
    /// `[patches] source`. Resolution guarantees this is `Some` exactly when
    /// [`patch_series`](Self::patch_series) is non-empty. A series always has a
    /// repo to come from, and a kernel with no series has nothing to fetch.
    pub patches_url: Option<String>,
    /// The `patches` ref the lock pins the series at — the definition's
    /// `patches_ref`, or [`DEFAULT_PATCHES_REF`].
    /// `Some` under the same condition as [`patches_url`](Self::patches_url).
    pub patches_ref: Option<String>,
    /// Kernel-owned fragments followed by device fragments, in apply order.
    pub config_fragments: Vec<String>,
    /// This tree is GNU Linux-libre. See [`CompiledKernelDef::libre`] for what it costs
    /// the build, and [`ResolvedImage::libre`] for the image-wide form the rest of the
    /// pipeline reads.
    pub libre: bool,
}

/// A resolved distro-package kernel: nothing but which package installs it. Its
/// exact version and hash ride the rootfs package manifest, like any other package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedDistroKernel {
    /// Kernel definition id (e.g. `debian-armmp`).
    pub id: String,
    /// The kernel package, which resolution has already added to
    /// [`ResolvedImage::rootfs_packages`].
    pub package: String,
}

/// Raw-gap layout offsets for a build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offsets {
    /// `idbloader.img` offset.
    pub idbloader: Size,
    /// `u-boot.itb` offset.
    pub uboot_itb: Size,
    /// Where the image's partitions begin
    /// ([`partition_offset`](RockchipRkbinLayer::partition_offset)).
    pub partitions: Size,
}

/// The most kernel slots one image can contain, and the length of the `KERN-A`..`KERN-D`
/// name set the image node draws from.
///
/// Two is the useful number, because it gives an upgrade its fallback. The cap turns a
/// typo in `kpart_slots` into a config error. Without it the typo would fill the disk
/// with kernel slots.
pub const MAX_KPART_SLOTS: u8 = 4;

/// The resolved ChromeOS kernel slots: where they sit and the attribute bits that
/// make the firmware boot one of them.
///
/// An image lays down [`slots`](Self::slots) partitions of the ChromeOS kernel type,
/// back to back from [`offset`](Self::offset), each [`size`](Self::size) long. The
/// **first** contains the signed payload and the attributes below. Every other ships
/// empty, with [`SlotAttributes::EMPTY`](cros_kpart::SlotAttributes::EMPTY), until the
/// first on-device kernel upgrade writes it. The spare is the entire reason an upgrade
/// can be rolled back. See [`SlotAttributes`](cros_kpart::SlotAttributes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kpart {
    /// Start of the first slot.
    pub offset: Size,
    /// Size of each slot.
    pub size: Size,
    /// Number of slots. Resolution guarantees `1..=MAX_KPART_SLOTS`. The image node
    /// derives each slot's start from `offset + i * size` and need not re-check it.
    pub slots: u8,
    /// Boot priority of the payload slot (GPT attribute bits 51:48).
    pub priority: u8,
    /// Remaining boot attempts for the payload slot (bits 55:52).
    pub tries: u8,
    /// Known-good flag for the payload slot (bit 56).
    pub successful: bool,
    /// The three fields above packed into the payload slot's 64-bit GPT attribute
    /// word — what is actually written to disk. Computed at resolution by
    /// [`SlotAttributes`](cros_kpart::SlotAttributes), which also range-checks
    /// `priority` and `tries`, so the image node writes a value it does not have to
    /// re-validate. Spare slots have
    /// [`SlotAttributes::EMPTY`](cros_kpart::SlotAttributes::EMPTY) instead.
    pub flags: u64,
}

/// The boot-method-specific half of a [`ResolvedBuild`].
///
/// Resolution has already enforced each method's own requirements. Those are rkbin blobs
/// and a `uboot_defconfig` for `rockchip-rkbin`, and a board profile for `depthcharge`.
/// Every field here is therefore guaranteed present for the method it belongs to, and the
/// engine matches once rather than testing for absent fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub enum ResolvedBoot {
    /// Compile u-boot, write idbloader + `u-boot.itb` into the raw gap. Boxed, so the
    /// depthcharge case does not pay for the bootloader sources' size.
    RockchipRkbin(Box<ResolvedRkbinBoot>),
    /// Place a `depthchargectl`-signed kernel FIT in a ChromeOS kernel partition.
    Depthcharge(ResolvedDepthchargeBoot),
    /// Lay a FAT boot volume holding the GPU firmware ahead of the rootfs.
    RpiFirmware(ResolvedRpiBoot),
}

impl ResolvedBoot {
    /// Where the image's partitions begin, after whatever the boot method places at the
    /// head of the medium. The image node reads this without caring which method
    /// resolved it, and lays the boot volume (the EFI system partition, where the loader
    /// has one, or the firmware's boot volume) and then the rootfs from here.
    pub fn partition_offset(&self) -> &Size {
        match self {
            ResolvedBoot::RockchipRkbin(b) => &b.offsets.partitions,
            ResolvedBoot::Depthcharge(b) => &b.rootfs_offset,
            ResolvedBoot::RpiFirmware(b) => &b.partition_offset,
        }
    }

    /// The partition table the image is written with: what the board's first-stage
    /// firmware reads.
    pub fn partition_table(&self) -> PartitionTable {
        match self {
            ResolvedBoot::RockchipRkbin(_) | ResolvedBoot::Depthcharge(_) => PartitionTable::Gpt,
            ResolvedBoot::RpiFirmware(_) => PartitionTable::Mbr,
        }
    }

    /// The resolved `rpi-firmware` half, when the build boots that way.
    pub fn rpi_firmware(&self) -> Option<&ResolvedRpiBoot> {
        match self {
            ResolvedBoot::RpiFirmware(b) => Some(b),
            _ => None,
        }
    }
}

/// The partition table an image is written with, decided by the boot method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PartitionTable {
    /// A GUID partition table, with its backup at the end of the medium. Every u-boot
    /// and depthcharge board reads one.
    Gpt,
    /// An MBR (DOS) partition table of primary entries, which is all a Raspberry Pi's
    /// boot ROM reads. Its partitions are identified by a 32-bit disk signature and an
    /// entry number (`PARTUUID=<signature>-<nn>`) rather than a GUID.
    Mbr,
}

impl std::fmt::Display for PartitionTable {
    /// The table's usual abbreviation, `GPT` or `MBR`, as a message shows it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PartitionTable::Gpt => "GPT",
            PartitionTable::Mbr => "MBR",
        })
    }
}

/// The resolved `rpi-firmware` boot configuration. Resolution guarantees both sizes
/// parse as whole numbers of MiB, and the SoC lists its GPU firmware. It also guarantees
/// the `config_txt` lines are safe to write and set no key twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedRpiBoot {
    /// Where the boot volume starts (from the boot method).
    pub partition_offset: Size,
    /// Size of the FAT32 boot volume (from the boot method).
    pub boot_size: Size,
    /// The authored `config.txt` lines, in order: the SoC's, then the boot method's.
    pub config_txt: Vec<String>,
    /// The GPU firmware: the files the boot volume contains and their repository.
    pub gpu_firmware: GpuFirmware,
}

/// The resolved `rockchip-rkbin` boot configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedRkbinBoot {
    /// u-boot defconfig for this board, from the device. Required by this method.
    pub uboot_defconfig: String,
    /// u-boot git source (from the boot method).
    pub uboot_source: String,
    /// u-boot ref constraint (from the boot method). Pinned exactly in the lock.
    pub uboot_ref: String,
    /// The selected u-boot patch series, or `None` when u-boot ships pristine (the
    /// authored [`NO_PATCH_SERIES`](crate::series::NO_PATCH_SERIES) sentinel, or a
    /// board that declares no series). `Some` is exactly when the u-boot node
    /// applies a `uboot`-scope series and the lock records a `[uboot.patches]` table.
    pub uboot_series: Option<String>,
    /// Clone URL of the `patches` repo the u-boot series comes from (from the boot
    /// method). Resolution guarantees this is `Some` exactly when
    /// [`uboot_series`](Self::uboot_series) is `Some`.
    pub uboot_patches_url: Option<String>,
    /// The `patches` ref the u-boot series is pinned at — the boot method's
    /// `patches_ref`, or [`DEFAULT_PATCHES_REF`].
    /// `Some` under the same condition as [`uboot_patches_url`](Self::uboot_patches_url).
    pub uboot_patches_ref: Option<String>,
    /// The selected BL31 and what its provider needs. Resolution guarantees the
    /// provider is in the device's `supported_bl31`.
    pub bl31: Bl31,
    /// rkbin blob set — the SoC's defaults merged with the device's overrides.
    /// Resolution guarantees `tpl` is present unless the device's [`DdrInit`] is
    /// `u-boot`.
    pub rkbin: Rkbin,
    /// Raw-gap offsets (from the boot method).
    pub offsets: Offsets,
}

impl ResolvedRkbinBoot {
    /// Which DDR init TPL the bootloader starts with.
    pub fn ddr_init(&self) -> DdrInit {
        match self.rkbin.tpl {
            Some(_) => DdrInit::Rkbin,
            None => DdrInit::UBoot,
        }
    }

    /// Every rkbin file this build consumes, by name, in the order the u-boot build reads
    /// them. The order is the rkbin BL31, the DDR TPL, then the BL32, each where there is
    /// one. Empty for a board whose BL31 and TPL are both built from source, and its lock
    /// then has no `[blobs]` table.
    pub fn rkbin_files(&self) -> Vec<&str> {
        [
            self.bl31.rkbin_file(),
            self.rkbin.tpl.as_deref(),
            self.rkbin.bl32.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The compressor `mkinitramfs` uses on a depthcharge board.
///
/// Here the initramfs travels **inside the signature**, sharing one fixed budget with
/// the kernel image. The compressor is therefore a trade between bytes in the slot and
/// seconds at every boot.
///
/// Which side of that trade a board sits on follows from [`Kpart::size`] and nothing
/// else, which is why this is resolved rather than authored. A board that widens its
/// slot gets the faster compressor with it.
///
/// The cost is visible at every boot. A depthcharge initramfs contains no display
/// driver unless the board has the headroom to add one. On a board that does not, every
/// second spent decompressing is a second of the firmware's blank screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InitramfsCompress {
    /// `xz` — the smallest and the slowest to decompress. What a 16 MiB slot has to take.
    /// At that limit a `zstd` initramfs leaves around 141 KB before the FIT and vboot
    /// headers are added. That is not margin a growing kernel can live in.
    Xz,
    /// `zstd` — Debian's own default, several times faster to decompress for roughly
    /// 2 MB more payload. What a slot wide enough to stop counting bytes takes.
    Zstd,
}

/// Kernel-slot size from which the payload budget stops choosing the compressor.
///
/// A 32 MiB slot fits an image of the shape these boards build with room to spare.
/// There is nothing left for `xz` to save, and its decompression time is pure boot
/// latency.
const ROOMY_KPART_BYTES: u64 = 32 * 1024 * 1024;

impl InitramfsCompress {
    /// The value `initramfs-tools` expects for `COMPRESS=`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xz => "xz",
            Self::Zstd => "zstd",
        }
    }

    /// The compressor a kernel slot of `kpart_bytes` can afford.
    pub fn for_kpart_size(kpart_bytes: u64) -> Self {
        if kpart_bytes >= ROOMY_KPART_BYTES {
            Self::Zstd
        } else {
            Self::Xz
        }
    }
}

/// The resolved `depthcharge` boot configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedDepthchargeBoot {
    /// The selected board profile, passed verbatim to `depthchargectl` (its `board`
    /// codename). Validated at resolution against the device's `supported_boards`.
    pub board: String,
    /// The ChromeOS kernel partition this build writes.
    pub kpart: Kpart,
    /// Kernel command line baked into the signed FIT, minus `root=` — which
    /// `depthchargectl` derives from `/etc/fstab`. The boot method's `cmdline`
    /// with the device's extra [`kernel_cmdline`](DeviceLayer::kernel_cmdline)
    /// (if any) appended. The merged value passes the same validation.
    pub cmdline: String,
    /// Start offset of the rootfs partition — the byte the **last** kernel slot ends
    /// at, so the two can never disagree.
    ///
    /// Derived rather than authored, because it is not a free choice. The slots are real
    /// GPT partitions laid back to back from [`offset`](Kpart::offset), and the rootfs
    /// begins where they stop.
    ///
    /// Authoring it alongside the slot geometry would let a device widen a slot and
    /// silently overlap the rootfs. That is the one arrangement that corrupts an image
    /// rather than failing to boot it.
    pub rootfs_offset: Size,
    /// The compressor this board's initramfs is built with, derived from
    /// [`kpart.size`](Kpart::size). See [`InitramfsCompress`] for the trade it decides.
    /// Written into the pre-install overlay, so the first initramfs a kernel package
    /// builds is already the right one.
    pub initramfs_compress: InitramfsCompress,
}

/// A complete, validated build point — the single input the engine consumes.
///
/// Produced by [`resolve_device`](crate::resolve::resolve_device) /
/// [`resolve_recipe`](crate::resolve::resolve_recipe): every axis is chosen and
/// every referenced layer merged, so the engine never re-reads config. Fields
/// with no default (e.g. blobs) are guaranteed present because resolution
/// validated them.
///
/// **What is here applies to every deliverable.** The hardware, the packaging root's
/// suite, and the limitations the silicon and the board impose apply to a bootloader as
/// much as for an image. Hardware here means device, SoC, arch and boot method.
///
/// Everything an image alone has is in [`image`](Self::image). A [`Deliverable::Uboot`]
/// build therefore contains no neutral placeholder for an axis it does not have, and
/// nothing can read one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBuild {
    /// Device name that was resolved.
    pub device: String,
    /// The resolved device and everything it extends, base-most first, ending with
    /// [`device`](Self::device).
    ///
    /// Recorded because the merged layers no longer show the chain, and the engine needs
    /// it. A device's `overlay/` tree is found by its *name*. Laying in only the resolved
    /// device's would silently drop the parent's runtime config from a variant image.
    ///
    /// Laid in lineage order, so a variant's copy of a file wins. A device that extends
    /// nothing has a one-entry lineage, which makes the no-inheritance case the same code
    /// path rather than a special case.
    pub device_lineage: Vec<String>,
    /// Device description.
    pub description: String,
    /// Target architecture (from the SoC layer).
    pub arch: Arch,
    /// Target SoC.
    pub soc: Soc,
    /// Selected boot method.
    pub boot_method: BootMethod,
    /// The suite whose `dpkg` archives this build's `.deb`s — the suite the packaging
    /// root is provisioned for.
    ///
    /// Present unconditionally, unlike [`ResolvedImage::suite`]: every deliverable
    /// packages something, including a [`Deliverable::Uboot`] build that resolves no
    /// image axis at all. It is the resolved [`ResolvedImage::suite`] where there is one,
    /// so an image and the `.deb`s inside it are archived by the same `dpkg`.
    ///
    /// It is the device's `default_suite` otherwise. That is the board's own declared
    /// suite, and also the one its image builds resolve. A bootloader-only build therefore
    /// reuses their cached packaging root instead of provisioning a second one.
    ///
    /// It affects the output. `dpkg-deb`'s version and `liblzma` decide the archive
    /// bytes, so this is an input to them and is folded into the u-boot and kmod output
    /// signatures.
    pub packaging_suite: String,
    /// The distribution serving [`packaging_suite`](Self::packaging_suite) for this
    /// board's architecture: its pockets, components and archive keyring.
    ///
    /// Resolved from the one [distro layer](crate::distro::DistroLayer) that lists the
    /// suite and the architecture. The image and the target-architecture build root draw
    /// from it.
    pub distro: crate::distro::ResolvedDistro,
    /// The distribution the host-architecture roots are provisioned from: the cross
    /// root the kernel, u-boot and modules compile in, and the packaging root that
    /// archives `.deb`s. It is [`distro`](Self::distro) itself unless that layer gives a
    /// [`host_distro`](crate::distro::DistroLayer::host_distro), as an archive that
    /// publishes no build host's architecture does. Either way it serves
    /// [`packaging_suite`](Self::packaging_suite), so the compiler and the archiver come
    /// from the same release as the image's userland.
    pub host_distro: crate::distro::ResolvedDistro,
    /// Image layout.
    pub layout: Layout,
    /// The boot-method-specific configuration, tagged by method: what the
    /// bootloader/boot payload is, where it goes, and what it needs. Every field is
    /// guaranteed present for the method it belongs to.
    pub boot: ResolvedBoot,
    /// Board DTB path, relative to the DT output dir. Resolution guarantees it ends in
    /// `.dtb`, has no `.`, `..` or empty segment, and is drawn from
    /// `[A-Za-z0-9/._+,-]`. It is safe to join onto a tree and to embed in the sourced
    /// `/etc/boot2deb/board.conf`.
    pub kernel_dtb: String,
    /// Config-root-relative device-tree sources the kernel stage copies into the
    /// in-tree DT dir before `make` (from the device). Empty when the board's DTB is
    /// already upstream. Resolution guarantees each path is contained (relative, no
    /// `..`), ends in `.dts`/`.dtsi`, and that [`kernel_dtb`](Self::kernel_dtb) is
    /// compiled from one of them.
    pub device_dts: Vec<String>,
    /// Extra kernel command-line arguments (from the device), space-separated and
    /// trimmed. Empty when the board declares none. Resolution guarantees the value
    /// is a single line of plain arguments, safe to embed in the sourced
    /// `/etc/boot2deb/board.conf` (no quote/escape/expansion characters), and free
    /// of `root=`. A loader's hooks read it from `board.conf` as `KERNEL_CMDLINE`. The
    /// depthcharge path has already folded it into [`ResolvedDepthchargeBoot::cmdline`].
    pub kernel_cmdline: String,
    /// Device-tree subdirectory (from the SoC).
    pub dt_dir: String,
    /// `ARCH=` for kbuild (from the arch).
    pub kernel_arch: String,
    /// `CROSS_COMPILE` prefix, from the arch. Used only when cross-building.
    pub cross_compile: String,
    /// `KBUILD_IMAGE` path (from the arch).
    pub kbuild_image: String,
    /// What this build point does **not** do, in sentences. It is the SoC's, the device
    /// lineage's, each selected feature's, and the recipe's [`Support::caveats`]
    /// concatenated in that order and de-duplicated by text, first-appearance order.
    /// Each entry contains the [`CaveatScope`] of the layer that stated it, which is
    /// what the `(soc)`/`(board)`/`(feature)`/`(recipe)` prefix renders from.
    ///
    /// Silicon, then board, then capability, then build point, because that is the order
    /// of increasing specificity. A reader meets the limitation that constrains the most
    /// before the one that constrains the least.
    ///
    /// A feature's limits sit between the two. They are narrower than the silicon's, since
    /// they hold only where the feature is selected. They are wider than a recipe's, since
    /// they hold in every recipe that selects it.
    ///
    /// De-duplicated so a device restating a caveat it inherits does not print it twice,
    /// keeping the *first* — and so the widest — scope. The concatenation is the whole
    /// rule, since a caveat states a limitation and no layer can lift one another layer
    /// declared.
    ///
    /// Empty for a build point whose layers declare none. That is not a claim of no
    /// limitations — nothing mechanical establishes that — only that none is stated.
    pub caveats: Vec<Caveat>,
    /// Everything a build that produces an **image** resolves, or `None` for a
    /// [`Deliverable::Uboot`] build, whose sole deliverable is the bootloader.
    ///
    /// The deliverable axis lives in the type rather than in a dozen optional-or-neutral
    /// fields. "This build has no rootfs" is therefore a shape the compiler enforces,
    /// instead of an invariant restated at each reader. A caller on the image path takes
    /// the
    /// [`ResolvedImage`] by pattern and reads its fields directly. One that might see
    /// either kind asks [`produces_image`](Self::produces_image).
    pub image: Option<ResolvedImage>,
}

/// Everything a build that produces an image resolves. That is the kernel, the suite and
/// its rootfs, the localization and account policy, and the out-of-tree modules. It is
/// also the media-accel sources and the checks the finished image must pass.
///
/// The half of a build point that a [`Deliverable::Uboot`] build does not have. It is
/// split out of [`ResolvedBuild`] because the absence is total. A bootloader has no rootfs
/// to hold an account and no `/etc/shadow` to splice a password into. It has no kernel to
/// build a module against, and no image for a check to run on.
///
/// A struct of neutral placeholders would state that absence in comments where a type
/// states it outright. Everything here is unconditionally present, since resolution
/// produces this value only for a build that has all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedImage {
    /// The resolved kernel axis: a kernel compiled from a pinned source tree, or a
    /// distro-package one installed from the mirror. Unconditional, because a build
    /// that resolves no kernel resolves no image either.
    pub kernel: ResolvedKernel,
    /// The suite this image is built from: the archive its rootfs is bootstrapped
    /// against and its packages are solved in. Its distribution is
    /// [`ResolvedBuild::distro`].
    ///
    /// Distinct from [`ResolvedBuild::packaging_suite`], which every deliverable has.
    /// This one is the suite the *image* is. On an image build the two are equal by
    /// construction, so an image and the `.deb`s inside it are archived by the same
    /// `dpkg`.
    pub suite: String,
    /// Composable rootfs features, in the order they apply. The ones the SoC and device
    /// layers give every image for the board come first, then the ones the build selects.
    /// Empty means a plain base image. Validated at resolution: each is known, compatible with the
    /// resolved SoC, and non-conflicting.
    pub features: Vec<String>,
    /// This build ships no nonfree firmware, because its kernel is GNU Linux-libre and
    /// could not load any. The resolved form of [`CompiledKernelDef::libre`], and `false`
    /// for every distro-package kernel.
    ///
    /// Three things read it, and each is a subtraction rather than an addition. The
    /// hardware layers' `nonfree_firmware_packages` are left out of
    /// [`rootfs_packages`](Self::rootfs_packages). Their `overlay-nonfree/` trees are not
    /// laid into the rootfs, and the image's [`components`](Self::components) narrow
    /// to the distro layer's free subset.
    pub libre: bool,
    /// The archive components this image resolves against and its apt sources offer:
    /// the distro layer's full set, or its free subset on a [`libre`](Self::libre)
    /// build.
    ///
    /// One answer for two questions that must not diverge. A package `apt` could not
    /// have installed at build time is then also one the board will not offer later.
    /// Never empty. Resolution refuses a libre build on a distribution with no free
    /// subset.
    pub components: Vec<String>,
    /// The login the image's account is created under, from the distro layer's
    /// [`default_user`](crate::distro::DistroLayer::default_user).
    pub user: String,
    /// The program that builds this image's initramfs. The distro layer's default
    /// unless the recipe picked the other one. Its package is in
    /// [`rootfs_packages`](Self::rootfs_packages), placed there by resolution and listed
    /// by no layer.
    pub initramfs_generator: crate::distro::InitramfsGenerator,
    /// The NTP client this image runs, from the distro layer's
    /// [`time_client`](crate::distro::DistroLayer::time_client). It decides where
    /// [`ntp_servers`](Self::ntp_servers) is written and which unit bounds the wait for
    /// the first synchronization. Its package is in
    /// [`rootfs_packages`](Self::rootfs_packages), placed there by resolution and listed
    /// by no layer.
    pub time_client: crate::distro::TimeClient,
    /// What finds the kernel on this image and starts it, or `None` under a boot
    /// method whose firmware loads the kernel itself (`depthcharge`). Resolution
    /// guarantees the loader is one the boot method lists. Under
    /// [`Efi`](ResolvedLoader::Efi) the architecture's GRUB package is in
    /// [`rootfs_packages`](Self::rootfs_packages), placed there by resolution and listed
    /// by no layer.
    pub loader: Option<ResolvedLoader>,
    /// Image size.
    pub image_size: ImageSize,
    /// Image hostname.
    pub hostname: String,
    /// Second disks this image mounts for data, in recipe order. Empty on a build
    /// that stores everything on the boot medium. Validated at resolution
    /// ([`crate::datavolume::validate_all`]) and paired with the `data-volume`
    /// feature, which includes the first-boot hook.
    ///
    /// This is an image property, not a source pin. It changes bytes in the rootfs, an
    /// fstab entry and a generated config, and nothing about what is compiled. That is why
    /// it lives here and not in the lock.
    pub data_volumes: Vec<crate::datavolume::DataVolume>,
    /// The merged rootfs package set, in this order:
    ///
    /// - Base, the distro, the initramfs generator and the time client
    /// - The SoC, the boot method, the loader and the device
    /// - A distro-package kernel
    /// - Each feature, then each app
    ///
    /// De-duplicated with order preserved, then with every name in
    /// [`rootfs_exclude`](Self::rootfs_exclude) removed (exclude wins). Installed into the
    /// rootfs from the local apt repo plus the suite mirror, which resolves each package's
    /// dependencies.
    pub rootfs_packages: Vec<String>,
    /// The union of every layer's and feature's `exclude`, de-duplicated,
    /// passed as the rootfs bootstrap's `--exclude` set. Reconciled against the
    /// include set: no name appears in both [`rootfs_packages`](Self::rootfs_packages)
    /// and here.
    pub rootfs_exclude: Vec<String>,
    /// System locale — the image's `LANG`, written to `/etc/locale.conf`. Resolution
    /// guarantees it also appears in [`locales_generate`](Self::locales_generate), so
    /// the `LANG` an image boots with can never name a locale that image does not have.
    pub locale: String,
    /// Every locale generated into the image, in `/etc/locale.gen` order: the system
    /// [`locale`](Self::locale) first, then the configured extras, de-duplicated.
    ///
    /// The build compiles these with `locale-gen`, which is what makes a *pre-built* image
    /// reconfigurable offline. Switching to one of them needs no network, because the data
    /// is already on the disk.
    pub locales_generate: Vec<String>,
    /// System timezone (a `tzdata` zone name), materialized as the `/etc/localtime`
    /// symlink.
    pub timezone: String,
    /// NTP servers the image prefers, in config order. Empty — the common case — writes
    /// no configuration and leaves the distribution's own servers as the only source.
    /// The [`time_client`](Self::time_client) decides the file:
    ///
    ///  - `systemd-timesyncd`: the `NTP=` line of a `/etc/systemd/timesyncd.conf.d`
    ///    drop-in, which leaves Debian's compiled-in `FallbackNTP` pool in place.
    ///  - `chrony`: one `server` line each in `/etc/chrony/sources.d`, beside Ubuntu's
    ///    NTS pools.
    ///
    /// Resolution guarantees each entry is a bare host, meaning a hostname or IP address
    /// with no scheme, port, or whitespace. Both clients split their configuration on
    /// whitespace.
    ///
    /// This never replaces the distribution's servers, so a configured server is a
    /// *preference* and not a commitment. What it does not do is make the clock correct
    /// before userspace needs it.
    ///
    /// Every image bounds that wait instead, holding `time-sync.target` until the clock is
    /// trustworthy but releasing it after 45 seconds. A board with no reachable time
    /// source still finishes booting.
    pub ntp_servers: Vec<String>,
    /// Console keyboard layout, or `None` on a board with no keyboard — in which case
    /// the build writes no `/etc/default/keyboard` and Debian's own default stands.
    pub keymap: Option<Keymap>,
    /// What `sudo` asks of the default account, materialized as its
    /// `/etc/sudoers.d/<user>` drop-in.
    pub sudo: SudoPolicy,
    /// The first-boot password the image node splices into the default account. That is
    /// a password it generates per assembled image or the operator's supplied hash, and
    /// whether it ships expired. Resolution guarantees the source is complete
    /// ([`FirstBootPassword`]). A generated source's inherited hash is dropped here, so
    /// nothing downstream can write it anywhere.
    pub first_boot_password: FirstBootPassword,
    /// SSH public keys written to the default account's `~/.ssh/authorized_keys`, in
    /// the order the config lists them. Empty when no config root authorizes anyone.
    /// Resolution guarantees each entry is a single well-formed `authorized_keys` line
    /// containing a public key ([`crate::authkeys::check_authorized_key`]).
    pub ssh_authorized_keys: Vec<String>,
    /// Supplementary groups the default account is added to, in the order the config
    /// lists them and with duplicates removed. Resolution guarantees each is a name
    /// `usermod` accepts, and that the set is non-empty of nothing. An empty list is legal
    /// and means the account gets its login group only.
    pub groups: Vec<String>,
    /// Kernel modules the initramfs must contain: the SoC layer's
    /// [`initramfs`](SocLayer::initramfs) list, then the device lineage's, in authored
    /// order and de-duplicated by [`module_key`](crate::initramfs::module_key).
    ///
    /// Resolution guarantees each name passes
    /// [`check_module_name`](crate::initramfs::check_module_name). Empty on a board
    /// that lists none, where `initramfs-tools` selects modules on its own. The rootfs
    /// stage then writes no drop-in and makes no landing check. Non-empty, the
    /// build fails unless every name is in the built initrd or built into the kernel,
    /// judged by [`coverage`](crate::initramfs::coverage).
    pub initramfs_modules: Vec<String>,
    /// Out-of-tree kernel-module sets, in the order the device lists them: each
    /// `kmods/<name>.toml` loaded and validated, built against this build's kernel tree
    /// and staged into `/lib/modules/<kver>/updates/`. Empty for a board that has
    /// none. Resolution guarantees each name is unique and dpkg-safe, each
    /// `subdir`/`patch_dir` is contained, and each patch/module entry is a bare name. It
    /// also guarantees the kernel is compiled rather than a distro package, since the
    /// modules need a tree to build against.
    pub device_kmods: Vec<ResolvedKmod>,
    /// Media-accel userspace source trees (from the SoC layer), in the order that layer
    /// declares them. Non-empty iff this build compiles the HW transcode stack — i.e. a
    /// selected feature declares
    /// [`requires_media_accel`](crate::feature::Feature::requires_media_accel).
    /// Resolution guarantees the SoC provides the trees in that case. Empty for a base
    /// build, and the userspace/ffmpeg compile + plan nodes are then skipped.
    ///
    /// This is the SoC's whole set, including the trees marked
    /// [`optional`](UserspaceTree::optional). Which of those a *build* compiles is a
    /// build-time choice (`--userspace <name>`), not a resolution one. The lock therefore
    /// pins every tree the part has, and a build narrows the set as it runs. The narrowing
    /// lives with the command that has the flag.
    pub userspace: Vec<UserspaceTree>,
    /// ffmpeg source pair (from the SoC layer). `Some`/`None` in lockstep with
    /// [`userspace`](Self::userspace) — the media-accel stack is built as a unit.
    pub ffmpeg: Option<FfmpegSources>,
    /// This build's FFmpeg is configured `--enable-nonfree`, admitting the encoders whose
    /// licenses cannot be combined with the GPL for redistribution. The resolved form of
    /// [`Feature::ffmpeg_nonfree`](crate::feature::Feature::ffmpeg_nonfree), and `false`
    /// unless a selected feature asks for it.
    ///
    /// It is the license *flavor* of the FFmpeg this build produces. It decides two things
    /// together: the `./configure` flags, and the build root's package set. A free build
    /// therefore contains neither the nonfree encoder nor its headers.
    ///
    /// `false` means the produced `ffmpeg-rk` `.deb`, and any image holding it, can be
    /// redistributed. `true` means it cannot.
    ///
    /// Meaningful only where the build has an FFmpeg to flavor. The feature that sets it
    /// requires the `ffmpeg` capability. A selection including it without a provider fails
    /// at resolution, rather than resolving to a flag nothing reads.
    pub ffmpeg_nonfree: bool,
    /// Third-party apt repositories the selected features contribute,
    /// unioned across features and de-duplicated by `name`. The rootfs bootstrap
    /// activates these before the package solve so an out-of-mirror app (e.g.
    /// Jellyfin) resolves. Empty when no feature adds one.
    pub apt_sources: Vec<AptSource>,
    /// Pre-built `.deb`s the layers and features pull from outside the Debian
    /// mirror, unioned and de-duplicated by sha256 (the content
    /// identity), first-appearance order. `update` fetches + content-pins these into
    /// the lock. `build` materializes them into the local apt repo before the
    /// solve. Empty when no layer or feature adds one.
    pub extra_debs: Vec<ExtraDeb>,
    /// Libraries the ffmpeg build links that Debian does not include, unioned across
    /// the selected features and de-duplicated by `flag`. Their bytes are the
    /// [`extra_debs`](Self::extra_debs) targeting [`ExtraDebTarget::Ffmpeg`]. This is
    /// what tells the stage which packages to layer and which flags to pass.
    ///
    /// Resolved rather than pinned. Like [`ffmpeg_nonfree`](Self::ffmpeg_nonfree) it is an
    /// axis of the build point that the selected features decide, not a source the lock has
    /// to pin. The pins are the debs' own hashes. Empty when no feature adds one.
    pub ffmpeg_libs: Vec<FfmpegLib>,
    /// Applications the selected features compile from source, unioned across them
    /// and de-duplicated by name in selection order. Each one's
    /// [`deb`](App::deb) is also in [`rootfs_packages`](Self::rootfs_packages).
    ///
    /// Resolved rather than pinned here, like [`ffmpeg_libs`](Self::ffmpeg_libs) —
    /// which features were selected is what decides it. The *commits* are pinned, in
    /// the lock's `[[apps]]`. Empty when no selected feature declares one, and the
    /// app compile and plan nodes are then skipped entirely.
    pub apps: Vec<App>,
    /// The layers' selftest expectations, one group per declaring layer in merge
    /// order — SoC, boot method, device, kernel, features (selection order), then
    /// each kmod. The rootfs stage writes each group as its own
    /// `/etc/boot2deb/selftest.d/<scope>-<name>.checks` file, so a failing check
    /// on the device shows the layer whose contract it is. Groups whose layer
    /// declares nothing are omitted. Empty means no layer expects anything —
    /// which, like an empty [`caveats`](ResolvedBuild::caveats), is a statement about the
    /// config, not the hardware.
    pub expectations: Vec<crate::expect::ExpectationGroup>,
    /// Enable the shipped `boot2deb-selftest.service` so the selftest runs once
    /// per boot ([`Recipe::selftest_on_boot`], and false for a direct device build,
    /// which has no recipe). The unit ships either way — this decides only the
    /// enable symlink the rootfs stage lays in.
    pub selftest_on_boot: bool,
}

/// The resolved loader of an image ([`ResolvedImage::loader`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "loader", rename_all = "kebab-case")]
pub enum ResolvedLoader {
    /// u-boot reads `/boot/extlinux/extlinux.conf` off the rootfs.
    Extlinux,
    /// GRUB on an EFI system partition, started by the firmware from the
    /// removable-media path.
    Efi(ResolvedEfi),
}

impl ResolvedLoader {
    /// Which loader this is.
    pub fn loader(&self) -> Loader {
        match self {
            ResolvedLoader::Extlinux => Loader::Extlinux,
            ResolvedLoader::Efi(_) => Loader::Efi,
        }
    }

    /// The EFI half, under the [`Efi`](Self::Efi) loader.
    pub fn efi(&self) -> Option<&ResolvedEfi> {
        match self {
            ResolvedLoader::Extlinux => None,
            ResolvedLoader::Efi(efi) => Some(efi),
        }
    }
}

/// The resolved [`Efi`](Loader::Efi) loader: the partition the image lays down and
/// what the architecture decides in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedEfi {
    /// Size of the EFI system partition, from the loader layer's
    /// [`esp_size`](EfiLayer::esp_size). Resolution guarantees it parses and is a whole
    /// number of MiB.
    pub esp_size: Size,
    /// The architecture's UEFI and GRUB names.
    pub arch: EfiArch,
    /// The DTB's path under the partition's `dtb/` directory: the name the board's
    /// u-boot loads by. That is the device's
    /// [`uboot_fdtfile`](DeviceLayer::uboot_fdtfile) where it sets one, and its
    /// [`kernel_dtb`](DeviceLayer::kernel_dtb) otherwise. Resolution guarantees a
    /// relative path of plain path characters ending in `.dtb`.
    pub dtb: String,
}

/// Where the EFI system partition is mounted on the running board, and so where
/// `grub-install` and the kernel hook that copies the DTB find it. Debian's own
/// installer and `grub-install` use the same path.
pub const ESP_MOUNT_POINT: &str = "/boot/efi";

/// Where the `rpi-firmware` boot volume is mounted on the running board. The kernel hook
/// writes the kernel, initramfs, DTB, `config.txt` and `cmdline.txt` the GPU firmware
/// reads there. Debian's own Raspberry Pi images use the same path.
pub const FIRMWARE_MOUNT_POINT: &str = "/boot/firmware";

/// The FAT volume a board's firmware reads at power-on. The image lays it at the boot
/// method's partition offset, ahead of the rootfs, and formats it from the tree's
/// subtree under its [mount point](Self::mount_point).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootVolume {
    /// The EFI system partition, under the `efi` loader. u-boot's UEFI boot starts the
    /// loader at its removable-media path.
    Esp,
    /// The `rpi-firmware` boot volume. The boot ROM loads the GPU firmware from it, and
    /// the firmware loads the kernel, initramfs and DTB `config.txt` lists.
    Firmware,
}

impl BootVolume {
    /// Where the volume is mounted on the running board: [`ESP_MOUNT_POINT`] or
    /// [`FIRMWARE_MOUNT_POINT`].
    pub fn mount_point(self) -> &'static str {
        match self {
            BootVolume::Esp => ESP_MOUNT_POINT,
            BootVolume::Firmware => FIRMWARE_MOUNT_POINT,
        }
    }

    /// How a message refers to the volume: `EFI system partition` or `boot volume`.
    pub fn describe(self) -> &'static str {
        match self {
            BootVolume::Esp => "EFI system partition",
            BootVolume::Firmware => "boot volume",
        }
    }
}

/// A build point and its image half, borrowed together — the argument every stage on
/// the image path takes.
///
/// The two are separate types because a [`Deliverable::Uboot`] build has only one of them
/// ([`ResolvedBuild::image`]). They are separate *values* because splitting them is what
/// removes the neutral placeholders.
///
/// But every image stage reads both, taking the boot method and the hardware from one and
/// the suite and the rootfs from the other. Passing them as a pair keeps that from
/// becoming two positional parameters at ten call sites. It also makes "this function runs
/// only on the image path" a thing the signature says.
///
/// Constructed by [`ResolvedBuild::as_image`], which is the single place the deliverable
/// is narrowed.
#[derive(Debug, Clone, Copy)]
pub struct ImageBuild<'a> {
    /// The half every deliverable has: hardware, boot method, packaging suite, caveats.
    pub build: &'a ResolvedBuild,
    /// The half only an image has: kernel, suite, rootfs, localization, account,
    /// out-of-tree modules, media-accel sources, expectations.
    pub image: &'a ResolvedImage,
}

impl<'a> ImageBuild<'a> {
    /// The image's boot volume and its authored size, or `None` when the firmware boots
    /// from neither (a raw gap with the `extlinux` loader, or a depthcharge kernel slot).
    ///
    /// The `efi` loader and the `rpi-firmware` boot method are never both resolved, since
    /// only `rockchip-rkbin` lists loaders, so at most one volume applies. Resolution
    /// guarantees the size is a non-zero whole number of MiB.
    pub fn boot_volume(&self) -> Option<(BootVolume, u64)> {
        if let Some(rpi) = self.build.boot.rpi_firmware() {
            return Some((BootVolume::Firmware, rpi.boot_size.bytes()));
        }
        self.image
            .loader
            .as_ref()
            .and_then(|l| l.efi())
            .map(|efi| (BootVolume::Esp, efi.esp_size.bytes()))
    }
}

/// One stated limitation, and how widely it applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Caveat {
    /// The sentence, as authored.
    pub text: String,
    /// Which layer stated it — what tells a reader whether it is the chip, the board,
    /// or this particular build.
    pub scope: CaveatScope,
}

impl std::fmt::Display for Caveat {
    /// The sentence prefixed with where it comes from — `(SoC) …`, `(board) …`,
    /// `(recipe) …`.
    ///
    /// The prefix is the whole reason the scope is recorded: "the chip cannot" and
    /// "this board does not" are different replies to "would another board do it",
    /// and a bare list of sentences makes the reader guess which they are reading.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}) {}", self.scope.as_str(), self.text)
    }
}

impl CaveatScope {
    /// The scope as the word a rendering prints for it.
    pub fn as_str(self) -> &'static str {
        match self {
            CaveatScope::Soc => "SoC",
            CaveatScope::Device => "board",
            CaveatScope::Kernel => "kernel",
            CaveatScope::Feature => "feature",
            CaveatScope::Recipe => "recipe",
        }
    }
}

/// Which layer a [`Caveat`] came from.
///
/// Recorded because a flat list loses the one thing a reader most wants from it. A
/// limitation of the silicon applies to every board on it, and to every recipe for those
/// boards. One from a recipe applies to that recipe only.
///
/// It is also what lets a rendering group them, instead of repeating a board's
/// limitations under each of its recipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CaveatScope {
    /// From [`SocLayer::caveats`]: true of the part, so of every board on it.
    Soc,
    /// From [`DeviceLayer::caveats`], the resolved device's or an ancestor's: true of
    /// the board, so of every recipe that builds for it.
    Device,
    /// From [`KernelDef::caveats`]: true wherever that kernel is selected, on any board
    /// it supports.
    Kernel,
    /// From [`Feature::caveats`](crate::feature::Feature::caveats): true wherever that feature is selected, on any board
    /// and in any recipe. What a capability does *not* do belongs to the capability —
    /// a recipe that composes it inherits the limitation without restating it.
    Feature,
    /// From the recipe's [`Support::caveats`]: true of this build point alone.
    Recipe,
}

impl ResolvedBuild {
    /// The `rockchip-rkbin` boot configuration, or `None` under another boot method.
    /// `Some` is exactly the condition under which this build compiles u-boot, consumes
    /// rkbin blobs, and writes a raw-gap bootloader. The u-boot node, the blob pins, and
    /// the raw-gap image path all key on it.
    pub fn rkbin_boot(&self) -> Option<&ResolvedRkbinBoot> {
        match &self.boot {
            ResolvedBoot::RockchipRkbin(b) => Some(b.as_ref()),
            _ => None,
        }
    }

    /// The `depthcharge` boot configuration, or `None` under another boot method.
    pub fn depthcharge_boot(&self) -> Option<&ResolvedDepthchargeBoot> {
        match &self.boot {
            ResolvedBoot::Depthcharge(b) => Some(b),
            _ => None,
        }
    }

    /// Whether this build compiles a kernel from source. False for a distro-package
    /// kernel, whose `linux-image-*` comes from the Debian mirror like any other package.
    /// Also false for a u-boot-only build, which has no kernel at all.
    ///
    /// The kernel compile node, its patch series, and its config fragments are then all
    /// skipped, and the lock pins no kernel commit.
    pub fn compiles_kernel(&self) -> bool {
        matches!(
            self.image.as_ref().map(|i| &i.kernel),
            Some(ResolvedKernel::Compiled(_))
        )
    }

    /// Whether this build compiles the source `kind`. A flag that sets such a source has
    /// no meaning for a build that does not.
    ///
    /// An optional userspace tree counts, whether or not the build was asked for it. The
    /// inputs that nothing compiles never do: the patches, the prebuilt blobs, and what
    /// an application restores.
    pub fn compiles(&self, kind: &PinKind) -> bool {
        let image = self.image.as_ref();
        match kind {
            PinKind::Kernel => self.compiles_kernel(),
            PinKind::Uboot => self.rkbin_boot().is_some(),
            PinKind::Tfa => self.rkbin_boot().is_some_and(|b| b.bl31.tfa().is_some()),
            PinKind::FfmpegBase => image.is_some_and(|i| i.ffmpeg.is_some()),
            PinKind::Userspace(name) => {
                image.is_some_and(|i| i.userspace.iter().any(|t| t.name == *name))
            }
            PinKind::Kmod(name) => {
                image.is_some_and(|i| i.device_kmods.iter().any(|k| k.name == *name))
            }
            PinKind::App(name) => image.is_some_and(|i| i.apps.iter().any(|a| a.name == *name)),
            PinKind::Patches
            | PinKind::Rkbin
            | PinKind::GpuFirmware
            | PinKind::FfmpegRockchip
            | PinKind::AppPackaging(_)
            | PinKind::AppSdk(_)
            | PinKind::AppNuget(_) => false,
        }
    }

    /// Whether this build compiles **anything** from source. That is a kernel, a
    /// bootloader, the media-accel userspace stack, or an application a feature declares.
    /// The out-of-tree modules ride with the kernel. A
    /// module is built by the compiler that produced the `Module.symvers` it links
    /// against, so a build with no kernel compile builds none either.
    ///
    /// The question a *host* cares about, and the only one it still cares about. A build
    /// that compiles clones its pinned trees with the host's `git` and layers each
    /// stage's build-dependencies over a provisioned root through an unprivileged
    /// overlay. A build that compiles nothing needs neither, meaning Debian's kernel, the
    /// board's own firmware, and no accel stack. It installs every byte it ships from
    /// the mirror. The engine's host preflight is driven by exactly this predicate.
    pub fn compiles_from_source(&self) -> bool {
        self.compiles_kernel()
            || self.rkbin_boot().is_some()
            || self
                .image
                .as_ref()
                .is_some_and(|i| !i.userspace.is_empty() || !i.apps.is_empty())
    }

    /// Whether this build produces a full image (kernel + rootfs + `.img`), as
    /// opposed to a [`Deliverable::Uboot`] build that emits only the bootloader.
    /// `true` is exactly when [`image`](Self::image) is present: the rootfs, image, and
    /// sandbox nodes all key on it.
    pub fn produces_image(&self) -> bool {
        self.image.is_some()
    }

    /// This build as an [`ImageBuild`], or `None` for a [`Deliverable::Uboot`] one.
    ///
    /// The single narrowing point: a caller that has one of these has been shown to hold
    /// both halves, so nothing downstream re-asks the question.
    pub fn as_image(&self) -> Option<ImageBuild<'_>> {
        self.image
            .as_ref()
            .map(|image| ImageBuild { build: self, image })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source flag is refused where the build has no such source.
    #[test]
    fn a_build_compiles_the_sources_its_board_and_kernel_have() {
        let root = crate::testsupport::repo_root();
        let of =
            |recipe: &str| crate::resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
        let tree = |name: &str| PinKind::Userspace(name.into());
        let full = of("turing-rk1/media-accel-forky");
        for kind in [
            PinKind::Kernel,
            PinKind::Uboot,
            PinKind::FfmpegBase,
            tree("mpp"),
        ] {
            assert!(full.compiles(&kind), "{kind}");
        }
        for kind in [PinKind::Tfa, PinKind::Patches, tree("no-such-tree")] {
            assert!(!full.compiles(&kind), "{kind}");
        }
        assert!(of("h96-max-m9/forky").compiles(&PinKind::Tfa));
        let loader = of("turing-rk1/util");
        assert!(loader.compiles(&PinKind::Uboot));
        assert!(!loader.compiles(&PinKind::Kernel));
    }

    #[test]
    fn a_ddr_init_reads_and_writes_as_its_axis_name() {
        #[derive(Serialize, Deserialize)]
        struct Holder {
            ddr_init: DdrInit,
        }
        for init in DdrInit::all() {
            let text = format!("ddr_init = \"{init}\"\n");
            let holder: Holder = toml::from_str(&text).unwrap();
            assert_eq!(holder.ddr_init, *init);
            assert_eq!(toml::to_string(&holder).unwrap(), text);
        }
        assert_eq!(DdrInit::default(), DdrInit::Rkbin);
    }

    #[test]
    fn debian_arch_maps_armv7_to_armhf() {
        // Debian's 32-bit Arm architecture is `armhf`, not the ISA spelling.
        assert_eq!(Arch::Armv7.as_str(), "armv7");
        assert_eq!(Arch::Armv7.debian_arch(), "armhf");
        // The others match their ISA name.
        assert_eq!(Arch::Arm64.debian_arch(), "arm64");
        assert_eq!(Arch::Riscv64.debian_arch(), "riscv64");
    }

    #[test]
    fn a_32_bit_arm_kernel_installs_its_dtbs_flat() {
        let dtb = "broadcom/bcm2835-rpi-zero-w.dtb";
        assert_eq!(Arch::Armv6.installed_dtb(dtb), "bcm2835-rpi-zero-w.dtb");
        assert_eq!(
            Arch::Armv7.installed_dtb("rockchip/rk3288-veyron-speedy.dtb"),
            "rk3288-veyron-speedy.dtb"
        );
        assert_eq!(
            Arch::Arm64.installed_dtb("rockchip/rk3588-turing-rk1.dtb"),
            "rockchip/rk3588-turing-rk1.dtb"
        );
        assert_eq!(Arch::Riscv64.installed_dtb("board.dtb"), "board.dtb");
    }

    #[test]
    fn kernel_source_string_is_named() {
        let s: KernelSource = toml::from_str("source = \"linux-stable\"")
            .map(|t: toml::Table| t["source"].clone().try_into().unwrap())
            .unwrap();
        assert_eq!(s, KernelSource::Named("linux-stable".into()));
    }

    #[test]
    fn kernel_source_table_is_git() {
        let toml = "git = \"https://example/linux.git\"\nref = \"v7.1.1\"\n";
        let s: KernelSource = toml::from_str(toml).unwrap();
        assert_eq!(
            s,
            KernelSource::Git {
                git: "https://example/linux.git".into(),
                git_ref: "v7.1.1".into(),
            }
        );
    }

    #[test]
    fn kernel_source_table_rejects_unknown_field() {
        // `branch` is not a valid key — a manual deny_unknown_fields catches it
        // rather than silently dropping it as `#[serde(untagged)]` would.
        let toml = "git = \"https://example/linux.git\"\nref = \"v7.1.1\"\nbranch = \"main\"\n";
        assert!(toml::from_str::<KernelSource>(toml).is_err());
    }

    #[test]
    fn extra_deb_validate_checks_locator_and_hash() {
        let hex64 = "a".repeat(64);
        // Exactly one locator + a 64-char lowercase-hex hash validates.
        let with_url = ExtraDeb {
            url: Some("https://x/a.deb".into()),
            path: None,
            sha256: hex64.clone(),
            targets: vec![ExtraDebTarget::Image],
        };
        assert!(with_url.validate().is_ok());
        assert_eq!(
            with_url.locator().unwrap(),
            ExtraDebLocator::Url("https://x/a.deb")
        );
        let with_path = ExtraDeb {
            url: None,
            path: Some("vendor/a.deb".into()),
            sha256: hex64.clone(),
            targets: vec![ExtraDebTarget::Image],
        };
        assert_eq!(
            with_path.locator().unwrap(),
            ExtraDebLocator::Path("vendor/a.deb")
        );

        // Neither locator and both locators are refused.
        let neither = ExtraDeb {
            url: None,
            path: None,
            sha256: hex64.clone(),
            targets: vec![ExtraDebTarget::Image],
        };
        let why = |deb: &ExtraDeb| deb.validate().unwrap_err().to_string();
        assert!(why(&neither).contains("exactly one of `url` or `path`"));
        let both = ExtraDeb {
            url: Some("u".into()),
            path: Some("p".into()),
            sha256: hex64.clone(),
            targets: vec![ExtraDebTarget::Image],
        };
        assert!(why(&both).contains("exactly one of `url` or `path`"));

        // A malformed hash (wrong length, uppercase, non-hex) is refused —
        // uppercase would spuriously mismatch the lowercase content hash.
        for bad in ["", "abc", &"A".repeat(64), &"g".repeat(64)] {
            let d = ExtraDeb {
                url: None,
                path: Some("p".into()),
                sha256: bad.to_string(),
                targets: vec![ExtraDebTarget::Image],
            };
            assert!(
                why(&d).contains("not 64 lowercase hex characters"),
                "expected a bad-hash error for {bad:?}"
            );
        }

        // Unknown key rejected (deny_unknown_fields).
        assert!(toml::from_str::<ExtraDeb>("sha256 = \"x\"\nbogus = 1\n").is_err());
    }

    #[test]
    fn extra_deb_path_must_stay_within_config_root() {
        let hex64 = "a".repeat(64);
        let unsafe_deb = |p: &str| ExtraDeb {
            url: None,
            path: Some(p.into()),
            sha256: hex64.clone(),
            targets: vec![ExtraDebTarget::Image],
        };
        // Absolute paths and `..` traversal escape the config root and are rejected
        // before any read — an out-of-root file is not a valid deb source.
        for bad in ["/etc/passwd", "../../etc/passwd", "vendor/../../x.deb"] {
            assert!(
                (unsafe_deb(bad).validate().unwrap_err().to_string())
                    .contains("expected a path within the config root"),
                "expected an unsafe-path error for {bad:?}"
            );
        }
        // A plain nested relative path is contained and validates.
        assert!(unsafe_deb("vendor/sub/a.deb").validate().is_ok());
    }

    #[test]
    fn a_support_claim_parses_and_rejects_impossible_dates() {
        let claim: Support = toml::from_str(
            "status = \"validated\"\ndate = \"2026-07-14\"\ncommit = \"7d1c6f5ec599\"\n",
        )
        .unwrap();
        assert_eq!(claim.status, SupportStatus::Validated);
        assert_eq!(claim.date, "2026-07-14");
        assert_eq!(claim.commit.as_deref(), Some("7d1c6f5ec599"));

        // A validated claim without its commit is evidence nothing can check, a commit
        // on any other claim is evidence of nothing, and a commit is a commit.
        for (bad, why) in [
            (
                "status = \"validated\"\ndate = \"2026-07-14\"\n",
                "names the commit",
            ),
            (
                "status = \"expected\"\ndate = \"2026-07-14\"\ncommit = \"7d1c6f5ec599\"\n",
                "only a validated claim",
            ),
            (
                "status = \"validated\"\ndate = \"2026-07-14\"\ncommit = \"7d1c6f5\"\n",
                "12 to 40",
            ),
            (
                "status = \"validated\"\ndate = \"2026-07-14\"\ncommit = \"7D1C6F5EC599\"\n",
                "lowercase hex",
            ),
        ] {
            let err = toml::from_str::<Support>(bad).unwrap_err().to_string();
            assert!(err.contains(why), "{bad:?}: {err}");
        }

        // A recipe may omit the claim entirely (`None` = no claim made), but an
        // unknown status is a typo, not a fourth state.
        let none: Recipe = toml::from_str("device = \"turing-rk1\"\n").unwrap();
        assert!(none.support.is_none());
        assert!(
            toml::from_str::<Support>("status = \"probably-fine\"\ndate = \"2026-07-14\"\n")
                .is_err()
        );

        // Shape failures.
        for bad in [
            "2026-7-14",
            "26-07-14",
            "2026/07/14",
            "2026-07-14T00:00:00Z",
            "",
            "x",
        ] {
            assert!(
                check_iso_date(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        // Calendar failures: a date that parses but cannot exist.
        for bad in [
            "2026-13-01",
            "2026-00-10",
            "2026-04-31",
            "2026-02-30",
            "2026-01-00",
        ] {
            assert!(
                check_iso_date(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        // February follows the proleptic-Gregorian leap rule: 2024 and 2000 are
        // leap years, 2026 and 1900 are not.
        assert!(check_iso_date("2024-02-29").is_ok());
        assert!(check_iso_date("2000-02-29").is_ok());
        assert!(check_iso_date("2026-02-29").is_err());
        assert!(check_iso_date("1900-02-29").is_err());
    }

    /// A caveat is published — into the support matrix and after every build of the
    /// recipe — so the two ways it can be malformed have to fail at load, where the
    /// file that contains it is still known.
    #[test]
    fn a_caveat_must_be_a_non_empty_sentence_without_ragged_edges() {
        let claim: Support = toml::from_str(
            "status = \"expected\"\ndate = \"2026-08-04\"\n\
             caveats = [\"HDMI tops out at 4K30.\", \"The radio needs a blob.\"]\n",
        )
        .unwrap();
        assert_eq!(claim.caveats.len(), 2);

        // A claim without the key at all is the ordinary case, and states nothing.
        let bare: Support = toml::from_str(
            "status = \"validated\"\ndate = \"2026-07-14\"\ncommit = \"7d1c6f5ec599\"\n",
        )
        .unwrap();
        assert!(bare.caveats.is_empty());

        for bad in ["\"\"", "\" leading\"", "\"trailing \"", "\"\\n\""] {
            let text = format!("status = \"expected\"\ndate = \"2026-08-04\"\ncaveats = [{bad}]\n");
            assert!(
                toml::from_str::<Support>(&text).is_err(),
                "expected {bad} to be rejected"
            );
        }
    }

    /// The scope is what tells a reader whether another board would do better, so it
    /// travels with the sentence rather than being inferred from where it is printed.
    #[test]
    fn a_caveat_renders_with_the_layer_that_stated_it() {
        let caveat = |scope| Caveat {
            text: "HDMI tops out at 4K30.".to_string(),
            scope,
        };
        assert_eq!(
            caveat(CaveatScope::Soc).to_string(),
            "(SoC) HDMI tops out at 4K30."
        );
        assert_eq!(
            caveat(CaveatScope::Device).to_string(),
            "(board) HDMI tops out at 4K30."
        );
        assert_eq!(
            caveat(CaveatScope::Recipe).to_string(),
            "(recipe) HDMI tops out at 4K30."
        );
    }

    #[test]
    fn the_initramfs_compressor_follows_the_slot_that_has_to_hold_it() {
        // The two sizes that exist on real hardware: the stock Veyron firmware buffer
        // and the libreboot one.
        assert_eq!(
            InitramfsCompress::for_kpart_size(16 * 1024 * 1024),
            InitramfsCompress::Xz
        );
        assert_eq!(
            InitramfsCompress::for_kpart_size(32 * 1024 * 1024),
            InitramfsCompress::Zstd
        );
        // The threshold is inclusive, and a byte under it is the constrained case —
        // the direction that matters, since guessing "roomy" on a board that is not
        // produces a payload the firmware refuses.
        assert_eq!(
            InitramfsCompress::for_kpart_size(32 * 1024 * 1024 - 1),
            InitramfsCompress::Xz
        );
        assert_eq!(InitramfsCompress::Xz.as_str(), "xz");
        assert_eq!(InitramfsCompress::Zstd.as_str(), "zstd");
    }

    /// A bare string and a table are both entries. TOML tells them apart by shape and
    /// the untagged enum follows, so a layer can mix the forms in one list.
    #[test]
    fn a_package_list_mixes_bare_names_and_conditional_entries() {
        #[derive(serde::Deserialize)]
        struct Layer {
            packages: Vec<PackageEntry>,
        }
        let layer: Layer = toml::from_str(
            r#"
            packages = [
                "network-manager",
                { name = "network-manager-tui", suites = ["forky", "sid"] },
                { name = "firmware-realtek", distros = ["debian"] },
            ]
            "#,
        )
        .expect("every form parses");
        assert_eq!(
            layer.packages,
            vec![
                PackageEntry::Plain("network-manager".into()),
                suites_entry("network-manager-tui", &["forky", "sid"]),
                distros_entry("firmware-realtek", &["debian"]),
            ]
        );
    }

    /// A misspelled key in a conditional table is refused at the parse rather than read
    /// as an entry with no condition.
    #[test]
    fn a_conditional_entry_refuses_an_unknown_key() {
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Layer {
            packages: Vec<PackageEntry>,
        }
        let parsed = toml::from_str::<Layer>(r#"packages = [{ name = "x", distro = ["debian"] }]"#);
        assert!(parsed.is_err(), "{parsed:?}");
    }

    fn suites_entry(name: &str, suites: &[&str]) -> PackageEntry {
        PackageEntry::Conditional(ConditionalPackage {
            name: name.into(),
            suites: Some(suites.iter().map(|s| s.to_string()).collect()),
            distros: None,
        })
    }

    fn distros_entry(name: &str, distros: &[&str]) -> PackageEntry {
        PackageEntry::Conditional(ConditionalPackage {
            name: name.into(),
            suites: None,
            distros: Some(distros.iter().map(|s| s.to_string()).collect()),
        })
    }

    /// The condition decides membership per build, which is the whole point: one layer
    /// file serves every suite.
    #[test]
    fn a_conditional_entry_applies_only_to_the_suites_it_names() {
        let entry = suites_entry("network-manager-tui", &["forky", "sid"]);
        assert!(entry.applies_to("debian", "forky"));
        assert!(entry.applies_to("debian", "sid"));
        assert!(!entry.applies_to("debian", "trixie"));
        // Verbatim: a suite is an archive's own name for itself, so a near-miss is a
        // different suite and not a match.
        assert!(!entry.applies_to("debian", "Forky"));
        assert!(!entry.applies_to("debian", "forky-backports"));
    }

    /// A distro condition is true for every release of that distribution and for none
    /// of another's.
    #[test]
    fn a_distro_entry_applies_to_every_suite_of_its_distro() {
        let entry = distros_entry("linux-firmware-misc", &["ubuntu"]);
        assert!(entry.applies_to("ubuntu", "resolute"));
        assert!(!entry.applies_to("debian", "forky"));
        assert_eq!(entry.distros(), Some(&["ubuntu".to_string()][..]));
        assert_eq!(entry.suites(), None);
    }

    /// An unconditional entry is the common case and is never filtered out.
    #[test]
    fn a_bare_name_applies_to_every_suite() {
        let entry = PackageEntry::from("network-manager");
        assert!(entry.applies_to("debian", "trixie"));
        assert!(entry.applies_to("ubuntu", "resolute"));
        assert_eq!(entry.suites(), None);
        assert_eq!(entry.distros(), None);
    }

    /// Config that can never take effect is a mistake, not a no-op, and so is a
    /// condition a reader would have to guess how to combine.
    #[test]
    fn a_malformed_condition_is_refused() {
        let both = PackageEntry::Conditional(ConditionalPackage {
            name: "nmtui".into(),
            suites: Some(vec!["forky".into()]),
            distros: Some(vec!["debian".into()]),
        });
        let neither = PackageEntry::Conditional(ConditionalPackage {
            name: "nmtui".into(),
            suites: None,
            distros: None,
        });
        for entry in [
            suites_entry("nmtui", &[]),
            distros_entry("nmtui", &[]),
            both,
            neither,
        ] {
            let err = entry
                .validate("soc 'rk3288'")
                .expect_err("a malformed condition is refused");
            assert!(matches!(err, ConfigError::PackageCondition { .. }));
            // The failure reports both the package and where to edit it.
            let message = err.to_string();
            assert!(message.contains("nmtui"), "{message}");
            assert!(message.contains("rk3288"), "{message}");
        }
    }

    /// A well-formed entry passes validation whichever form it takes.
    #[test]
    fn a_well_formed_entry_validates() {
        for entry in [
            PackageEntry::from("bash"),
            suites_entry("nmtui", &["forky"]),
            distros_entry("firmware-realtek", &["debian"]),
        ] {
            assert!(entry.validate("the base layer").is_ok(), "{entry:?}");
        }
    }
}
