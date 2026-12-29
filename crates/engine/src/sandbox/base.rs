//! Base roots: provisioned Debian userlands that every run on this machine shares.
//!
//! A base root is a function of what it was asked for and of what the archive gave.
//! Nothing else in the build that asked is part of it. It is therefore stored once,
//! beside every other one, and used by each recipe that needs it. The layers over it
//! belong to one build and stay in that build's work directory. The `.deb`s that go into
//! a root are kept in a [`PackageCache`], which is shared in the same way.
//!
//! # Names
//!
//! A root's name has two parts:
//!
//! - The **key** is the request: the root's role, architecture, suite, archive, package
//!   set and recipe version ([`base_root_name`], [`packaging_root_name`]). It is known
//!   without a network, and it is what a build's cache keys contain.
//! - The **generation** is the result: a digest of the packages the archive resolved the
//!   request to. The archive moves, so one key has several generations over time.
//!
//! A published root never changes. A run that finds the archive has moved publishes
//! another generation beside the one that stands. A run that is compiling keeps the
//! generation it started with, and nothing waits for that compile to end.
//!
//! # The locking rule
//!
//! Each root has a `.use` lock file beside it ([`crate::lockfile`]).
//!
//! | Who | Has the lock | For how long |
//! | --- | --- | --- |
//! | A run with a command in the root, or a layer over it | Shared | From the first use to the end of the run |
//! | The run that publishes the root | Alone | While it is being bootstrapped |
//! | A run that removes the root | Alone | While it is being removed |
//!
//! Three properties follow, and the tests here hold each one:
//!
//! - **A root in use stays.** Removing it needs the lock alone, and a removal never waits
//!   for that: it leaves a root that is in use where it is ([`BaseRoot::claim`]).
//! - **A root is bootstrapped once.** Two runs that need the same missing root meet at the
//!   lock. One publishes it, and the other then uses it.
//! - **No two runs can wait for each other.** The only thing a run waits for is another
//!   run's bootstrap or removal of one root. A run that does either waits for no other root. It never waits for the lock alone, since that could be as long as a compile.
//!
//! Any number of overlays can have one root as their read-only lower at once. The kernel
//! requires that the lower does not change while it is mounted, and a published root does
//! not. Commands that run in a root with no overlay ([`PackagingSandbox`]) write their
//! output to bound host directories. What such a launch leaves in the root is the empty
//! directories the binds are mounted on.
//!
//! [`PackagingSandbox`]: super::PackagingSandbox

use super::{forward_bootstrap_event, private_dir, reclaim_tree, PublicationLock, SandboxRole};
use crate::bootstrap::Archive;
use crate::error::{cage_message, EngineError};
use crate::event::Step;
use crate::lockfile::LockFile;
use boot2deb_core::hex;
use boot2deb_core::manifest::Package;
use ferroday_cage::provision::debian::{Debian, DebianBuilder, DebianEvent, Plan};
use ferroday_cage::provision::{self};
use ferroday_cage::IdentityMap;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ending of the lock file beside a shared directory: held for as long as a run uses it.
const USE_LOCK: &str = ".use";

/// Ending of the package manifest beside a root. A root is published once it has one.
const MANIFEST: &str = ".pkgs";

/// How long a run waits before it looks again at a root that another run is about to
/// publish. That run has the lock within this time or not at all.
const RETRY: Duration = Duration::from_millis(20);

/// Recipe version of a [`SandboxRole::Target`] base — this module's own logic, folded
/// into the root's key so a tree published under a different version is never reused.
///
/// Bump it when a change means a tree an earlier version published is no longer a base
/// this one may compile in, for a reason the rest of the key does not already capture.
/// The base is immutable and its manifest states exactly what the bootstrap resolved,
/// so what this guards is compiling in an environment whose own record contradicts it.
const BASE_STAGE_VERSION: u32 = 2;

/// Recipe version of a [`SandboxRole::Cross`] base, versioned independently of
/// [`BASE_STAGE_VERSION`] for the reason [`PACKAGING_STAGE_VERSION`] is: a reason to
/// retire one kind of tree is rarely a reason to retire another.
const CROSS_STAGE_VERSION: u32 = 1;

/// Recipe version of the packaging root, versioned independently of
/// [`BASE_STAGE_VERSION`] so a reason to retire one tree does not retire the other.
/// The two are provisioned from the same archive but hold different package sets for
/// different jobs.
const PACKAGING_STAGE_VERSION: u32 = 1;

/// Role token in the **packaging root**'s key. The build sandboxes' come from
/// [`SandboxRole::token`].
///
/// The digest already separates the roots — it covers each one's package set, and no two
/// agree — so the token is for the reader: which tree is which should be legible without
/// hashing anything.
const PACKAGING_ROLE: &str = "package";

impl SandboxRole {
    /// Recipe version of this role's base, versioned independently so a reason to retire
    /// one role's trees does not retire the other's.
    fn stage_version(self) -> u32 {
        match self {
            SandboxRole::Target => BASE_STAGE_VERSION,
            SandboxRole::Cross { .. } => CROSS_STAGE_VERSION,
        }
    }
}

/// The key of a build sandbox's base root.
///
/// `arch` is the architecture the root itself is provisioned at, which the role decides:
/// the *target's* for [`SandboxRole::Target`], the *host's* for [`SandboxRole::Cross`].
///
/// It starts with the role, the arch and the suite, and ends in a digest of three more
/// things. Each stops a specific wrong answer:
///
/// - **The archive.** Each pocket and its mirrors. Turning on `--snapshot pin` would
///   otherwise reuse the sandbox a previous live-mirror build left behind, while the
///   output signature
///   ([`BuildEnv::sandbox_id`](crate::build::BuildEnv::sandbox_id)) asserted the
///   snapshot's toolchain.
/// - **The base package set.** Adding a package to it would otherwise leave every tree
///   in place without it. This is also what keeps two cross roots for different targets
///   apart.
/// - **The recipe version.** A tree can also stop being a valid base for a reason its
///   inputs do not name.
///
/// The key is the identity a build's cache keys contain, so it says nothing of the package
/// *versions* a root has. Those are the root's generation. See [`BaseRoot`].
pub fn base_root_name(role: SandboxRole, arch: &str, archive: &Archive) -> String {
    root_name(
        role.token(),
        arch,
        archive.suite(),
        &archive.identity(),
        &role.base_packages(arch),
        role.stage_version(),
    )
}

