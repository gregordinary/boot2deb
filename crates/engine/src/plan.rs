//! `why-rebuild` — explain, per compile node, whether its cached source
//! tree will be reused or rebuilt on the next `build`. The explanation is in terms of
//! the pinned inputs that changed since the tree was last stamped.
//!
//! This is "the payoff of structure". Each compile stage stamps its cloned+patched
//! tree with a diffable [`SignatureManifest`]. `why-rebuild` recomputes the current
//! manifest from the lock and diffs it against the stamp. A rebuild is then explained
//! as "kernel.commit changed", not "the hash differs". Pure except reading the on-disk
//! stamps: no network, no build, no hardware.
//!
//! Both build caches are predicted. A user planning around this output is asking
//! about the *expensive* case, and the two tiers answer different halves of it:
//!
//! - **Tier 1** ([`NodeStatus`]) — the cloned+patched source tree, stamped in the work
//!   dir. A miss costs a clone and a patch run.
//! - **Tier 2** ([`ArtifactStatus`]) — the node's produced `.deb`s, in the durable
//!   store outside any work dir ([`crate::artstore`]). A *hit here skips the compile
//!   entirely*, so it dominates: a node can rebuild its tree and still not compile.
//!
//! **Nothing here is a second copy of the build's own answer.** Every prediction is
//! taken from the build itself:
//!
//! - The set of nodes and their order come from [`nodes()`], which every stage reads what
//!   it compiles through.
//! - Each node's keys come from its stage's own `keys`
//!   ([`kernel::keys`] and its siblings), the ones the stage
//!   stamps its tree with and asks the store by.
//! - Each node's tree comes from the stage's own path helper
//!   ([`kernel::tree_dir`] and its siblings), and its
//!   *name* from the stage's own [`NODE`](crate::build::kernel::NODE) constant.
//!
//! The name matters because the artifact store is keyed by `(node, signature)`. A
//! prediction under a different name would answer a question about an entry no build
//! ever wrote.
//!
//! Out of scope, because it is not a static prediction: the rootfs node's cache keys
//! on the live package solve, which needs the mirror. The image node caches nothing.

use crate::artstore::{ArtifactStore, StoreKey};
use crate::build::{
    app, ffmpeg, kernel, kmod, nodes, tfa, uboot, userspace, BuildEnv, Keys, NodeKind,
};
use crate::error::EngineError;
use crate::signature::{self, RecordChange, SignatureManifest};
use boot2deb_core::lock::Lock;
use boot2deb_core::model::{ResolvedBuild, UserspaceTree};
use boot2deb_core::pins::PinKind;
use std::path::{Path, PathBuf};

/// The Tier-2 artifact-cache verdict for one node: whether the next `build` restores
/// its stored `.deb`s instead of compiling them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactStatus {
    /// The store has this node's current output signature: the compile is skipped.
    Hit,
    /// No entry for the current signature — the node compiles, then stores.
    Miss,
    /// The store is off for the predicted build (`--no-artifact-cache`), so the
    /// question does not arise.
    Disabled,
}

/// The reuse decision `build` will make for one compile node's source tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeStatus {
    /// No previous build: the tree is absent, so it will be freshly built.
    Absent,
    /// The tree exists but contains no readable current-format signature stamp — an
    /// interrupted build or a foreign/older stamp. It will be rebuilt (fail-safe:
    /// an unverifiable tree is never trusted).
    Unstamped,
    /// The stamp matches the recomputed signature: the tree will be reused as-is
    /// (the compile step still re-runs).
    Reuse,
    /// The stamp differs: the tree will be rebuilt. The changes explain which pinned
    /// inputs moved (empty ⇒ only the stage-recipe version bumped, a build-logic
    /// change).
    Rebuild(Vec<RecordChange>),
}

