//! `verify-image`: hold a finished image artifact to the invariants that are checkable
//! without a board.
//!
//! This is the off-board half of the hardware gate. It takes several points and gives
//! one exit status for them all, the form a gate pass checks its builds in.
//!
//! First it reads the point's build record ([`boot2deb_core::buildrecord`]). The
//! artifact directory contains whatever the last build to finish a stage left there. Only
//! the record says whether the newest build of the point was a whole one that
//! succeeded. When it was not (a failed or unfinished run, or a later `--stage kernel`)
//! that is the point's whole report, since every other check would be judging files the
//! newest build did not write.
//!
//! The image is the one in the point's artifact inventory
//! ([`boot2deb_core::inventory`]). That is the image stage's entry for the current lock,
//! in the layout that stage laid out. The artifact is the one for the role that contains
//! the rootfs: the whole disk, or a split build's rootfs image. Then it asks:
//!
//!  1. **The artifact is the bytes the build recorded.** A file changed since ends the
//!     report there, since everything below reads it. An image formatted from
//!     an external `--rootfs-tar` fails here too: it is not the lock's.
//!  2. The provenance manifest records this artifact among its outputs, with the same
//!     digest, so the manifest describes this image and not an earlier one.
//!  3. The plan parses, and its digest is the one the provenance records.
//!  4. `[[archives]]` is well formed. It contains at least the mirror and the build's
//!     own pool. The pool is marked `local` with no mirror URL, since a per-run path
//!     is not portable provenance. `signed_by` is written on every row, because an
//!     empty `signed_by` is a *fact* (trusted unsigned) and must be present rather
//!     than absent.
//!  5. The disk is the length the build's digest record and the provenance both state, and
//!     its bytes hash to that record. A container can be intact and still decompress to
//!     another disk.
//!  6. **Both copies of the partition table validate.** The primary is read strictly
//!     (header and entry-array CRCs, every extent inside the disk), and the backup sits
//!     on the disk's last LBA and agrees with it.
//!  7. The rootfs partition is the one with the PARTUUID the image's identity gives it,
//!     whatever its `--rootfs-label`. Its type is a Linux filesystem's. The filesystem in
//!     it has the UUID the identity gives it, and its `/etc/fstab` mounts this disk's
//!     partitions.
//!  8. **The ext4 filesystem is exactly its GPT partition**, as the superblock on the
//!     disk states it and as the provenance recorded it. Larger and it will not mount
//!     at all. Smaller and the difference is wasted.
//!  9. **The partition a scanning bootloader must open is marked bootable.** U-Boot's
//!     `bootflow scan` narrows to the partitions with the legacy-BIOS-bootable
//!     attribute, as soon as any partition on the medium has it. It scans partition 1
//!     alone when none does, and partition 1 is the seed. The partition is the rootfs,
//!     or under the `efi` loader the EFI system partition. That one also has to have the
//!     EFI system type, be FAT32, and scan clean. It has to hold the loader at the
//!     removable-media path, and the DTB under the name u-boot loads it by.
//! 10. A fitted `image_size` left the slack it asked for, by the superblock's count.
//! 11. Under `rockchip-rkbin`, **the boot region contains the payloads the image stage
//!     placed**. Each is read at its offset and compared with the digest the stage
//!     recorded for the file it consumed. A split build's boot image is checked against
//!     the same record.
//! 12. **The seed partition is one the board finds and reads.** It has the label or the
//!     type the first-boot script looks for, and a FAT12 volume labeled `B2D-SEED` that
//!     scans clean and contains `seed.txt`.
//! 13. Under `depthcharge`, **the first kernel slot contains a kernel that boots this
//!     image**. Its signatures verify and its command line roots on this disk. Every slot
//!     has the place, type and attributes the firmware selects it by, and the spare ones
//!     are empty.
//! 14. **The rootfs contains exactly the files its manifest lists.** The rootfs partition
//!     is walked where it sits and compared with the `<stem>.rootfs.uapi16` the build
//!     wrote from the same filesystem, every field of every path.
//! 15. Where the recipe has a committed outputs record (`recipes/<recipe>.outputs`),
//!     **the artifact directory has every file it lists for this build host, byte for
//!     byte.** The files are hashed where they sit, so the check covers what would
//!     ship, whichever run wrote it. A record with no entry for this host passes, saying
//!     so, since another host's compilers make other bytes.
//! 16. Where the build compiles anything, **every `.deb` it recorded as
//!     local-repository input follows the package rules**
//!     ([`boot2deb_core::debcheck`]). That is the check that accepted each package,
//!     run again on the bytes in the artifact directory.
//!
//! Every structure is read by the code that writes it, or by the strict reader that
//! checks it. [`image::inspect`](boot2deb_engine::image::inspect) reads the tables, the
//! superblock and the boot volume, and [`ProvenanceManifest`](boot2deb_core::provenance::ProvenanceManifest) reads the record. The gate
//! therefore cannot drift from the build by parsing the same bytes differently.
//!
//! It needs no root, and changes nothing it verifies. The disk checks read the image by
//! offset, every read bounded by the disk. A compressed image is therefore decompressed
//! once, into a sparse temporary file in the artifact directory that is removed when the
//! point's checks end. The committed-outputs check hashes the recorded files, and the
//! package check reads each recorded package's members.

