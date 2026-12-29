//! Fetch the sources a build is going to compile before its first stage, all at once.
//!
//! The stages run one after another, and each would wait for its own source. Which nodes
//! compile is the prediction `why-rebuild` prints ([`Predictor`]), made under the build's
//! own environment.
//!
//! This only fills the [source cache](sources_cache). A stage that finds its source missing
//! there fetches it, so a node this leaves out costs time and nothing else.

use crate::args::{BuildArgs, StageArg};
use crate::commands::why_rebuild::{PredictOptions, Predictor};
use crate::config::{git_pins, sources_cache, PinnedBuild};
use boot2deb_core::pins::PinKind;
use boot2deb_core::ConfigRoot;
use boot2deb_engine::build::{BuildEnv, NodeKind};
use boot2deb_engine::git::PinnedTree;
use boot2deb_engine::plan::{ArtifactStatus, NodePlan, NodeStatus};
use boot2deb_engine::{srcfetch, EventSink};

/// Fetch what the stages `args` selects will compile from and the source cache lacks. The
/// build is the one of `pinned` that `opts` describes, under `env`.
///
/// # Errors
///
/// A source that cannot be fetched, which the stage that needs it would stop at too.
pub(crate) fn run(
    root: &ConfigRoot,
    pinned: &PinnedBuild,
    args: &BuildArgs,
    opts: &PredictOptions,
    env: &BuildEnv,
    sink: &dyn EventSink,
) -> Result<(), Box<dyn std::error::Error>> {
    if matches!(args.stage, StageArg::Rootfs | StageArg::Image) {
        return Ok(());
    }
    // The prediction reads the inputs of every node, and this run can be of one stage. A
    // file that another stage lacks is no reason to stop, and a stage reports its own.
    let predictor = Predictor::new(root, pinned);
    let Ok(plan) = predictor.and_then(|predictor| predictor.nodes(env, opts)) else {
        return Ok(());
    };
    let rows = git_pins(&pinned.lock);
    let mut sources = Vec::new();
    for node in needing_source(&plan, args.stage) {
        for row in rows.iter().filter(|row| node.sources.contains(&row.kind)) {
            let Some((url, commit)) = row.git() else {
                continue;
            };
            // A tree that has the commit is reset in place. An app's is always made anew.
            if node.kind != NodeKind::App && srcfetch::has_commit(&node.tree, commit) {
                continue;
            }
            let url = override_of(args, &row.kind).unwrap_or(url);
            sources.push((what(&row.kind), url, row.reference.as_str(), commit));
        }
    }
    let pins: Vec<PinnedTree> = sources
        .iter()
        .map(|(what, url, reference, commit)| PinnedTree {
            what,
            url,
            reference,
            commit,
        })
        .collect();
    Ok(srcfetch::prefetch(&pins, &sources_cache(root), sink)?)
}

/// The nodes of `plan` whose source tree a run of `stage` has to make or bring up to date.
fn needing_source(plan: &[NodePlan], stage: StageArg) -> Vec<&NodePlan> {
    let compiles = |kind| {
        plan.iter()
            .any(|n| n.kind == kind && n.artifact != ArtifactStatus::Hit)
    };
    let runs = |kind| {
        stage == StageArg::All
            || match kind {
                NodeKind::Kernel => stage == StageArg::Kernel,
                NodeKind::Kmod => stage == StageArg::Kmod,
                NodeKind::Tfa | NodeKind::Uboot => stage == StageArg::Uboot,
                NodeKind::Userspace => stage == StageArg::Userspace,
                NodeKind::Ffmpeg => stage == StageArg::Ffmpeg,
                NodeKind::App => stage == StageArg::App,
            }
    };
    let needed = |node: &NodePlan| {
        let compiled = runs(node.kind) && node.artifact != ArtifactStatus::Hit;
        match node.kind {
            // The device tree comes from the kernel tree and from no cache, and a module is
            // built against that tree even where the kernel's own packages are restored.
            NodeKind::Kernel => {
                compiled
                    || stage == StageArg::Dtb
                    || (runs(NodeKind::Kmod) && compiles(NodeKind::Kmod))
            }
            // Its BL31 is only an input of u-boot, which can be restored whole.
            NodeKind::Tfa => compiled && compiles(NodeKind::Uboot),
            _ => compiled,
        }
    };
    plan.iter()
        .filter(|node| node.status != NodeStatus::Reuse && needed(node))
        .collect()
}

