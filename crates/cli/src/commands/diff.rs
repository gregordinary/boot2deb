//! `diff`: what moved between two build points.
//!
//! Reads the documents a build already leaves behind:
//!
//! - A recipe's `.lock`.
//! - A published `.provenance.toml`.
//! - The solved package manifest that each refers to.
//! - The kernel fragments in the config tree.
//!
//! It normalizes each side into a [`boot2deb_core::diff::Side`] and renders the
//! comparison. All the deciding happens in [`boot2deb_core::diff`]. This module
//! reads files and prints.
//!
//! The one section that uses anything outside those documents is the per-patch file delta.
//! It needs the `patches` repo to resolve a moved commit into the files that changed. It
//! degrades to a note rather than failing, since a comparison missing one section is
//! worth more than no comparison.

use crate::config::{default_patches_checkout, fragment_paths};
use crate::render::print_columns;
use boot2deb_core::diff::{
    compare, ArchiveChange, BlobChange, BuilderChanges, Change, ExtraDebChange, KernelChanges,
    PackageChanges, PinChange, Report, RootfsChanges, Section, Side, Unstated,
};
use boot2deb_core::hex::short;
use boot2deb_core::kconfig::FragmentSet;
use boot2deb_core::model::Overrides;
use boot2deb_core::pins::PinKind;
use boot2deb_core::provenance::ProvenanceManifest;
use boot2deb_core::{resolve_recipe, BuildPoint, ConfigRoot};
use boot2deb_engine::patchdelta::{series_delta, SeriesDelta};
use clap::ValueEnum;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Which sections `--section` can select.
///
/// The command's default is all of them; naming one narrows the report to it, for
/// the reader who already knows which question they are asking.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SectionArg {
    /// The solved package set: added, removed, re-versioned, rebuilt.
    Packages,
    /// The kernel pin and the requested kernel configuration.
    Kernel,
    /// Patch series membership, their pins, and the patch files behind a moved pin.
    Patches,
    /// Every other pinned source tree.
    Sources,
    /// rkbin blob pins.
    Blobs,
    /// GPU firmware file pins, by file name.
    GpuFirmware,
    /// Pre-built `.deb`s from outside the suite's archive, by URL or path.
    ExtraDebs,
    /// The release, the package list's digest and the timestamp of the rootfs.
    Rootfs,
    /// What built each side, and the archive state it resolved against.
    Builder,
    /// Every file each image's rootfs contains, from the file manifests two provenance
    /// manifests point to.
    Files,
}

impl SectionArg {
    /// The key this section has in the `--json` report.
    fn json_key(self) -> &'static str {
        match self {
            SectionArg::Packages => "packages",
            SectionArg::Kernel => "kernel",
            SectionArg::Patches => "patches",
            SectionArg::Sources => "sources",
            SectionArg::Blobs => "blobs",
            SectionArg::GpuFirmware => "gpu_firmware",
            SectionArg::ExtraDebs => "extra_debs",
            SectionArg::Rootfs => "rootfs",
            SectionArg::Builder => "builder",
            SectionArg::Files => "files",
        }
    }
}

