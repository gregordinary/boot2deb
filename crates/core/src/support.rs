//! The generated support matrix: every shipped recipe's declared support claim,
//! joined to the exact pins its lock records.
//!
//! Pure and deterministic — it reads the committed config and lock files and
//! formats them, resolving nothing upstream.
//!
//! The matrix exists so "which patch series worked with which kernel, on what
//! board" is answerable without decoding a SHA. It is *generated* on purpose. The
//! locks already hold every pin, so a table derived from them cannot drift from what
//! was actually built. There is no second copy for someone to forget.
//!
//! One thing no lock can know is whether a human booted the result, and when. That is
//! the recipe's [`Support`] claim, which is the only hand-written input here.

use crate::diff::{self, Change, Section, Side};
use crate::hex::short;
use crate::lock::{blob_pin_file, AppliedSeries, Bl31, GitPin, Lock};
use crate::model::{Caveat, CaveatScope, Support, SupportStatus};
use crate::pins::{PinKind, SourcePin};
use crate::{BuildPoint, ConfigError, ConfigRoot};

/// One row: a shipped recipe, the point it builds, and what is claimed about it.
///
/// Every field but [`status`](Self::status) and [`date`](Self::date) is read from
/// the recipe's resolution and its lock. A row therefore cannot describe a point the
/// build would not produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixRow {
    /// Recipe name — the handle `boot2deb build` takes.
    pub recipe: String,
    /// Device the recipe builds.
    pub device: String,
    /// Debian suite, or [`None`] for a u-boot-only recipe, which resolves no rootfs.
    pub suite: Option<String>,
    /// Kernel definition id (e.g. `rk3588-mainline-7.1`), or [`None`] for a
    /// u-boot-only recipe, which resolves no kernel.
    pub kernel: Option<String>,
    /// The recipe's lock, which the other cells of the row are read from.
    pub lock: Lock,
    /// The maintainer's claim.
    pub status: SupportStatus,
    /// `YYYY-MM-DD` the claim was last established.
    pub date: String,
    /// The commit a validated claim's image was built from, truncated for display.
    /// [`None`] for any other claim.
    pub commit: Option<String>,
    /// What this build point does not do
    /// ([`ResolvedBuild::caveats`](crate::model::ResolvedBuild::caveats)): the SoC's,
    /// the board's, and the recipe's limitations concatenated. Empty for a point whose
    /// layers declare none.
    ///
    /// The one part of a row that is neither a pin nor a claim about a pin. It is
    /// here rather than in a document of its own, because a status without its
    /// limitations overstates itself. `validated` means an image booted, not that
    /// everything on the board works.
    pub caveats: Vec<Caveat>,
}

/// The matrix plus the recipes deliberately left out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matrix {
    /// One row per recipe declaring a support claim, ordered by recipe name.
    pub rows: Vec<MatrixRow>,
    /// Recipes containing no claim, ordered by name. Reported rather than silently
    /// dropped. For a locally authored recipe an absent claim is correct, but for one
    /// about to ship it is an omission. Only the caller knows which it is.
    pub unclaimed: Vec<String>,
    /// Recipes whose lock does not describe what they resolve to, ordered by name. They
    /// have no row: the claim is about one build, and the pins are another's.
    pub mismatched: Vec<Mismatch>,
}

/// A recipe whose committed lock is not a lock of it. The lock is another recipe's, copied
/// over, or its own from before the recipe or the config tree changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The recipe.
    pub recipe: String,
    /// What the lock and the resolved recipe disagree about.
    pub why: String,
}

/// Build the matrix from the committed recipes and locks under `root`.
///
/// Resolution supplies the declarative axes (device, kernel id, suite), so a recipe
/// that omits one and inherits the device default is still described completely. The
/// lock supplies the exact refs and commits.
///
/// A recipe whose lock is missing is an error rather than an empty row. A shipped
/// recipe without one is not buildable, so there is no validated point to describe.
///
/// A row joins a claim to the pins of a lock, and a lock does not say whose it is. `check` therefore decides whether the lock is one of what the recipe resolves to, and
/// says what differs where it is not. It is the caller's because the check a build makes
/// also reads the kernel fragments, which this crate does not. A recipe it refuses goes
/// in [`Matrix::mismatched`].
pub fn matrix(
    root: &ConfigRoot,
    check: impl Fn(&crate::ResolvedBuild, &Lock) -> Result<(), String>,
) -> Result<Matrix, ConfigError> {
    let mut out = Matrix::default();
    for recipe in root.list_recipes()? {
        let Some(claim) = root.recipe(&recipe)?.support else {
            out.unclaimed.push(recipe);
            continue;
        };
        let build = crate::resolve_recipe(root, &recipe, &Default::default())?;
        let lock = root.lock(&BuildPoint::parse(&recipe)?)?;
        if let Err(why) = check(&build, &lock) {
            out.mismatched.push(Mismatch { recipe, why });
            continue;
        }
        out.rows.push(row(recipe, &claim, &build, lock));
    }
    Ok(out)
}

