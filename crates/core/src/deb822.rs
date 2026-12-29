//! Fields and stanzas: the format of a control file, a `dpkg` status database and the
//! headers of an email.
//!
//! Pure: a [`Stanza`] borrows the text it was read from. Every reader of such text in
//! boot2deb uses this one, so they agree on what continues a field and on what ends a
//! stanza.
//!
//! The rules are deb822's, and RFC 5322's headers follow the same ones:
//!
//! - A field is a name, a colon and a value. Names compare without regard to case.
//! - A line that starts with a space or a tab continues the field above it.
//! - A line with nothing but whitespace ends the stanza.
//! - Any other line is no field. It is skipped with whatever continues it. An mbox
//!   separator (`From <sha> Mon Sep 17 00:00:00 2001`) is such a line.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// One field of a [`Stanza`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field<'a> {
    /// The name as written, without the colon.
    pub name: &'a str,
    /// Everything after the colon, continuation lines included, as written.
    raw: &'a str,
}

impl<'a> Field<'a> {
    /// The value on one line: each line trimmed, and joined to the next by one space.
    pub fn folded(&self) -> Cow<'a, str> {
        let value = self.raw.trim();
        if !value.contains('\n') {
            return Cow::Borrowed(value);
        }
        Cow::Owned(value.lines().map(str::trim).collect::<Vec<_>>().join(" "))
    }
}

/// The fields up to the first blank line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stanza<'a> {
    fields: Vec<Field<'a>>,
}

impl<'a> Stanza<'a> {
    /// The first stanza of `text`, empty if `text` starts with a blank line.
    pub fn parse(text: &'a str) -> Self {
        split_first(text).0
    }

    /// The value of the field `name`, [folded](Field::folded) onto one line. The last
    /// one, where a stanza repeats a field.
    ///
    /// ```
    /// use boot2deb_core::deb822::Stanza;
    /// let stanza = Stanza::parse("Package: mpv\nDepends: libc6,\n\tlibmpv2\n");
    /// assert_eq!(stanza.get("depends").unwrap(), "libc6, libmpv2");
    /// assert!(stanza.get("Provides").is_none());
    /// ```
    pub fn get(&self, name: &str) -> Option<Cow<'a, str>> {
        self.fields
            .iter()
            .rfind(|f| f.name.eq_ignore_ascii_case(name))
            .map(Field::folded)
    }

    /// Every field, folded onto one line, by its lowercase name.
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.fields
            .iter()
            .map(|f| (f.name.to_ascii_lowercase(), f.folded().into_owned()))
            .collect()
    }
}

/// Every stanza of `text` that contains a field, in order.
pub fn stanzas(text: &str) -> impl Iterator<Item = Stanza<'_>> {
    let mut rest = text;
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            let (stanza, after) = split_first(rest);
            rest = after;
            if !stanza.fields.is_empty() {
                return Some(stanza);
            }
        }
        None
    })
}

/// The first stanza of `text`, and the text after the blank line that ends it.
fn split_first(text: &str) -> (Stanza<'_>, &str) {
    let mut fields: Vec<Field> = Vec::new();
    // Where the value of the field being read starts, while a line can continue it.
    let mut open = None;
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        let start = end;
        end += line.len();
        if line.trim().is_empty() {
            return (Stanza { fields }, &text[end..]);
        }
        if line.starts_with([' ', '\t']) {
            if let (Some(value), Some(field)) = (open, fields.last_mut()) {
                field.raw = &text[value..end];
            }
            continue;
        }
        open = match line.split_once(':') {
            Some((name, _)) if is_name(name.trim_end()) => {
                let value = start + name.len() + 1;
                fields.push(Field {
                    name: name.trim_end(),
                    raw: &text[value..end],
                });
                Some(value)
            }
            _ => None,
        };
    }
    (Stanza { fields }, "")
}

/// Whether `name` can be a field's: not empty, and with no whitespace in it.
fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_space_or_a_tab_continues_the_field_above() {
        for indent in [" ", "\t", " \t  "] {
            let text = format!("Depends: a,\n{indent}b,\n{indent}c\nArchitecture: all\n");
            let stanza = Stanza::parse(&text);
            assert_eq!(stanza.get("Depends").unwrap(), "a, b, c", "{indent:?}");
            assert_eq!(stanza.get("Architecture").unwrap(), "all");
        }
        // A value that starts on the line after its name.
        let stanza = Stanza::parse("Conffiles:\n /etc/a 1\n /etc/b 2\n");
        assert_eq!(stanza.get("conffiles").unwrap(), "/etc/a 1 /etc/b 2");
    }

    #[test]
    fn a_blank_line_ends_a_stanza_and_blank_runs_are_no_stanza() {
        let text = "\n\nA: 1\n \nB: 2\r\n\r\n\n\nC: 3";
        let all: Vec<_> = stanzas(text).map(|s| s.to_map()).collect();
        let one = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        assert_eq!(all, [one("a", "1"), one("b", "2"), one("c", "3")]);
        assert_eq!(Stanza::parse(text), Stanza::default());
    }

    #[test]
    fn a_line_that_is_no_field_takes_its_continuation_with_it() {
        let stanza = Stanza::parse(
            "From 0123abc Mon Sep 17 00:00:00 2001\nSubject: one\nnot a field\n more of it\nDate: x\n",
        );
        assert_eq!(
            stanza.to_map(),
            BTreeMap::from([
                ("date".to_string(), "x".to_string()),
                ("subject".to_string(), "one".to_string()),
            ])
        );
    }

    #[test]
    fn a_repeated_field_is_the_last_one() {
        let stanza = Stanza::parse("A: 1\na: 2\n");
        assert_eq!(stanza.get("A").unwrap(), "2");
        assert_eq!(stanza.to_map()["a"], "2");
    }
}
