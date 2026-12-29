//! `support-matrix`: what each shipped recipe has been taken through.
//!
//! Reads the committed recipes and locks and formats them — the terminal table by
//! default, the docs page under `--markdown`. Resolves nothing upstream, so the
//! output is a function of the working tree.
//!
//! Each lock is checked against its recipe the way a build checks it. A recipe whose lock
//! does not match has no row, and the command then exits non-zero.

use boot2deb_core::assets::BuildAssets;
use boot2deb_core::support::{self, Matrix, Mismatch};
use boot2deb_core::ConfigRoot;
use boot2deb_engine::lockcheck::check_lock;

use crate::render::{advise, print_columns};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

/// Run `support-matrix`.
pub(crate) fn run(root: &ConfigRoot, markdown: bool) -> Result {
    let matrix = shipped(root)?;
    // The page is published, so a page with a recipe missing is not written at all. The
    // table is read here and now, next to the error that says what is missing from it.
    if markdown && !matrix.mismatched.is_empty() {
        return Err(mismatch_error(&matrix.mismatched).into());
    }
    if markdown {
        print!("{}", support::render_markdown(&matrix));
    } else {
        print_table(&matrix);
    }
    // A recipe with no claim is omitted from the matrix, which is right for one
    // authored locally and wrong for one about to ship. Naming them on stderr keeps
    // the artifact clean while making the omission visible to whoever can judge it.
    if !matrix.unclaimed.is_empty() {
        advise(format!(
            "{} recipe(s) declare no [support] claim and are not in the matrix: {}",
            matrix.unclaimed.len(),
            matrix.unclaimed.join(", ")
        ));
    }
    if !matrix.mismatched.is_empty() {
        return Err(mismatch_error(&matrix.mismatched).into());
    }
    Ok(())
}

/// The matrix of the recipes under `root`, each lock held to the check `build` makes.
fn shipped(root: &ConfigRoot) -> std::result::Result<Matrix, boot2deb_core::ConfigError> {
    support::matrix(root, |build, lock| {
        BuildAssets::resolve(root, build)
            .map_err(|e| e.to_string())
            .and_then(|assets| check_lock(lock, build, &assets).map_err(|e| e.to_string()))
    })
}

/// Say which recipes have no row, why, and what puts each right.
fn mismatch_error(mismatched: &[Mismatch]) -> String {
    let mut out = format!(
        "{} recipe(s) are not in the matrix, because the lock is not a lock of what the \
         recipe resolves to:",
        mismatched.len()
    );
    for m in mismatched {
        out.push_str(&format!(
            "\n  {}: {}\n    run `boot2deb update {}`",
            m.recipe, m.why, m.recipe
        ));
    }
    out
}

/// Print the matrix as an aligned terminal table: the published page's cells, undecorated.
fn print_table(matrix: &Matrix) {
    let mut rows = vec![support::COLUMNS.map(str::to_uppercase).to_vec()];
    rows.extend(
        matrix
            .rows
            .iter()
            .map(|r| r.cells().map(|cell| cell.terminal()).to_vec()),
    );
    print_columns(&rows);
    // Wrapped under the table, not inside it: a caveat is a sentence, and a sentence
    // in a column makes the table unreadable. Printed only for the recipes that have
    // any, so a matrix with none looks exactly as it did.
    for r in matrix.rows.iter().filter(|r| !r.caveats.is_empty()) {
        println!("\n{} — caveats:", r.recipe);
        for c in &r.caveats {
            println!("  - {c}");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testsupport::{repo_root, repo_root_path};
    use boot2deb_core::support;

    /// The page under `docs/` is generated output, and the only thing keeping a
    /// generated file honest is a gate that regenerates it. Without this, a re-pinned
    /// lock or an edited claim silently leaves the published matrix describing a
    /// build that no longer exists.
    #[test]
    fn the_committed_docs_page_matches_the_generated_one() {
        let matrix = super::shipped(&repo_root()).expect("the shipped config builds a matrix");
        let path = repo_root_path().join("docs/src/reference/support-matrix.md");
        let committed =
            std::fs::read_to_string(&path).expect("the support-matrix page is committed");
        assert_eq!(
            committed,
            support::render_markdown(&matrix),
            "{} is stale — regenerate it with `boot2deb support-matrix --markdown`",
            path.display()
        );
    }

    /// A lock is only evidence for the recipe it is a lock of. One copied from another
    /// recipe takes the recipe out of the matrix, with what differs, and its neighbours
    /// stay.
    #[test]
    fn a_lock_of_another_recipe_is_not_a_row() {
        let (_tmp, root) = crate::testsupport::editable_recipes();
        let before = super::shipped(&root).unwrap();
        assert_eq!(before.mismatched, []);
        std::fs::copy(
            root.path()
                .join("recipes/turing-rk1/media-accel-forky.lock"),
            root.path().join("recipes/turing-rk1/forky.lock"),
        )
        .unwrap();
        let after = super::shipped(&root).unwrap();
        assert_eq!(after.rows.len(), before.rows.len() - 1);
        assert_eq!(after.mismatched.len(), 1);
        assert_eq!(after.mismatched[0].recipe, "turing-rk1/forky");
        let err = super::run(&root, true).unwrap_err().to_string();
        assert!(err.contains("boot2deb update turing-rk1/forky"), "{err}");
    }

    /// Every recipe boot2deb ships makes a support claim. Shipping one without a
    /// claim would drop it from the matrix silently, which is the one way a reader
    /// can be misled by a table that is otherwise generated.
    #[test]
    fn every_shipped_recipe_declares_a_support_claim() {
        let matrix = super::shipped(&repo_root()).expect("the shipped config builds a matrix");
        assert!(
            matrix.unclaimed.is_empty(),
            "shipped recipes with no [support] claim: {}",
            matrix.unclaimed.join(", ")
        );
    }
}
