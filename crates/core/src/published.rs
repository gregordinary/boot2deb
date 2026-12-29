//! File names of the documents a build publishes beside its image.
//!
//! Each name starts with the build point's
//! [artifact stem](crate::BuildPoint::artifact_stem). The commands that read a build
//! find its documents by these names, so the writer and every reader take them from
//! here. The other published names have their own modules:
//!
//! - The images: [`ArtifactRole::file_name`](crate::press::ArtifactRole::file_name).
//! - The solved package manifest: [`manifest_name`](crate::manifest::manifest_name).
//! - The artifact inventory: [`inventory_name`](crate::inventory::inventory_name).
//! - The build record: [`record_name`](crate::buildrecord::record_name).
//! - The credentials document: [`credential_name`](crate::credential::credential_name).

/// What a provenance manifest's name ends with, after the stem.
pub const PROVENANCE_SUFFIX: &str = ".provenance.toml";

/// What a plan document's name ends with, after the stem.
pub const PLAN_SUFFIX: &str = ".plan";

/// The provenance manifest of the build `stem`.
pub fn provenance_name(stem: &str) -> String {
    format!("{stem}{PROVENANCE_SUFFIX}")
}

/// The artifact stem in a provenance manifest's file name, or `None` for any other name.
///
/// The stem is how a reader that is given only the manifest finds the documents beside
/// it.
pub fn provenance_stem(file_name: &str) -> Option<&str> {
    file_name
        .strip_suffix(PROVENANCE_SUFFIX)
        .filter(|stem| !stem.is_empty())
}

/// The plan document of the build `stem`: every package of its rootfs, pinned.
pub fn plan_name(stem: &str) -> String {
    format!("{stem}{PLAN_SUFFIX}")
}

/// A provisioned root whose package manifest a build publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildRoot {
    /// The target-architecture root that userspace and FFmpeg compile in.
    Sandbox,
    /// The host-architecture root that contains the cross toolchain.
    Cross,
    /// The host-architecture root that archives every `.deb`.
    Packaging,
}

impl BuildRoot {
    /// The root's name in a file name and in a build's event stream.
    pub fn as_str(self) -> &'static str {
        match self {
            BuildRoot::Sandbox => "sandbox",
            BuildRoot::Cross => "cross",
            BuildRoot::Packaging => "packaging",
        }
    }

    /// The package manifest of this root in the build `stem`.
    pub fn manifest_name(self, stem: &str) -> String {
        format!("{stem}.{}.pkgs", self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stem contains dots and a `+` in a variant, so only the suffix may be read back.
    #[test]
    fn a_provenance_name_gives_its_stem_back() {
        for stem in ["turing-rk1-forky", "h96-max-m9-forky+jellyfin", "a.b"] {
            assert_eq!(provenance_stem(&provenance_name(stem)), Some(stem));
        }
        assert_eq!(provenance_stem("x.pkgs.lock"), None);
        assert_eq!(provenance_stem(".provenance.toml"), None);
    }

    #[test]
    fn every_document_of_one_build_has_its_own_name() {
        let names = [
            provenance_name("b"),
            plan_name("b"),
            BuildRoot::Sandbox.manifest_name("b"),
            BuildRoot::Cross.manifest_name("b"),
            BuildRoot::Packaging.manifest_name("b"),
            crate::manifest::manifest_name("b"),
        ];
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");
    }
}