/// The `--*-src` this run gives for the source `kind`, if any.
fn override_of<'a>(args: &'a BuildArgs, kind: &PinKind) -> Option<&'a str> {
    fn named<'a>(sources: &'a [(String, String)], name: &str) -> Option<&'a str> {
        let (_, source) = sources.iter().find(|(n, _)| n == name)?;
        Some(source)
    }
    match kind {
        PinKind::Kernel => args.sources.kernel.kernel_src.as_deref(),
        PinKind::Uboot => args.sources.uboot_src.as_deref(),
        PinKind::Tfa => args.tfa_src.as_deref(),
        PinKind::FfmpegBase => args.sources.ffmpeg_base_src.as_deref(),
        PinKind::Kmod(name) => named(&args.kmod_srcs, name),
        PinKind::Userspace(name) => named(&args.sources.userspace_srcs, name),
        _ => None,
    }
}

/// The source as its stage calls it, which an error about an unreachable commit takes the
/// flag it suggests from.
fn what(kind: &PinKind) -> String {
    match kind {
        PinKind::Tfa => "TF-A".into(),
        PinKind::FfmpegBase => "ffmpeg base".into(),
        PinKind::Kmod(name) => format!("kmod {name}"),
        PinKind::Userspace(name) => format!("userspace {name}"),
        PinKind::App(name) => format!("app {name}"),
        PinKind::AppPackaging(name) => format!("app {name} packaging"),
        other => other.label(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Staleness;
    use crate::workdir::WorkDir;
    use boot2deb_core::model::Overrides;
    use boot2deb_core::BuildPoint;
    use std::path::PathBuf;

    /// A plan of one node per kind, `(kind, restored)`, none of them with a tree.
    fn plan(nodes: &[(NodeKind, bool)]) -> Vec<NodePlan> {
        let node = |&(kind, restored): &(NodeKind, bool)| NodePlan {
            node: kind.as_str().into(),
            kind,
            sources: Vec::new(),
            tree: PathBuf::from("/w").join(kind.as_str()),
            status: NodeStatus::Absent,
            artifact: if restored {
                ArtifactStatus::Hit
            } else {
                ArtifactStatus::Miss
            },
            keys: Vec::new(),
        };
        nodes.iter().map(node).collect()
    }

    fn needed(plan: &[NodePlan], stage: StageArg) -> Vec<&'static str> {
        needing_source(plan, stage)
            .iter()
            .map(|n| n.kind.as_str())
            .collect()
    }

    #[test]
    fn only_the_nodes_that_compile_need_their_source() {
        use NodeKind::*;
        let cold = plan(&NodeKind::ALL.map(|kind| (kind, false)));
        assert_eq!(needed(&cold, StageArg::All).len(), NodeKind::ALL.len());
        assert_eq!(needed(&cold, StageArg::Kernel), ["kernel"]);
        assert_eq!(needed(&cold, StageArg::Kmod), ["kernel", "kmod"]);
        assert_eq!(needed(&cold, StageArg::Uboot), ["tfa", "uboot"]);
        assert_eq!(needed(&cold, StageArg::Ffmpeg), ["ffmpeg"]);

        let warm = plan(&NodeKind::ALL.map(|kind| (kind, true)));
        assert!(needed(&warm, StageArg::All).is_empty());
        assert_eq!(needed(&warm, StageArg::Dtb), ["kernel"]);

        // A module needs the kernel's tree, and a restored u-boot no BL31.
        let mixed = plan(&[(Kernel, true), (Kmod, false), (Tfa, false), (Uboot, true)]);
        assert_eq!(needed(&mixed, StageArg::All), ["kernel", "kmod"]);
        assert!(needed(&mixed, StageArg::Kernel).is_empty());

        let mut reused = plan(&[(Kernel, false)]);
        reused[0].status = NodeStatus::Reuse;
        assert!(needed(&reused, StageArg::All).is_empty());
    }

    /// Every source of a node is a row of the lock, for a recipe with each kind of node.
    #[test]
    fn a_planned_nodes_sources_are_rows_of_its_lock() {
        let root = crate::testsupport::repo_root();
        for recipe in [
            "h96-max-m9/media-accel",
            "turing-rk1/forky+media-accel-rockchip+jellyfin+jellyfin-v4l2request+vulkan+avs-decode",
        ] {
            let point = BuildPoint::parse(recipe).unwrap();
            let pinned =
                PinnedBuild::load(&root, point, &Overrides::default(), Staleness::Enforce).unwrap();
            let predictor = Predictor::new(&root, &pinned).unwrap();
            let opts = PredictOptions {
                work_dir: &WorkDir::at("/nonexistent".into()),
                userspace: &pinned.userspace(&[]).unwrap(),
                patches_path: None,
                artifact_store: None,
            };
            let rows = git_pins(&pinned.lock);
            let plan = predictor
                .nodes(&predictor.env(None).unwrap(), &opts)
                .unwrap();
            assert!(!plan.is_empty());
            for source in plan.iter().flat_map(|node| &node.sources) {
                assert!(
                    rows.iter().any(|r| &r.kind == source && r.git().is_some()),
                    "{recipe}: {source}"
                );
            }
        }
    }
}
