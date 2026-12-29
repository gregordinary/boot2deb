//! `why-rebuild`: explain, per compile node, what the next `build` will actually redo:
//!
//! - Whether it reuses or rebuilds the cached source tree.
//! - Which pinned inputs changed, if it will rebuild.
//! - Whether the durable artifact cache lets it skip the compile entirely.
//!
//! A lock that the config tree has moved away from is refused with the error `build` gives,
//! since that build would redo nothing.
//!
//! Offline. It reads the lock, the on-disk build stamps, and the artifact store's
//! directory listing. It runs no build, and touches no network or hardware.

use crate::args::WhyRebuildArgs;
use crate::config::{PinnedBuild, Staleness};
use crate::render::{print_columns, print_json};
use crate::sandboxes;
use crate::workdir::WorkDir;
use boot2deb_core::assets::BuildAssets;
use boot2deb_core::lock::{Lock, SnapshotMode};
use boot2deb_core::model::{Overrides, ResolvedBuild, UserspaceTree};
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::build::BuildEnv;
use boot2deb_engine::plan::{self, ArtifactStatus, NodePlan, NodeStatus};
use serde_json::json;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The build a prediction is about: the choices a `build` run makes that move the
/// compile nodes' keys, beyond what the lock and the resolution already fix.
pub(crate) struct PredictOptions<'a> {
    /// The work dir whose stamped trees the Tier-1 verdict reads.
    pub(crate) work_dir: &'a WorkDir,
    /// The userspace trees the build compiles, from [`PinnedBuild::userspace`].
    pub(crate) userspace: &'a [UserspaceTree],
    /// The co-dev `--patches-path` checkout, when the build uses one.
    pub(crate) patches_path: Option<&'a Path>,
    /// The artifact store the build restores from, or `None` under
    /// `--no-artifact-cache`.
    pub(crate) artifact_store: Option<PathBuf>,
}

/// Predicts both cache decisions for the compile nodes of one lock's builds.
///
/// The one place a prediction is assembled. `why-rebuild` explains its answer, and
/// `clean --artifacts` reads the store keys off it to decide which entries some lock
/// still uses. Both therefore ask exactly the question a `build` asks, under the
/// same environment it composes.
///
/// What every build of the lock shares is found once, in [`new`](Self::new): the files of
/// the config tree, and the host. A caller that asks about several builds of one lock pays
/// for it once.
pub(crate) struct Predictor<'a> {
    lock: &'a Lock,
    build: &'a ResolvedBuild,
    /// The signatures fold the contents of the kconfig fragments, the board's device-tree
    /// sources and the modules' local patches, so an edit to any of them is reported as a
    /// rebuild and not a reuse.
    assets: BuildAssets,
    preflight: boot2deb_engine::Preflight,
    toolchain: boot2deb_engine::toolchain::HostToolchain,
}

impl<'a> Predictor<'a> {
    /// Predict builds of `pinned`.
    ///
    /// # Errors
    ///
    /// A file that a layer names and no config root has: a fragment, a device-tree source
    /// or a module's local patch.
    pub(crate) fn new(root: &ConfigRoot, pinned: &'a PinnedBuild) -> Result<Self> {
        let preflight = boot2deb_engine::preflight(pinned.build.arch);
        Ok(Self {
            lock: &pinned.lock,
            build: &pinned.build,
            assets: BuildAssets::resolve(root, &pinned.build)?,
            toolchain: sandboxes::host_toolchain(&pinned.build, &preflight),
            preflight,
        })
    }

    /// The [`BuildEnv`] a build with `--snapshot` set to `snapshot` assembles, because the
    /// output signatures fold it.
    ///
    /// Every root's identity is *derived* from the arch, suite and mirror list rather
    /// than probed, so the prediction needs nothing provisioned and stays offline. The
    /// only probe left is the `qemu-user` interpreter, which is a read of the kernel's
    /// binfmt registration and a digest of the file it points to — no network.
    ///
    /// # Errors
    ///
    /// A mode that needs a snapshot, for a lock that captured none.
    pub(crate) fn env(&self, snapshot: Option<SnapshotMode>) -> Result<BuildEnv> {
        let archive = sandboxes::archive_for(self.build, Some(self.lock), snapshot)?;
        Ok(sandboxes::build_env(
            self.build,
            // An unmodelled host arch has no root, so it derives no identity; the
            // prediction then reports rebuilds it cannot rule out, which is the fail-safe
            // direction, and the build itself refuses such a host outright.
            self.preflight.host.debian_arch(),
            &archive,
            &sandboxes::host_archive(self.build, &archive)?,
            &self.toolchain,
            // Not folded into any signature (a build whose output depends on its job
            // count has a bug), so the prediction need not know the build's `--jobs`.
            None,
        ))
    }