/// The key of the packaging root, composed as [`base_root_name`]'s is and for the same
/// reasons. `arch` is the **host's**, since packaging runs natively.
pub fn packaging_root_name(arch: &str, archive: &Archive) -> String {
    root_name(
        PACKAGING_ROLE,
        arch,
        archive.suite(),
        &archive.identity(),
        super::PACKAGING_DEPS,
        PACKAGING_STAGE_VERSION,
    )
}

/// A root's key from its ingredients: `<role>-<arch>-<suite>-<digest>`.
///
/// Pure and parameterized over the recipe, so what the digest covers is testable without
/// editing the constants it normally reads.
fn root_name<S: AsRef<str>>(
    role: &str,
    arch: &str,
    suite: &str,
    archive: &[String],
    base_deps: &[S],
    version: u32,
) -> String {
    // Short digest, not the ingredients: an archive's identity is long and contains
    // characters no directory name should contain. 12 hex characters is 48 bits — far
    // past collision range for the handful of bases one machine ever sees. The `\0`
    // separators keep two different recipes from spelling one digest input. The role is
    // in the *name* and not in the digest on purpose: it is a label for the reader, and
    // the package set it labels is already covered.
    let deps: Vec<&str> = base_deps.iter().map(AsRef::as_ref).collect();
    let recipe = format!("{version}\0{}\0{}", archive.join("\n"), deps.join("\n"));
    let digest = crate::blobs::sha256_hex(recipe.as_bytes());
    format!("{role}-{arch}-{suite}-{}", hex::short(&digest))
}

/// The generation a resolved package set makes: a digest over each package's name,
/// version, architecture and sha256, in whatever order the resolution gave them.
fn generation(packages: &[Package]) -> String {
    let set = boot2deb_core::manifest::render("", packages);
    hex::short(&crate::blobs::sha256_hex(set.as_bytes())).to_string()
}

/// One base root: a generation of a key, at its place in the directory of all of them.
///
/// The value is a name. The root need not exist, and nothing keeps it there without its
/// lock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BaseRoot {
    /// The directory every base root is in.
    dir: PathBuf,
    /// What the root was asked for.
    key: String,
    /// What the archive gave for it.
    generation: String,
}

impl BaseRoot {
    /// The root that the directory entry `entry` belongs to: the tree itself, one of the
    /// files beside it, or the hidden staging tree of its bootstrap. Each is the root's
    /// name with a `.` and more after it, or a `.` before it, or both.
    fn from_entry(dir: &Path, entry: &str) -> Option<Self> {
        let is_digest = |s: &str| s.len() == hex::SHORT && s.bytes().all(|b| b.is_ascii_hexdigit());
        let named = |name: &str| {
            let (key, generation) = name.rsplit_once('-')?;
            let (_, request) = key.rsplit_once('-')?;
            (is_digest(generation) && is_digest(request)).then(|| BaseRoot {
                dir: dir.to_path_buf(),
                key: key.to_string(),
                generation: generation.to_string(),
            })
        };
        let entry = entry.strip_prefix('.').unwrap_or(entry);
        named(entry).or_else(|| {
            entry
                .match_indices('.')
                .find_map(|(end, _)| named(&entry[..end]))
        })
    }

    /// Everything in the directory that belongs to this root.
    fn entries(&self) -> Result<Vec<PathBuf>, EngineError> {
        let mut found = entries_of(&self.dir)?;
        found.retain(|(root, _)| root == self);
        Ok(found.into_iter().map(|(_, path)| path).collect())
    }

    /// The root's key: what [`base_root_name`] or [`packaging_root_name`] gives.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Where the root's tree is.
    pub fn path(&self) -> PathBuf {
        self.beside("")
    }

    /// Where the root's package manifest is: beside the tree and named for it.
    ///
    /// A sibling rather than a file inside the tree, because the tree is a Debian
    /// userland a command sees as `/`, and because the manifest has to be readable
    /// without entering it.
    fn manifest(&self) -> PathBuf {
        self.beside(MANIFEST)
    }

    /// The root's lock file.
    ///
    /// Not the provisioner's own `<tree>.lock`. That one covers a bootstrap or a removal
    /// and goes with the tree. This one covers the time a run uses it.
    fn use_lock(&self) -> PathBuf {
        self.beside(USE_LOCK)
    }

    fn beside(&self, ending: &str) -> PathBuf {
        self.dir
            .join(format!("{}-{}{ending}", self.key, self.generation))
    }

    /// Whether the root is complete. The manifest is written last, so a tree without one
    /// is a bootstrap that was killed. It could not state its own contents either, and so
    /// is never compiled in.
    fn is_published(&self) -> bool {
        self.path().is_dir() && self.manifest().is_file()
    }

    /// Take the root out of use, to remove it. `None` while another run is using it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when its lock file cannot be opened or locked.
    pub fn claim(&self) -> Result<Option<Claim>, EngineError> {
        Claim::take(self.path(), self.use_lock(), Some(self.clone()))
    }
}

/// A shared directory that no run is using, and none can start to use while this value
/// exists.
#[derive(Debug)]
#[must_use = "the directory can be used again as soon as this is dropped"]
pub struct Claim {
    /// The directory.
    path: PathBuf,
    /// The base root it is, if it is one. A root has more than its tree.
    root: Option<BaseRoot>,
    /// Its lock file, and the lock.
    lock_path: PathBuf,
    _alone: LockFile,
}

impl Claim {
    fn take(
        path: PathBuf,
        lock_path: PathBuf,
        root: Option<BaseRoot>,
    ) -> Result<Option<Self>, EngineError> {
        Ok(LockFile::try_exclusive(&lock_path)?.map(|alone| Claim {
            path,
            root,
            lock_path,
            _alone: alone,
        }))
    }

    /// The directory this is for.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the directory, whatever else belongs to it, and last its lock file. A run
    /// that was waiting for the lock finds that its file is gone and makes the directory
    /// again.
    ///
    /// # Errors
    ///
    /// What could not be removed. The lock file is then still there.
    pub fn remove(self) -> Result<(), EngineError> {
        match &self.root {
            None => reclaim_tree(&self.path, PublicationLock::Keep)?,
            Some(root) => {
                // The manifest first. A tree without one is not a published root, so a
                // removal that is killed leaves nothing that a run would use.
                remove_if_present(&root.manifest())?;
                reclaim_tree(&self.path, PublicationLock::Take)?;
                // What a killed bootstrap staged.
                for entry in root.entries()? {
                    if entry != self.lock_path {
                        reclaim_tree(&entry, PublicationLock::Keep)?;
                    }
                }
            }
        }
        remove_if_present(&self.lock_path)
    }
}