/// Run `diff <a> <b>`.
///
/// Each side is a recipe name, a path to a `.lock`, or a path to a
/// `.provenance.toml`. A recipe name resolves to both its lock *and* its resolved
/// kernel fragments, which is why it gives the kconfig delta and a bare lock path
/// does not.
pub(crate) fn run(
    root: &ConfigRoot,
    left: &str,
    right: &str,
    sections: &[SectionArg],
    patches_path: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    let left = read_side(root, left)?;
    let right = read_side(root, right)?;
    let report = compare(&left, &right);
    let wanted = |s: SectionArg| sections.is_empty() || sections.contains(&s);

    // The per-patch file delta, for every axis whose pin moved. Computed here rather
    // than in the pure comparison because it reads a git repository.
    let deltas = if wanted(SectionArg::Patches) {
        patch_file_deltas(root, patches_path, &report, &left, &right)
    } else {
        Vec::new()
    };

    if json_out {
        let doc = json_report(&report, &deltas, wanted)?;
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }

    println!("{}  ->  {}\n", report.left, report.right);
    let mut verdict = Verdict::default();
    if wanted(SectionArg::Packages) {
        verdict.add(section("packages", &report.packages, print_packages));
    }
    if wanted(SectionArg::Kernel) {
        verdict.add(section("kernel", &report.kernel, print_kernel));
    }
    if wanted(SectionArg::Patches) {
        verdict.add(section("patches", &report.patches, |changes| {
            print_patches(changes, &deltas)
        }));
    }
    if wanted(SectionArg::Sources) {
        verdict.add(section("sources", &report.sources, |c| print_sources(c)));
    }
    if wanted(SectionArg::Blobs) {
        verdict.add(section("blobs", &report.blobs, |c| print_blobs(c)));
    }
    if wanted(SectionArg::GpuFirmware) {
        verdict.add(section("gpu firmware", &report.gpu_firmware, |c| {
            print_blobs(c)
        }));
    }
    if wanted(SectionArg::ExtraDebs) {
        verdict.add(section("extra debs", &report.extra_debs, |c| {
            print_extra_debs(c)
        }));
    }
    if wanted(SectionArg::Rootfs) {
        verdict.add(section("rootfs", &report.rootfs, print_rootfs));
    }
    if wanted(SectionArg::Builder) {
        verdict.add(section("builder", &report.builder, print_builder));
    }
    if wanted(SectionArg::Files) {
        verdict.add(section("files", &report.files, print_files));
    }
    // Over the sections that were *asked for*, not the whole report: under
    // `--section kernel` the claim has to be about the kernel alone, or it would
    // vouch for sections this run never printed.
    if let Some(line) = verdict.closing_line() {
        println!("{line}");
    }
    Ok(())
}

/// What the printed sections add up to.
#[derive(Default)]
struct Verdict {
    /// Sections both sides answered.
    compared: usize,
    /// Of those, the sections that found a difference.
    differing: usize,
}

impl Verdict {
    /// Count one section, given what [`section`] found: `None` where it was not compared.
    fn add(&mut self, differs: Option<bool>) {
        if let Some(differs) = differs {
            self.compared += 1;
            self.differing += usize::from(differs);
        }
    }

    /// The line that closes the report, or `None` when the sections above show what
    /// differs. Agreement is claimed only over sections that were compared: a report in
    /// which none was found nothing out.
    fn closing_line(&self) -> Option<&'static str> {
        match self {
            Verdict { compared: 0, .. } => {
                Some("nothing was compared: no selected section is recorded by both sides")
            }
            Verdict { differing: 0, .. } => {
                Some("the two build points state the same thing in every section compared")
            }
            _ => None,
        }
    }
}

/// The report as `--json` prints it: the two labels and the sections `wanted` selects,
/// with the patch files beside the `patches` section.
fn json_report(
    report: &Report,
    deltas: &[(PinKind, SeriesDelta)],
    wanted: impl Fn(SectionArg) -> bool,
) -> Result<serde_json::Value> {
    let mut doc = serde_json::to_value(report)?;
    let map = doc
        .as_object_mut()
        .expect("a report serializes to an object");
    for section in SectionArg::value_variants() {
        if !wanted(*section) {
            map.remove(section.json_key());
        }
    }
    if wanted(SectionArg::Patches) {
        map.insert(
            "patch_files".into(),
            deltas.iter().map(delta_json).collect(),
        );
    }
    Ok(doc)
}

/// Read one side of the comparison.
///
/// A path is taken as a document and read by its shape; anything else is a recipe
/// name. Naming a recipe is the fuller of the two: it yields the lock, the solved
/// manifest committed beside it, *and* the resolved kernel fragments, which no
/// single document on disk contains.
fn read_side(root: &ConfigRoot, spec: &str) -> Result<Side> {
    let path = Path::new(spec);
    if path.is_file() {
        read_document(path)
    } else {
        read_recipe(root, spec)
    }
}

