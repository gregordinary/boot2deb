//! The record of the sandbox every build command ran in: its posture, its environment and
//! its mounts. The engine fills it from the sandbox library's own resolved inputs.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The posture, environment and mounts every sandboxed build command runs under, as the
/// sandbox library resolves them.
///
/// What a compiled package contains depends on the environment its build ran in and the
/// filesystem that build saw. It also depends on the identity it held, whether it could
/// reach a network, and which syscalls succeeded.
///
/// None of that is stated by a source pin, and none of it is stable across
/// sandbox-library releases. The base environment, the mount profile and the defaults
/// behind every posture are all outside that library's compatibility promise. The values
/// are therefore recorded rather than inferred from a version. Two images built from one
/// lock that differ can then be compared on the inputs that could explain it.
///
/// This is the profile every command *starts from*, meaning what the sandbox establishes
/// before a run adds anything of its own.
///
/// A run appends its own working and artifact directories as binds, and pivots into its
/// own root. That root is a plain provisioned tree for the rootfs customize. For a
/// package build it is an overlay of a sandbox base plus one stage's increment. The
/// customize additionally swaps in the subordinate identity map its ownership-preserving
/// tree needs.
///
/// All of those are per-run and host-specific paths, so none of them is part of the
/// record. What is recorded is the profile they start from.
///
/// Passed through [`BuildFacts`](super::BuildFacts) as one value because it is one fact.
/// The manifest splits it into [`sandbox`](super::ProvenanceManifest::sandbox),
/// [`sandbox_env`](super::ProvenanceManifest::sandbox_env) and
/// [`sandbox_mounts`](super::ProvenanceManifest::sandbox_mounts), because TOML requires
/// every array-of-tables after every table. It is therefore not a section of its own, and
/// has no `Serialize` of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProvenance {
    /// How the sandbox is rooted, who the command is, what it can reach, and what it is
    /// confined by. The manifest's `[sandbox]`.
    pub posture: SandboxPosture,
    /// The command's complete environment, keyed by variable name.
    pub env: BTreeMap<String, String>,
    /// Every mount the sandbox establishes, in the order it establishes them.
    pub mounts: Vec<SandboxMount>,
}