/// Remove the file at `path`, if there is one.
fn remove_if_present(path: &Path) -> Result<(), EngineError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(EngineError::io(path, e)),
        _ => Ok(()),
    }
}

/// Every base root in `dir`, sorted by name: published, being published, or left by a run
/// that was killed. An entry that is none of these is not listed. Empty where `dir` does
/// not exist.
///
/// # Errors
///
/// [`EngineError::Io`] when `dir` cannot be read.
pub fn base_roots(dir: &Path) -> Result<Vec<BaseRoot>, EngineError> {
    let found: BTreeSet<BaseRoot> = entries_of(dir)?.into_iter().map(|(root, _)| root).collect();
    Ok(found.into_iter().collect())
}

/// Every entry of `dir` that belongs to a base root, with the root it belongs to.
fn entries_of(dir: &Path) -> Result<Vec<(BaseRoot, PathBuf)>, EngineError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(EngineError::io(dir, e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| EngineError::io(dir, e))?;
        let root = entry
            .file_name()
            .to_str()
            .and_then(|name| BaseRoot::from_entry(dir, name));
        found.extend(root.map(|root| (root, entry.path())));
    }
    Ok(found)
}

/// The base roots in `dir` that no later run will use. `wanted` is the keys that some
/// lock's build asks for. A root of another key is unused, and so is a root of a wanted
/// key that a newer one has replaced.
///
/// It decides by name and date alone. A root on the list can still be in use, which its
/// [`claim`](BaseRoot::claim) says.
///
/// # Errors
///
/// [`EngineError::Io`] when `dir` cannot be read.
pub fn unused_base_roots(
    dir: &Path,
    wanted: &BTreeSet<String>,
) -> Result<Vec<BaseRoot>, EngineError> {
    let mut roots = base_roots(dir)?;
    let mut newest: BTreeMap<String, BaseRoot> = BTreeMap::new();
    for key in wanted {
        if let Some(root) = newest_published(&roots, key) {
            newest.insert(key.clone(), root.clone());
        }
    }
    roots.retain(|root| newest.get(&root.key) != Some(root));
    Ok(roots)
}

/// The published root of `key` whose manifest was written last.
fn newest_published<'a>(roots: &'a [BaseRoot], key: &str) -> Option<&'a BaseRoot> {
    roots
        .iter()
        .filter(|root| root.key == key && root.is_published())
        .max_by_key(|root| {
            std::fs::metadata(root.manifest())
                .and_then(|m| m.modified())
                .ok()
        })
}

/// Bring `root` to where it stands published and this run shares it, calling `publish` if
/// it has to be made. `publish` runs while this run has the root alone.
///
/// The lock cannot be raised in place without two runs waiting for each other, so it is
/// dropped and taken again, and the root is looked at after each acquisition. It is only
/// ever *tried* alone. Another run may have published the root in between and be compiling
/// in it, and the root is then ready to share.
fn settle(
    root: &BaseRoot,
    waiting: &dyn Fn(),
    publish: &mut dyn FnMut() -> Result<(), EngineError>,
) -> Result<LockFile, EngineError> {
    let mut said = false;
    loop {
        let shared = LockFile::shared(&root.use_lock(), || {
            if !std::mem::replace(&mut said, true) {
                waiting();
            }
        })?;
        if root.is_published() {
            return Ok(shared);
        }
        drop(shared);
        match LockFile::try_exclusive(&root.use_lock())? {
            Some(_alone) => {
                if !root.is_published() {
                    publish()?;
                }
            }
            None => std::thread::sleep(RETRY),
        }
    }
}

/// The directory of downloaded `.deb`s every provisioner on this machine shares, for as
/// long as one is using it.
///
/// Each entry is content-addressed, verified against its digest before reuse, and
/// published by rename, so any number of provisioners can fill it at once. What the lock
/// keeps out is a removal of the whole directory ([`PackageCache::claim`]).
#[derive(Debug)]
pub struct PackageCache {
    dir: PathBuf,
    _shared: LockFile,
}

impl PackageCache {
    /// Share the cache at `dir` until the returned value is dropped.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when its lock file, beside it, cannot be made or locked.
    pub fn open(dir: &Path) -> Result<Self, EngineError> {
        Ok(PackageCache {
            dir: dir.to_path_buf(),
            _shared: LockFile::shared(&Self::use_lock(dir), || {})?,
        })
    }

    /// The directory, for a provisioner's builder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Take the cache at `dir` out of use, to remove it. `None` while a provisioner is
    /// using it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Io`] when its lock file cannot be opened or locked.
    pub fn claim(dir: &Path) -> Result<Option<Claim>, EngineError> {
        Claim::take(dir.to_path_buf(), Self::use_lock(dir), None)
    }

    fn use_lock(dir: &Path) -> PathBuf {
        let mut name = dir.file_name().unwrap_or_default().to_os_string();
        name.push(USE_LOCK);
        dir.with_file_name(name)
    }
}

/// What a run does when the archive has moved past the base root another run is using.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MovedBase {
    /// Set up a root from the archive as it is now. A build does this, because what it
    /// compiles must come from there.
    #[default]
    SetUp,
    /// Use the root the other run has, and say so. `boot2deb shell` does this: a session
    /// opened during a build is there to look at that build, and should not wait for a
    /// bootstrap first.
    UseRunning,
}

/// What a sandbox is provisioned from: its archive, keyring and architecture, and the two
/// directories it shares with every other sandbox.
///
/// One value, so that a run's sandboxes are provisioned from *the same* set of values.
/// Only their role and their package set differ.
#[derive(Clone)]
pub struct SandboxSpec {
    /// The directory of every base root on this machine.
    pub bases: PathBuf,
    /// The directory of downloaded `.deb`s ([`PackageCache`]).
    pub packages: PathBuf,
    /// Architecture to bootstrap: the *target's* for a build sandbox, the *host's* for
    /// a cross or packaging root.
    pub arch: String,
    /// The build's own archive, every pocket of its suite. Under `--snapshot pin` the
    /// compiler and archiver have to come from the same point-in-time archive the
    /// packages they produce do. This is therefore the build's archive rather than a
    /// fixed default.
    pub archive: Archive,
    /// The archive components to resolve against: the distribution's full set
    /// ([`ResolvedDistro::components`](boot2deb_core::distro::ResolvedDistro::components)),
    /// whatever the image narrows its own to.
    pub components: Vec<String>,
    /// The archive keyring verifying every pocket's `Release` signature. Vendored, so
    /// the bootstrap does not depend on which distribution the build host runs.
    pub keyring: PathBuf,
}