    /// Both cache decisions for every compile node of the build `opts` describes, under
    /// `env` from [`env`](Self::env).
    ///
    /// # Errors
    ///
    /// An input of a stage's key that cannot be read, such as a fragment.
    pub(crate) fn nodes(&self, env: &BuildEnv, opts: &PredictOptions) -> Result<Vec<NodePlan>> {
        Ok(plan::plan_nodes(&plan::PlanInputs {
            lock: self.lock,
            work_dir: opts.work_dir,
            patches_dev: opts.patches_path,
            userspace: opts.userspace,
            device_dts: &self.assets.device_dts,
            kmod_local_patches: &self.assets.kmod_local_patches,
            build: self.build,
            env,
            fragments: &self.assets.fragments,
            artifact_store: opts.artifact_store.as_deref(),
            // An app's key folds the SDK tarball this host runs. A host with no Debian
            // name has no tarball either, and no app node matches then, as for a build.
            host_arch: self.preflight.host.debian_arch().unwrap_or_default(),
        })?)
    }
}

/// Run `why-rebuild <recipe>`.
pub(crate) fn run(
    root: &ConfigRoot,
    point: BuildPoint,
    args: WhyRebuildArgs,
    json_out: bool,
) -> Result<()> {
    // A build of a stale lock redoes nothing: it stops here, and so does the answer.
    let pinned = PinnedBuild::load(root, point, &Overrides::default(), Staleness::Enforce)?;
    let recipe = pinned.reference.as_str();
    let work_dir = WorkDir::of(root, recipe, args.work.work_dir);
    let cache_disabled = args.artifact_cache.no_artifact_cache;
    let predictor = Predictor::new(root, &pinned)?;
    let nodes = predictor.nodes(
        &predictor.env(args.snapshot.snapshot)?,
        &PredictOptions {
            work_dir: &work_dir,
            userspace: &pinned.userspace(&args.userspace.userspace)?,
            patches_path: args.patches_path.as_deref(),
            artifact_store: (!cache_disabled).then(|| crate::config::artifact_cache(root)),
        },
    )?;
    let freshness = crate::builder::freshness(root);
    if json_out {
        let builder = freshness.note().map(|note| {
            json!({
                "verdict": builder_verb(&freshness),
                "note": note,
            })
        });
        // An empty `nodes` array is the answer for a recipe that compiles nothing.
        return print_json(&json!({
            "recipe": recipe,
            "work_dir": &*work_dir,
            "builder": builder,
            "nodes": nodes.iter().map(node_json).collect::<Vec<_>>(),
        }));
    }

    println!("why-rebuild {recipe} (work {})", work_dir.display());
    // The builder leads, because it is the one input that governs every node at once
    // and the only one a build will refuse to proceed on. It is not a compile node —
    // nothing here is cached or restored — so it sits above the list rather than in it.
    // An installed binary run against a config tree raises no question, and has no row.
    let mut rows: Vec<Vec<String>> = Vec::new();
    if let Some(note) = freshness.note() {
        rows.push(row("builder", builder_verb(&freshness), &note, ""));
    }
    // A recipe can legitimately have no compile nodes at all — a board that installs
    // Debian's kernel and boots its own firmware compiles nothing, so there is nothing
    // to rebuild. Say that, rather than printing an empty list that reads as a bug.
    if nodes.is_empty() {
        print_columns(&rows);
        println!(
            "  this recipe compiles nothing from source (the kernel is a distro package \
             and the boot method builds no bootloader), so it has no compile nodes to \
             reuse or rebuild. Its rootfs is keyed on the live package solve."
        );
        return Ok(());
    }
    for node in &nodes {
        let verb = tree_verb(&node.status);
        let reason = match &node.status {
            NodeStatus::Absent => "no previous build".to_string(),
            NodeStatus::Unstamped => "tree present but not stamped".to_string(),
            NodeStatus::Reuse => String::new(),
            NodeStatus::Rebuild(changes) if changes.is_empty() => "build logic changed".to_string(),
            NodeStatus::Rebuild(changes) => changes
                .iter()
                .map(|c| c.summary())
                .collect::<Vec<_>>()
                .join(", "),
        };
        // The artifact verdict leads the line when it is a hit, because it overrides
        // everything else about the node: the tree decision costs a clone, the compile
        // it skips costs tens of minutes.
        let tier2 = match node.artifact {
            ArtifactStatus::Hit => "[artifact cache hit — compile skipped]",
            ArtifactStatus::Miss | ArtifactStatus::Disabled => "",
        };
        rows.push(row(&node.node, verb, &reason, tier2));
    }
    print_columns(&rows);
    println!("{}", scope_note(&nodes, cache_disabled));
    Ok(())
}

/// One line of the listing: what it is about, the verdict, then why and what the artifact
/// cache does, where there is something to say.
fn row(name: &str, verb: &str, reason: &str, tier2: &str) -> Vec<String> {
    let mut detail = Vec::new();
    if !reason.is_empty() {
        detail.push(format!("({reason})"));
    }
    if !tier2.is_empty() {
        detail.push(tier2.to_string());
    }
    vec![format!("  {name}"), verb.to_string(), detail.join("  ")]
}

/// What the builder's state does to the next build. A stale one *blocks* it, where a node
/// only rebuilds: "rebuild" here would read as "compiles the kernel again".
fn builder_verb(freshness: &crate::builder::Freshness) -> &'static str {
    if freshness.is_stale() {
        "blocks"
    } else {
        "warns"
    }
}

