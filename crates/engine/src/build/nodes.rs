//! Which compile nodes a build has.
//!
//! One node is one kind of source tree a build compiles. Whether a build has it follows
//! from the resolved axes alone: the kernel's flavor, the boot method, the selected
//! features. [`nodes`] is the one place that is decided, and it has three readers. A stage
//! reads what it compiles through the accessor here. [`plan`](crate::plan) predicts
//! exactly the nodes this lists. A caller that offers a stage by name takes the reason it
//! is absent from [`Node::why_absent`].
//!
//! Pure: it reads the resolution and nothing else.

use crate::error::EngineError;
use boot2deb_core::model::{
    App, ResolvedCompiledKernel, ResolvedKmod, ResolvedRkbinBoot, TfaSource,
};
use boot2deb_core::{ResolvedBuild, ResolvedImage};

/// One kind of compile node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// The kernel ([`kernel`](super::kernel)).
    Kernel,
    /// The board's out-of-tree modules ([`kmod`](super::kmod)).
    Kmod,
    /// The Trusted Firmware-A BL31 ([`tfa`](super::tfa)).
    Tfa,
    /// The bootloader ([`uboot`](super::uboot)).
    Uboot,
    /// The SoC's media libraries ([`userspace`](super::userspace)).
    Userspace,
    /// The `ffmpeg-rk` package ([`ffmpeg`](super::ffmpeg)).
    Ffmpeg,
    /// The applications the features compile ([`app`](super::app)).
    App,
}

impl NodeKind {
    /// Every kind, in build order: a node comes after each one it reads the output of.
    pub const ALL: [NodeKind; 7] = [
        NodeKind::Kernel,
        NodeKind::Kmod,
        NodeKind::Tfa,
        NodeKind::Uboot,
        NodeKind::Userspace,
        NodeKind::Ffmpeg,
        NodeKind::App,
    ];

    /// The node's name, as `--stage` and the artifact store spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            NodeKind::Kernel => "kernel",
            NodeKind::Kmod => "kmod",
            NodeKind::Tfa => "tfa",
            NodeKind::Uboot => "uboot",
            NodeKind::Userspace => "userspace",
            NodeKind::Ffmpeg => "ffmpeg",
            NodeKind::App => "app",
        }
    }

    /// The error of a stage run for a build that has no such node, for the reason `why`.
    pub(crate) fn not_applicable(self, why: &'static str) -> EngineError {
        EngineError::StageNotApplicable {
            stage: self.as_str(),
            why,
        }
    }
}

/// One compile node of a build, present or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// Which node.
    pub kind: NodeKind,
    /// Why the build does not have it, as a clause that follows "this build has no
    /// `<kind>` stage:", or `None` where it has.
    pub why_absent: Option<&'static str>,
}

impl Node {
    /// Whether the build compiles this node.
    pub fn applies(&self) -> bool {
        self.why_absent.is_none()
    }
}

/// Every compile node of `build` in build order, the ones it does not have included.
pub fn nodes(build: &ResolvedBuild) -> Vec<Node> {
    NodeKind::ALL
        .into_iter()
        .map(|kind| node(build, kind))
        .collect()
}

/// One node of `build`.
pub fn node(build: &ResolvedBuild, kind: NodeKind) -> Node {
    let why_absent = match kind {
        NodeKind::Kernel => kernel(build).err(),
        NodeKind::Kmod => kmods(build).err(),
        NodeKind::Tfa => tfa(build).err(),
        NodeKind::Uboot => uboot(build).err(),
        NodeKind::Userspace | NodeKind::Ffmpeg => media_accel(build).err(),
        NodeKind::App => apps(build).err(),
    };
    Node { kind, why_absent }
}

/// Why a build that produces no image has none of an image's nodes.
const NO_IMAGE: &str = "this build produces no image, only a bootloader";

/// The compiled kernel, or why the build has none.
pub(crate) fn kernel(build: &ResolvedBuild) -> Result<&ResolvedCompiledKernel, &'static str> {
    build
        .image
        .as_ref()
        .ok_or(NO_IMAGE)?
        .kernel
        .compiled()
        .ok_or(
            "its kernel is a distribution package installed from the mirror, so there is no \
         kernel source tree",
        )
}

