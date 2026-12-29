//! `resolve`: resolve a device or recipe to a complete build and print it.
//!
//! The documented first coherence gate. It does no build work. It validates the cheap
//! local invariants (geometry, fragments, keyrings) after the printout, so the
//! resolved values sit beside any failure they explain.
//!
//! It accepts a wider override set than any command that can *build* the result,
//! deliberately. The point of the command is to see what a choice resolves to before
//! committing it to config. [`unbuildable_note`] closes the gap that opens, by saying
//! so at the moment a resolution describes a point only config can build.

use crate::build_report::{print_build, Described};
use crate::config::{preflight_config, resolve};
use crate::render::print_json;
use boot2deb_core::assets::BuildAssets;
use boot2deb_core::model::Overrides;
use boot2deb_core::ConfigRoot;
use boot2deb_engine::lockcheck::kernel_config_sha256;

/// Run `resolve <target>`, rendering the resolved build for a human or as one JSON
/// document under `--json`.
pub(crate) fn run(
    root: &ConfigRoot,
    target: &str,
    overrides: Overrides,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let advice = unbuildable_note(target, &overrides);
    let build = resolve(root, target, overrides)?;
    if json {
        print_json(&build)?;
    } else {
        let assets = BuildAssets::resolve(root, &build)?;
        print_build(
            &build,
            &Described::load(root, &build)?,
            kernel_config_sha256(&build, &assets)?.as_deref(),
        );
        // After the printout, like the preflight below: the resolved values are what
        // the advice is about, so they should already be on screen.
        if let Some(advice) = advice {
            println!("\n{advice}");
        }
    }
    preflight_config(root, &build)?;
    Ok(())
}

/// An axis `resolve` accepts that no build command can act on.
struct RecipeOnlyAxis {
    /// Its flag here.
    flag: &'static str,
    /// The recipe key that sets it.
    key: &'static str,
    /// The TOML value of that key which the overrides ask for. `None` when the flag was
    /// not given.
    value: fn(&Overrides) -> Option<String>,
}

/// Every [`RecipeOnlyAxis`], in flag order.
///
/// `--layout`, `--image-size`, and `--feature` are absent because `build` takes them
/// directly. `--boot-method` is absent because it is not a recipe key at all — it is
/// handled separately below, since the answer for it is a device rather than a recipe.
const RECIPE_ONLY_AXES: &[RecipeOnlyAxis] = &[
    RecipeOnlyAxis {
        flag: "--kernel",
        key: "kernel",
        value: |ov| ov.kernel.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--uboot-series",
        key: "uboot_series",
        value: |ov| ov.uboot_series.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--suite",
        key: "suite",
        value: |ov| ov.suite.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--board",
        key: "board",
        value: |ov| ov.board.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--locale",
        key: "locale",
        value: |ov| ov.locale.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--locale-gen",
        key: "locales_generate",
        value: |ov| ov.locales_generate.as_deref().map(array),
    },
    RecipeOnlyAxis {
        flag: "--timezone",
        key: "timezone",
        value: |ov| ov.timezone.as_deref().map(quoted),
    },
    RecipeOnlyAxis {
        flag: "--ntp-server",
        key: "ntp_servers",
        value: |ov| ov.ntp_servers.as_deref().map(array),
    },
    RecipeOnlyAxis {
        flag: "--keymap",
        key: "keymap",
        value: |ov| ov.keymap.as_ref().map(|k| quoted(&k.layout)),
    },
    RecipeOnlyAxis {
        flag: "--sudo",
        key: "sudo",
        value: |ov| ov.sudo.map(|s| quoted(s.as_str())),
    },
    RecipeOnlyAxis {
        flag: "--password-length",
        key: "first_boot_password_length",
        value: |ov| ov.first_boot_password_length.map(|n| n.to_string()),
    },
];

/// `value` as a TOML string.
fn quoted(value: &str) -> String {
    format!("{value:?}")
}

/// `values` as a TOML array of strings.
fn array(values: &[String]) -> String {
    let values: Vec<String> = values.iter().map(|v| quoted(v)).collect();
    format!("[{}]", values.join(", "))
}