/// The root a run is using, and the lock that keeps it there.
#[derive(Clone)]
pub(super) struct HeldBase {
    root: BaseRoot,
    /// Shared by the sandbox and by every build root over the base, so the base outlives
    /// whichever of them is dropped last.
    lock: Arc<LockFile>,
}

impl HeldBase {
    /// Where the base's tree is.
    pub(super) fn path(&self) -> PathBuf {
        self.root.path()
    }

    /// The lock on the base, for a build root to keep.
    pub(super) fn lock(&self) -> Arc<LockFile> {
        Arc::clone(&self.lock)
    }
}

/// A provisioned Debian userland and everything needed to provision it: the shared
/// half of [`RootlessSandbox`](super::RootlessSandbox) and
/// [`PackagingSandbox`](super::PackagingSandbox).
///
/// The two roots differ in what they are *for*: one is layered and compiles, the other
/// is fixed and archives. They differ in nothing about how a suite, an architecture and
/// a mirror list become a tree on disk.
///
/// That half lives here so the two cannot drift in which archive they resolve from,
/// which keyring they trust, or how a base states its own contents.
pub(super) struct SandboxBase {
    /// The base's key.
    key: String,
    /// The packages the base is bootstrapped with.
    packages: Vec<String>,
    /// Header line of the base's manifest.
    header: &'static str,
    /// Where it is provisioned from and to.
    spec: SandboxSpec,
    /// The base this run uses, from the first [`ensure`](Self::ensure) on.
    ///
    /// A published root outlives the run that made it, so its presence says only that
    /// some run once needed one. What the build's provenance has to record is the roots
    /// *this* build used, which is what this is.
    held: Mutex<Option<HeldBase>>,
    /// What to do when another run is using an older generation.
    pub(super) when_moved: MovedBase,
}

impl SandboxBase {
    /// The base that `role` compiles in.
    pub(super) fn for_role(role: SandboxRole, spec: SandboxSpec) -> Self {
        Self::new(
            base_root_name(role, &spec.arch, &spec.archive),
            role.base_packages(&spec.arch),
            role.manifest_header(),
            spec,
        )
    }

    /// The base staged trees are archived in.
    pub(super) fn for_packaging(spec: SandboxSpec) -> Self {
        Self::new(
            packaging_root_name(&spec.arch, &spec.archive),
            super::PACKAGING_DEPS
                .iter()
                .map(|p| (*p).to_string())
                .collect(),
            super::PACKAGING_MANIFEST_HEADER,
            spec,
        )
    }

    fn new(key: String, packages: Vec<String>, header: &'static str, spec: SandboxSpec) -> Self {
        SandboxBase {
            key,
            packages,
            header,
            spec,
            held: Mutex::new(None),
            when_moved: MovedBase::default(),
        }
    }

    /// The architecture the base is provisioned at.
    pub(super) fn arch(&self) -> &str {
        &self.spec.arch
    }

    /// The suite the base is provisioned from.
    pub(super) fn suite(&self) -> &str {
        self.spec.archive.suite()
    }

    /// The manifest of the base **this run** uses, or `None` for a run that has used none.
    pub(super) fn manifest(&self) -> Option<PathBuf> {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.as_ref().map(|held| held.root.manifest())
    }

    /// Share the package cache for one provisioner run.
    pub(super) fn open_packages(&self) -> Result<PackageCache, EngineError> {
        PackageCache::open(&self.spec.packages)
    }

    /// The provisioner configuration the base bootstrap and every build root over it
    /// resolve against: the archive's pockets, components, keyring, stale-release
    /// posture, transport, download cache, and identity map.
    ///
    /// One definition because a base and a layer over it must agree on all of it. They
    /// resolve from the same archive against the same trust anchor, and
    /// [`Debian::stage_layer`] additionally *requires* the map to match the one the
    /// base was configured under — a layer configured differently is not an increment
    /// over this base, it is a second bootstrap that happens to share a directory.
    ///
    /// The caller adds what is its own: [`ensure`](Self::ensure) the base package set,
    /// [`build_root`](super::BuildSandbox::build_root) the component's packages and any
    /// feed-forward pool.
    pub(super) fn debian_builder(
        &self,
        packages: &PackageCache,
    ) -> Result<DebianBuilder, EngineError> {
        let builder = Debian::builder(self.suite())
            .architecture(self.arch())
            // Declared, not defaulted. It is the library's default, but `stage_layer`
            // rejects a layer whose map differs from its base's, so stating it here is
            // what makes the two agree by construction rather than by both happening to
            // take the same default. `dpkg` needs the caller mapped to root inside.
            .identity_map(IdentityMap::Single)
            .cache_dir(packages.dir());
        let spec = &self.spec;
        spec.archive
            .configure(builder, &spec.components, &spec.keyring)
    }