/// Read a side from a `.lock` or a `.provenance.toml` on disk.
///
/// The solved manifest is looked for beside the given file. A lock's is committed beside
/// it in `recipes/`, under the name its `manifest` key gives. A build publishes its own
/// beside the provenance, named for the artifact stem as the provenance is. The name
/// the provenance's `manifest` key gives is the committed one, which is not in the
/// artifact directory. A manifest that is not there leaves the packages section
/// unavailable rather than failing the whole comparison.
///
/// A document lists no fragments, so a side read this way never gives the kconfig
/// delta. That is what the recipe form is for: a fragment set is a property of the
/// config tree, not of anything a build writes out.
fn read_document(path: &Path) -> Result<Side> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let label = path.display().to_string();
    let dir = path.parent().unwrap_or(Path::new("."));
    if let Some(published) = published_manifest(path) {
        let prov = ProvenanceManifest::from_toml_str(&text, &label)?;
        let mut side = Side::from_provenance(&label, &prov);
        side.packages = read_manifest(&published, Some(&prov.rootfs.manifest_sha256));
        // Best-effort like the packages above: a listing that is not beside the record,
        // or will not parse, leaves the files section unavailable and the rest compared.
        side.files = crate::artifacts::files_manifest(&prov, dir).ok().flatten();
        return Ok(side);
    }
    let lock = boot2deb_core::lock::Lock::from_toml_str(&text, &label)?;
    let mut side = Side::from_lock(&label, &lock);
    side.packages = lock
        .rootfs
        .as_ref()
        .and_then(|r| read_manifest(&dir.join(&r.manifest), r.manifest_sha256.as_deref()));
    Ok(side)
}

/// Read a side from a recipe name: its lock, the manifest committed beside it, and
/// the fragments its resolved kernel merges.
fn read_recipe(root: &ConfigRoot, recipe: &str) -> Result<Side> {
    let point = BuildPoint::parse(recipe)?;
    let lock = root.lock(&point)?;
    let build = resolve_recipe(root, recipe, &Overrides::default())?;
    // The resolve supplies the kernel's identity, which a lock cannot state for a
    // distro-package kernel: it pins no commit, so it writes no `[kernel]` table, and
    // two boards' kernels would otherwise compare as absent on both sides.
    let mut side = Side::from_lock(recipe, &lock).merge(Side::from_resolved(recipe, &build));
    if let Some(rootfs) = &lock.rootfs {
        side.packages = read_manifest(
            &root.lock_sibling(&point, &rootfs.manifest)?,
            rootfs.manifest_sha256.as_deref(),
        );
    }
    side.kconfig = read_fragments(root, &build)?;
    Ok(side)
}

/// Merge a resolved build's kernel fragments, naming each by its config-root-relative
/// path so the delta can attribute a symbol to a file a reader can open.
///
/// `None` for a distro-package kernel, which merges no fragments because Debian defines
/// its configuration. That is an absence and not an empty set: comparing it as empty
/// would report every symbol the other side's fragments name as newly enabled, which
/// says nothing about how the two kernels differ.
fn read_fragments(
    root: &ConfigRoot,
    build: &boot2deb_core::model::ResolvedBuild,
) -> Result<Option<FragmentSet>> {
    if build
        .image
        .as_ref()
        .and_then(|i| i.kernel.compiled())
        .is_none()
    {
        return Ok(None);
    }
    let paths = fragment_paths(root, build)?;
    let mut texts = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("read fragment {}: {e}", path.display()))?;
        let name = path
            .strip_prefix(root.path())
            .unwrap_or(&path)
            .display()
            .to_string();
        texts.push((name, text));
    }
    Ok(Some(FragmentSet::merge(
        texts.iter().map(|(n, t)| (n.as_str(), t.as_str())),
    )))
}

/// The solved manifest a build published beside the provenance manifest at `path`,
/// `<stem>.pkgs.lock` for `<stem>.provenance.toml`. `None` when `path` is not named as a
/// published provenance manifest.
fn published_manifest(path: &Path) -> Option<std::path::PathBuf> {
    let stem = path
        .file_name()?
        .to_str()?
        .strip_suffix(".provenance.toml")?;
    Some(path.with_file_name(boot2deb_core::manifest::manifest_name(stem)))
}