mod disk;
mod records;

use crate::args::{DirArgs, FeatureArgs};
use crate::inventory;
use crate::published::{read_provenance, PublishedImage};
use crate::render::{print_columns, print_json, verdict};
use boot2deb_core::inventory::Stage;
use boot2deb_core::{published, ConfigRoot};
use serde_json::json;
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One checked invariant and what it came to.
struct Check {
    /// Short label, for the human table and the JSON key.
    what: &'static str,
    /// What was found — printed either way, because a passing check's *value* is what
    /// makes the report worth reading.
    detail: String,
    /// Whether the invariant is met.
    ok: bool,
}

/// The check `what`, whose whole outcome is `found`: what it found, or why it failed.
fn fact(what: &'static str, found: std::result::Result<String, String>) -> Check {
    Check {
        what,
        ok: found.is_ok(),
        detail: found.unwrap_or_else(|why| why),
    }
}

/// What verifying one point came to: the image read, and every invariant checked.
struct PointReport {
    /// The point's reference.
    point: String,
    /// The image artifact read, once one was found.
    artifact: Option<PathBuf>,
    /// The invariants, in the order they were checked.
    checks: Vec<Check>,
}

impl PointReport {
    /// How many invariants failed.
    fn failed(&self) -> usize {
        self.checks.iter().filter(|c| !c.ok).count()
    }

    /// Whether every invariant checked so far is met.
    fn passes(&self) -> bool {
        self.failed() == 0
    }
}

/// Run `verify-image <recipe>...`.
///
/// Verifies every point, then exits non-zero when any invariant of any point failed,
/// so a CI job or the gate script branches on one status rather than on the text. A
/// point that cannot be verified at all (no image, no provenance) is a failure of that
/// point, reported in its place, and the others are still verified.
pub(crate) fn run(
    root: &ConfigRoot,
    points: &[String],
    features: &FeatureArgs,
    dirs: &DirArgs,
    json_out: bool,
) -> Result<()> {
    if let (Some(flag), true) = (dirs.given().next(), points.len() > 1) {
        return Err(format!(
            "{flag} is for one point, and {} points were given",
            points.len()
        )
        .into());
    }
    let mut reports = Vec::with_capacity(points.len());
    for point in points {
        let mut report = PointReport {
            point: point.clone(),
            artifact: None,
            checks: Vec::new(),
        };
        if let Err(e) = verify_point(root, features, dirs, &mut report) {
            report.checks.push(fact("artifacts", Err(e.to_string())));
        }
        reports.push(report);
    }
    let failed_points = reports.iter().filter(|r| !r.passes()).count();
    if json_out {
        print_json(&json!({
            "points": reports.iter().map(|r| json!({
                "recipe": r.point,
                "artifact": r.artifact.as_ref().map(|a| a.display().to_string()),
                "checks": r.checks.iter().map(|c| json!({
                    "what": c.what, "detail": c.detail, "ok": c.ok,
                })).collect::<Vec<_>>(),
                "failed": r.failed(),
                "result": verdict(r.passes()),
            })).collect::<Vec<_>>(),
            "failed": failed_points,
            "result": verdict(failed_points == 0),
        }))?;
    } else {
        print_reports(&reports);
    }
    match (failed_points, reports.as_slice()) {
        (0, _) => Ok(()),
        (_, [only]) => Err(format!(
            "{} of {} image invariants failed",
            only.failed(),
            only.checks.len()
        )
        .into()),
        (n, all) => Err(format!("{n} of {} points failed verification", all.len()).into()),
    }
}