/// The board's out-of-tree modules, or why the build compiles none.
pub(crate) fn kmods(build: &ResolvedBuild) -> Result<&[ResolvedKmod], &'static str> {
    // A module is compiled against a kernel tree, so a build without one has no module
    // node either.
    kernel(build)?;
    match build.image.as_ref().map(|i| i.device_kmods.as_slice()) {
        Some(kmods) if !kmods.is_empty() => Ok(kmods),
        _ => Err("this board declares no out-of-tree kernel modules"),
    }
}

/// The boot method that builds a bootloader, or why the build has none.
pub(crate) fn uboot(build: &ResolvedBuild) -> Result<&ResolvedRkbinBoot, &'static str> {
    build
        .rkbin_boot()
        .ok_or("this board's boot method builds no bootloader, because its firmware is its own")
}

/// The Trusted Firmware-A source, or why the build compiles none.
pub(crate) fn tfa(build: &ResolvedBuild) -> Result<&TfaSource, &'static str> {
    uboot(build)?
        .bl31
        .tfa()
        .ok_or("this build packs the rkbin BL31, a prebuilt file that is not compiled")
}

/// The image whose features select the media stack, or why the build has no such stack.
/// The userspace and ffmpeg nodes are both part of it, so a build has both or neither.
pub(crate) fn media_accel(build: &ResolvedBuild) -> Result<&ResolvedImage, &'static str> {
    build
        .image
        .as_ref()
        .ok_or(NO_IMAGE)
        .and_then(|image| match image.ffmpeg {
            Some(_) => Ok(image),
            None => Err("no selected feature requires the media-accel stack"),
        })
}

/// The applications compiled from source, or why the build has none.
pub(crate) fn apps(build: &ResolvedBuild) -> Result<&[App], &'static str> {
    match build.image.as_ref().ok_or(NO_IMAGE)?.apps.as_slice() {
        [] => Err("no selected feature compiles an application from source"),
        apps => Ok(apps),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_of, repo_root, RK1_MEDIA_ACCEL};

    fn present(recipe: &str) -> Vec<&'static str> {
        nodes(&build_of(recipe))
            .iter()
            .filter(|n| n.applies())
            .map(|n| n.kind.as_str())
            .collect()
    }

    /// One recipe per shape a build takes, since every caller reads the set here.
    #[test]
    fn the_nodes_follow_the_resolved_axes() {
        assert_eq!(
            present(RK1_MEDIA_ACCEL),
            ["kernel", "uboot", "userspace", "ffmpeg"]
        );
        assert_eq!(present("turing-rk1/forky"), ["kernel", "uboot"]);
        // A driver out of tree, and BL31 from source.
        assert_eq!(
            present("h96-max-m9/media-accel"),
            ["kernel", "kmod", "tfa", "uboot", "userspace", "ffmpeg"]
        );
        // Bootloader only, with the rkbin BL31.
        assert_eq!(present("h96-max-m9/util"), ["uboot"]);
        // Debian's kernel, on firmware of the board's own.
        assert!(present("asus-c201/forky").is_empty());
    }

    /// The two media nodes come and go together, which [`media_accel`] relies on.
    #[test]
    fn a_shipped_image_has_ffmpeg_exactly_when_it_has_userspace_trees() {
        for recipe in repo_root().list_recipes().unwrap() {
            if let Some(image) = build_of(&recipe).image {
                assert_eq!(
                    image.ffmpeg.is_some(),
                    !image.userspace.is_empty(),
                    "{recipe}"
                );
            }
        }
    }

    #[test]
    fn an_absent_node_says_why() {
        let build = build_of("h96-max-m9/util");
        assert_eq!(node(&build, NodeKind::Kernel).why_absent, Some(NO_IMAGE));
        assert!(node(&build, NodeKind::Tfa)
            .why_absent
            .is_some_and(|why| why.contains("rkbin BL31")));
    }
}
