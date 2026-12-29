//! Config values with a shorthand: a string for the common case, a table for the rest.
//!
//! A package is usually a bare name and sometimes a name with a condition. The two TOML
//! shapes read into one type, and a mistake in either is reported by its key.

use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;
use std::marker::PhantomData;

/// A config type written as a string or as a table.
///
/// [`shorthand_deserialize!`] implements `Deserialize` from it. An untagged serde enum
/// reads the same two shapes. Its one error is "did not match any variant", which names
/// neither the misspelt key nor the missing one.
pub(crate) trait Shorthand: Sized {
    /// The table form. It should refuse unknown fields, so a misspelt key is an error.
    type Table: for<'de> Deserialize<'de> + Into<Self>;

    /// What the two forms are, in the words of an error: "a layout code or a table".
    const EXPECTING: &'static str;

    /// The value the string form stands for.
    fn from_shorthand(text: &str) -> Self;
}

/// Read a [`Shorthand`] type, by the kind of value the document has.
pub(crate) fn deserialize<'de, T: Shorthand, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    struct Either<T>(PhantomData<T>);

    impl<'de, T: Shorthand> Visitor<'de> for Either<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(T::EXPECTING)
        }

        fn visit_str<E: Error>(self, text: &str) -> Result<T, E> {
            Ok(T::from_shorthand(text))
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::Table::deserialize(MapAccessDeserializer::new(map)).map(Into::into)
        }
    }

    deserializer.deserialize_any(Either(PhantomData))
}

/// Implement `Deserialize` for a type through its [`Shorthand`].
macro_rules! shorthand_deserialize {
    ($($ty:ty),+ $(,)?) => {$(
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                $crate::shorthand::deserialize(d)
            }
        }
    )+};
}
pub(crate) use shorthand_deserialize;

#[cfg(test)]
mod tests {
    use crate::model::{KernelSource, Keymap, PackageEntry};
    use crate::series::PatchEntry;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Doc<T> {
        v: T,
    }

    fn read<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
        toml::from_str::<Doc<T>>(&format!("v = {value}"))
            .map(|doc| doc.v)
            .map_err(|e| e.to_string())
    }

    /// Both forms of every type that has them, and an error that shows the misspelt key.
    #[test]
    fn both_forms_read_and_a_misspelt_key_is_named() {
        assert_eq!(read::<PackageEntry>("\"iw\""), Ok("iw".into()));
        let conditional: PackageEntry = read("{ name = \"iw\", suites = [\"sid\"] }").unwrap();
        assert_eq!(conditional.suites(), Some(&["sid".to_string()][..]));
        assert_eq!(read("\"gb\""), Ok(Keymap::from_layout("gb")));
        assert_eq!(read("{ layout = \"gb\" }"), Ok(Keymap::from_layout("gb")));
        assert_eq!(
            read("\"linux-stable\""),
            Ok(KernelSource::Named("linux-stable".into()))
        );
        assert_eq!(
            read("\"a.patch\""),
            Ok(PatchEntry::Always("a.patch".into()))
        );

        let errors = [
            read::<PackageEntry>("{ name = \"iw\", suite = [\"sid\"] }").unwrap_err(),
            read::<Keymap>("{ layout = \"gb\", suite = 1 }").unwrap_err(),
            read::<KernelSource>("{ git = \"u\", ref = \"r\", suite = 1 }").unwrap_err(),
            read::<PatchEntry>("{ path = \"a\", kernels = \"<7\", suite = 1 }").unwrap_err(),
        ];
        for error in errors {
            assert!(error.contains("unknown field `suite`"), "{error}");
        }
    }

    /// A table that lacks its key, and a value of neither kind, each say what is wanted.
    #[test]
    fn a_missing_key_and_a_wrong_kind_say_what_is_wanted() {
        let missing = read::<PackageEntry>("{ suites = [\"sid\"] }").unwrap_err();
        assert!(missing.contains("missing field `name`"), "{missing}");
        let number = read::<PackageEntry>("7").unwrap_err();
        assert!(number.contains("a package name"), "{number}");
    }
}
