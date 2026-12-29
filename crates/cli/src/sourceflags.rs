//! Refusing a flag for a source or a stage that the recipe does not have.
//!
//! Which ones a build has depends on its board, kernel and features, so the argument
//! parser cannot know. Such a flag would otherwise do nothing, and the operator would
//! take the result for one that used it.

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Refuse the first of `flags`, each `(flag, given, applies)`, that is given and does not
/// apply to `recipe`. The error lists the ones that do.
pub(crate) fn refuse_absent(recipe: &str, flags: &[(&str, bool, bool)]) -> Result<()> {
    let Some((flag, ..)) = flags.iter().find(|(_, given, applies)| *given && !applies) else {
        return Ok(());
    };
    let applicable: Vec<&str> = flags
        .iter()
        .filter_map(|(flag, _, applies)| applies.then_some(*flag))
        .collect();
    Err(format!(
        "{flag} sets a source that recipe '{recipe}' does not have. Flags for its sources: {}",
        listed(&applicable)
    )
    .into())
}

/// Refuse the first of `given`, the names `flag` was passed, that is not one of `has`.
pub(crate) fn refuse_unknown<'a>(
    recipe: &str,
    flag: &str,
    given: impl IntoIterator<Item = &'a str>,
    has: &[&str],
) -> Result<()> {
    match given.into_iter().find(|name| !has.contains(name)) {
        None => Ok(()),
        Some(name) => Err(format!(
            "{flag} names '{name}', which recipe '{recipe}' does not build. It builds: {}",
            listed(has)
        )
        .into()),
    }
}

/// The refusal of a `--stage` that `recipe` does not have, for the reason `why`
/// ([`Node::why_absent`](boot2deb_engine::build::Node::why_absent)).
pub(crate) fn stage_absent(recipe: &str, stage: &str, why: &str) -> String {
    format!("recipe '{recipe}' has no {stage} stage: {why}")
}

fn listed(names: &[&str]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flag_for_an_absent_source_is_refused_with_the_ones_the_recipe_has() {
        let flags = [("--uboot-ref", false, true), ("--tfa-ref", true, false)];
        let err = refuse_absent("b/forky", &flags).unwrap_err().to_string();
        assert!(
            err.starts_with("--tfa-ref ") && err.ends_with(": --uboot-ref"),
            "{err}"
        );
        refuse_absent("b/forky", &[("--uboot-ref", true, true)]).unwrap();

        let err = refuse_unknown("b/forky", "--userspace-ref", ["mpp", "mmp"], &["mpp"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("'mmp'") && err.ends_with(": mpp"), "{err}");
        assert!(refuse_unknown("b/forky", "--kmod-src", ["x"], &[])
            .unwrap_err()
            .to_string()
            .ends_with(": none"));
    }
}
