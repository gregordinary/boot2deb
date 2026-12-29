//! Re-pin ref selection — which git ref an `update` pins for each source.
//!
//! [`Refs::choose`] makes the choice for a whole build. The inputs are the caller's
//! flags, the previous lock, and the refs the config declares.
//!
//! Pure: a three-way choice over strings, no network and no I/O. Resolving the
//! chosen refs to commits is the engine's job.
//!
//! The config layers declare a *constraint* (`uboot_ref = "v2026.07"`,
//! `[userspace.mpp] ref = "v1.5.0-…"`) and the lock records the *exact pin*. Editing
//! a constraint is an authored decision that must reach every recipe on the next
//! `update`. Otherwise a bump committed to `boot-methods/` leaves the boards that
//! already have locks silently behind. So the config's ref is what an omitted flag
//! takes.
//!
//! The exception is a lock pinned to a bare commit sha, which no config layer can
//! author. A 40-hex ref only ever arrives through an explicit `--<tree>-ref`, so it
//! is a deliberate hand-pin. Re-reading the constraint over it would discard the
//! operator's choice and float the tree back to a branch tip.
//!
//! Those pins are left alone. [`PinForm`](crate::sources::PinForm) draws the same
//! named-ref/bare-commit line for durability.
//!
//! Two sources differ. The kernel's config contains a `track` rather than a concrete ref,
//! so its ref is inherited from the lock. An application's is its feature's to say: it has
//! no flag, and a lock's bare commit is not kept over it.

use crate::error::ConfigError;
use crate::lock::Lock;
use crate::model::{AppBuild, ResolvedBuild};
use crate::pins::PinKind;
use crate::sources::is_full_sha;

/// The ref to pin for each source of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refs {
    refs: Vec<(PinKind, String)>,
    /// Each source that moved because a config constraint did, as `u-boot v1 -> v2`. The
    /// caller reports them, since the move otherwise reads as a no-op re-pin until someone
    /// reads the lock diff.
    pub bumps: Vec<String>,
}

impl Refs {
    /// Choose the refs of `build` from `flags`, its config, and `prev`, the lock it
    /// replaces.
    ///
    /// `flags` has the refs the caller was given, each for its source. One for a source
    /// the build does not have is ignored. `recipe` is for the error.
    ///
    /// The `patches` repository and the firmware repositories are not among them. The one
    /// is pinned at a local checkout's `HEAD`, and the others keep the lock's commit.
    ///
    /// # Errors
    ///
    /// [`ConfigError::NoKernelRef`] for a compiled kernel with no flag and no lock to take
    /// a ref from.
    pub fn choose(
        recipe: &str,
        build: &ResolvedBuild,
        flags: &[(PinKind, String)],
        prev: Option<&Lock>,
    ) -> Result<Self, ConfigError> {
        let locked: Vec<(PinKind, String)> = prev
            .iter()
            .flat_map(|lock| lock.source_pins())
            .map(|pin| (pin.kind, pin.reference))
            .collect();
        let of = |refs: &[(PinKind, String)], kind: &PinKind| {
            let found = refs.iter().find(|(k, _)| k == kind);
            found.map(|(_, reference)| reference.clone())
        };
        let mut chosen = Refs {
            refs: Vec::new(),
            bumps: Vec::new(),
        };
        if build.compiles_kernel() {
            let kernel = of(flags, &PinKind::Kernel)
                .or_else(|| of(&locked, &PinKind::Kernel))
                .ok_or_else(|| ConfigError::NoKernelRef {
                    recipe: recipe.to_string(),
                })?;
            chosen.refs.push((PinKind::Kernel, kernel));
        }
        for (kind, configured) in configured_refs(build) {
            let locked = of(&locked, &kind);
            let locked = locked.as_deref();
            let reference = pick_ref(of(flags, &kind), locked, configured);
            if is_config_bump(locked, &reference, configured) {
                let from = locked.unwrap_or_default();
                chosen.bumps.push(format!("{kind} {from} -> {reference}"));
            }
            chosen.refs.push((kind, reference));
        }
        for app in build.image.iter().flat_map(|i| &i.apps) {
            let AppBuild::DotnetDeb(dotnet) = &app.build;
            let packaging = PinKind::AppPackaging(app.name.clone());
            chosen.refs.extend([
                (PinKind::App(app.name.clone()), app.git_ref.clone()),
                (packaging, dotnet.packaging.git_ref.clone()),
            ]);
        }
        Ok(chosen)
    }