/// The sandbox profile's posture, for the manifest's `[sandbox]`: everything about a
/// sandboxed command that is neither its environment nor a mount.
///
/// Each field is a first-order build input in its own right:
///
/// - The rooting mode decides what filesystem the command sees.
/// - The identity decides whether it sees uid 0. That is what a Debian build's
///   `Rules-Requires-Root` handling turns on, and what a file's recorded ownership
///   follows from.
/// - The network is what a reproducibility claim is most often challenged on.
/// - The hostname is what `uname -n` returns, and a build that stamps its host into
///   what it produces stamps this.
/// - A limit a build adapts its parallelism to changes what it produces.
/// - A seccomp policy changes which syscalls succeed. A configure test that probes one
///   reads the refusal as an absent feature, and two builds differ with nothing else to
///   show for it.
///
/// # Kinds, not paths
///
/// [`root`](Self::root) and [`identity`](Self::identity) record *which kind* rather than
/// the values inside it. An overlay's lower stack is per-build paths, and a range map's
/// id extents are host subuid allocations. A record that contained them would be a
/// property of the machine rather than of the builder. That is the same reason the
/// mount list omits a run's own binds.
///
/// The engine's projection is checked against the sandbox library's whole resolved
/// record by a test that pins every key the library reports. A key the library adds
/// fails that test until the projection records it or states why it does not. It is
/// never silently omitted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPosture {
    /// How the command's root filesystem is composed: `host` (no root swap), `plain` (a
    /// rootfs pivoted into), or `overlay` (an overlay assembled and pivoted into).
    pub root: String,
    /// The identity the command has inside: `caller` (no user namespace), `single` (the
    /// calling user is root inside and nothing else is mapped), or `ranged` (a range
    /// map written by a delegate).
    pub identity: String,
    /// What the command can reach: `isolated` (a fresh namespace with loopback only),
    /// `host` (the host's own namespace), or `none` (a fresh namespace with no interface
    /// at all, not even loopback).
    pub network: String,
    /// The hostname the command sees. The profile declares it, so it is the same on
    /// every build host rather than the name of whichever machine ran the build.
    pub hostname: String,
    /// Whether the command runs in a PID namespace of its own. Without one it sees the
    /// host's processes in `/proc`, and its descendants can outlive it.
    pub pid_namespace: bool,
    /// Whether the command runs with the no-new-privileges flag set, under which a
    /// set-user-ID binary or a file capability grants nothing across `execve`. A build
    /// step that uses `sudo` or a capability-bearing helper behaves differently under
    /// it.
    pub no_new_privileges: bool,
    /// The identity the command switches to before it executes, as ids inside the
    /// sandbox. Absent where it runs as uid 0 of the sandbox's user namespace, which is
    /// what `dpkg-buildpackage` requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<SandboxRunAs>,
    /// Where the command's three standard streams are wired. This is the profile's plan, which
    /// a capturing launch supersedes on the output pair.
    ///
    /// Recorded because a build's output depends on it. `isatty` steers debconf's
    /// frontend, a compiler's color diagnostics, and every progress display. Two
    /// builds under two stream postures can therefore differ with nothing else to show
    /// for it.
    #[serde(default)]
    pub streams: SandboxStreams,
    /// Whether the sandbox library's hardening layer is compiled in. It is
    /// `unavailable` when it is not, and `applied` when it is. Under `applied` the
    /// fields below are the controls in force. All of them being empty is a build that
    /// *could* have hardened and did not.
    ///
    /// Recorded even when unavailable. An absent key cannot be
    /// told from one written before the key existed. A record that simply omitted it
    /// would stop being readable without knowing which builder wrote it.
    pub hardening: String,
    /// The installed seccomp filter's length in BPF instructions, which is what
    /// distinguishes one policy from another at a glance. Absent where no filter is
    /// installed, including whenever [`hardening`](Self::hardening) is `unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp_instructions: Option<usize>,
    /// The capability bits retained across the drop, `0x`-prefixed 16-digit hex
    /// like [`SandboxMount::flags`]. Absent where the namespaced capability
    /// set is left untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_capabilities: Option<String>,
    /// The resource limits applied to the command process, in the order they are
    /// applied. Omitted when the profile applies none, which leaves the caller's own in
    /// force.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rlimits: Vec<SandboxRlimit>,
    /// The Landlock filesystem grants, in the order they were declared. Omitted when
    /// there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landlock_fs: Vec<SandboxLandlockFs>,
    /// The Landlock network grants, in the order they were declared. Omitted when there
    /// are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landlock_net: Vec<SandboxLandlockNet>,
    /// The `LANDLOCK_SCOPE_*` flags the ruleset requests, rendered as
    /// [`SandboxLandlockFs::access`] is. Absent whenever [`hardening`](Self::hardening)
    /// is not `applied`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landlock_scope: Option<String>,
    /// The Landlock ABI the build host's kernel offered. The grants and the scope above
    /// are requests, which the kernel narrows to this ABI. Two hosts recording the same
    /// requests can therefore have enforced different postures, and this is what tells
    /// them apart. Absent where the posture requests nothing of Landlock or the kernel
    /// offers none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landlock_abi: Option<i32>,
    /// The syscalls the sandbox's network filter refuses, in the order the filter
    /// checks them. The library installs the filter on every sandbox with a network
    /// namespace of its own ([`network`](Self::network) `isolated` or `none`). It keeps a
    /// vsock socket or an io_uring from reaching past the namespace.
    ///
    /// Recorded because a build's output can depend on it: a configure test that probes
    /// one of these calls reads the refusal as an absent feature. The list follows the
    /// library's version and the build host's architecture, so two hosts can record
    /// different lists for the same profile. Omitted where no filter is installed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_filter: Vec<SandboxSyscallRefusal>,
}

/// One syscall the sandbox's network filter refuses, for `[[sandbox.network_filter]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSyscallRefusal {
    /// The syscall, by its name in the kernel's syscall table. The refusal covers each
    /// entry point the host's kernel presents: 64-bit, x32 and 32-bit. The number
    /// differs between them, so the record gives the call's name.
    pub syscall: String,
    /// The low 32 bits of the call's first argument where the call is refused: the
    /// address family for `socket`, the call number for `socketcall`. Absent where the
    /// refusal does not depend on it. A refusal with none of the three arguments applies
    /// whatever they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_argument: Option<u32>,
    /// The low 32 bits of the call's second argument where the call is refused: the
    /// request for `ioctl`, the level for `setsockopt`. Absent where the refusal does not
    /// depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_argument: Option<u32>,
    /// The low 32 bits of the call's third argument where the call is refused: the
    /// protocol for `socket`, the option for `setsockopt`. Absent where the refusal does
    /// not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_argument: Option<u32>,
    /// The errno the command reads in place of the call's result, as the kernel numbers
    /// it.
    pub errno: u16,
}

