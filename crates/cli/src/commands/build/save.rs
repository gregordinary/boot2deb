//! The `--save-*` flags: what a finished build writes back beside its recipe's lock.

use super::run::{BuildState, Run};
use boot2deb_core::hex::short;
use boot2deb_core::lock::{SnapshotMode, SnapshotPin};
use boot2deb_core::outputs::Output;
use boot2deb_core::{BuildPoint, ConfigRoot};
use boot2deb_engine::pins;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

impl Run<'_> {
    /// Write what the `--save-*` flags ask for back beside the recipe. `recorded` is the
    /// provenance manifest's output rows, or `None` when this run wrote no manifest.
    ///
    /// A lock that is rewritten pins what this run built. The run's inventory entries
    /// therefore move to the new lock's digest. An entry that an earlier run wrote under
    /// another lock stays that lock's.
    pub(super) fn save(&self, state: &BuildState, recorded: Option<&[Output]>) -> Result<()> {
        let args = self.args;
        if !(args.save_outputs || args.save_snapshot || args.save_manifest) {
            return Ok(());
        }
        // `check_args` saw to it that every stage these need is one this run ran.
        let outputs = match args.save_outputs {
            true => Some(recorded.ok_or(
                "--save-outputs records the outputs the provenance manifest lists, and this \
                 build wrote none",
            )?),
            false => None,
        };
        let manifest = match args.save_manifest {
            true => Some(
                state
                    .rootfs
                    .as_ref()
                    .ok_or("--save-manifest needs the rootfs stage, and it left no manifest")?,
            ),
            false => None,
        };
        let snapshot = args
            .save_snapshot
            .then(|| crate::clock::now_secs().map(boot2deb_core::datetime::format_compact))
            .transpose()?;
        let (saved, rewritten) = save_back(
            self.root,
            &self.pinned.point,
            self.lock(),
            SaveBack {
                outputs: outputs.map(|rows| (self.prepared.preflight.host.arch, rows)),
                snapshot,
                manifest: manifest.map(|r| (r.manifest.as_path(), r.manifest_sha256.as_str())),
            },
            self.json,
        )?;
        if let Some(rewritten) = rewritten {
            let mut inventory = self.inventory()?;
            inventory.restamp(&self.pinned.lock_sha256, &rewritten);
            crate::inventory::save(self.out_dir, &self.pinned.stem, &inventory)?;
        }
        for line in saved {
            self.note("build", line);
        }
        Ok(())
    }
}

/// What a finished build writes back beside its recipe's lock.
struct SaveBack<'a> {
    /// `--save-outputs`: the build host's architecture and what it wrote.
    outputs: Option<(&'a str, &'a [Output])>,
    /// `--save-snapshot`: the timestamp to record.
    snapshot: Option<String>,
    /// `--save-manifest`: the solved manifest this run published, and its sha256.
    manifest: Option<(&'a Path, &'a str)>,
}