/// Assemble one row from a recipe's claim, its resolution, and its lock.
fn row(
    recipe: String,
    claim: &Support,
    build: &crate::model::ResolvedBuild,
    lock: Lock,
) -> MatrixRow {
    MatrixRow {
        recipe,
        device: build.device.clone(),
        suite: build.image.as_ref().map(|i| i.suite.clone()),
        kernel: build.image.as_ref().map(|i| i.kernel.id().to_string()),
        lock,
        status: claim.status,
        date: claim.date.clone(),
        commit: claim.commit.as_ref().map(|c| short(c).to_string()),
        // From the resolution, not from `claim`: the recipe's own caveats are only
        // the narrowest scope, and resolution is what joins them to the rest.
        caveats: build.caveats.clone(),
    }
}

impl MatrixRow {
    /// The caveats the hardware imposes, meaning the SoC's and the board's. They are
    /// the same under every recipe for this device, and so are rendered once per
    /// device.
    ///
    /// Membership is by scope rather than by "not a recipe's". A feature's caveats
    /// hold only where that feature is selected. Listing them under the device would
    /// claim them for every recipe on the board, including the ones that did not
    /// select it.
    pub fn hardware_caveats(&self) -> impl Iterator<Item = &Caveat> {
        self.caveats
            .iter()
            .filter(|c| matches!(c.scope, CaveatScope::Soc | CaveatScope::Device))
    }

    /// The caveats this build point imposes on top of the hardware's: its own, and
    /// those of the kernel and the features it selected. All of them vary between recipes
    /// for one device, which is what makes them a per-recipe list.
    pub fn build_point_caveats(&self) -> impl Iterator<Item = &Caveat> {
        self.caveats
            .iter()
            .filter(|c| !matches!(c.scope, CaveatScope::Soc | CaveatScope::Device))
    }

    /// Whether this build point states any limitation beyond the hardware's.
    pub fn has_build_point_caveats(&self) -> bool {
        self.build_point_caveats().next().is_some()
    }

    /// The row's cells, one per [`COLUMNS`] entry. Both renderings of the matrix are these
    /// cells, so they state the same thing and only their decoration differs.
    pub fn cells(&self) -> [Cell; COLUMNS.len()] {
        let lock = &self.lock;
        let kernel = match (&self.kernel, &lock.kernel) {
            (Some(id), Some(pin)) => Cell::code(id).text(" ").push_code(&pin.reference),
            // A distro kernel's version is set by the suite's package set rather than by a
            // commit, so the lock has none to state.
            (Some(id), None) => Cell::code(id).text(" (from the suite)"),
            (None, _) => Cell::plain("(u-boot only)"),
        };
        let bl31 = match lock.bl31() {
            Some(Bl31::Rkbin(pin)) => Cell::plain("rkbin ").push_code(blob_pin_file(pin)),
            Some(Bl31::Tfa(pin)) => Cell::plain("TF-A ").pin(&pin.reference, &pin.commit),
            None => Cell::plain("none"),
        };
        // A `.ko` built from a driver repository is shipped bytes like any other pin, so
        // each module states its own.
        let kmods = Cell::list(&lock.kmods, |cell, k| {
            cell.push_code(&k.name)
                .text(" ")
                .pin(&k.reference, &k.commit)
        });
        let as_of = match &self.commit {
            Some(commit) => Cell::plain(&self.date)
                .text(" (")
                .push_code(commit)
                .text(")"),
            None => Cell::plain(&self.date),
        };
        [
            Cell::code(&self.recipe),
            Cell::plain(&self.device),
            Cell::plain(self.suite.as_deref().unwrap_or("—")),
            kernel,
            Cell::patches(
                lock.kernel.as_ref().and_then(|k| k.patches.as_ref()),
                lock.patches.as_ref(),
            ),
            Cell::patches(
                lock.uboot.as_ref().and_then(|u| u.patches.as_ref()),
                lock.patches.as_ref(),
            ),
            bl31,
            kmods,
            Cell::code(self.status.as_str()),
            as_of,
        ]
    }
}

/// The matrix's columns, in the order [`MatrixRow::cells`] fills them.
pub const COLUMNS: [&str; 10] = [
    "Recipe", "Device", "Suite", "Kernel", "Patches", "U-boot", "BL31", "Modules", "Status",
    "As of",
];

/// One cell of the matrix: runs of text, each a value a reader would copy or prose about
/// one.
///
/// The values are ids, tags and commits, which the page sets in code. The words around them
/// ("from the suite", "none") are not values, and code would invite reading them as such.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cell(Vec<(bool, String)>);

