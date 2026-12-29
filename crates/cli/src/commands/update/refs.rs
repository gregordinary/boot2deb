//! Which ref `update` pins on each source axis.
//!
//! A flag decides. Without one, an axis takes the ref that the config declares. An edit to
//! `boot-methods/` or `socs/` therefore applies to every locked recipe at its next `update`. A
//! lock pinned to a bare commit sha is the exception and keeps it. [`boot2deb_core::repin`]
//! has the whole rule.

use crate::args::UpdateArgs;
use boot2deb_core::lock::Lock;
use boot2deb_core::model::ResolvedBuild;
use boot2deb_core::pins::PinKind;
use boot2deb_core::repin::{is_config_bump, pick_ref};

/// The ref to pin on each axis. An axis that the build has no source for is the empty
/// string, which `resolve_lock` never reads.
pub(super) struct Refs {
    pub(super) kernel: String,
    pub(super) uboot: String,
    pub(super) tfa: String,
    /// One for each media userspace tree the build has, by name.
    pub(super) userspace: Vec<(String, String)>,
    pub(super) ffmpeg_base: String,
    pub(super) ffmpeg_rockchip: String,
    /// One for each out-of-tree module the build has, by name.
    pub(super) kmods: Vec<(String, String)>,
    /// Each axis that moved because a config constraint did, reported after the lock is
    /// written. Without it the move reads as a no-op re-pin until someone reads the lock
    /// diff.
    pub(super) bumps: Vec<String>,
}

impl Refs {
    /// Choose the refs of `build` from `args`, its config, and `prev`, the lock it
    /// replaces.
    ///
    /// # Errors
    ///
    /// A compiled kernel with no `--kernel-ref` and no lock to take one from.
    pub(super) fn choose(
        recipe: &str,
        args: &UpdateArgs,
        build: &ResolvedBuild,
        prev: Option<&Lock>,
    ) -> Result<Self, String> {
        let mut choice = Choice {
            prev: prev
                .iter()
                .flat_map(|lock| lock.source_pins())
                .map(|pin| (pin.kind, pin.reference))
                .collect(),
            bumps: Vec::new(),
        };
        // The config has only a `track` for the kernel and not a tag, so an omitted
        // `--kernel-ref` takes the previous lock's ref. A distro kernel's version comes
        // from the package set and has no ref.
        let kernel = match (&args.kernel_ref, build.compiles_kernel()) {
            (Some(flag), _) => flag.clone(),
            (None, false) => String::new(),
            (None, true) => choice.locked(&PinKind::Kernel).ok_or_else(|| {
                format!(
                    "no --kernel-ref given and no existing lock for '{recipe}' to inherit it \
                     from — pass --kernel-ref <tag> (e.g. v7.2) for the first update"
                )
            })?,
        };
        let image = build.image.as_ref();
        let boot = build.rkbin_boot();
        let ffmpeg = image.and_then(|i| i.ffmpeg.as_ref());
        Ok(Refs {
            kernel,
            uboot: choice.of(
                PinKind::Uboot,
                args.uboot_ref.as_deref(),
                boot.map(|b| b.uboot_ref.as_str()),
            ),
            tfa: choice.of(
                PinKind::Tfa,
                args.tfa_ref.as_deref(),
                boot.and_then(|b| b.bl31.tfa()).map(|t| t.git_ref.as_str()),
            ),
            userspace: image
                .into_iter()
                .flat_map(|i| &i.userspace)
                .map(|tree| {
                    let flag = args.userspace_refs.iter().find(|(n, _)| n == &tree.name);
                    let kind = PinKind::Userspace(tree.name.clone());
                    let flag = flag.map(|(_, reference)| reference.as_str());
                    (
                        tree.name.clone(),
                        choice.of(kind, flag, Some(&tree.git_ref)),
                    )
                })
                .collect(),
            ffmpeg_base: choice.of(
                PinKind::FfmpegBase,
                args.ffmpeg_base_ref.as_deref(),
                ffmpeg.map(|f| f.base.git_ref.as_str()),
            ),
            ffmpeg_rockchip: choice.of(
                PinKind::FfmpegRockchip,
                args.ffmpeg_rockchip_ref.as_deref(),
                ffmpeg
                    .and_then(|f| f.rockchip.as_ref())
                    .map(|s| s.git_ref.as_str()),
            ),
            // A module's layer declares its ref, and there is no flag for one.
            kmods: image
                .into_iter()
                .flat_map(|i| &i.device_kmods)
                .map(|kmod| {
                    let kind = PinKind::Kmod(kmod.name.clone());
                    (
                        kmod.name.clone(),
                        choice.of(kind, None, Some(&kmod.git_ref)),
                    )
                })
                .collect(),
            bumps: choice.bumps,
        })
    }
}