/// The packages of a solved manifest, when its bytes are the ones `sha256` pins.
///
/// `None` leaves the packages section unavailable and every other section compared. A file
/// that is not there is an ordinary absence, since an old artifact directory may have been
/// swept. A file that is there and is not the one the document pins describes another
/// build, so its packages are not compared either, and a note says why.
fn read_manifest(
    path: &Path,
    sha256: Option<&str>,
) -> Option<Vec<boot2deb_core::manifest::Package>> {
    if !path.is_file() {
        return None;
    }
    let read = match sha256 {
        Some(sha256) => {
            boot2deb_engine::manifest::read_verified(path, sha256).map_err(|e| e.to_string())
        }
        None => Err(format!("no digest is recorded of {}", path.display())),
    };
    read.map_err(|e| eprintln!("note: its packages are not compared: {e}"))
        .ok()
}

/// The per-patch file delta for every axis whose patches-repo commit moved, keyed by
/// axis.
///
/// Skipped entirely where no axis's commit moved, so a comparison of two build points
/// on the same patches commit never touches the repository.
///
/// The series to describe come from the two sides rather than from the report: a
/// commit can move under an *unchanged* series list, which is the ordinary case — a
/// re-pin onto a newer `patches` HEAD — and it is exactly the case where naming the
/// files that moved is worth the most.
fn patch_file_deltas(
    root: &ConfigRoot,
    patches_path: Option<&Path>,
    report: &Report,
    left: &Side,
    right: &Side,
) -> Vec<(PinKind, SeriesDelta)> {
    let Section::Compared { changes, .. } = &report.patches else {
        return Vec::new();
    };
    let repo = patches_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_patches_checkout(root));
    changes
        .iter()
        .filter_map(|axis| {
            let commit = axis.commit.as_ref()?;
            let (from, to) = (commit.from.as_deref()?, commit.to.as_deref()?);
            // Every series either side applies on this axis: one that appeared has a
            // file list worth showing, one that vanished had one, and one that stayed
            // is where a moved commit hides.
            let mut series: Vec<&String> = [left, right]
                .iter()
                .flat_map(|side| side.pins.iter().flatten())
                .filter(|p| p.kind == axis.axis)
                .flat_map(|p| &p.series)
                .collect();
            series.sort();
            series.dedup();
            Some(
                series
                    .into_iter()
                    .map(|s| (axis.axis.clone(), series_delta(&repo, from, to, s)))
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect()
}

/// Print one section under its heading, or the reason it could not be compared.
/// Returns whether it found a difference, or `None` where it was not compared.
///
/// A section that compared clean prints its heading and `unchanged`, so a reader can
/// see it was asked — the difference between an answer and a silence. The values one side
/// does not state follow it, since `unchanged` says nothing about them.
fn section<T: boot2deb_core::diff::IsEmpty + 'static>(
    name: &str,
    section: &Section<T>,
    print: impl FnOnce(&T),
) -> Option<bool> {
    let Section::Compared { changes, unstated } = section else {
        if let Section::Unavailable { why } = section {
            println!("{name}: not compared — {why}\n");
        }
        return None;
    };
    if changes.is_empty() {
        println!("{name}: unchanged");
    } else {
        println!("{name}:");
        print(changes);
    }
    for line in unstated_lines(unstated) {
        println!("  {line}");
    }
    println!();
    Some(!changes.is_empty())
}

/// One line per side that leaves values unstated, naming them.
fn unstated_lines(unstated: &[Unstated]) -> Vec<String> {
    unstated
        .iter()
        .map(|u| {
            format!(
                "not compared, not recorded in {}: {}",
                u.side,
                u.fields.join(", ")
            )
        })
        .collect()
}

/// The files section: each added, removed and changed path, with what changed.
fn print_files(c: &boot2deb_core::files::FilesDiff) {
    for path in &c.added {
        println!("  + {path}");
    }
    for path in &c.removed {
        println!("  - {path}");
    }
    for changed in &c.changed {
        println!("  ~ {} ({})", changed.path, changed.fields.join(", "));
    }
}

/// A [`Change`]'s two sides, with `-` for a side that does not state the value.
fn arrow(change: &Change) -> String {
    let side = |v: &Option<String>| v.as_deref().unwrap_or("-").to_string();
    format!("{} -> {}", side(&change.from), side(&change.to))
}

/// A [`Change`] over commit ids, shortened for display.
fn commit_arrow(change: &Change) -> String {
    let side = |v: &Option<String>| v.as_deref().map(short).unwrap_or("-").to_string();
    format!("{} -> {}", side(&change.from), side(&change.to))
}

fn print_packages(c: &PackageChanges) {
    let mut rows = Vec::new();
    for p in &c.changed {
        rows.push(vec![
            "changed".into(),
            p.name.clone(),
            format!("{} -> {}", p.from, p.to),
        ]);
    }
    for p in &c.added {
        rows.push(vec![
            "added".into(),
            p.name.clone(),
            format!("{} [{}]", p.version, p.architecture),
        ]);
    }
    for p in &c.removed {
        rows.push(vec![
            "removed".into(),
            p.name.clone(),
            format!("{} [{}]", p.version, p.architecture),
        ]);
    }
    for p in &c.rebuilt {
        rows.push(vec![
            "rebuilt".into(),
            p.name.clone(),
            format!("{} (same version, different .deb)", p.version),
        ]);
    }
    print_columns(&rows);
    println!(
        "  {} changed, {} added, {} removed, {} rebuilt",
        c.changed.len(),
        c.added.len(),
        c.removed.len(),
        c.rebuilt.len()
    );
}

/// A [`Change`] over digests that can each be several comma-separated `name:hex` pairs,
/// with every hex shortened for display.
fn digest_arrow(change: &Change) -> String {
    let side = |v: &Option<String>| match v.as_deref() {
        None => "-".to_string(),
        Some(digests) => digests
            .split(',')
            .map(|d| match d.split_once(':') {
                Some((name, hex)) => format!("{name}:{}", short(hex)),
                None => short(d).to_string(),
            })
            .collect::<Vec<_>>()
            .join(","),
    };
    format!("{} -> {}", side(&change.from), side(&change.to))
}

fn print_rootfs(c: &RootfsChanges) {
    let mut rows = Vec::new();
    for (label, change) in [
        ("distro", c.distro.as_ref().map(arrow)),
        ("suite", c.suite.as_ref().map(arrow)),
        ("timestamp", c.source_date_epoch.as_ref().map(arrow)),
        ("package list", c.manifest_sha256.as_ref().map(commit_arrow)),
        ("snapshot", c.snapshot.as_ref().map(arrow)),
    ] {
        if let Some(change) = change {
            rows.push(vec![label.to_string(), change]);
        }
    }
    print_columns(&rows);
}

fn print_kernel(c: &KernelChanges) {
    let pin = |get: fn(&PinChange) -> &Option<Change>| match &c.pin {
        Some(pin) => get(pin),
        None => &None,
    };
    let mut rows = Vec::new();
    for (label, change, is_commit) in [
        ("id", &c.id, false),
        ("flavor", &c.flavor, false),
        ("source", pin(|p| &p.source), false),
        ("ref", pin(|p| &p.reference), false),
        ("commit", pin(|p| &p.commit), true),
        ("revision", pin(|p| &p.revision), false),
        ("config digest", pin(|p| &p.digest), true),
        ("package", &c.package, false),
    ] {
        if let Some(change) = change {
            rows.push(vec![
                label.to_string(),
                if is_commit {
                    commit_arrow(change)
                } else {
                    arrow(change)
                },
            ]);
        }
    }
    print_columns(&rows);
    match &c.kconfig {
        Section::Unavailable { why } => println!("  kconfig: not compared — {why}"),
        Section::Compared { changes, .. } if changes.is_empty() => {
            println!("  kconfig: unchanged")
        }
        Section::Compared { changes, .. } => {
            // The count first: two kernel definitions with different fragment sets
            // differ in thousands of symbols, and a reader wants the scale before
            // the list.
            println!("  kconfig: {} symbols differ", changes.len());
            let rows: Vec<Vec<String>> = changes
                .iter()
                .map(|s| {
                    vec![
                        format!("  {}", s.symbol),
                        format!("{} -> {}", s.from, s.to),
                        // The fragment behind the value on the side that has one —
                        // the whole reason to compare fragment sets rather than the
                        // `.config` files they generate.
                        s.to_fragment
                            .as_deref()
                            .or(s.from_fragment.as_deref())
                            .unwrap_or("-")
                            .to_string(),
                    ]
                })
                .collect();
            print_columns(&rows);
        }
    }
}

fn print_patches(changes: &[PinChange], deltas: &[(PinKind, SeriesDelta)]) {
    for axis in changes {
        println!("  {}:", axis.axis);
        let mut rows = Vec::new();
        if !axis.series_added.is_empty() {
            rows.push(vec!["    series +".into(), axis.series_added.join(", ")]);
        }
        if !axis.series_removed.is_empty() {
            rows.push(vec!["    series -".into(), axis.series_removed.join(", ")]);
        }
        if let Some(o) = &axis.series_order {
            rows.push(vec!["    series order".into(), arrow(o)]);
        }
        if let Some(s) = &axis.source {
            rows.push(vec!["    source".into(), arrow(s)]);
        }
        if let Some(r) = &axis.reference {
            rows.push(vec!["    ref".into(), arrow(r)]);
        }
        if let Some(c) = &axis.commit {
            rows.push(vec!["    commit".into(), commit_arrow(c)]);
        }
        print_columns(&rows);
        for (_, delta) in deltas.iter().filter(|(a, _)| *a == axis.axis) {
            print_series_delta(delta);
        }
    }
}

/// The named patch files behind a moved commit, or the reason they could not be
/// resolved.
fn print_series_delta(delta: &SeriesDelta) {
    match delta {
        SeriesDelta::Unavailable { series, why } => {
            println!("    {series}: patch files not compared — {why}")
        }
        SeriesDelta::Compared {
            series,
            added,
            removed,
            modified,
            reordered,
        } => {
            if delta.is_quiet() {
                println!("    {series}: the pin moved, but no patch file in it did");
                return;
            }
            println!("    {series}:");
            let mut rows = Vec::new();
            for (mark, files) in [("+", added), ("-", removed), ("~", modified)] {
                for f in files {
                    rows.push(vec![format!("      {mark}"), f.clone()]);
                }
            }
            print_columns(&rows);
            if *reordered {
                println!("      the files it lists at both commits apply in another order");
            }
        }
    }
}

fn print_sources(changes: &[PinChange]) {
    print_columns(&source_rows(changes));
}

/// The rows [`print_sources`] prints, header first.
///
/// Headed, unlike the sections whose first column is a field name: a source row is
/// three arrows, and which of them is the ref and which the commit is not evident from
/// an axis that pins a bare sha as its ref. A revision, digest or source column follows
/// only where a change has one, since few axes state them and fewer move them.
fn source_rows(changes: &[PinChange]) -> Vec<Vec<String>> {
    type Cell = fn(&PinChange) -> Option<String>;
    let optional: [(&str, Cell); 3] = [
        ("revision", |c| c.revision.as_ref().map(arrow)),
        ("digest", |c| c.digest.as_ref().map(digest_arrow)),
        ("source", |c| c.source.as_ref().map(arrow)),
    ];
    let shown: Vec<_> = optional
        .iter()
        .filter(|(_, cell)| changes.iter().any(|c| cell(c).is_some()))
        .collect();
    let mut header = vec!["axis".to_string(), "ref".to_string(), "commit".to_string()];
    header.extend(shown.iter().map(|(name, _)| name.to_string()));
    let mut rows = vec![header];
    rows.extend(changes.iter().map(|c| {
        let mut row = vec![
            c.axis.label(),
            c.reference.as_ref().map(arrow).unwrap_or_default(),
            c.commit.as_ref().map(commit_arrow).unwrap_or_default(),
        ];
        row.extend(shown.iter().map(|(_, cell)| cell(c).unwrap_or_default()));
        row
    }));
    rows
}

/// The blob pins that moved, one row each: the rkbin pins by role, the GPU firmware by
/// file name.
fn print_blobs(changes: &[BlobChange]) {
    let rows: Vec<Vec<String>> = changes
        .iter()
        .map(|c| vec![c.axis.clone(), arrow(&c.pin)])
        .collect();
    print_columns(&rows);
}

fn print_extra_debs(changes: &[ExtraDebChange]) {
    // Headed like the sources: a row whose targets held still leaves that column
    // blank, and a bare digest arrow does not say which column it is.
    let mut rows = vec![vec![
        "deb".to_string(),
        "sha256".to_string(),
        "targets".to_string(),
    ]];
    rows.extend(changes.iter().map(|c| {
        vec![
            c.location.clone(),
            c.sha256.as_ref().map(commit_arrow).unwrap_or_default(),
            c.targets.as_ref().map(arrow).unwrap_or_default(),
        ]
    }));
    print_columns(&rows);
}

fn print_builder(c: &BuilderChanges) {
    let mut rows = Vec::new();
    for (label, change) in [
        ("boot2deb", &c.version),
        ("commit", &c.commit),
        ("dirty", &c.dirty),
        ("config commit", &c.config_commit),
        ("config dirty", &c.config_dirty),
        ("ferroday-cage", &c.ferroday_cage),
        ("host arch", &c.host_arch),
        ("target arch", &c.target_arch),
        ("CROSS_COMPILE", &c.cross_compile),
    ] {
        if let Some(change) = change {
            rows.push(vec![label.to_string(), arrow(change)]);
        }
    }
    for ArchiveChange {
        mirror,
        suite,
        release_sha256,
    } in &c.archives
    {
        rows.push(vec![
            format!("archive {mirror} {suite}"),
            commit_arrow(release_sha256),
        ]);
    }
    print_columns(&rows);
}

/// One series' file delta as a JSON object, for `--json`.
fn delta_json((axis, delta): &(PinKind, SeriesDelta)) -> serde_json::Value {
    match delta {
        SeriesDelta::Compared {
            series,
            added,
            removed,
            modified,
            reordered,
        } => serde_json::json!({
            "axis": axis, "series": series, "status": "compared",
            "added": added, "removed": removed, "modified": modified,
            "reordered": reordered,
        }),
        SeriesDelta::Unavailable { series, why } => serde_json::json!({
            "axis": axis, "series": series, "status": "unavailable", "why": why,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::diff::Change;

    /// A provenance side reads the manifest its own build published, named for the
    /// artifact stem, and not the committed name its `manifest` key contains.
    #[test]
    fn a_provenance_side_reads_the_manifest_published_beside_it() {
        assert_eq!(
            published_manifest(Path::new("out/asus-c201-forky.provenance.toml")),
            Some(Path::new("out/asus-c201-forky.pkgs.lock").to_path_buf())
        );
        assert_eq!(
            published_manifest(Path::new("recipes/asus-c201/forky.lock")),
            None
        );
    }

    /// A manifest beside a document is read as that document's only when it is the file the
    /// document pins.
    #[test]
    fn a_manifest_another_build_wrote_is_not_compared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pkgs.lock");
        assert_eq!(read_manifest(&path, None), None);
        std::fs::write(&path, "libc6 2.41-1 arm64 aaaa\n").unwrap();
        let sha256 = boot2deb_engine::manifest::digest(&path).unwrap();
        assert_eq!(read_manifest(&path, Some(&sha256)).unwrap().len(), 1);
        assert_eq!(read_manifest(&path, Some(&"0".repeat(64))), None);
        assert_eq!(read_manifest(&path, None), None);
    }

    /// The rows of the source table between two locks that differ as `edit` says.
    fn table(edit: fn(&mut boot2deb_core::lock::Lock)) -> Vec<Vec<String>> {
        let old = boot2deb_core::testsupport::full_lock();
        let mut new = old.clone();
        edit(&mut new);
        let report = compare(&Side::from_lock("a", &old), &Side::from_lock("b", &new));
        let Section::Compared { changes, .. } = report.sources else {
            panic!("both locks pin sources");
        };
        source_rows(&changes)
    }

    /// The source table gains a revision column only when a row moved one, so every other
    /// diff has no empty column.
    #[test]
    fn the_source_table_shows_a_revision_column_only_when_one_moved() {
        let rows = table(|l| l.userspace[0].reference = "multicore".into());
        assert_eq!(rows[0], ["axis", "ref", "commit"]);
        assert_eq!(rows[1].len(), 3);

        let rows = table(|l| {
            l.userspace[0].reference = "multicore".into();
            l.uboot.as_mut().unwrap().revision = 2;
        });
        assert_eq!(rows[0], ["axis", "ref", "commit", "revision"]);
        assert_eq!(rows[1], ["u-boot", "", "", "1 -> 2"]);
        assert_eq!(rows[2][3], "");
    }

    /// A digest column appears for the axis that moved one, with each architecture's
    /// digest shortened under its name.
    #[test]
    fn the_source_table_shows_a_moved_digest_shortened() {
        let rows = table(|l| {
            let sdk = &mut l.apps[0].dotnet.as_mut().unwrap().sdk;
            sdk.sha512.insert("amd64".into(), "b".repeat(128));
        });
        assert_eq!(rows[0], ["axis", "ref", "commit", "digest"]);
        assert_eq!(rows[1][3], "amd64:aaaaaaaaaaaa -> amd64:bbbbbbbbbbbb");
    }

    fn side(label: &str, epoch: u64) -> Side {
        Side {
            label: label.into(),
            rootfs: Some(boot2deb_core::diff::RootfsFacts {
                distro: "debian".into(),
                suite: "forky".into(),
                source_date_epoch: epoch,
                manifest_sha256: None,
                snapshot: None,
            }),
            ..Side::default()
        }
    }

    /// Agreement is claimed over what was compared. A report that compared nothing says
    /// that, and one that found a difference claims neither.
    #[test]
    fn the_closing_line_claims_agreement_only_where_something_was_compared() {
        let report = compare(&side("a", 1), &side("b", 1));
        let mut verdict = Verdict::default();
        verdict.add(section("packages", &report.packages, |_| {}));
        verdict.add(section("builder", &report.builder, |_| {}));
        assert!(verdict.closing_line().unwrap().starts_with("nothing was"));
        verdict.add(section("rootfs", &report.rootfs, |_| {}));
        assert!(verdict.closing_line().unwrap().contains("the same thing"));

        let moved = compare(&side("a", 1), &side("b", 2));
        verdict.add(section("rootfs", &moved.rootfs, |_| {}));
        assert_eq!(verdict.closing_line(), None);
    }

    /// `--json` prints the sections that were asked for and no others, and every section
    /// of the report has a name that selects it.
    #[test]
    fn the_json_report_has_only_the_selected_sections() {
        let report = compare(&side("a", 1), &side("b", 2));
        let keys = |sections: &[SectionArg]| -> Vec<String> {
            let doc = json_report(&report, &[], |s| {
                sections.is_empty() || sections.contains(&s)
            })
            .unwrap();
            let mut keys: Vec<String> = doc.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&[SectionArg::Rootfs]), ["left", "right", "rootfs"]);
        assert_eq!(
            keys(&[SectionArg::Patches]),
            ["left", "patch_files", "patches", "right"]
        );
        let mut all: Vec<String> = SectionArg::value_variants()
            .iter()
            .map(|s| s.json_key().to_string())
            .chain(["left", "right", "patch_files"].map(String::from))
            .collect();
        all.sort();
        assert_eq!(keys(&[]), all);
    }

    #[test]
    fn an_arrow_marks_a_side_that_does_not_state_the_value() {
        assert_eq!(
            arrow(&Change {
                from: Some("v7.1.5".into()),
                to: Some("v7.1.6".into())
            }),
            "v7.1.5 -> v7.1.6"
        );
        // An axis that appeared: the left side has nothing to say, which reads as a
        // dash rather than as an empty string a reader would take for a bug.
        assert_eq!(
            arrow(&Change {
                from: None,
                to: Some("v1.3.0".into())
            }),
            "- -> v1.3.0"
        );
    }

    #[test]
    fn commit_ids_are_shortened_on_both_sides() {
        let long = |c: char| c.to_string().repeat(40);
        assert_eq!(
            commit_arrow(&Change {
                from: Some(long('a')),
                to: Some(long('b'))
            }),
            "aaaaaaaaaaaa -> bbbbbbbbbbbb"
        );
    }

    /// The GPU firmware is a section of its own, selected as `--section gpu-firmware`
    /// beside the rkbin `blobs`.
    #[test]
    fn the_gpu_firmware_section_is_selectable_by_name() {
        let name = |s: SectionArg| s.to_possible_value().unwrap().get_name().to_owned();
        assert_eq!(name(SectionArg::GpuFirmware), "gpu-firmware");
        assert!(SectionArg::from_str("gpu-firmware", false) == Ok(SectionArg::GpuFirmware));
    }
}