impl Cell {
    /// A cell of prose.
    fn plain(text: &str) -> Self {
        Cell::default().text(text)
    }

    /// A cell of one value.
    fn code(value: &str) -> Self {
        Cell::default().push_code(value)
    }

    fn text(mut self, text: &str) -> Self {
        self.0.push((false, text.to_string()));
        self
    }

    fn push_code(mut self, value: &str) -> Self {
        self.0.push((true, value.to_string()));
        self
    }

    /// `ref (commit)`, the commit truncated for display.
    fn pin(self, reference: &str, commit: &str) -> Self {
        self.push_code(reference)
            .text(" (")
            .push_code(short(commit))
            .text(")")
    }

    /// Each of `items` as `each` adds it, comma-joined, or `none`.
    fn list<T>(items: &[T], each: impl Fn(Cell, &T) -> Cell) -> Self {
        if items.is_empty() {
            return Cell::plain("none");
        }
        let mut cell = Cell::default();
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                cell = cell.text(", ");
            }
            cell = each(cell, item);
        }
        cell
    }

    /// The series applied to a tree, then the release and commit of the `patches` repository
    /// they come from. `none` where no series applies.
    fn patches(applied: Option<&AppliedSeries>, from: Option<&GitPin>) -> Self {
        match (applied, from) {
            (Some(applied), Some(from)) => {
                Cell::list(&applied.series, |cell, series| cell.push_code(series))
                    .text(" ")
                    .pin(&from.reference, &from.commit)
            }
            _ => Cell::plain("none"),
        }
    }

    /// The cell for a terminal, undecorated.
    pub fn terminal(&self) -> String {
        self.0.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// The cell for a markdown table, its values in code spans.
    pub fn markdown(&self) -> String {
        self.0
            .iter()
            .map(|(code, text)| match code {
                true => format!("`{text}`"),
                false => text.clone(),
            })
            .collect()
    }
}

/// Describe what moved between two locks, one line per changed axis.
///
/// This is the evidence question behind a [`Validated`](SupportStatus::Validated)
/// claim. The claim rests on a build from specific pins, so a re-pin that moves any
/// of them retires the evidence. The claim would otherwise transfer, silently, to a
/// combination nobody booted.
///
/// `update` has both locks, which makes it the one place the drift can be caught as it
/// is introduced rather than audited for later.
///
/// An axis absent from one lock and present in the other is a change. Gaining or
/// losing a patched tree or a bootloader is exactly the kind of move that invalidates
/// a boot claim.
///
/// It is [`diff::compare`] of the two locks without the rows a claim does not rest on:
///
/// - A clone URL, since a commit id identifies the tree whichever repository serves it.
/// - The commit of the `patches` repository, of rkbin, and of the GPU firmware's. Each is
///   where files are fetched from, and what was built is their contents. The digest of each
///   tree's applied patches and the hash of each blob are compared instead. A `patches`
///   commit that changes nothing a recipe applies therefore keeps its claim, its revisions
///   and its epoch.
/// - The names of a tree's series, where another list comes to the same patches.
/// - The package manifest, the snapshot and the epoch, which a build or an `update`
///   writes and no build reads as a choice.
///
/// Both locks have their final revisions when this compares them, so a caller that
/// replaces a lock takes the old one's revisions over first
/// ([`Lock::follow`](crate::lock::Lock::follow)).
pub fn pin_changes(prev: &Lock, next: &Lock) -> Vec<String> {
    let mut out = Vec::new();
    let mut moved = |label: &str, change: &Option<Change>, show: fn(&str) -> String| {
        if let Some(Change { from, to }) = change {
            let side = |v: &Option<String>| v.as_deref().map_or_else(|| "none".to_string(), show);
            out.push(format!("{label} {} -> {}", side(from), side(to)));
        }
    };
    let (before, after) = (prev.source_pins(), next.source_pins());
    let report = diff::compare(&Side::from_lock("", prev), &Side::from_lock("", next));

    if let Section::Compared { changes, .. } = &report.kernel {
        moved("kernel definition", &changes.id, str::to_string);
    }
    for row in diff::compare_pins(&before, &after) {
        let label = row.axis.label();
        // Written as one value, so a commit that moves under a branch shows the branch.
        if row.reference.is_some() || row.commit.is_some() {
            let pin = |pins: &[SourcePin]| {
                let pin = pins.iter().find(|p| p.kind == row.axis)?;
                Some(match &pin.commit {
                    Some(commit) => format!("{} ({})", pin.reference, short(commit)),
                    None => pin.reference.clone(),
                })
            };
            let change = Change {
                from: pin(&before),
                to: pin(&after),
            };
            // These commits are where files are fetched from, not what ships. One that
            // moved with every digest unchanged ships the same bytes.
            if !matches!(
                row.axis,
                PinKind::Patches | PinKind::Rkbin | PinKind::GpuFirmware
            ) {
                moved(&label, &Some(change), str::to_string);
            }
        }
        moved(&format!("{label} revision"), &row.revision, str::to_string);
        moved(&format!("{label} digest"), &row.digest, short_digest);
    }
    for row in diff::compare_applied(&before, &after) {
        let pin = |pins: &[SourcePin]| pins.iter().find(|p| p.kind == row.axis).cloned();
        // Where the tree itself was gained or lost, its own line above is the report.
        let (Some(was), Some(now), Some(_)) = (pin(&before), pin(&after), &row.sha256) else {
            continue;
        };
        let shown = |pin: SourcePin| {
            pin.patches
                .map(|p| format!("{} ({})", p.series.join(", "), short(&p.sha256)))
        };
        let change = Change {
            from: shown(was),
            to: shown(now),
        };
        moved(
            &format!("{} patches", row.axis),
            &Some(change),
            str::to_string,
        );
    }
    if let Section::Compared { changes, .. } = &report.rootfs {
        moved("distro", &changes.distro, str::to_string);
        moved("suite", &changes.suite, str::to_string);
    }
    if let Section::Compared { changes, .. } = &report.extra_debs {
        for deb in changes {
            let label = format!("extra deb {}", deb.location);
            moved(&label, &deb.sha256, short_digest);
            moved(&format!("{label} targets"), &deb.targets, str::to_string);
        }
    }
    for section in [&report.blobs, &report.gpu_firmware] {
        if let Section::Compared { changes, .. } = section {
            for blob in changes {
                moved(&blob.axis, &Some(blob.pin.clone()), str::to_string);
            }
        }
    }
    out
}