/// The identity a sandboxed build command switches to, for `[sandbox.run_as]`.
///
/// Every id is one inside the sandbox's user namespace, which the profile chooses, so
/// unlike a range map's host extents it is recorded by value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRunAs {
    /// The user id the command runs as.
    pub uid: u32,
    /// The primary group id.
    pub gid: u32,
    /// The supplementary group ids, in the order they are set. Empty where none is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
}

/// Where a sandboxed build command's three standard streams are wired, for
/// `[sandbox.streams]`.
///
/// Each is a *kind* (`inherit`, `null`, or `fd`) for the reason [`SandboxPosture`]'s
/// root and identity are. A descriptor refers to a live resource of the build's, and no
/// record can preserve that.
///
/// What this states is the profile every launch shares. A launch that attaches a
/// conduit of its own supersedes it at that one call site. That is what a capturing
/// launch does to the output pair. `inherit` on [`stdout`](Self::stdout) is therefore a
/// true statement about the plan, rather than a claim that a compile wrote to a
/// terminal.
///
/// Standard input is the one that is not superseded, and the one that decides whether
/// the command keeps the caller's controlling terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxStreams {
    /// Standard input's disposition. `null` additionally puts the command in a session
    /// of its own, where `/dev/tty` fails rather than reaching the operator's terminal.
    pub stdin: String,
    /// Standard output's disposition in the profile, before a capturing launch attaches
    /// its own pipe.
    pub stdout: String,
    /// Standard error's disposition, on the same terms as [`stdout`](Self::stdout).
    pub stderr: String,
}

/// One resource limit a sandboxed build command runs under, for `[[sandbox.rlimits]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRlimit {
    /// The kernel resource the limit governs, as the sandbox library writes it
    /// (`open-files`, `processes`, `address-space`, …).
    pub resource: String,
    /// The soft limit, which the kernel enforces: a decimal count, or `unlimited`.
    pub soft: String,
    /// The hard limit: the maximum the command can raise its soft limit to. Same
    /// spelling as [`soft`](Self::soft).
    pub hard: String,
}

/// One Landlock filesystem grant, for `[[sandbox.landlock_fs]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLandlockFs {
    /// The granted path, as the command sees it after the root swap.
    pub path: String,
    /// The `LANDLOCK_ACCESS_FS_*` rights allowed beneath it, as the kernel writes them
    /// and unmasked, before the command stage narrows them to the running kernel's ABI.
    /// `0x`-prefixed 16-digit hex, since it is a bit set.
    pub access: String,
}

/// One Landlock network grant, for `[[sandbox.landlock_net]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLandlockNet {
    /// The TCP port the grant governs.
    pub port: u16,
    /// The `LANDLOCK_ACCESS_NET_*` rights allowed on the port, rendered as
    /// [`SandboxLandlockFs::access`] is.
    pub access: String,
}

/// One mount a sandboxed build command runs under, for the manifest's
/// `[[sandbox_mounts]]` list.
///
/// One flat shape covers every kind, so the list diffs a line at a time. A field the
/// kind does not have is absent rather than empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxMount {
    /// What the mount is. One of `tmpfs`, `procfs` or `devpts`, else `bind`, `symlink`
    /// or `raw`.
    pub kind: String,
    /// Where it is established, as an absolute path **inside** the sandbox. For a
    /// symlink this is the link itself, not what it points at.
    pub target: String,
    /// What is exposed at [`target`](Self::target): the host path a bind takes, or the
    /// path a symlink points at. Absent for a kind that has neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The filesystem type, where the mount states one. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fstype: Option<String>,
    /// The kernel's `MS_*` flag word, `0x`-prefixed 8-digit hex. Hex rather than a
    /// decimal integer because it is a bit set, and only hex diffs one bit at a time.
    /// Absent for a kind that passes no flags at all, and `0x00000000` where it passes
    /// an empty word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    /// The filesystem data string the kernel receives (`mode=1777`). Absent where the
    /// mount has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
    /// Whether a bind is remounted read-only. Absent for every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
}