/// Write `save` into `point`'s committed files, and return a line for each thing saved
/// plus the lock file's new digest when it was rewritten. `built` is the lock this run
/// built from. `json` is as [`guard`](crate::recipelock::guard) takes it.
///
/// The build took long enough for an `update` to run beside it. So the lock is read again
/// under its [guard](crate::recipelock::guard), only the two fields that are this command's
/// change, and nothing is written when the pins are no longer the ones that were built.
fn save_back(
    root: &ConfigRoot,
    point: &BuildPoint,
    built: &boot2deb_core::lock::Lock,
    save: SaveBack,
    json: bool,
) -> Result<(Vec<String>, Option<String>)> {
    use boot2deb_engine::publish;
    let mut saved = Vec::new();
    let _guard = crate::recipelock::guard(root, point, json)?;
    let path = root.lock_path(point)?;
    let mut lock = crate::recipelock::read(root, point)?
        .filter(|now| crate::recipelock::same_pins(now, built))
        .ok_or_else(|| {
            format!(
                "{} was changed while this build ran, so its pins are not the ones that \
                 were built. Nothing was saved; build again to save from the new pins",
                path.display()
            )
        })?;
    if let Some((host, outputs)) = save.outputs {
        let path = root.outputs_path(point)?;
        let mut committed = match std::fs::read_to_string(&path) {
            Ok(text) => boot2deb_core::outputs::CommittedOutputs::from_toml_str(
                &text,
                &path.display().to_string(),
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(format!("read {}: {e}", path.display()).into()),
        };
        committed.record(host, outputs);
        publish::write(&path, committed.to_toml_string()?.as_bytes())?;
        saved.push(format!(
            "saved outputs : {} ({} for {host})",
            path.display(),
            committed.hosts[host].len(),
        ));
    }
    if save.snapshot.is_none() && save.manifest.is_none() {
        return Ok((saved, None));
    }
    if let Some(timestamp) = save.snapshot {
        saved.push(format!(
            "saved snapshot: {timestamp} (mode off — activate with --snapshot fallback|pin)"
        ));
        // Captured dormant (mode=off): provenance until a later `--snapshot`
        // activates it, so it never silently changes the hot path.
        lock.snapshot = Some(SnapshotPin {
            timestamp,
            mode: SnapshotMode::Off,
        });
    }
    let mut parts = Vec::new();
    if let Some((solved, digest)) = save.manifest {
        let bytes = std::fs::read(solved).map_err(|e| format!("read {}: {e}", solved.display()))?;
        if boot2deb_engine::blobs::sha256_hex(&bytes) != digest {
            return Err(format!(
                "{} was changed after the rootfs stage wrote it, so it is not saved",
                solved.display()
            )
            .into());
        }
        let pin = lock
            .rootfs
            .as_mut()
            .ok_or("the lock pins no rootfs to save a package manifest for")?;
        let committed = root.lock_sibling(point, &pin.manifest)?;
        parts.push(publish::Staged::new(&committed, &bytes)?);
        pin.manifest_sha256 = Some(digest.to_string());
        saved.push(format!(
            "saved manifest: {} (sha256 {})",
            committed.display(),
            short(digest)
        ));
    }
    publish::publish_with(&parts, || pins::write_lock(&path, &lock))?;
    saved.push(format!("updated lock  : {}", path.display()));
    let (_, text) = root.lock_with_text(point)?;
    Ok((saved, Some(crate::config::lock_digest(&text))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_a_builds_findings_keeps_what_changed_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ConfigRoot::new(tmp.path());
        let shipped = crate::testsupport::repo_root();
        let point = BuildPoint::parse("turing-rk1/forky").unwrap();
        let path = tmp.path().join("recipes/turing-rk1/forky.lock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let built = shipped.lock(&point).unwrap();
        // Another build captured a snapshot while this one ran.
        let mut now = built.clone();
        now.snapshot = Some(SnapshotPin {
            timestamp: "20260101T000000Z".into(),
            mode: SnapshotMode::Off,
        });
        pins::write_lock(&path, &now).unwrap();
        let solved = tmp.path().join("solved.pkgs");
        std::fs::write(&solved, "a 1\n").unwrap();
        let digest = boot2deb_engine::blobs::sha256_hex(b"a 1\n");
        let save = |sha: &str| {
            save_back(
                &root,
                &point,
                &built,
                SaveBack {
                    outputs: None,
                    snapshot: None,
                    manifest: Some((&solved, sha)),
                },
                false,
            )
        };
        let (_, rewritten) = save(&digest).unwrap();
        assert_eq!(
            rewritten.unwrap(),
            crate::config::lock_digest(&root.lock_with_text(&point).unwrap().1)
        );
        let saved = root.lock(&point).unwrap();
        let rootfs = saved.rootfs.as_ref().unwrap();
        assert_eq!(rootfs.manifest_sha256.as_deref(), Some(digest.as_str()));
        assert_eq!(saved.snapshot, now.snapshot);
        let committed = root.lock_sibling(&point, &rootfs.manifest).unwrap();
        assert_eq!(std::fs::read(&committed).unwrap(), b"a 1\n");

        // An update moved a pin: nothing is written.
        let mut moved = saved.clone();
        moved.kernel.as_mut().unwrap().commit = "f".repeat(40);
        pins::write_lock(&path, &moved).unwrap();
        std::fs::write(&committed, "theirs").unwrap();
        let err = save(&digest).unwrap_err().to_string();
        assert!(err.contains("was changed while this build ran"), "{err}");
        assert_eq!(root.lock(&point).unwrap(), moved);
        assert_eq!(std::fs::read(&committed).unwrap(), b"theirs");
    }
}
