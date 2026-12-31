//! The shipped hardware layers state each fact once.
//!
//! A package on two boards, a check on every SoC of an architecture, or a default repeated
//! on a device starts as a copy and is then changed in one place. These tests read the
//! layer files as they are written, before `extends` and the layer order merge them.

use boot2deb_core::testsupport::repo_root;
use std::collections::{BTreeMap, BTreeSet};
use toml::{Table, Value};

/// Packages that more than one SoC or device installs, with the reason that a feature or
/// the base layer is not their home.
const SHARED_PACKAGES: &[(&str, &str)] = &[
    ("alsa-utils", "each board with a sound card installs it"),
    ("bluez", "each board with a Bluetooth radio installs it"),
    (
        "bluez-firmware",
        "each board with a Broadcom Bluetooth radio installs it",
    ),
    (
        "firmware-brcm80211",
        "each board with a Broadcom radio installs it",
    ),
    (
        "gpiod",
        "each board with GPIO lines that userspace drives installs it",
    ),
    ("v4l-utils", "each SoC with a mainline codec installs it"),
];

/// The layer file at `path`, relative to the root.
fn layer(path: &str) -> Table {
    let text = std::fs::read_to_string(repo_root().path().join(path)).unwrap();
    text.parse().unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Every layer of `kind`, by name.
fn layers(kind: &str) -> BTreeMap<String, Table> {
    std::fs::read_dir(repo_root().path().join(kind))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter_map(|file| {
            let name = file.strip_suffix(".toml")?;
            Some((name.to_string(), layer(&format!("{kind}/{file}"))))
        })
        .collect()
}

fn text<'a>(table: &'a Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(Value::as_str)
}

#[test]
fn a_package_on_several_boards_is_a_feature() {
    let mut on: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for kind in ["socs", "devices"] {
        for (name, table) in layers(kind) {
            for key in ["packages", "nonfree_firmware_packages"] {
                let list = table.get(key).and_then(Value::as_array);
                for package in list.into_iter().flatten().filter_map(Value::as_str) {
                    let layer = format!("{kind}/{name}");
                    on.entry(package.to_string()).or_default().insert(layer);
                }
            }
        }
    }
    on.retain(|_, layers| layers.len() > 1);
    let allowed: BTreeMap<_, _> = SHARED_PACKAGES.iter().copied().collect();
    for (package, layers) in &on {
        assert!(
            allowed.contains_key(package.as_str()),
            "{package} is on {layers:?}: move it to a feature they select, or to `base.toml`"
        );
    }
    for (package, reason) in allowed {
        assert!(
            on.contains_key(package),
            "{package} is on one layer: drop it from SHARED_PACKAGES ({reason})"
        );
    }
}

/// A device inherits from the base, its SoC, its boot method and the device it extends. A
/// key with the inherited value says nothing and keeps the old value when the default moves.
#[test]
fn no_device_restates_what_it_inherits() {
    let (socs, methods, devices) = (layers("socs"), layers("boot-methods"), layers("devices"));
    let base = layer("base.toml");
    let mut restated = Vec::new();
    for (name, device) in &devices {
        let parent = text(device, "extends").map(|parent| &devices[parent]);
        let named = |key| text(device, key).or_else(|| text(parent?, key));
        let inherited = [
            Some(&base),
            parent,
            named("soc").map(|soc| &socs[soc]),
            named("boot_method").map(|method| &methods[method]),
        ];
        for (key, value) in device {
            if inherited
                .iter()
                .flatten()
                .any(|t| t.get(key) == Some(value))
            {
                restated.push(format!("devices/{name}: {key} = {value}"));
            }
        }
    }
    assert_eq!(restated, Vec::<String>::new(), "remove these keys");
}

/// A check on every SoC of an architecture is a fact about the architecture.
#[test]
fn no_check_is_on_every_soc_of_an_architecture() {
    let mut by_arch: BTreeMap<String, Vec<Table>> = BTreeMap::new();
    for soc in layers("socs").into_values() {
        let arch = text(&soc, "arch").expect("a SoC states its architecture");
        by_arch.entry(arch.to_string()).or_default().push(soc);
    }
    for (arch, socs) in by_arch.iter().filter(|(_, socs)| socs.len() > 1) {
        let checks = |soc: &Table| -> Vec<Value> {
            let list = soc.get("expect").and_then(Value::as_array);
            list.cloned().unwrap_or_default()
        };
        for check in checks(&socs[0]) {
            assert!(
                !socs.iter().all(|soc| checks(soc).contains(&check)),
                "every {arch} SoC has this check: move it to arches/{arch}.toml\n{check}"
            );
        }
    }
}

/// Two SoCs that build the same source tree build it from the same place, at the same ref.
#[test]
fn socs_that_share_a_source_tree_agree_on_it() {
    let mut trees: BTreeMap<String, (String, Value)> = BTreeMap::new();
    for (soc, table) in layers("socs") {
        let userspace = table.get("userspace").and_then(Value::as_array);
        let mut own: Vec<(String, Value)> = userspace
            .into_iter()
            .flatten()
            .map(|tree| (tree["name"].to_string(), tree.clone()))
            .collect();
        if let Some(ffmpeg) = table.get("ffmpeg") {
            own.push(("ffmpeg.base".into(), ffmpeg["base"].clone()));
        }
        for (name, tree) in own {
            let (first, expected) = trees
                .entry(name.clone())
                .or_insert_with(|| (soc.clone(), tree.clone()));
            assert_eq!(&tree, expected, "{name} differs between {first} and {soc}");
        }
    }
    assert!(trees.contains_key("ffmpeg.base"), "no SoC layer was read");
}