/// The refs the previous lock pins, and the bumps found so far.
struct Choice {
    prev: Vec<(PinKind, String)>,
    bumps: Vec<String>,
}

impl Choice {
    /// The ref the previous lock pins for `kind`.
    fn locked(&self, kind: &PinKind) -> Option<String> {
        let pin = self.prev.iter().find(|(k, _)| k == kind);
        pin.map(|(_, reference)| reference.clone())
    }

    /// The ref to pin for `kind`. `configured` is `None` for a source the build does not
    /// have, which pins nothing.
    fn of(&mut self, kind: PinKind, flag: Option<&str>, configured: Option<&str>) -> String {
        let Some(configured) = configured else {
            return String::new();
        };
        let locked = self.locked(&kind);
        let locked = locked.as_deref();
        let chosen = pick_ref(flag.map(str::to_string), locked, configured);
        if is_config_bump(locked, &chosen, configured) {
            let from = locked.unwrap_or_default();
            self.bumps.push(format!("{kind} {from} -> {chosen}"));
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::model::Overrides;
    use boot2deb_core::BuildPoint;

    /// An omitted flag takes the config's ref, a given one wins, a bare commit in the lock
    /// is kept, and the kernel, which the config has no ref of, takes the lock's.
    #[test]
    fn each_axis_takes_its_flag_then_a_hand_pin_then_the_config() {
        use clap::Parser;
        let recipe = "turing-rk1/media-accel-forky";
        let root = crate::testsupport::repo_root();
        let build = boot2deb_core::resolve_recipe(&root, recipe, &Overrides::default()).unwrap();
        let args = |flags: &[&str]| {
            let argv = [&["boot2deb", "update", recipe], flags].concat();
            let cli = crate::args::Cli::try_parse_from(argv).unwrap();
            let crate::args::Command::Update { args, .. } = cli.command else {
                unreachable!("an update command line parses as update");
            };
            args
        };
        let mut lock = root.lock(&BuildPoint::parse(recipe).unwrap()).unwrap();
        let choose =
            |flags: &[&str], lock: Option<&Lock>| Refs::choose(recipe, &args(flags), &build, lock);
        let configured = &build.rkbin_boot().unwrap().uboot_ref;

        let kept = choose(&[], Some(&lock)).unwrap();
        assert_eq!(kept.kernel, lock.kernel.as_ref().unwrap().reference);
        assert_eq!(&kept.uboot, configured);
        assert_eq!(kept.tfa, "", "this build has no source for it");
        assert_eq!(kept.bumps, Vec::<String>::new());
        let given = choose(&["--uboot-ref", "v2099.01"], Some(&lock)).unwrap();
        assert_eq!(given.uboot, "v2099.01");

        lock.uboot.as_mut().unwrap().reference = "v2020.01".into();
        let moved = choose(&[], Some(&lock)).unwrap();
        assert_eq!(&moved.uboot, configured);
        assert_eq!(moved.bumps, [format!("u-boot v2020.01 -> {configured}")]);
        lock.uboot.as_mut().unwrap().reference = "a".repeat(40);
        let by_hand = choose(&[], Some(&lock)).unwrap();
        assert_eq!(by_hand.uboot, "a".repeat(40));

        assert!(choose(&[], None).is_err_and(|e| e.contains("--kernel-ref")));
    }
}