/// Print each point with its checks under it.
fn print_reports(reports: &[PointReport]) {
    for (i, r) in reports.iter().enumerate() {
        if i > 0 {
            println!();
        }
        match &r.artifact {
            Some(image) => println!("{}  {}", r.point, image.display()),
            None => println!("{}", r.point),
        }
        let rows: Vec<Vec<String>> = r
            .checks
            .iter()
            .map(|c| match c.ok {
                true => vec![format!("  {}", c.what), c.detail.clone()],
                false => vec!["  FAIL".to_string(), format!("{}: {}", c.what, c.detail)],
            })
            .collect();
        print_columns(&rows);
    }
}

/// Verify the artifact directory of the point that `report` is for, adding each check to
/// it. An error is a point that cannot be verified any further, and the checks before it
/// stand.
///
/// The build record is read first. When the newest build of the point does not vouch
/// for the directory, that is the whole report: the other checks would be judging
/// files the newest build did not write.
fn verify_point(
    root: &ConfigRoot,
    features: &FeatureArgs,
    dirs: &DirArgs,
    report: &mut PointReport,
) -> Result<()> {
    let point = features.point(&report.point)?;
    report.point = point.reference();
    let built = PublishedImage::load(root, point, dirs)?;
    let recipe = built.pinned.reference.as_str();
    let dir = &built.out_dir;

    // 0. The newest build of this point wrote this directory, whole.
    let record = records::build_record(dir, &built.pinned.stem);
    report.checks.push(fact("build", record));
    if !report.passes() {
        return Ok(());
    }
    let role = built.rootfs_role().ok_or_else(|| {
        format!("recipe '{recipe}' builds only a bootloader, so there is no image to verify")
    })?;
    let entry = built.entry(Stage::Image)?;
    let layout = entry
        .layout
        .ok_or("the image stage's inventory entry records no layout — rebuild")?;
    let (row, disk) = built.disk_image(role)?;
    let image = dir.join(&row.file);
    report.artifact = Some(image.clone());

    // 1. The artifact is the bytes the build recorded. Everything below reads it, so a
    //    file changed since is the whole report.
    let recorded = format!(
        "the {} the build recorded ({layout} layout",
        role.describe()
    );
    let artifact = match inventory::verified(dir, row) {
        Err(e) => Err(e.to_string()),
        Ok(_) if entry.external_rootfs => {
            Err(format!("{recorded}, from an external --rootfs-tar)"))
        }
        Ok(_) => Ok(format!("{recorded})")),
    };
    report.checks.push(fact("artifact", artifact));
    if !report.passes() {
        return Ok(());
    }

    // 2 to 4. The documents beside the image.
    let prov = read_provenance(&built.document(published::provenance_name)?)?;
    let plan = boot2deb_engine::rootfs::read_plan(&built.document(published::plan_name)?)?;
    report.checks.extend(records::provenance(&prov, row, &plan));

    // 5 to 14. The disk itself.
    let disk = disk::Disk::open(&built, entry, &prov, row, disk)?;
    report.checks.extend(disk.checks()?);
    drop(disk);

    // 15. The bytes a build of this lock wrote before, where the recipe records them.
    let committed = root.outputs_path(&built.pinned.point)?;
    if committed.is_file() {
        let host = &prov.toolchain.host_arch;
        let judged = records::committed_outputs(&committed, host, dir)?;
        report.checks.push(fact("outputs", judged));
    }

    // 16. Every package the rootfs stage took into its local repository follows the
    //     package rules: the same check that accepted it, run again on the bytes that
    //     are there now, each compared first with the digest the rootfs stage recorded. A
    //     build that compiles nothing took no package, and its every package came from
    //     the mirror.
    if built.pinned.build.compiles_from_source() {
        report
            .checks
            .push(fact("packages", records::packages(&built)));
    }
    Ok(())
}