/// One compile node's tree and the two cache decisions `build` will make for it.
#[derive(Debug, Clone)]
pub struct NodePlan {
    /// The build node (e.g. `kernel`, `userspace:mpp`, `ffmpeg`).
    pub node: String,
    /// The stage the node belongs to.
    pub kind: NodeKind,
    /// The lock's pins whose sources `tree` contains, its own first. An app has two.
    pub sources: Vec<PinKind>,
    /// The stamped source tree the Tier-1 decision applies to.
    pub tree: PathBuf,
    /// What `build` will do with `tree`.
    pub status: NodeStatus,
    /// Whether the compile is skipped by a Tier-2 artifact-cache hit. Independent of
    /// [`status`](Self::status). The store lives outside the work dir and is keyed by
    /// the node's *inputs*. A freshly cloned tree with no stamp at all can still
    /// restore its `.deb`s and compile nothing.
    pub artifact: ArtifactStatus,
    /// Every artifact-store entry the node's restore reads: its own output key, and for
    /// a module that ships firmware the firmware deb's key too.
    ///
    /// Present whether or not the predicted build uses the store, because the keys are a
    /// fact about the node's inputs rather than about the store. A liveness sweep of the
    /// store is the consumer that needs them with the store's own verdict set aside.
    pub keys: Vec<StoreKey>,
}

impl NodePlan {
    /// Evaluate a node: compare the recomputed `current` manifest against the stamp
    /// beside `tree`, and ask the artifact store for every one of its `outputs`, each a
    /// store node with its key. The compile is skipped only when all of them are there.
    fn evaluate(
        kind: NodeKind,
        sources: Vec<PinKind>,
        tree: PathBuf,
        current: &SignatureManifest,
        outputs: &[(String, &SignatureManifest)],
        store: Option<&ArtifactStore>,
    ) -> NodePlan {
        let status = if !tree.exists() {
            NodeStatus::Absent
        } else {
            match signature::read_manifest(&tree) {
                None => NodeStatus::Unstamped,
                Some(prev) if prev.matches(current) => NodeStatus::Reuse,
                Some(prev) => NodeStatus::Rebuild(SignatureManifest::diff(&prev, current)),
            }
        };
        let keys: Vec<StoreKey> = outputs
            .iter()
            .map(|(node, manifest)| StoreKey {
                node: node.clone(),
                signature: manifest.signature().as_str().to_string(),
            })
            .collect();
        let artifact = match store {
            None => ArtifactStatus::Disabled,
            Some(store) if keys.iter().all(|k| store.has(&k.node, &k.signature)) => {
                ArtifactStatus::Hit
            }
            Some(_) => ArtifactStatus::Miss,
        };
        NodePlan {
            node: outputs[0].0.clone(),
            kind,
            sources,
            tree,
            status,
            artifact,
            keys,
        }
    }
}

/// Inputs for [`plan_nodes`] — the lock plus the same dir / co-dev / libmali choices
/// `build` resolves. The predicted trees and signatures then match what a build uses.
pub struct PlanInputs<'a> {
    /// The recipe's resolved lock (the source pins).
    pub lock: &'a Lock,
    /// The build scratch dir (`build/RECIPE` by default) holding the source trees.
    pub work_dir: &'a Path,
    /// The `--patches-path` checkout of a co-development build, or `None` for one that
    /// applies the pinned series. The signatures fold the files in it, so an edited patch
    /// is a rebuild and a co-dev tree never matches a pinned stamp.
    pub patches_dev: Option<&'a Path>,
    /// The userspace trees this build compiles, as the SoC declares them and resolution
    /// narrowed them. An optional tree is here only when the build asked for it.
    ///
    /// The prediction needs the declarations and not only the lock's pins, because the
    /// output key folds the whole set. One tree's `build_deps` are layered for the
    /// whole stage, so enabling an optional tree moves every tree's key.
    pub userspace: &'a [UserspaceTree],
    /// The build's resolved `device_dts` sources. Their content folds into the kernel's
    /// output signature, so an edited board `.dts` is an artifact-cache miss while the
    /// source tree is reused. Empty for a board whose DTB is upstream.
    pub device_dts: &'a [PathBuf],
    /// The resolved local compat-patch paths per kmod name (as [`kmod`]
    /// consumes them). Their content folds into each kmod tree signature, so an edited
    /// shim is reported as a rebuild. A kmod absent here folds no local patch.
    pub kmod_local_patches: &'a [(String, Vec<PathBuf>)],
    /// The resolved build. The Tier-2 output signatures fold axes the lock does not
    /// contain — the kernel arch, the `KBUILD_IMAGE` path, the base defconfig, the
    /// u-boot defconfig. Predicting the artifact cache therefore needs the resolution,
    /// not just the pins.
    pub build: &'a ResolvedBuild,
    /// The host-side identities the output signatures fold (the compiler that
    /// produces the kernel/u-boot bytes, the sandbox userland that produces the
    /// media-accel `.deb`s), assembled exactly as `build` assembles them.
    pub env: &'a BuildEnv,
    /// The resolved kconfig fragment files, in merge order. Their *contents* fold
    /// into the kernel's output signature, so an edited fragment is an artifact-cache
    /// miss even though the source tree is untouched.
    pub fragments: &'a [PathBuf],
    /// Root of the Tier-2 artifact store, or `None` when the predicted build passes
    /// `--no-artifact-cache`. A root that cannot be opened predicts
    /// [`ArtifactStatus::Disabled`] for every node, which is what an unusable store
    /// means for the build too.
    pub artifact_store: Option<&'a Path>,
    /// The build host's Debian architecture. An app's output key folds the SDK tarball
    /// this host runs, which the host's architecture selects.
    pub host_arch: &'a str,
}