    /// The ref to pin for `kind`, or `None` for a source the build does not have.
    pub fn get(&self, kind: &PinKind) -> Option<&str> {
        let found = self.refs.iter().find(|(k, _)| k == kind);
        found.map(|(_, reference)| reference.as_str())
    }

    /// The sources a ref was chosen for.
    pub fn kinds(&self) -> impl Iterator<Item = &PinKind> {
        self.refs.iter().map(|(kind, _)| kind)
    }
}

/// The sources of `build` whose ref a config layer declares and `update` can override,
/// each with that ref.
fn configured_refs(build: &ResolvedBuild) -> Vec<(PinKind, &str)> {
    let mut refs = Vec::new();
    if let Some(boot) = build.rkbin_boot() {
        refs.push((PinKind::Uboot, boot.uboot_ref.as_str()));
        if let Some(tfa) = boot.bl31.tfa() {
            refs.push((PinKind::Tfa, tfa.git_ref.as_str()));
        }
    }
    let Some(image) = &build.image else {
        return refs;
    };
    for tree in &image.userspace {
        refs.push((PinKind::Userspace(tree.name.clone()), &tree.git_ref));
    }
    if let Some(ffmpeg) = &image.ffmpeg {
        refs.push((PinKind::FfmpegBase, &ffmpeg.base.git_ref));
        if let Some(rockchip) = &ffmpeg.rockchip {
            refs.push((PinKind::FfmpegRockchip, &rockchip.git_ref));
        }
    }
    for kmod in &image.device_kmods {
        refs.push((PinKind::Kmod(kmod.name.clone()), &kmod.git_ref));
    }
    refs
}

/// Choose the ref to pin for one source axis.
///
/// Precedence:
/// 1. `flag` — an explicit `--<tree>-ref`, which always wins.
/// 2. `locked`, when it is a bare commit sha — a hand-pin no config can have
///    authored, so a constraint change does not override it.
/// 3. `configured` — the config layer's declared ref, so an authored bump
///    propagates. Identical to `locked` whenever the constraint has not moved.
/// 4. `locked`, when `configured` is empty — the axis declares no constraint, so
///    there is nothing to prefer over the existing pin.
///
/// Returns the empty string when nothing declares the axis and no lock pins it.
fn pick_ref(flag: Option<String>, locked: Option<&str>, configured: &str) -> String {
    if let Some(f) = flag {
        return f;
    }
    match locked {
        Some(l) if is_full_sha(l) || configured.is_empty() => l.to_string(),
        _ => configured.to_string(),
    }
}