    /// The base this run uses, published first if it has to be.
    ///
    /// The archive is asked once in a run. The first call resolves the base's package set,
    /// uses the root that has exactly that set, and bootstraps it if there is none. Every
    /// later call returns the same root. All of a run's stages therefore compile over one
    /// base, which is the one the run records, even if the archive moves between them.
    ///
    /// The older generations of the same key are removed on the way, except those another
    /// run is using.
    pub(super) fn ensure(&self, step: &Step) -> Result<HeldBase, EngineError> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = &*held {
            return Ok(held.clone());
        }
        step.log(format!(
            "checking the {} {} base root against the archive",
            self.arch(),
            self.suite()
        ));
        // A root contains setuid programs owned by the calling user, so no other user of
        // the host has a way into the directory they are in.
        private_dir(&self.spec.bases)?;
        let cache = self.open_packages()?;
        let mut resolver = self.configured(
            "resolution",
            self.debian_builder(&cache)?.include(&self.packages),
        )?;
        let plan = resolver.resolve().map_err(|source| {
            self.failed(
                "resolve the base root's packages for",
                cage_message(&source),
            )
        })?;
        drop(resolver);
        let packages = crate::manifest::packages(&plan)?;
        let root = BaseRoot {
            dir: self.spec.bases.clone(),
            key: self.key.clone(),
            generation: generation(&packages),
        };
        let current = root.is_published();
        let base = match self.running(&root)? {
            Some(running) => {
                step.log(
                    "the archive has moved past this base root, and another run is using \
                     it: using it as it is",
                );
                running
            }
            None => {
                if !current {
                    self.report_moved(&root, &packages, step)?;
                }
                let waiting =
                    || step.log("waiting for another run to finish setting up this base root");
                let lock = settle(&root, &waiting, &mut || {
                    self.publish(&root, &plan, &packages, &cache, step)
                })?;
                self.remove_replaced(&root, step);
                HeldBase {
                    root,
                    lock: Arc::new(lock),
                }
            }
        };
        step.log(format!(
            "using the {} {} base root at {}",
            self.arch(),
            self.suite(),
            base.path().display()
        ));
        Ok(held.insert(base).clone())
    }

    /// The generation another run is using, where [`MovedBase::UseRunning`] asks for it
    /// and `root`, the one the archive gives now, does not stand.
    fn running(&self, root: &BaseRoot) -> Result<Option<HeldBase>, EngineError> {
        if self.when_moved != MovedBase::UseRunning || root.is_published() {
            return Ok(None);
        }
        for other in self.generations()? {
            if !other.is_published() || LockFile::try_exclusive(&other.use_lock())?.is_some() {
                continue;
            }
            // Looked at again under the lock. What had the root could have been a removal.
            let lock = LockFile::shared(&other.use_lock(), || {})?;
            if other.is_published() {
                return Ok(Some(HeldBase {
                    root: other,
                    lock: Arc::new(lock),
                }));
            }
        }
        Ok(None)
    }

    /// Every generation of this base's key.
    fn generations(&self) -> Result<Vec<BaseRoot>, EngineError> {
        let mut roots = base_roots(&self.spec.bases)?;
        roots.retain(|root| root.key == self.key);
        Ok(roots)
    }

    /// Say which packages moved since the newest generation there is, if there is one.
    ///
    /// Every package, not the first: an archive step usually moves a library and
    /// everything built against it at once, and the shape of the whole list is what
    /// identifies it as an archive step rather than one odd package.
    fn report_moved(
        &self,
        root: &BaseRoot,
        packages: &[Package],
        step: &Step,
    ) -> Result<(), EngineError> {
        let generations = self.generations()?;
        let Some(before) = newest_published(&generations, &root.key) else {
            return Ok(());
        };
        let moved = crate::manifest::diverged(&before.manifest(), packages)?;
        step.log(format!(
            "the archive has moved past the base root at {}: {} package(s) resolve \
             differently now, so another one is being set up:",
            before.path().display(),
            moved.len()
        ));
        for m in moved {
            step.log(format!("  {}", m.describe()));
        }
        Ok(())
    }

    /// Bootstrap `root` from `plan`, whose packages are `packages`, and write its
    /// manifest. The caller has the root alone.
    ///
    /// The plan is installed verbatim, so the root's name, the installed set and the
    /// manifest are one claim. A bootstrap left to resolve for itself could pick up an
    /// archive that published in between. The plan was archive-verified moments ago in
    /// this process, and every `.deb` is still verified against the digest it records.
    fn publish(
        &self,
        root: &BaseRoot,
        plan: &Plan,
        packages: &[Package],
        cache: &PackageCache,
        step: &Step,
    ) -> Result<(), EngineError> {
        // What a killed bootstrap or removal left.
        remove_if_present(&root.manifest())?;
        reclaim_tree(&root.path(), PublicationLock::Take)?;
        step.log(format!(
            "setting up the {} {} base root at {}",
            self.arch(),
            self.suite(),
            root.path().display()
        ));
        let mut debian = self.configured(
            "bootstrap",
            // No `include` beside a plan: the plan lists every package, so the selectors
            // that would shape a resolution are refused with it.
            self.debian_builder(cache)?.plan(plan.clone()),
        )?;
        let mut sink = |event: DebianEvent<'_>| forward_bootstrap_event(step, event);
        provision::ensure(root.path(), &mut debian.observe(&mut sink))
            .map_err(|source| self.failed("bootstrap the base root for", cage_message(&source)))?;
        let text = boot2deb_core::manifest::render(self.header, packages);
        crate::publish::write(&root.manifest(), text.as_bytes())?;
        step.log(format!(
            "base root ready: {} packages, listed with their sha256s in {}",
            packages.len(),
            root.manifest().display()
        ));
        Ok(())
    }

    /// Remove the generations that `root` replaces and no run is using. One that cannot
    /// be removed is reported and left, since this run does not need it gone.
    fn remove_replaced(&self, root: &BaseRoot, step: &Step) {
        let removed = |old: &BaseRoot| -> Result<bool, EngineError> {
            match old.claim()? {
                Some(claim) => claim.remove().map(|()| true),
                None => Ok(false),
            }
        };
        for old in self.generations().unwrap_or_default() {
            if old == *root {
                continue;
            }
            match removed(&old) {
                Ok(true) => step.log(format!(
                    "removed the base root it replaces, {}",
                    old.path().display()
                )),
                Ok(false) => {}
                Err(e) => step.log(format!("could not remove a replaced base root: {e}")),
            }
        }
    }

    /// Build a configured provisioner, naming `what` it is for in a failure.
    fn configured(&self, what: &str, builder: DebianBuilder) -> Result<Debian, EngineError> {
        builder.build().map_err(|source| {
            self.failed(
                &format!("configure the base root {what} for"),
                cage_message(&source),
            )
        })
    }

    /// A failure to do `what` with this base, whose suite and architecture complete the
    /// sentence.
    fn failed(&self, what: &str, message: String) -> EngineError {
        EngineError::Bootstrap {
            context: format!("{what} {} {}", self.arch(), self.suite()),
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        spec_for_tests, BuildRootSpec, BuildSandbox, PackagingSandbox, RootlessSandbox, SandboxRun,
        BASE_DEPS,
    };
    use super::*;
    use boot2deb_core::lock::SnapshotMode;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Barrier;

    /// The key of the live forky archive's target base.
    fn key() -> String {
        let (archive, _) = crate::bootstrap::test_archive("forky");
        base_root_name(SandboxRole::Target, "arm64", &archive)
    }

    /// The root of `key` in `dir` whose generation is `n`.
    fn root(dir: &Path, key: &str, n: u32) -> BaseRoot {
        BaseRoot {
            dir: dir.to_path_buf(),
            key: key.into(),
            generation: format!("{n:012x}"),
        }
    }

    /// Put `root` in place without a bootstrap. Its one package has version `version`.
    fn stand_up(root: &BaseRoot, version: &str) {
        std::fs::create_dir_all(root.path().join("usr")).unwrap();
        std::fs::write(
            root.manifest(),
            format!("dpkg {version} arm64 {}\n", "0".repeat(64)),
        )
        .unwrap();
    }

    fn names(roots: &[BaseRoot]) -> Vec<String> {
        roots
            .iter()
            .map(|r| r.path().file_name().unwrap().to_str().unwrap().to_string())
            .collect()
    }

    /// `f`'s log lines.
    fn logged(f: impl FnOnce(&Step)) -> Vec<String> {
        let lines = RefCell::new(Vec::new());
        let sink = |e: crate::event::Event| {
            if let crate::event::Event::Log { line, .. } = e {
                lines.borrow_mut().push(line);
            }
        };
        let step = Step::start(&sink, "test");
        f(&step);
        step.finish();
        lines.into_inner()
    }

    /// What a base contains reaches its name: the package set and the recipe version
    /// alongside the mirrors.
    ///
    /// A build that finds the key it wants uses the root behind it, so anything that
    /// changes what a base *contains* has to change the key. Adding to `BASE_DEPS`
    /// otherwise leaves every existing root standing without the new package.
    #[test]
    fn the_base_recipe_reaches_the_name() {
        let mirrors = crate::bootstrap::test_archive("forky").0.identity();
        let deps: Vec<&str> = BASE_DEPS.to_vec();
        let name = |d: &[&str], v: u32| root_name("build", "arm64", "forky", &mirrors, d, v);

        let base = name(&deps, BASE_STAGE_VERSION);
        assert_eq!(base, name(&deps, BASE_STAGE_VERSION), "stable");

        // A package added to the base set is a different base.
        let mut grown = deps.clone();
        grown.push("cmake");
        assert_ne!(base, name(&grown, BASE_STAGE_VERSION));
        // So is one removed, and order is not a set: the digest covers the list as
        // written, which is the conservative answer for a name that gates a rebuild.
        assert_ne!(base, name(&deps[1..], BASE_STAGE_VERSION));
        let mut reordered = deps.clone();
        reordered.reverse();
        assert_ne!(base, name(&reordered, BASE_STAGE_VERSION));

        // The version retires a root whose ingredients are unchanged — the one thing
        // only it can express.
        assert_ne!(base, name(&deps, BASE_STAGE_VERSION - 1));

        // And the separators are required: a package set cannot be written as part
        // of the archive's identity.
        assert_ne!(
            name(&["a", "b"], 1),
            root_name("build", "arm64", "forky", &["a".to_string()], &["b"], 1)
        );
    }

    /// A root bootstrapped from one archive must never be reused for another.
    ///
    /// Otherwise turning on `--snapshot pin` would keep compiling in the root a
    /// live-mirror build left behind, while the output signature claimed the snapshot's
    /// toolchain.
    #[test]
    fn a_different_archive_gets_a_different_root() {
        let (live, _) = crate::bootstrap::test_archive("forky");
        let (sid, _) = crate::bootstrap::test_archive("sid");
        let snapshot =
            |mode| crate::bootstrap::test_snapshot_archive("forky", "20260628T083000Z", mode);
        // A pocket more or less is a different archive too.
        let mut release_only = live.clone();
        release_only.pockets.truncate(1);
        let archives = [
            live.clone(),
            sid,
            snapshot(SnapshotMode::Pin),
            snapshot(SnapshotMode::Fallback),
            release_only,
        ];
        let mut all = Vec::new();
        for archive in &archives {
            for arch in ["arm64", "amd64"] {
                // The packaging root has the same grammar and is in the same directory, so
                // the two must not collide even at one arch and suite.
                all.push(packaging_root_name(arch, archive));
                all.push(base_root_name(SandboxRole::Target, arch, archive));
            }
        }
        assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
        assert!(key().starts_with("build-arm64-forky-"));
        assert!(packaging_root_name("amd64", &live).starts_with("package-amd64-forky-"));
        for name in all {
            assert!(
                name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "{name}"
            );
        }
    }

    /// The generation is what the archive gave, in no particular order. A package that
    /// moved, by version or by bytes, makes another one.
    #[test]
    fn a_generation_is_the_resolved_set() {
        let package = |name: &str, version: &str, sha: &str| Package {
            name: name.into(),
            version: version.into(),
            architecture: "arm64".into(),
            sha256: sha.repeat(64),
        };
        let (a, b) = (
            package("libc6", "2.43-1", "a"),
            package("dpkg", "1.23", "b"),
        );
        let set = generation(&[a.clone(), b.clone()]);
        assert_eq!(set.len(), hex::SHORT);
        assert_eq!(set, generation(&[b.clone(), a.clone()]));
        assert_ne!(set, generation(&[a.clone(), package("dpkg", "1.24", "b")]));
        assert_ne!(set, generation(&[a.clone(), package("dpkg", "1.23", "c")]));
        assert_ne!(set, generation(&[a]));
    }

    /// A directory entry is read as the root it is, or is beside. Anything else in the
    /// directory is not a root, and so is never removed as one.
    #[test]
    fn a_root_is_read_back_from_what_is_on_disk() {
        let dir = Path::new("/bases");
        let root = root(dir, &key(), 7);
        for path in [root.path(), root.manifest(), root.use_lock()] {
            let entry = path.file_name().unwrap().to_str().unwrap().to_string();
            assert_eq!(BaseRoot::from_entry(dir, &entry), Some(root.clone()));
        }
        // What the provisioner leaves beside a tree, and what it stages one in.
        for entry in [format!("{}.lock", names(std::slice::from_ref(&root))[0]), {
            format!(".{}.staging", names(std::slice::from_ref(&root))[0])
        }] {
            assert_eq!(BaseRoot::from_entry(dir, &entry), Some(root.clone()));
        }
        for other in [
            "layers",
            "build-arm64-forky-0123456789ab",
            "build-arm64-forky-0123456789ab-notahexdigit",
            "0123456789ab-0123456789ab",
            ".build-arm64-forky-0123456789ab.staging",
        ] {
            assert_eq!(BaseRoot::from_entry(dir, other), None, "{other}");
        }
    }

    /// Runs that need the same missing root at once bootstrap it once, and all of them
    /// then use it together.
    #[test]
    fn a_missing_root_is_published_once_and_then_shared() {
        const RUNS: usize = 8;
        let tmp = tempfile::tempdir().unwrap();
        let root = root(tmp.path(), &key(), 1);
        let published = AtomicU32::new(0);
        // Every run reaches this while it has the root, so it passes only if they all
        // have it at the same time.
        let together = Barrier::new(RUNS);
        std::thread::scope(|s| {
            for _ in 0..RUNS {
                s.spawn(|| {
                    let held = settle(&root, &|| {}, &mut || {
                        assert!(
                            LockFile::try_exclusive(&root.use_lock()).unwrap().is_none(),
                            "the root is published without its lock"
                        );
                        published.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        stand_up(&root, "1");
                        Ok(())
                    })
                    .unwrap();
                    together.wait();
                    drop(held);
                });
            }
        });
        assert_eq!(published.load(Ordering::SeqCst), 1);
    }

    /// A bootstrap that fails gives the root up, so the next run can make it.
    #[test]
    fn a_failed_bootstrap_leaves_the_root_to_the_next_run() {
        let tmp = tempfile::tempdir().unwrap();
        let root = root(tmp.path(), &key(), 1);
        // A tree without a manifest is what a killed bootstrap leaves. It is not a root.
        std::fs::create_dir_all(root.path()).unwrap();
        let failed = settle(&root, &|| {}, &mut || {
            Err(EngineError::EmptyArgv {
                context: "no network".into(),
            })
        });
        assert!(failed.is_err());
        let held = settle(&root, &|| {}, &mut || {
            stand_up(&root, "1");
            Ok(())
        });
        assert!(held.is_ok());
    }

    /// A run that found no root does not wait for one that is by then compiling in it.
    /// The other run has it for as long as its build takes.
    #[test]
    fn a_run_shares_a_root_that_another_has_just_published() {
        let tmp = tempfile::tempdir().unwrap();
        let root = root(tmp.path(), &key(), 1);
        let compiling = LockFile::shared(&root.use_lock(), || {}).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let held = settle(&root, &|| {}, &mut || panic!("another run has the root"));
                tx.send(held).unwrap();
            });
            // Long enough for the other thread to have found the root missing.
            std::thread::sleep(Duration::from_millis(100));
            stand_up(&root, "1");
            let held = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the run waited for a compile to end");
            assert!(held.is_ok());
        });
        drop(compiling);
    }

    /// A root in use is not removed, and nothing waits for it. The run that has replaced
    /// it leaves it to a later one.
    #[test]
    fn a_replaced_root_is_kept_until_no_run_uses_it() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec_for_tests(tmp.path(), "arm64", "forky");
        let (old, new) = (root(&spec.bases, &key(), 1), root(&spec.bases, &key(), 2));
        let other = root(&spec.bases, "build-armhf-forky-0123456789ab", 1);
        for r in [&old, &new, &other] {
            stand_up(r, "1");
        }
        // A bootstrap of the old one that was killed before it was run again.
        let staged = spec
            .bases
            .join(format!(".{}.staging", names(std::slice::from_ref(&old))[0]));
        std::fs::create_dir_all(staged.join("usr")).unwrap();
        let base = SandboxBase::for_role(SandboxRole::Target, spec);
        let compiling = LockFile::shared(&old.use_lock(), || {}).unwrap();

        assert!(old.claim().unwrap().is_none());
        let said = logged(|step| base.remove_replaced(&new, step));
        assert!(said.is_empty(), "{said:?}");
        assert!(old.is_published());

        drop(compiling);
        let said = logged(|step| base.remove_replaced(&new, step));
        assert!(said[0].contains("removed the base root it replaces"));
        // Nothing of it is left, and the roots it did not replace are.
        assert_eq!(base_roots(tmp.path().join("bases").as_path()).unwrap(), {
            let mut left = vec![new, other];
            left.sort();
            left
        });
        for path in [old.path(), old.manifest(), old.use_lock(), staged] {
            assert!(!path.exists(), "{}", path.display());
        }
    }

    /// A removed root can be made again, also by a run that was waiting for the removal.
    #[test]
    fn a_run_that_waited_for_a_removal_makes_the_root_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = root(tmp.path(), &key(), 1);
        stand_up(&root, "1");
        let claim = root.claim().unwrap().expect("no run uses it");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let waiting = tx.clone();
            let root = &root;
            s.spawn(move || {
                let held = settle(root, &|| waiting.send("waiting").unwrap(), &mut || {
                    stand_up(root, "2");
                    tx.send("published").unwrap();
                    Ok(())
                });
                assert!(held.is_ok());
            });
            assert_eq!(rx.recv().unwrap(), "waiting");
            claim.remove().unwrap();
            assert_eq!(rx.recv().unwrap(), "published");
        });
        assert!(root.is_published());
    }

    /// A root that has moved is described by every package that did, and a session can ask
    /// for the root a build is using instead of a new one.
    #[test]
    fn a_session_uses_the_root_a_build_has() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec_for_tests(tmp.path(), "arm64", "forky");
        let (old, new) = (root(&spec.bases, &key(), 1), root(&spec.bases, &key(), 2));
        stand_up(&old, "1.22");
        let mut base = SandboxBase::for_role(SandboxRole::Target, spec);

        let now = [Package {
            name: "dpkg".into(),
            version: "1.23".into(),
            architecture: "arm64".into(),
            sha256: "0".repeat(64),
        }];
        let said = logged(|step| base.report_moved(&new, &now, step).unwrap()).join("\n");
        assert!(said.contains("1 package(s)"), "{said}");
        assert!(said.contains("1.22") && said.contains("1.23"), "{said}");

        // A build never takes the older root, and a session takes only one in use.
        let build = LockFile::shared(&old.use_lock(), || {}).unwrap();
        assert!(base.running(&new).unwrap().is_none());
        base.when_moved = MovedBase::UseRunning;
        let session = base.running(&new).unwrap().expect("a build has it");
        assert_eq!(session.path(), old.path());
        drop(build);
        assert!(old.claim().unwrap().is_none(), "the session keeps it");
        drop(session);
        assert!(base.running(&new).unwrap().is_none());

        // With the current root in place there is nothing to choose.
        stand_up(&new, "1.23");
        let _build = LockFile::shared(&old.use_lock(), || {}).unwrap();
        assert!(base.running(&new).unwrap().is_none());
    }

    /// Unused is every root no lock asks for, every root a newer one has replaced, and
    /// what a killed bootstrap left.
    #[test]
    fn the_unused_roots_are_those_no_later_run_would_use() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(unused_base_roots(&dir.join("none"), &BTreeSet::new())
            .unwrap()
            .is_empty());

        let (old, new) = (root(dir, &key(), 9), root(dir, &key(), 2));
        let unwanted = root(dir, "cross-amd64-forky-0123456789ab", 1);
        let killed = root(dir, &key(), 5);
        for (r, age) in [(&old, 60), (&new, 0), (&unwanted, 0)] {
            stand_up(r, "1");
            let manifest = std::fs::File::options()
                .write(true)
                .open(r.manifest())
                .unwrap();
            manifest
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        }
        std::fs::create_dir(killed.path()).unwrap();
        std::fs::create_dir(dir.join("something else")).unwrap();

        let wanted = BTreeSet::from([key()]);
        assert_eq!(
            names(&unused_base_roots(dir, &wanted).unwrap()),
            names(&{
                let mut unused = [killed, old, unwanted.clone()];
                unused.sort();
                unused
            })
        );
        assert_eq!(unused_base_roots(dir, &BTreeSet::new()).unwrap().len(), 4);
    }

    /// The cache is removed only when no provisioner is using it, and any number can.
    #[test]
    fn a_package_cache_in_use_is_not_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("packages");
        let first = PackageCache::open(&dir).unwrap();
        let second = PackageCache::open(&dir).unwrap();
        std::fs::create_dir_all(second.dir()).unwrap();
        drop(first);
        assert!(PackageCache::claim(&dir).unwrap().is_none());
        drop(second);
        PackageCache::claim(&dir)
            .unwrap()
            .unwrap()
            .remove()
            .unwrap();
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// A root on *disk* is not a root the *build* used, and only the second belongs in
    /// the image's provenance.
    #[test]
    fn a_base_this_run_never_used_is_not_in_the_record() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = spec_for_tests(tmp.path(), "arm64", "forky");
        let root = root(&spec.bases, &key(), 1);
        stand_up(&root, "1");
        let base = SandboxBase::for_role(SandboxRole::Target, spec);
        assert_eq!(base.manifest(), None);

        let lock = LockFile::shared(&root.use_lock(), || {}).unwrap();
        *base.held.lock().unwrap() = Some(HeldBase {
            root: root.clone(),
            lock: Arc::new(lock),
        });
        assert_eq!(base.manifest(), Some(root.manifest()));
        // Outside the tree, so no boot2deb file is visible to a build that sees it as `/`.
        assert!(!root.manifest().starts_with(root.path()));
        // The run asks the archive once: with a base in hand there is nothing to resolve,
        // which this spec could not do.
        let said = logged(|step| {
            assert_eq!(base.ensure(step).unwrap().path(), root.path());
        });
        assert!(said.is_empty(), "{said:?}");
    }

    /// Under a pinned snapshot the mirror of every root is an `https://` one, and the
    /// compiler comes from the same point-in-time archive as the packages.
    #[test]
    fn a_base_and_its_layers_fetch_over_https() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = spec_for_tests(tmp.path(), "arm64", "forky");
        (spec.archive, _) = crate::bootstrap::https_archive("forky");
        let base = SandboxBase::for_role(SandboxRole::Target, spec);
        let builder = base.debian_builder(&base.open_packages().unwrap()).unwrap();
        crate::bootstrap::assert_fetches_https(&mut builder.build().unwrap());
    }

    /// **The live proof that a root the archive moved past is not reused**, and that one
    /// it still agrees with is.
    ///
    /// The older generation is written by hand, since waiting for Debian to move a package
    /// would make the test unrunnable on demand. Everything else is the production path,
    /// with a real resolve and a real bootstrap. The packaging root is used because it is
    /// the cheapest one: host-arch, and two packages.
    #[test]
    #[ignore = "bootstraps a real Debian root: needs network and a minute"]
    fn a_moved_archive_makes_another_root_and_an_unmoved_one_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let arch = boot2deb_core::HostInfo::detect().debian_arch().unwrap();
        let sandbox = || PackagingSandbox::new(spec_for_tests(tmp.path(), arch, "forky"));
        let (archive, _) = crate::bootstrap::test_archive("forky");
        let bases = tmp.path().join("bases");
        let old = root(&bases, &packaging_root_name(arch, &archive), 0);
        stand_up(&old, "0.0.0-stale");

        let said = logged(|step| drop(sandbox().base.ensure(step).unwrap())).join("\n");
        assert!(said.contains("the archive has moved past"), "{said}");
        assert!(said.contains("0.0.0-stale"), "{said}");
        let roots = base_roots(&bases).unwrap();
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert_ne!(roots[0], old);

        let before = std::fs::metadata(roots[0].manifest()).unwrap().modified();
        let said = logged(|step| drop(sandbox().base.ensure(step).unwrap())).join("\n");
        assert!(!said.contains("setting up"), "{said}");
        let after = std::fs::metadata(roots[0].manifest()).unwrap().modified();
        assert_eq!(before.unwrap(), after.unwrap());
    }

    /// **The live proof that one base serves several builds at once.** Two runs start with
    /// no root at all. They end up with one, and each stages its own layer over it and
    /// runs a command there while the other has it mounted too.
    #[test]
    #[ignore = "bootstraps a real Debian root: needs network and some minutes"]
    fn two_builds_compile_over_one_base() {
        let tmp = tempfile::tempdir().unwrap();
        let arch = boot2deb_core::HostInfo::detect().debian_arch().unwrap();
        let mounted = Barrier::new(2);
        std::thread::scope(|s| {
            for package in ["hello", "tree"] {
                let (tmp, mounted) = (tmp.path(), &mounted);
                s.spawn(move || {
                    let work = tmp.join(package);
                    std::fs::create_dir(&work).unwrap();
                    let sandbox = RootlessSandbox::new(
                        SandboxRole::Target,
                        spec_for_tests(tmp, arch, "forky"),
                        super::super::build_root_uppers(&work),
                    );
                    let said = logged(|step| {
                        let built = sandbox
                            .build_root(
                                &BuildRootSpec {
                                    packages: &[package],
                                    pool: None,
                                    stage: "test",
                                },
                                step,
                            )
                            .unwrap();
                        mounted.wait();
                        let script = format!("command -v {package} && ls /usr/bin/{package}");
                        built
                            .run(
                                &SandboxRun {
                                    work: &work,
                                    binds: std::slice::from_ref(&work),
                                    env: &[],
                                    argv: &["sh".into(), "-ec".into(), script],
                                    context: "look for the layered package",
                                    probe: None,
                                },
                                step,
                            )
                            .unwrap();
                        mounted.wait();
                    });
                    assert!(said.contains(&format!("/usr/bin/{package}")), "{said:?}");
                });
            }
        });
        assert_eq!(base_roots(&tmp.path().join("bases")).unwrap().len(), 1);
    }
}