/// Predict both cache decisions for every compile node the build has, in build order.
/// Reads only the lock, the config tree's files, the on-disk stamps, and the artifact
/// store's directory listing.
///
/// # Errors
///
/// What the stages' own `keys` report, which a build stops at too. That is a lock without
/// a pin the build needs, or a configuration file or local patch that cannot be read.
pub fn plan_nodes(inputs: &PlanInputs) -> Result<Vec<NodePlan>, EngineError> {
    let PlanInputs {
        lock,
        work_dir: work,
        patches_dev: dev,
        build,
        env,
        ..
    } = *inputs;
    let arch = build.arch.debian_arch();
    // An unopenable store is reported as disabled rather than as a miss: it is what a
    // build would do with it, and claiming "will compile" from a failed `open` would be
    // a prediction about the store rather than about the build.
    let store = inputs
        .artifact_store
        .and_then(|root| ArtifactStore::open(root).ok());
    let one = |kind: NodeKind, sources, node: String, tree: PathBuf, keys: &Keys| {
        let outputs = [(node, &keys.output)];
        NodePlan::evaluate(kind, sources, tree, &keys.tree, &outputs, store.as_ref())
    };
    let kernel_keys = || kernel::keys(build, lock, inputs.fragments, inputs.device_dts, dev, env);

    let mut plan = Vec::new();
    for node in nodes(build).iter().filter(|node| node.applies()) {
        match node.kind {
            NodeKind::Kernel => {
                let keys = kernel_keys()?;
                plan.push(NodePlan::evaluate(
                    node.kind,
                    vec![PinKind::Kernel],
                    kernel::tree_dir(work),
                    &keys.tree,
                    &[(kernel::NODE.into(), &keys.output)],
                    store.as_ref(),
                ));
            }
            NodeKind::Kmod => {
                let linked = kernel_keys()?.linked.signature();
                for k in build.image.iter().flat_map(|i| &i.device_kmods) {
                    let patches = kmod::local_patches_for(inputs.kmod_local_patches, &k.name);
                    let keys =
                        kmod::keys(build, k, kmod::pin_for(lock, k)?, patches, &linked, env)?;
                    let mut outputs = vec![(kmod::node_name(&k.name), &keys.modules)];
                    if let Some(firmware) = &keys.firmware {
                        outputs.push((kmod::firmware_node_name(&k.name), firmware));
                    }
                    plan.push(NodePlan::evaluate(
                        node.kind,
                        vec![PinKind::Kmod(k.name.clone())],
                        kmod::stage_dir(work).join(&k.name),
                        &keys.tree,
                        &outputs,
                        store.as_ref(),
                    ));
                }
            }
            NodeKind::Tfa => {
                let keys = tfa::keys(build, lock, env)?;
                plan.push(one(
                    node.kind,
                    vec![PinKind::Tfa],
                    tfa::NODE.into(),
                    tfa::tree_dir(work),
                    &keys,
                ));
            }
            NodeKind::Uboot => {
                let keys = uboot::keys(build, lock, dev, env)?;
                plan.push(one(
                    node.kind,
                    vec![PinKind::Uboot],
                    uboot::NODE.into(),
                    uboot::tree_dir(work),
                    &keys,
                ));
            }
            NodeKind::Userspace => {
                for (tree, pin) in userspace::pinned(lock, inputs.userspace) {
                    let keys = userspace::keys(lock, tree, pin, inputs.userspace, dev, arch, env)?;
                    plan.push(one(
                        node.kind,
                        vec![PinKind::Userspace(tree.name.clone())],
                        userspace::node_name(&tree.name),
                        userspace::stage_dir(work).join(&tree.name),
                        &keys,
                    ));
                }
            }
            NodeKind::Ffmpeg => {
                let image = crate::build::nodes::media_accel(build)
                    .map_err(|why| node.kind.not_applicable(why))?;
                let selection = ffmpeg::Selection::of(image, inputs.userspace);
                let keys = ffmpeg::keys(lock, &selection, dev, arch, env)?;
                plan.push(one(
                    node.kind,
                    vec![PinKind::FfmpegBase],
                    ffmpeg::NODE.into(),
                    ffmpeg::tree_dir(work),
                    &keys,
                ));
            }
            NodeKind::App => {
                for app in build.image.iter().flat_map(|i| &i.apps) {
                    let keys = app::keys(lock, app, dev, arch, inputs.host_arch, env)?;
                    plan.push(one(
                        node.kind,
                        vec![
                            PinKind::App(app.name.clone()),
                            PinKind::AppPackaging(app.name.clone()),
                        ],
                        app::node_name(&app.name),
                        app::tree_dir(work, &app.name),
                        &keys,
                    ));
                }
            }
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::write_manifest;
    use crate::test_support::{
        build_of, cross_build_env, kernel_files, lock_of, rk1_build, rk1_lock,
    };
    use boot2deb_core::pins::PinKind;
    use boot2deb_core::series::Scope;

    /// A build, its lock and everything else a prediction reads.
    struct Fixture {
        lock: Lock,
        build: ResolvedBuild,
        env: BuildEnv,
        userspace: Vec<UserspaceTree>,
        fragments: Vec<PathBuf>,
        device_dts: Vec<PathBuf>,
    }

    impl Fixture {
        /// `recipe` as a plain `build` compiles it: the optional trees are left out.
        fn of(recipe: &str) -> Self {
            Self::new(build_of(recipe), lock_of(recipe))
        }

        fn rk1() -> Self {
            Self::new(rk1_build(), rk1_lock())
        }

        fn new(build: ResolvedBuild, lock: Lock) -> Self {
            let (fragments, device_dts) = kernel_files(&build);
            let trees = build.image.iter().flat_map(|i| &i.userspace);
            Fixture {
                lock,
                env: cross_build_env(),
                userspace: trees.filter(|t| !t.optional).cloned().collect(),
                fragments,
                device_dts,
                build,
            }
        }

        fn inputs<'a>(&'a self, work_dir: &'a Path, store: Option<&'a Path>) -> PlanInputs<'a> {
            PlanInputs {
                lock: &self.lock,
                work_dir,
                patches_dev: None,
                userspace: &self.userspace,
                device_dts: &self.device_dts,
                kmod_local_patches: &[],
                build: &self.build,
                env: &self.env,
                fragments: &self.fragments,
                artifact_store: store,
                host_arch: "amd64",
            }
        }

        fn plan(&self, work_dir: &Path, store: Option<&Path>) -> Vec<NodePlan> {
            plan_nodes(&self.inputs(work_dir, store)).unwrap()
        }

        fn kernel_keys(&self) -> kernel::KernelKeys {
            let (fragments, dts) = (&self.fragments, &self.device_dts);
            kernel::keys(&self.build, &self.lock, fragments, dts, None, &self.env).unwrap()
        }
    }

    fn of<'a>(plan: &'a [NodePlan], node: &str) -> &'a NodePlan {
        plan.iter()
            .find(|n| n.node == node)
            .unwrap_or_else(|| panic!("no node {node}"))
    }

    fn names(plan: &[NodePlan]) -> Vec<&str> {
        plan.iter().map(|n| n.node.as_str()).collect()
    }

    #[test]
    fn absent_trees_are_reported_as_first_build() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = Fixture::rk1().plan(tmp.path(), None);
        // No trees on disk yet → every node is a fresh build.
        assert!(plan.iter().all(|n| n.status == NodeStatus::Absent));
        // In build order, without the optional libmali.
        assert_eq!(
            names(&plan),
            [
                "kernel",
                "uboot",
                "userspace:mpp",
                "userspace:librga",
                "ffmpeg"
            ]
        );
    }

    /// An optional tree gets a node exactly when the build asks for it. The prediction is
    /// given the same narrowed set the build compiles, so a `--userspace libmali` run
    /// and a plain one predict different node sets — which is the truth, since only one
    /// of them builds that tree.
    #[test]
    fn an_optional_trees_node_appears_only_when_the_build_asks_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rk1 = Fixture::rk1();
        assert!(!names(&rk1.plan(tmp.path(), None)).contains(&"userspace:libmali"));
        rk1.userspace = rk1.build.image.as_ref().unwrap().userspace.clone();
        assert!(names(&rk1.plan(tmp.path(), None)).contains(&"userspace:libmali"));
    }

    /// A `patches` repository in which every series the lock applies has a patch of its own
    /// for each tree. Beside them is one that only a later kernel selects.
    struct PatchesRepo(tempfile::TempDir);

    impl PatchesRepo {
        fn of(lock: &Lock) -> Self {
            let repo = PatchesRepo(tempfile::tempdir().unwrap());
            std::fs::create_dir(repo.0.path().join("series")).unwrap();
            for name in lock
                .source_pins()
                .iter()
                .flat_map(|p| lock.applied(&p.kind))
                .flat_map(|a| &a.series)
            {
                let mut manifest = String::new();
                for scope in Scope::ALL {
                    let scope = scope.as_str();
                    repo.write(&format!("{name}/{scope}.patch"), scope);
                    manifest.push_str(&format!("{scope} = [\"{name}/{scope}.patch\""));
                    if scope == "kernel" {
                        repo.write(&format!("{name}/later.patch"), scope);
                        let later = format!("{name}/later.patch");
                        manifest
                            .push_str(&format!(", {{ path = \"{later}\", kernels = \">=99.0\" }}"));
                    }
                    manifest.push_str("]\n");
                }
                repo.write(&format!("series/{name}.toml"), &manifest);
            }
            repo
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// `prev` as `update` re-pins it at the commit `commit` of this repository.
        fn repin(&self, prev: &Lock, build: &ResolvedBuild, commit: char) -> Lock {
            let root = self.0.path();
            let applied = |kind: PinKind| {
                let version = prev.series_version(&kind).unwrap();
                crate::pins::applied_series(build, &kind, version, root).unwrap()
            };
            let mut lock = prev.clone();
            lock.patches.as_mut().unwrap().commit = commit.to_string().repeat(40);
            lock.rootfs.as_mut().unwrap().source_date_epoch += 60;
            lock.kernel.as_mut().unwrap().patches = applied(PinKind::Kernel);
            lock.uboot.as_mut().unwrap().patches = applied(PinKind::Uboot);
            lock.ffmpeg.as_mut().unwrap().patches = applied(PinKind::FfmpegBase);
            for pin in &mut lock.userspace {
                pin.patches = applied(PinKind::Userspace(pin.name.clone()));
            }
            for pin in &mut lock.apps {
                pin.patches = applied(PinKind::App(pin.name.clone()));
            }
            crate::package_inputs::record(&mut lock, build, &[]).unwrap();
            lock.follow(prev);
            lock
        }
    }

    /// The tree key and the output key of each node of `build` under `lock`.
    fn keys_of(build: &ResolvedBuild, lock: &Lock) -> Vec<(String, String, String)> {
        let f = Fixture::new(build.clone(), lock.clone());
        let (build, lock, env) = (&f.build, &f.lock, &f.env);
        let mut keys = Vec::new();
        let mut push = |node: String, tree: &SignatureManifest, output: &SignatureManifest| {
            let hex = |m: &SignatureManifest| m.signature().as_str().to_string();
            keys.push((node, hex(tree), hex(output)));
        };
        let kernel = f.kernel_keys();
        push("kernel".into(), &kernel.tree, &kernel.output);
        let uboot = uboot::keys(build, lock, None, env).unwrap();
        push("uboot".into(), &uboot.tree, &uboot.output);
        for (tree, pin) in userspace::pinned(lock, &f.userspace) {
            let keys = userspace::keys(lock, tree, pin, &f.userspace, None, "arm64", env).unwrap();
            push(tree.name.clone(), &keys.tree, &keys.output);
        }
        let image = build.image.as_ref().unwrap();
        let selection = ffmpeg::Selection::of(image, &f.userspace);
        let ffmpeg = ffmpeg::keys(lock, &selection, None, "arm64", env).unwrap();
        push("ffmpeg".into(), &ffmpeg.tree, &ffmpeg.output);
        for app in &image.apps {
            let keys = app::keys(lock, app, None, "arm64", "amd64", env).unwrap();
            push(app.name.clone(), &keys.tree, &keys.output);
        }
        keys
    }

    /// A lock pins one commit of the `patches` repository, and each package is identified
    /// by the patches it applies. So a commit that changes something else re-pins the
    /// commit and nothing more: no revision, no key, no epoch and no evidence of a support
    /// claim. One that changes a patch moves the packages built from it, and those alone.
    #[test]
    fn a_patches_commit_moves_only_the_packages_whose_patches_it_changed() {
        const RECIPE: &str =
            "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode";
        let build = build_of(RECIPE);
        let repo = PatchesRepo::of(&lock_of(RECIPE));
        let base = repo.repin(&lock_of(RECIPE), &build, 'a');
        let revisions = |lock: &Lock| {
            let pins = lock.source_pins();
            let revised = pins.into_iter().filter_map(|p| Some((p.kind, p.revision?)));
            revised.collect::<Vec<_>>()
        };
        // The packages whose revision `next` moved on, then the nodes whose tree it moved.
        let moved = |next: &Lock| {
            let packages = revisions(next)
                .into_iter()
                .zip(revisions(&base))
                .filter(|(next, base)| next.1 != base.1)
                .map(|(next, _)| next.0.label())
                .collect::<Vec<_>>();
            let (next, base) = (keys_of(&build, next), keys_of(&build, &base));
            let pairs = next.iter().zip(&base);
            let trees = pairs.clone().filter(|(a, b)| a.1 != b.1);
            let trees = trees.map(|(a, _)| a.0.clone()).collect::<Vec<_>>();
            let outputs = pairs.filter(|(a, b)| a.2 != b.2);
            let outputs = outputs.map(|(a, _)| a.0.clone()).collect::<Vec<_>>();
            [packages, trees, outputs]
        };
        let none: [Vec<String>; 3] = Default::default();

        // Another collection, a series no part of this build applies, and a patch another
        // kernel selects.
        repo.write("other/1.patch", "new");
        repo.write("series/other.toml", "kernel = [\"other/1.patch\"]\n");
        let kernel_series = base.applied(&PinKind::Kernel).unwrap().series[0].clone();
        repo.write(&format!("{kernel_series}/later.patch"), "edited");
        let unrelated = repo.repin(&base, &build, 'b');
        assert_eq!(moved(&unrelated), none);
        assert!(boot2deb_core::support::pin_changes(&base, &unrelated).is_empty());
        let mut expected = base.clone();
        expected.patches.as_mut().unwrap().commit = "b".repeat(40);
        assert_eq!(unrelated, expected);

        // One tree's patch. ffmpeg links MPP, so MPP's packages are an input of its own.
        let uboot_series = base.applied(&PinKind::Uboot).unwrap().series[0].clone();
        for (file, packages, trees, outputs) in [
            (
                format!("{kernel_series}/kernel.patch"),
                vec!["kernel"],
                vec!["kernel"],
                vec!["kernel"],
            ),
            (
                format!("{kernel_series}/userspace.patch"),
                vec!["mpp", "ffmpeg-base"],
                vec!["mpp"],
                vec!["mpp", "ffmpeg"],
            ),
            (
                format!("{kernel_series}/ffmpeg.patch"),
                vec!["ffmpeg-base"],
                vec!["ffmpeg"],
                vec!["ffmpeg"],
            ),
            (
                format!("{uboot_series}/uboot.patch"),
                vec!["u-boot"],
                vec!["uboot"],
                vec!["uboot"],
            ),
            (
                "jellyfin/app_packaging.patch".to_string(),
                vec!["app:jellyfin"],
                vec!["jellyfin"],
                vec!["jellyfin"],
            ),
        ] {
            let before = std::fs::read_to_string(repo.0.path().join(&file)).unwrap();
            repo.write(&file, "edited");
            let next = repo.repin(&base, &build, 'c');
            assert_eq!(moved(&next), [packages, trees, outputs], "{file}");
            assert!(!boot2deb_core::support::pin_changes(&base, &next).is_empty());
            repo.write(&file, &before);
        }
    }

    /// The nodes are the build's: no media stack for a base recipe, and none at all for a
    /// board that compiles nothing.
    #[test]
    fn a_build_plans_only_the_nodes_it_has() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = |recipe| {
            let plan = Fixture::of(recipe).plan(tmp.path(), None);
            names(&plan).join(" ")
        };
        assert_eq!(plan("turing-rk1/forky"), "kernel uboot");
        assert_eq!(plan("asus-c201/forky"), "");
    }

    #[test]
    fn matching_stamp_reuses_drift_rebuilds_with_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path();
        let mut rk1 = Fixture::rk1();

        // Stamp the kernel + mpp trees as if a build had run. The paths are literals here
        // on purpose: `plan_nodes` asks each stage where its tree is, so a fixture that
        // asked the same way would agree with a moved layout instead of catching it.
        let linux = work.join("linux");
        std::fs::create_dir_all(&linux).unwrap();
        write_manifest(&linux, &rk1.kernel_keys().tree).unwrap();
        let mpp = work.join("userspace").join("mpp");
        std::fs::create_dir_all(&mpp).unwrap();
        let (tree, pin) = userspace::pinned(&rk1.lock, &rk1.userspace)
            .find(|(tree, _)| tree.name == "mpp")
            .expect("the lock pins mpp");
        let keys = userspace::keys(
            &rk1.lock,
            tree,
            pin,
            &rk1.userspace,
            None,
            "arm64",
            &rk1.env,
        )
        .unwrap();
        write_manifest(&mpp, &keys.tree).unwrap();

        // The lock's kernel commit moves; its mpp commit does not.
        let old = rk1.lock.kernel.as_ref().unwrap().commit.clone();
        rk1.lock.kernel.as_mut().unwrap().commit = "kc2".into();
        let plan = rk1.plan(work, None);
        assert_eq!(of(&plan, "userspace:mpp").status, NodeStatus::Reuse);
        match &of(&plan, "kernel").status {
            NodeStatus::Rebuild(changes) => {
                let summary: Vec<String> = changes.iter().map(|c| c.summary()).collect();
                assert_eq!(summary.len(), 1, "{summary:?}");
                assert!(summary[0].starts_with("kernel.commit: "), "{summary:?}");
                assert!(summary[0].contains(&old[..7]), "{summary:?}");
            }
            other => panic!("expected kernel rebuild, got {other:?}"),
        }
        // uboot was never built → absent.
        assert_eq!(of(&plan, "uboot").status, NodeStatus::Absent);
    }

    #[test]
    fn an_unstamped_tree_is_rebuilt() {
        let tmp = tempfile::tempdir().unwrap();
        // A tree present with no stamp (an interrupted build) is not trusted.
        std::fs::create_dir_all(tmp.path().join("linux")).unwrap();
        let plan = Fixture::rk1().plan(tmp.path(), None);
        assert_eq!(of(&plan, "kernel").status, NodeStatus::Unstamped);
    }

    #[test]
    fn the_artifact_verdict_is_independent_of_the_tree_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let store_root = tmp.path().join("store");
        let rk1 = Fixture::rk1();

        // No store configured (`--no-artifact-cache`): every node reports disabled,
        // never "will compile" — the difference matters, because a disabled cache is
        // the user's own choice and a miss is a fact about the store.
        let off = rk1.plan(&work, None);
        assert!(off.iter().all(|n| n.artifact == ArtifactStatus::Disabled));

        // An empty store: same nodes, now genuinely missing.
        let on = rk1.plan(&work, Some(&store_root));
        assert!(on.iter().all(|n| n.artifact == ArtifactStatus::Miss));
        // The trees are all absent in this fresh work dir, which is exactly the case
        // the two tiers come apart in: nothing is stamped, yet a stored artifact would
        // still let the compile be skipped.
        assert!(on.iter().all(|n| n.status == NodeStatus::Absent));

        // Store the kernel's output under the stage's own key, and the kernel — and only
        // the kernel — flips to a hit while its tree stays absent.
        let store = ArtifactStore::open(&store_root).unwrap();
        let sig = rk1.kernel_keys().output.signature();
        let deb = tmp.path().join("linux-image.deb");
        std::fs::write(&deb, b"deb").unwrap();
        store
            .put("kernel", sig.as_str(), &[("image_deb", &deb)])
            .unwrap();

        let hit = rk1.plan(&work, Some(&store_root));
        assert_eq!(of(&hit, "kernel").artifact, ArtifactStatus::Hit);
        assert_eq!(of(&hit, "kernel").status, NodeStatus::Absent);
        assert!(hit
            .iter()
            .filter(|n| n.node != "kernel")
            .all(|n| n.artifact == ArtifactStatus::Miss));

        // The keys are the ones the store is asked by, and they are the same with the
        // store off: a liveness sweep reads them with no store verdict at all.
        let key = StoreKey {
            node: "kernel".into(),
            signature: sig.as_str().to_string(),
        };
        assert_eq!(of(&hit, "kernel").keys, [key]);
        assert_eq!(of(&off, "kernel").keys, of(&hit, "kernel").keys);
    }

    /// A driver that ships firmware restores two packages, so it is a hit only when the
    /// store has both. Its modules follow the kernel they link to, and an edited device
    /// tree is another kernel package but the same kernel to link to.
    #[test]
    fn a_module_node_has_both_its_packages_keys_and_follows_the_kernel() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h96 = Fixture::of("h96-max-m9/media-accel");
        let k = &h96.build.image.as_ref().unwrap().device_kmods[0];
        let (modules, firmware) = (kmod::node_name(&k.name), kmod::firmware_node_name(&k.name));
        let store_root = tmp.path().join("store");
        let store = ArtifactStore::open(&store_root).unwrap();
        let deb = tmp.path().join("one.deb");
        std::fs::write(&deb, b"deb").unwrap();

        let base = h96.plan(tmp.path(), Some(&store_root));
        let keys = of(&base, &modules).keys.clone();
        assert_eq!(
            keys.iter().map(|k| k.node.as_str()).collect::<Vec<_>>(),
            [modules.as_str(), firmware.as_str()]
        );
        for (key, then) in keys.iter().zip([ArtifactStatus::Miss, ArtifactStatus::Hit]) {
            store
                .put(&key.node, &key.signature, &[("deb", &deb)])
                .unwrap();
            let plan = h96.plan(tmp.path(), Some(&store_root));
            assert_eq!(of(&plan, &modules).artifact, then);
        }

        // Which of the kernel's key and the module's an edit moves.
        let moved = |h96: &Fixture| {
            let plan = h96.plan(tmp.path(), None);
            ["kernel", &modules].map(|node| of(&plan, node).keys[0] != of(&base, node).keys[0])
        };
        let edited = tmp.path().join("edited");
        std::fs::write(&edited, "edited\n").unwrap();
        let dts = std::mem::replace(&mut h96.device_dts[0], edited.clone());
        assert_eq!(moved(&h96), [true, false]);
        h96.device_dts[0] = dts;
        let fragment = std::mem::replace(&mut h96.fragments[0], edited);
        assert_eq!(moved(&h96), [true, true]);
        h96.fragments[0] = fragment;
        assert_eq!(moved(&h96), [false, false]);
        h96.lock.kernel.as_mut().unwrap().revision += 1;
        assert_eq!(moved(&h96), [true, true]);
    }

    /// A lock without a pin the build needs is an error, as it is for the build. It is not
    /// a node left out of the answer.
    #[test]
    fn a_missing_pin_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h96 = Fixture::of("h96-max-m9/media-accel");
        h96.lock.kmods.clear();
        assert!(plan_nodes(&h96.inputs(tmp.path(), None)).is_err());
    }
}