/// The verb a node's tree verdict reads as: what the next `build` does with the tree.
/// Shared by the table and the JSON form, so the two cannot name one verdict two ways.
fn tree_verb(status: &NodeStatus) -> &'static str {
    match status {
        NodeStatus::Absent => "build",
        NodeStatus::Unstamped | NodeStatus::Rebuild(_) => "rebuild",
        NodeStatus::Reuse => "reuse",
    }
}

/// The artifact-cache verdict's token in the JSON form.
fn artifact_token(status: ArtifactStatus) -> &'static str {
    match status {
        ArtifactStatus::Hit => "hit",
        ArtifactStatus::Miss => "miss",
        ArtifactStatus::Disabled => "disabled",
    }
}

/// One node as a JSON object: both verdicts, what moved, and the store keys the
/// node's restore reads. The keys are what a caller compares against the store's own
/// listing, so they are given whole rather than shortened.
fn node_json(node: &NodePlan) -> serde_json::Value {
    let changes: Vec<String> = match &node.status {
        NodeStatus::Rebuild(changes) => changes.iter().map(|c| c.summary()).collect(),
        _ => Vec::new(),
    };
    json!({
        "node": node.node,
        "tree": node.tree,
        "tree_status": tree_verb(&node.status),
        "unstamped": matches!(node.status, NodeStatus::Unstamped),
        "changes": changes,
        "artifact": artifact_token(node.artifact),
        "keys": node
            .keys
            .iter()
            .map(|k| json!({"node": k.node, "signature": k.signature}))
            .collect::<Vec<_>>(),
    })
}

/// The closing scope note: what each verdict above does and does not cover.
///
/// The two caches answer different questions, and conflating them misleads in the
/// expensive direction — a node can rebuild its tree and still compile nothing. So
/// the note states what the tree verdict governs, what the artifact cache governs,
/// and the one node neither predicts.
///
/// Pure, so it is unit-testable.
fn scope_note(nodes: &[NodePlan], cache_disabled: bool) -> String {
    let mut s = String::from(
        "note: the per-node verdict is the *source tree*: whether the clone and patch \
         run again.\n      The compile itself is governed by the artifact cache",
    );
    if cache_disabled {
        s.push_str(
            ", which --no-artifact-cache\n      turns off — so every node above \
             recompiles. Drop the flag to see what would be restored.",
        );
    } else {
        let hits = nodes
            .iter()
            .filter(|n| n.artifact == ArtifactStatus::Hit)
            .count();
        s.push_str(&format!(
            " (<root>/cache/artifacts, keyed on\n      each node's full inputs): \
             {hits} of {} node(s) would restore stored `.deb`s and skip\n      \
             compiling. That store is shared across work dirs; `boot2deb clean\n      \
             --artifacts` prunes it to what the locks still reach.",
            nodes.len()
        ));
    }
    s.push_str(
        "\n      The rootfs is predicted by neither: its cache keys on the live package solve.",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_engine::build::NodeKind;

    fn node(name: &str, artifact: ArtifactStatus) -> NodePlan {
        NodePlan {
            node: name.into(),
            kind: NodeKind::Kernel,
            sources: Vec::new(),
            tree: PathBuf::from("/w").join(name),
            status: NodeStatus::Reuse,
            artifact,
            keys: Vec::new(),
        }
    }

    #[test]
    fn the_json_node_contains_both_verdicts_and_the_full_store_keys() {
        let mut n = node("kmod:aic8800", ArtifactStatus::Miss);
        n.status = NodeStatus::Unstamped;
        n.keys = vec![
            boot2deb_engine::artstore::StoreKey {
                node: "kmod:aic8800".into(),
                signature: "a".repeat(64),
            },
            boot2deb_engine::artstore::StoreKey {
                node: "kmod-fw:aic8800".into(),
                signature: "b".repeat(64),
            },
        ];
        let v = node_json(&n);
        assert_eq!(v["tree_status"], "rebuild");
        assert_eq!(v["unstamped"], true);
        assert_eq!(v["artifact"], "miss");
        // Whole signatures: a caller matches them against the store's directory names.
        assert_eq!(v["keys"][1]["node"], "kmod-fw:aic8800");
        assert_eq!(v["keys"][1]["signature"], "b".repeat(64));
    }

    #[test]
    fn the_scope_note_counts_the_compiles_the_cache_would_skip() {
        let nodes = [
            node("kernel", ArtifactStatus::Hit),
            node("uboot", ArtifactStatus::Miss),
        ];
        let s = scope_note(&nodes, false);
        assert!(s.contains("1 of 2 node(s) would restore"), "{s}");
        // And it never repeats the claim the review found wrong — that the compile
        // step always re-runs.
        assert!(!s.contains("always re-runs"), "{s}");
    }

    #[test]
    fn disabling_the_cache_is_reported_as_the_reason_nothing_restores() {
        let s = scope_note(&[node("kernel", ArtifactStatus::Disabled)], true);
        assert!(s.contains("--no-artifact-cache"), "{s}");
        assert!(s.contains("every node above recompiles"), "{s}");
        assert!(!s.contains("would restore"), "{s}");
    }
}