/// Whether choosing `chosen` over the existing `locked` pin is a *constraint* bump,
/// as opposed to a no-op re-pin or an explicit flag.
///
/// A constraint bump is where the config moved and the omitted-flag path followed it.
///
/// `update` reports these so a propagated bump is visible at pin time. The
/// alternative is discovering it later as an unexplained ref change in the lock diff.
fn is_config_bump(locked: Option<&str>, chosen: &str, configured: &str) -> bool {
    matches!(locked, Some(l) if l != chosen && chosen == configured)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "2cffdf6f332c3ddb93eb087841d78e8b487db2a3";

    #[test]
    fn an_explicit_flag_beats_both_the_lock_and_the_config() {
        assert_eq!(
            pick_ref(Some("v2026.10".into()), Some("v2026.04"), "v2026.07"),
            "v2026.10"
        );
        // Including over a hand-pinned bare commit: a later flag re-pins it.
        assert_eq!(
            pick_ref(Some("master".into()), Some(SHA), "master"),
            "master"
        );
    }

    #[test]
    fn an_authored_constraint_bump_propagates_to_an_existing_lock() {
        // The reported case: `boot-methods/rockchip-rkbin.toml` moves to v2026.07 and a
        // plain `update` moves every already-locked board with it.
        assert_eq!(pick_ref(None, Some("v2026.04"), "v2026.07"), "v2026.07");
        assert!(is_config_bump(Some("v2026.04"), "v2026.07", "v2026.07"));
    }

    #[test]
    fn an_unmoved_constraint_re_pins_the_same_ref() {
        assert_eq!(pick_ref(None, Some("master"), "master"), "master");
        assert_eq!(
            pick_ref(None, Some("v4l2-request-n8.1"), "v4l2-request-n8.1"),
            "v4l2-request-n8.1"
        );
        assert!(!is_config_bump(Some("master"), "master", "master"));
    }

    #[test]
    fn a_hand_pinned_bare_commit_survives_a_constraint_it_differs_from() {
        // librga/libmali/ffmpeg have deliberate sha pins against a `master`
        // constraint. Re-reading the config over them would float the tree.
        assert_eq!(pick_ref(None, Some(SHA), "master"), SHA);
        assert_eq!(pick_ref(None, Some(SHA), "v4l2-request-n8.1"), SHA);
        assert!(!is_config_bump(Some(SHA), SHA, "master"));
    }

    #[test]
    fn an_uppercase_sha_is_still_recognized_as_a_hand_pin() {
        // `normalize_ref` lowercases on the way into a lock, but the shape test is
        // case-insensitive so a hand-edited lock is read the same way.
        let upper = SHA.to_ascii_uppercase();
        assert_eq!(pick_ref(None, Some(&upper), "master"), upper);
    }

    #[test]
    fn a_first_update_takes_the_config_constraint() {
        assert_eq!(pick_ref(None, None, "v2026.07"), "v2026.07");
        // …and reports nothing, having moved no existing pin.
        assert!(!is_config_bump(None, "v2026.07", "v2026.07"));
    }

    #[test]
    fn an_undeclared_axis_keeps_its_lock_and_otherwise_reads_empty() {
        assert_eq!(pick_ref(None, Some("v2026.04"), ""), "v2026.04");
        assert_eq!(pick_ref(None, None, ""), "");
    }

    /// Every source of a build has a ref: the flag's, a hand-pin's, or the config's, and
    /// the kernel, which the config has no ref of, takes the lock's.
    #[test]
    fn each_source_takes_its_flag_then_a_hand_pin_then_the_config() {
        let root = crate::testsupport::repo_root();
        let recipe = "turing-rk1/media-accel-forky";
        let build = crate::resolve_recipe(&root, recipe, &Default::default()).unwrap();
        let mut lock = root
            .lock(&crate::BuildPoint::parse(recipe).unwrap())
            .unwrap();
        let configured = build.rkbin_boot().unwrap().uboot_ref.as_str();
        let choose = |flags: &[(PinKind, String)], lock: Option<&Lock>| {
            Refs::choose(recipe, &build, flags, lock)
        };
        let kept = choose(&[], Some(&lock)).unwrap();
        let kernel = lock.kernel.as_ref().unwrap();
        assert_eq!(kept.get(&PinKind::Kernel), Some(kernel.reference.as_str()));
        assert_eq!(kept.get(&PinKind::Uboot), Some(configured));
        assert_eq!(kept.get(&PinKind::Tfa), None);
        assert_eq!(kept.bumps, Vec::<String>::new());
        for pin in lock.source_pins() {
            let firmware = matches!(pin.kind, PinKind::Patches | PinKind::Rkbin);
            assert_eq!(kept.get(&pin.kind).is_none(), firmware, "{}", pin.kind);
        }
        let flag = [(PinKind::Uboot, "v2099.01".to_string())];
        let given = choose(&flag, Some(&lock)).unwrap();
        assert_eq!(given.get(&PinKind::Uboot), Some("v2099.01"));

        lock.uboot.as_mut().unwrap().reference = "v2020.01".into();
        let moved = choose(&[], Some(&lock)).unwrap();
        assert_eq!(moved.get(&PinKind::Uboot), Some(configured));
        assert_eq!(moved.bumps, [format!("u-boot v2020.01 -> {configured}")]);
        lock.uboot.as_mut().unwrap().reference = SHA.into();
        let by_hand = choose(&[], Some(&lock)).unwrap();
        assert_eq!(by_hand.get(&PinKind::Uboot), Some(SHA));

        let bare = choose(&[], None).unwrap_err();
        assert!(bare.to_string().contains("--kernel-ref"), "{bare}");
    }
}
