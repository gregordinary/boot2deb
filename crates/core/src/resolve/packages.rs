//! The rootfs package set: which layers contribute to it, in what order, and how their
//! entries merge.
//!
//! [`layers`] is the one list of those layers. The set an image installs, the set it
//! excludes and the [check for a suite nothing builds](unreachable_suites) all read it.
//! A layer kind added there is merged and checked alike.

use super::Hardware;
use crate::distro::{DistroLayer, InitramfsGenerator};
use crate::error::ConfigError;
use crate::loader::ConfigRoot;
use crate::model::{
    App, BaseLayer, LoaderLayer, Overrides, PackageEntry, ResolvedKernel, ResolvedLoader,
};
use std::collections::{BTreeSet, HashSet};

/// What one layer contributes to the package set.
pub(super) struct PackageLayer {
    /// The layer as an error names it, such as `device 'turing-rk1'`: the file to edit.
    label: String,
    packages: Vec<PackageEntry>,
    exclude: Vec<String>,
}

/// The loaded layers and resolved axes a package set is made from.
pub(super) struct Sources<'a> {
    pub base: &'a BaseLayer,
    /// The distro layer with its stem.
    pub distro: (&'a str, &'a DistroLayer),
    pub initramfs_generator: InitramfsGenerator,
    pub hw: &'a Hardware<'a>,
    /// `None` where the firmware loads the kernel itself.
    pub loader: Option<&'a (ResolvedLoader, LoaderLayer)>,
    pub kernel: &'a ResolvedKernel,
    /// The selected features, in selection order.
    pub features: &'a [(String, crate::Feature)],
    pub apps: &'a [App],
}

/// Every layer's contribution, in merge order.
///
/// apt solves the set, so nothing depends on the order. It only keeps the merged list
/// stable.
pub(super) fn layers(from: &Sources) -> Vec<PackageLayer> {
    let (device, soc, bm) = (&from.hw.device, &from.hw.soc, &from.hw.bm);
    // The two hardware layers' nonfree firmware merges in its own layer's position, and
    // is left out entirely on a libre build, where the kernel has no loader that could
    // ask for it — see `ResolvedImage::libre`. It is a subtraction from the *include* set
    // rather than an exclude. The package is not unwanted but unreachable, and excluding
    // it would also forbid it as any other package's dependency.
    let with_firmware = |packages: &[PackageEntry], firmware: &[PackageEntry]| {
        let firmware = match from.kernel.libre() {
            true => &[],
            false => firmware,
        };
        [packages, firmware].concat()
    };
    let layer = |label: String, packages: Vec<PackageEntry>, exclude: &[String]| PackageLayer {
        label,
        packages,
        exclude: exclude.to_vec(),
    };
    // A package that comes from an axis and from no layer, so an image is never asked for
    // both of two that conflict, and the one the build configures is the one installed.
    let axis = |label: &str, package: &str| {
        layer(label.to_string(), vec![PackageEntry::from(package)], &[])
    };
    let (distro_name, distro) = from.distro;

    let mut layers = vec![
        layer(
            "the base layer".to_string(),
            from.base.packages.clone(),
            &from.base.exclude,
        ),
        layer(
            format!("distro '{distro_name}'"),
            distro.packages.clone(),
            &distro.exclude,
        ),
        axis(
            "the initramfs generator",
            from.initramfs_generator.package(),
        ),
        axis("the time client", distro.time_client.package()),
        layer(
            format!("soc '{}'", device.soc),
            with_firmware(&soc.packages, &soc.nonfree_firmware_packages),
            &soc.exclude,
        ),
        layer(
            format!("boot method '{}'", bm.method()),
            bm.packages().to_vec(),
            bm.exclude(),
        ),
    ];
    if let Some((resolved, loader)) = from.loader {
        // GRUB's package is the architecture's, so it always matches the platform the
        // customize step installs GRUB for.
        let grub = resolved.efi().map(|efi| efi.arch.grub_package);
        let packages = grub.into_iter().map(PackageEntry::from);
        layers.push(layer(
            format!("loader '{}'", resolved.loader()),
            packages.chain(loader.packages().iter().cloned()).collect(),
            loader.exclude(),
        ));
    }
    layers.push(layer(
        format!("device '{}'", from.hw.device_name),
        with_firmware(&device.packages, &device.nonfree_firmware_packages),
        &device.exclude,
    ));
    // A distro kernel installs from the mirror like any other package, and is pinned like
    // one in the solved manifest.
    if let ResolvedKernel::Distro(kernel) = from.kernel {
        layers.push(axis("the kernel", &kernel.package));
    }
    for (name, feature) in from.features {
        layers.push(layer(
            format!("feature '{name}'"),
            feature.packages.clone(),
            &feature.exclude,
        ));
    }
    // An app's deb is a package the image installs, whether or not the feature that
    // declares the app also lists it: the build produced it for this image.
    layers.extend(
        from.apps
            .iter()
            .map(|app| axis("the selected apps", &app.deb)),
    );
    layers
}