/// Build the advisory for a resolution whose overrides name a point `build` cannot
/// reach, or `None` when every override in play is one `build` also takes.
///
/// A green `resolve` reads as "this point is buildable", and for these axes it is
/// not: `build` reads them from the config its lock was resolved against, so the way
/// to build the point is to write it down. The note gives the file and the keys, which
/// is the whole answer — without it the user has to discover from the docs that the
/// flags they just used do not exist on `build`.
///
/// Pure (string in, string out), so it is unit-testable without a config tree.
fn unbuildable_note(target: &str, ov: &Overrides) -> Option<String> {
    // The device half of the reference: `turing-rk1/forky` and `turing-rk1` both
    // suggest a recipe under `recipes/turing-rk1/`.
    let device = target.split('/').next().unwrap_or(target);

    // `--boot-method` first: it is the one axis whose answer is a device file, so a
    // note that lumped it in with the recipe keys would name the wrong file.
    if let Some(bm) = ov.boot_method {
        return Some(format!(
            "note: --boot-method is a resolve-only override — how a board boots is a \
             property of the hardware, so it is not a recipe axis. To build this point, \
             give it a device: devices/<name>.toml with\n    \
             extends     = \"{device}\"\n    boot_method = \"{}\"\n\
             then a recipe naming that device.",
            bm.as_str()
        ));
    }

    let asked: Vec<(&RecipeOnlyAxis, String)> = RECIPE_ONLY_AXES
        .iter()
        .filter_map(|axis| Some((axis, (axis.value)(ov)?)))
        .collect();
    if asked.is_empty() {
        return None;
    }

    // `device` is emitted alongside them, so it joins the alignment: the note is a
    // TOML fragment to paste, and a misaligned `=` reads as two separate blocks.
    let width = asked
        .iter()
        .map(|(axis, _)| axis.key.len())
        .chain(std::iter::once(DEVICE_KEY.len()))
        .max()
        .unwrap_or(0);
    let body = asked
        .iter()
        .map(|(axis, value)| format!("    {:<width$} = {value}", axis.key))
        .collect::<Vec<_>>()
        .join("\n");
    let flags: Vec<&str> = asked.iter().map(|(axis, _)| axis.flag).collect();
    let (verb, subject) = if flags.len() == 1 {
        ("is", "that axis")
    } else {
        ("are", "those axes")
    };
    Some(format!(
        "note: {} {verb} resolve-only — `build` reads {subject} from the config its \
         lock was resolved against, not from a flag. To build this point, write it \
         down: recipes/{device}/<leaf>.toml with\n    \
         {DEVICE_KEY:<width$} = {device:?}\n{body}\n\
         then `boot2deb update {device}/<leaf>` to pin it.",
        flags.join(", "),
    ))
}

/// The recipe key naming the device, emitted with every suggested fragment because a
/// recipe without it does not load.
const DEVICE_KEY: &str = "device";

#[cfg(test)]
mod tests {
    use super::*;
    use boot2deb_core::model::{BootMethod, Keymap, Layout};

    #[test]
    fn an_override_build_also_takes_produces_no_note() {
        let ov = Overrides {
            layout: Some(Layout::Split),
            image_size: Some("4G".parse().unwrap()),
            features: Some(vec!["jellyfin".into()]),
            ..Default::default()
        };
        assert!(unbuildable_note("turing-rk1", &ov).is_none());
        assert!(unbuildable_note("turing-rk1", &Overrides::default()).is_none());
    }

    #[test]
    fn a_recipe_only_override_names_the_file_and_every_key() {
        let ov = Overrides {
            suite: Some("trixie".into()),
            keymap: Some(Keymap::from_layout("gb")),
            // A buildable axis alongside them is not mentioned: `build` takes it.
            layout: Some(Layout::Split),
            ..Default::default()
        };
        let note = unbuildable_note("turing-rk1/forky", &ov).expect("a note");
        assert!(
            note.contains("--suite, --keymap are resolve-only"),
            "{note}"
        );
        assert!(note.contains("recipes/turing-rk1/<leaf>.toml"), "{note}");
        assert!(note.contains("device = \"turing-rk1\""), "{note}");
        assert!(note.contains("suite  = \"trixie\""), "{note}");
        assert!(note.contains("keymap = \"gb\""), "{note}");
        assert!(!note.contains("layout"), "{note}");
        assert!(note.contains("boot2deb update turing-rk1/<leaf>"), "{note}");
    }

    #[test]
    fn a_single_override_reads_as_singular() {
        let ov = Overrides {
            board: Some("speedy-libreboot".into()),
            ..Default::default()
        };
        let note = unbuildable_note("asus-c201", &ov).expect("a note");
        assert!(note.contains("--board is resolve-only"), "{note}");
        assert!(note.contains("board  = \"speedy-libreboot\""), "{note}");
    }

    #[test]
    fn the_boot_method_axis_points_at_a_device_not_a_recipe() {
        // The one override a recipe cannot express: naming a recipe for it would send
        // the user to write a key that does not exist.
        let ov = Overrides {
            boot_method: Some(BootMethod::Depthcharge),
            suite: Some("trixie".into()),
            ..Default::default()
        };
        let note = unbuildable_note("turing-rk1", &ov).expect("a note");
        assert!(note.contains("--boot-method"), "{note}");
        assert!(note.contains("devices/<name>.toml"), "{note}");
        assert!(note.contains("extends     = \"turing-rk1\""), "{note}");
        assert!(!note.contains("recipes/"), "{note}");
    }

    #[test]
    fn a_repeatable_axis_renders_as_a_toml_array() {
        let ov = Overrides {
            locales_generate: Some(vec!["fr_FR.UTF-8".into(), "de_DE.UTF-8".into()]),
            ..Default::default()
        };
        let note = unbuildable_note("h96-max-m9", &ov).expect("a note");
        assert!(
            note.contains("locales_generate = [\"fr_FR.UTF-8\", \"de_DE.UTF-8\"]"),
            "{note}"
        );
    }
}