/// A digest truncated for display. An SDK's is one per host architecture, and each keeps
/// its architecture.
fn short_digest(digest: &str) -> String {
    digest
        .split(',')
        .map(|part| match part.split_once(':') {
            Some((arch, hex)) => format!("{arch}:{}", short(hex)),
            None => short(part).to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Header marking the rendered page generated, in the spirit of the lock banner:
/// the file is an output, and editing it is a change that the next generation
/// discards.
const PAGE_BANNER: &str = "\
<!-- Generated by `boot2deb support-matrix --markdown`; do not hand-edit.
     Regenerate after changing a recipe's [support] claim or re-pinning a lock. -->
";

/// The prose above the table. Fixed text, emitted with the table so the whole page
/// is one generated artifact — a page half generated and half hand-written has a
/// seam someone eventually edits on the wrong side.
const PAGE_INTRO: &str = "\
# Support matrix

What each shipped recipe has been taken through, and against which pins. Every
column but the last two is read from the recipe's lock — the exact pins a build
resolves — so this table cannot claim a combination that was never built.

| Status | Meaning |
|---|---|
| `validated` | An image built from this recipe booted on the hardware. |
| `expected` | Derived from a validated sibling, differing only along an axis not expected to change the outcome; never built, or built and never booted. |
| `experimental` | Under active bring-up. It may not build. |

The date is when the claim was last established: for `validated`, the day the image
booted, beside the commit that image was built from; otherwise the day the claim was
last assessed. Re-pinning a lock under a `validated` claim is flagged by
`boot2deb update`, because moving the pins retires the evidence the claim rested on.
An edit to the configuration a build reads retires it as surely, and
`boot2deb affected --claims` names each `validated` claim whose inputs have changed
since its commit.

A status says how far a build point has been taken, not that everything on the board
works. What each one does *not* do is under [Caveats](#caveats) below, and is printed
at the end of a build of that recipe.
";

/// Heading and prose above the caveat list.
const CAVEATS_INTRO: &str = "
## Caveats

Limitations that hold whatever you build: they come from the silicon, the board, a
capability the recipe selected, or the build point itself, and no rebuild lifts them.
The first two are listed once per device, since they hold for every recipe on it; the
rest are listed per recipe, and a `(feature)` tag marks the ones that follow their
capability onto any other recipe composing it. A recipe with none listed is not a
recipe with none — nothing mechanical establishes that — only one that states none.

Anything a running system could be asked about belongs in that board's selftest
expectations instead, where it fails rather than merely informs. These are the ones
that cannot be checked from the running system.
";

/// Render the matrix as the complete `docs/src/reference/support-matrix.md` page.
///
/// The output is byte-for-byte what the committed page must contain. A test
/// regenerates it and compares, which is what keeps the page from going stale
/// without anyone noticing.
pub fn render_markdown(matrix: &Matrix) -> String {
    let mut s = String::from(PAGE_BANNER);
    s.push('\n');
    s.push_str(PAGE_INTRO);
    let row = |cells: &[String]| format!("| {} |\n", cells.join(" | "));
    s.push('\n');
    s.push_str(&row(&COLUMNS.map(String::from)));
    s.push_str(&format!("{}|\n", "|---".repeat(COLUMNS.len())));
    for r in &matrix.rows {
        s.push_str(&row(&r.cells().map(|cell| cell.markdown())));
    }
    // Below the table rather than in it: a caveat is a sentence, and sentences in a
    // cell make a table nothing can read. Omitted entirely when no recipe declares
    // one, so the page does not contain an empty heading.
    if matrix.rows.iter().any(|r| !r.caveats.is_empty()) {
        s.push_str(CAVEATS_INTRO);
        s.push_str(&render_caveats(matrix));
    }
    s
}

/// The caveat sections: one per device for what the hardware imposes, then one per
/// recipe for what only that build point does.
///
/// Grouped rather than listed per recipe because a board's limitations are the same
/// under each of its recipes, and repeating them three times buries the one line that
/// differs. Devices and recipes both appear in the matrix's own order, which is the
/// order of the table above.
fn render_caveats(matrix: &Matrix) -> String {
    let mut s = String::new();
    let mut seen_device: Vec<&str> = Vec::new();
    for r in &matrix.rows {
        if seen_device.contains(&r.device.as_str()) {
            continue;
        }
        let hardware: Vec<&Caveat> = r.hardware_caveats().collect();
        if hardware.is_empty() {
            continue;
        }
        seen_device.push(&r.device);
        s.push_str(&format!("\n### `{}`\n\n", r.device));
        for c in hardware {
            // The scope is shown because "the chip cannot" and "this board does not"
            // are different replies to "would another board do it".
            s.push_str(&format!("- *({})* {}\n", c.scope.as_str(), c.text));
        }
    }
    for r in matrix.rows.iter().filter(|r| r.has_build_point_caveats()) {
        s.push_str(&format!("\n### `{}`\n\n", r.recipe));
        for c in r.build_point_caveats() {
            // The heading is already the recipe, so tagging its own caveats `(recipe)`
            // restates it. "This came from the kernel or a feature you selected" is what
            // the heading does not say. It tells a reader the limitation follows that
            // choice onto any other recipe that makes it.
            match c.scope {
                CaveatScope::Recipe => s.push_str(&format!("- {}\n", c.text)),
                scope => s.push_str(&format!("- *({})* {}\n", scope.as_str(), c.text)),
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::applied;

    /// A row of `recipe` over `lock`, claimed on a date and with no caveat.
    fn row_of(recipe: &str, kernel: Option<&str>, lock: Lock) -> MatrixRow {
        MatrixRow {
            recipe: recipe.into(),
            device: recipe.split('/').next().unwrap().into(),
            suite: kernel.map(|_| "forky".into()),
            kernel: kernel.map(Into::into),
            status: SupportStatus::Expected,
            date: "2026-07-20".into(),
            commit: None,
            caveats: vec![],
            lock,
        }
    }

    /// The cell of `column`, as the terminal shows it.
    fn cell(row: &MatrixRow, column: &str) -> String {
        let i = COLUMNS.iter().position(|c| *c == column).unwrap();
        row.cells()[i].terminal()
    }

    /// A row's cells describe the lock, including the two shapes a lock can take:
    /// a compiled kernel with a patch series, and a distro kernel with neither.
    #[test]
    fn cells_report_what_the_lock_pins() {
        use crate::testsupport::full_lock;
        let compiled = row_of("turing-rk1/forky", Some("rk3588-mainline-7.4"), full_lock());
        assert_eq!(cell(&compiled, "Kernel"), "rk3588-mainline-7.4 v7.1.1");
        assert_eq!(cell(&compiled, "Patches"), "rk3588-accel main (pc)");
        assert_eq!(
            cell(&compiled, "U-boot"),
            "rk3588-uboot-fixes, turing-rk1-uboot main (pc)"
        );
        // Each BL31 provider states its own identity: a release and commit, or a file.
        assert_eq!(cell(&compiled, "BL31"), "TF-A v2.16.0 (tc)");
        assert_eq!(cell(&compiled, "Modules"), "rga3 main (kmc)");
        let mut rkbin = compiled.clone();
        rkbin.lock.tfa = None;
        rkbin.lock.blobs.as_mut().unwrap().atf = Some("rk3588_bl31_v1.56.elf@sha256:1".into());
        assert_eq!(cell(&rkbin, "BL31"), "rkbin rk3588_bl31_v1.56.elf");

        // A distro kernel pins no commit, because its version comes from the suite, and
        // applies no series. Neither cell may imply a pin the lock does not hold.
        let distro = row_of("asus-c201/forky", Some("debian-armmp"), Lock::default());
        assert_eq!(cell(&distro, "Kernel"), "debian-armmp (from the suite)");
        for column in ["Patches", "U-boot", "BL31", "Modules"] {
            assert_eq!(cell(&distro, column), "none", "{column}");
        }

        // A u-boot-only recipe has no kernel or suite, and its cells say so.
        let uboot_only = row_of("rk3576-generic/loader", None, Lock::default());
        assert_eq!(cell(&uboot_only, "Kernel"), "(u-boot only)");
        assert_eq!(cell(&uboot_only, "Suite"), "—");

        // A board with several out-of-tree modules states each one's pin.
        let mut with_kmods = compiled;
        let mut second = with_kmods.lock.kmods[0].clone();
        second.name = "sunplus".into();
        with_kmods.lock.kmods.push(second);
        assert_eq!(
            cell(&with_kmods, "Modules"),
            "rga3 main (kmc), sunplus main (kmc)"
        );
    }

    /// The rendered page contains the generated banner and one table row per matrix
    /// row, in matrix order.
    #[test]
    fn the_rendered_page_is_a_generated_artifact() {
        let matrix = |row: MatrixRow| Matrix {
            rows: vec![row],
            unclaimed: vec![],
            mismatched: Vec::new(),
        };
        let row = row_of("asus-c201/forky", Some("debian-armmp"), Lock::default());
        let page = render_markdown(&matrix(row.clone()));
        assert!(page.starts_with("<!-- Generated by"));
        assert!(page.contains("| `asus-c201/forky` | asus-c201 | forky |"));
        assert!(page.contains("| `expected` | 2026-07-20 |"));
        // A validated row shows the commit its claim rests on beside the boot date.
        let validated = render_markdown(&matrix(MatrixRow {
            status: SupportStatus::Validated,
            date: "2026-07-14".into(),
            commit: Some("7d1c6f5ec599".into()),
            ..row
        }));
        assert!(
            validated.contains("| `validated` | 2026-07-14 (`7d1c6f5ec599`) |"),
            "{validated}"
        );
        // A distro kernel's qualifier is prose, not a value: setting "(from the
        // suite)" in a code span would read as something to copy into a config.
        assert!(page.contains("| `debian-armmp` (from the suite) | none |"));
        // Every status the enum has is documented in the legend, so a new
        // variant cannot ship into the table undescribed.
        for status in SupportStatus::all() {
            assert!(
                PAGE_INTRO.contains(&format!("`{status}`")),
                "the page legend does not describe status '{status}'"
            );
        }
    }

    /// A lock parsed from its committed TOML form, for the pin-diff tests.
    fn lock(toml: &str) -> Lock {
        toml::from_str(toml).unwrap()
    }

    const BASE: &str = "\
[kernel]
id = \"rk3588-mainline-7.1\"
source = \"https://example.invalid/linux.git\"
ref = \"v7.1.1\"
commit = \"c9acdc466e9aa96352f658b9276aa8a45b8e817d\"
revision = 1
config_sha256 = \"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd\"

[kernel.patches]
series = [\"rk3588-accel\"]
sha256 = \"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\"

[patches]
source = \"https://example.invalid/patches.git\"
ref = \"main\"
commit = \"527d03d54ea68a375b814ccb3314901530cb8b32\"

[rootfs]
distro = \"debian\"
suite = \"forky\"
source_date_epoch = 1790347034
";

    #[test]
    fn a_re_pin_reports_every_axis_that_moved() {
        // An unchanged lock has moved nothing: the guard must not cry wolf on a
        // routine `update` that re-resolves to the same commits.
        assert!(pin_changes(&lock(BASE), &lock(BASE)).is_empty());

        // A kernel bump shows the axis and both sides of the move, so a reader can
        // see what the claim used to rest on.
        let bumped = BASE.replace("v7.1.1", "v7.1.4").replace(
            "c9acdc466e9aa96352f658b9276aa8a45b8e817d",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        );
        assert_eq!(
            pin_changes(&lock(BASE), &lock(&bumped)),
            ["kernel v7.1.1 (c9acdc466e9a) -> v7.1.4 (a1b2c3d4e5f6)"]
        );

        // Losing a whole axis is a change, not an absence to skip over: a build that
        // stops applying a patch series is not the build that was validated.
        let (head, tail) = (
            BASE.find("[kernel.patches]").unwrap(),
            BASE.find("[rootfs]").unwrap(),
        );
        let no_patches = lock(&format!("{}{}", &BASE[..head], &BASE[tail..]));
        assert_eq!(
            pin_changes(&lock(BASE), &no_patches),
            ["kernel patches rk3588-accel (eeeeeeeeeeee) -> none"]
        );

        // The `patches` repository is where a series is fetched from. Its commit moving
        // moves no evidence while every package is patched with the same patches.
        let fetched_elsewhere = BASE.replace(
            "527d03d54ea68a375b814ccb3314901530cb8b32",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
        );
        assert!(pin_changes(&lock(BASE), &lock(&fetched_elsewhere)).is_empty());

        // Independent moves are reported together rather than one per run.
        let suite_and_kernel = bumped.replace("suite = \"forky\"", "suite = \"trixie\"");
        assert_eq!(
            pin_changes(&lock(BASE), &lock(&suite_and_kernel)),
            [
                "kernel v7.1.1 (c9acdc466e9a) -> v7.1.4 (a1b2c3d4e5f6)",
                "suite forky -> trixie",
            ]
        );
    }

    /// The pins that move without a ref or a commit moving. Each is part of what was
    /// booted: a series taken out of the list, a fragment edited under an unchanged
    /// kernel, another definition at the same tag, a revision. A re-pin that moves one
    /// moves the claim's basis.
    #[test]
    fn a_pin_that_moves_under_an_unchanged_commit_is_a_reported_move() {
        type Edit = fn(&mut Lock);
        let edits: [(Edit, &str); 14] = [
            (
                |l| {
                    let kernel = l.kernel.as_mut().unwrap();
                    kernel.patches = Some(applied(&["rk3588-accel", "rocket"], "b1"));
                },
                "kernel patches rk3588-accel (a1a1a1a1a1a1) -> rk3588-accel, rocket (b1b1b1b1b1b1)",
            ),
            (
                |l| {
                    let uboot = l.uboot.as_mut().unwrap();
                    uboot.patches.as_mut().unwrap().sha256 = "b1".repeat(32);
                },
                "u-boot patches rk3588-uboot-fixes, turing-rk1-uboot (a4a4a4a4a4a4) -> \
                 rk3588-uboot-fixes, turing-rk1-uboot (b1b1b1b1b1b1)",
            ),
            (
                |l| l.kernel.as_mut().unwrap().config_sha256 = "0".repeat(64),
                "kernel digest dddddddddddd -> 000000000000",
            ),
            (
                |l| l.uboot.as_mut().unwrap().config_sha256 = "0".repeat(64),
                "u-boot digest 999999999999 -> 000000000000",
            ),
            (
                |l| l.kernel.as_mut().unwrap().id = "other".into(),
                "kernel definition rk3588-mainline-7.4 -> other",
            ),
            (
                |l| l.kernel.as_mut().unwrap().revision = 2,
                "kernel revision 1 -> 2",
            ),
            (
                |l| l.uboot.as_mut().unwrap().revision = 2,
                "u-boot revision 1 -> 2",
            ),
            (
                |l| l.rootfs.as_mut().unwrap().distro = "ubuntu".into(),
                "distro debian -> ubuntu",
            ),
            (
                |l| l.extra_debs[0].targets = vec![crate::model::ExtraDebTarget::Ffmpeg],
                "extra deb https://vendor.example/foo_1.2_arm64.deb targets image -> ffmpeg",
            ),
            (
                |l| l.apps[0].patches = None,
                "app:jellyfin patches jellyfin (a5a5a5a5a5a5) -> none",
            ),
            (
                |l| {
                    let sdk = &mut l.apps[0].dotnet.as_mut().unwrap().sdk;
                    sdk.sha512.insert("amd64".into(), "b".repeat(128));
                },
                "app:jellyfin:sdk digest amd64:aaaaaaaaaaaa -> amd64:bbbbbbbbbbbb",
            ),
            (
                |l| l.tfa.as_mut().unwrap().commit = "other".into(),
                "tf-a v2.16.0 (tc) -> v2.16.0 (other)",
            ),
            (
                |l| l.blobs.as_mut().unwrap().tpl = Some("tpl@sha256:2".into()),
                "rkbin:tpl tpl@sha256:1 -> tpl@sha256:2",
            ),
            (
                |l| l.gpu_firmware.as_mut().unwrap().files = vec!["start.elf@sha256:3".into()],
                "gpu-firmware:start.elf start.elf@sha256:2 -> start.elf@sha256:3",
            ),
        ];
        let base = crate::testsupport::full_lock();
        for (edit, expected) in edits {
            let mut next = base.clone();
            edit(&mut next);
            assert_eq!(pin_changes(&base, &next), [expected]);
        }
    }

    /// What a claim does not rest on: where a tree is cloned from, since the commit
    /// identifies it, and what an earlier build captured.
    #[test]
    fn a_moved_url_or_a_dropped_capture_is_not_a_moved_pin() {
        let base = crate::testsupport::full_lock();
        let mut next = base.clone();
        next.kernel.as_mut().unwrap().source = "https://mirror.invalid/linux.git".into();
        next.blobs.as_mut().unwrap().commit = "0".repeat(40);
        next.patches.as_mut().unwrap().commit = "0".repeat(40);
        next.rootfs.as_mut().unwrap().manifest_sha256 = None;
        next.snapshot = None;
        assert!(pin_changes(&base, &next).is_empty());
    }

    /// A lock's per-item pins — one per out-of-tree module, one per pre-built `.deb` —
    /// are part of its identity too: each is a `.ko` or a package the image ships,
    /// so moving one under a `validated` claim leaves the claim describing different
    /// bytes. Keyed by the item's own name, so a board's modules move independently.
    #[test]
    fn moving_a_kmod_or_an_extra_deb_is_a_reported_move() {
        const WITH_ITEMS: &str = "\
[[kmods]]
name = \"aic8800\"
source = \"https://example.invalid/aic8800.git\"
ref = \"main\"
commit = \"1111111111111111111111111111111111111111\"
revision = 1
inputs_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"

[[kmods]]
name = \"sunplus\"
source = \"https://example.invalid/sunplus.git\"
ref = \"v1.2\"
commit = \"2222222222222222222222222222222222222222\"
revision = 1
inputs_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"

[[extra_debs]]
url = \"https://example.invalid/vendor-firmware.deb\"
sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
";
        assert!(pin_changes(&lock(WITH_ITEMS), &lock(WITH_ITEMS)).is_empty());

        // One module bumped: named individually, so the reader sees which driver moved
        // rather than "kmods changed".
        let bumped = WITH_ITEMS.replace(
            "1111111111111111111111111111111111111111",
            "3333333333333333333333333333333333333333",
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&bumped)),
            ["kmod:aic8800 main (111111111111) -> main (333333333333)"]
        );

        // A content-pinned deb has no ref or commit between the claim and the bytes,
        // so the sha256 is the axis.
        let rehashed = WITH_ITEMS.replace(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&rehashed)),
            ["extra deb https://example.invalid/vendor-firmware.deb \
                 aaaaaaaaaaaa -> bbbbbbbbbbbb"]
        );

        // A setting that moved with no pin moves the revision and the digest. The image
        // ships another module, so it is a move like any other.
        let resettled = WITH_ITEMS
            .replacen("revision = 1", "revision = 2", 1)
            .replacen(&"0".repeat(64), &"1".repeat(64), 1);
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&resettled)),
            [
                "kmod:aic8800 revision 1 -> 2",
                "kmod:aic8800 digest 000000000000 -> 111111111111",
            ]
        );

        // Dropping a module entirely is a move to `none`, not silence.
        let (head, _) =
            WITH_ITEMS.split_at(WITH_ITEMS.find("[[kmods]]\nname = \"sunplus\"").unwrap());
        let dropped = format!(
            "{head}{}",
            &WITH_ITEMS[WITH_ITEMS.find("[[extra_debs]]").unwrap()..]
        );
        assert_eq!(
            pin_changes(&lock(WITH_ITEMS), &lock(&dropped)),
            ["kmod:sunplus v1.2 (222222222222) -> none"]
        );
    }

    /// An application's commit decides a binary the image ships, so moving it is a move
    /// like any other pin's, keyed by the app's name.
    #[test]
    fn moving_an_app_pin_is_a_reported_move() {
        let with_app = format!(
            "\
[[apps]]
name = \"jellyfin\"
source = \"https://example.invalid/jellyfin.git\"
ref = \"v12.1\"
commit = \"{app}\"
revision = 1
inputs_sha256 = \"{inputs}\"

[apps.dotnet.packaging]
source = \"https://example.invalid/jellyfin-packaging.git\"
ref = \"v12.1-1\"
commit = \"{packaging}\"

[apps.dotnet.sdk]
version = \"10.0.401\"

[apps.dotnet.sdk.sha512]
amd64 = \"{sha512}\"

[apps.dotnet.nuget]
manifest = \"x.jellyfin.nuget.lock\"
manifest_sha256 = \"{nuget}\"
",
            app = "4".repeat(40),
            inputs = "0".repeat(64),
            packaging = "6".repeat(40),
            sha512 = "a".repeat(128),
            nuget = "7".repeat(64),
        );
        assert!(pin_changes(&lock(&with_app), &lock(&with_app)).is_empty());
        let bumped = with_app
            .replace("v12.1\"", "v12.2\"")
            .replace(&"4".repeat(40), &"5".repeat(40));
        assert_eq!(
            pin_changes(&lock(&with_app), &lock(&bumped)),
            ["app:jellyfin v12.1 (444444444444) -> v12.2 (555555555555)"]
        );
        // Each other input the app's build pins moves on its own axis, so a new SDK
        // or a re-resolved NuGet set is reported even when the app's commit stays put.
        let rebuilt = with_app
            .replace("10.0.401", "10.0.402")
            .replace(&"7".repeat(64), &"8".repeat(64));
        assert_eq!(
            pin_changes(&lock(&with_app), &lock(&rebuilt)),
            [
                "app:jellyfin:sdk 10.0.401 -> 10.0.402",
                "app:jellyfin:nuget digest 777777777777 -> 888888888888",
            ]
        );
    }
}