/// The build a package entry's condition is decided against.
pub(super) struct Target<'a> {
    /// The distro layer the suite resolved to.
    pub distro: &'a str,
    pub suite: &'a str,
    /// The distro layers the tree defines, one of which a `distros` condition must name.
    pub known_distros: &'a [String],
}

/// Merge `layers` into the packages the image installs and the ones it excludes, each
/// de-duplicated by name with the first layer's position kept.
///
/// An entry is filtered to `target` as it merges, since one layer file serves every
/// suite. One that does not apply reserves no name, which is what lets a rename be
/// written as two entries over disjoint suites: on any one build exactly one applies.
///
/// Exclude wins. A name that one layer includes and another excludes is left out of the
/// first list, so the bootstrap is never handed the same package as both.
pub(super) fn merge(
    layers: &[PackageLayer],
    target: &Target,
) -> Result<(Vec<String>, Vec<String>), ConfigError> {
    let mut include = Unique::default();
    let mut exclude = Unique::default();
    for layer in layers {
        for entry in &layer.packages {
            entry.validate(&layer.label)?;
            for distro in entry.distros().unwrap_or_default() {
                if !target.known_distros.contains(distro) {
                    return Err(ConfigError::UnknownPackageDistro {
                        package: entry.name().to_string(),
                        layer: layer.label.clone(),
                        distro: distro.clone(),
                        known: target.known_distros.join(", "),
                    });
                }
            }
            if entry.applies_to(target.distro, target.suite) {
                include.push(entry.name());
            }
        }
        for name in &layer.exclude {
            exclude.push(name);
        }
    }
    include.names.retain(|name| !exclude.seen.contains(name));
    Ok((include.names, exclude.names))
}

/// Names in first-appearance order.
#[derive(Default)]
struct Unique {
    names: Vec<String>,
    seen: HashSet<String>,
}

impl Unique {
    fn push(&mut self, name: &str) {
        if self.seen.insert(name.to_string()) {
            self.names.push(name.to_string());
        }
    }
}

/// One conditional package entry whose `suites` name nothing this config tree builds.
///
/// Almost always a typo. Enumerating suites is what makes a conditional entry checkable
/// against the archive (see [`PackageEntry`]). The cost of enumerating is that a
/// misspelled suite name is silent. The entry simply never applies, so the package goes
/// missing from every image with nothing said. This is the check that makes it visible.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnreachableSuite {
    /// The layer or feature the entry was read from.
    pub layer: String,
    /// The package in the entry.
    pub package: String,
    /// The suite in the entry that no recipe in this tree builds.
    pub suite: String,
}

/// Conditional package entries naming a suite that no recipe in this tree builds, sorted.
///
/// Each recipe is resolved, and the package layers it merges are read. A layer that no
/// recipe uses contributes to no image, so a suite in it is not reported. A recipe that does not resolve is left out, since
/// resolving it reports its own error.
///
/// A report is advice, not a verdict. A tree can contain a layer ahead of the recipe that
/// will use it, such as one for a suite that is being prepared for. A caller says so
/// rather than refusing.
///
/// # Errors
///
/// The recipes cannot be listed.
pub fn unreachable_suites(root: &ConfigRoot) -> Result<Vec<UnreachableSuite>, ConfigError> {
    // Debian's symbolic suite names are permanent fixtures of the archive, so naming one
    // is never a typo however the tree's recipes are written. `sid` in particular is the
    // codename of unstable and, alone among codenames, never becomes a release.
    let mut built: HashSet<String> = ["sid", "unstable", "testing", "stable", "oldstable"]
        .map(String::from)
        .into();
    let mut named = BTreeSet::new();
    for recipe in root.list_recipes()? {
        let Ok((build, layers)) = super::resolve_reference(root, &recipe, &Overrides::default())
        else {
            continue;
        };
        built.extend(build.image.map(|image| image.suite));
        for layer in layers {
            for entry in &layer.packages {
                for suite in entry.suites().unwrap_or_default() {
                    named.insert(UnreachableSuite {
                        layer: layer.label.clone(),
                        package: entry.name().to_string(),
                        suite: suite.clone(),
                    });
                }
            }
        }
    }
    named.retain(|entry| !built.contains(&entry.suite));
    Ok(named.into_iter().collect())
}
