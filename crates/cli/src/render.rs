//! Output rendering: the one stdout contract for every command.
//!
//! A build streams [`Event`]s, rendered either for a human ([`print_event_at`], at the
//! caller's [`Verbosity`]) or as NDJSON under `--json` ([`print_event_json`]).
//! Artifact locations travel on that same stream ([`emit_artifact`]) rather than as
//! stray prints. Status lines go through [`note`], so both modes contain the same
//! facts. The
//! remaining helpers format the non-streaming commands' output — [`print_columns`]
//! sizing every `list-*` table from its own data.

use boot2deb_engine::event::{Event, LogOrigin, Stream};
use boot2deb_engine::EventSink;
use std::path::Path;

/// How much of the [`Event`] stream a human rendering shows.
///
/// The levels exist because the stream contains two very different volumes: what a
/// stage *decided* is tens of lines, and what its subprocesses *printed* is tens of
/// thousands. Showing both by default made a documented tens-of-minutes kernel
/// compile unreadable, and showing neither would hide the one thing a stuck build has
/// to say — so the split is on [`LogOrigin`], not on a line budget.
///
/// `--json` is unaffected: NDJSON is the whole stream by definition, and filtering it
/// would hand a scripted consumer a partial record of the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Verbosity {
    /// `--quiet`: artifacts and errors only — the result of the build and nothing
    /// about its progress. For a scripted caller that wants the paths.
    Quiet,
    /// The default: step boundaries, coarse progress, each stage's own decisions, the
    /// artifacts, and errors. Enough to follow a build, without the compile chatter.
    #[default]
    Normal,
    /// `--verbose`: the above plus every relayed subprocess line — what `make`, `git`,
    /// and `dpkg-buildpackage` actually printed. The level to reach for when a stage
    /// fails or hangs.
    Verbose,
}

impl Verbosity {
    /// Resolve the two flags into a level. They are mutually exclusive at the clap
    /// layer, so both set cannot reach here.
    pub(crate) fn from_flags(quiet: bool, verbose: bool) -> Self {
        match (quiet, verbose) {
            (true, _) => Verbosity::Quiet,
            (_, true) => Verbosity::Verbose,
            _ => Verbosity::Normal,
        }
    }

    /// Whether this level renders `event`.
    ///
    /// Errors, artifacts and the first-boot credential pass at every level: an error is
    /// why the command failed, an artifact path is the thing the command was run to
    /// produce, and the credential is how the image it produced is opened.
    fn shows(self, event: &Event) -> bool {
        match event {
            Event::Error { .. } | Event::Artifact { .. } | Event::Credential { .. } => true,
            Event::Log {
                origin: LogOrigin::Subprocess,
                ..
            } => self == Verbosity::Verbose,
            _ => self != Verbosity::Quiet,
        }
    }
}

/// Render one build [`Event`] to the terminal: step boundaries as `==>` headers,
/// log lines indented (stderr to stderr), progress and errors called out — showing
/// only what `verbosity` allows.
pub(crate) fn print_event_at(verbosity: Verbosity, event: &Event) {
    match event_line(verbosity, event) {
        Some((Stream::Stdout, line)) => println!("{line}"),
        Some((Stream::Stderr, line)) => eprintln!("{line}"),
        None => {}
    }
}

/// [`print_event_at`] with every line on stderr. For a command whose stdout is one JSON
/// document under `--json`: the work it does to reach the verdict stays visible, and
/// stdout stays parseable.
pub(crate) fn print_event_beside_json(verbosity: Verbosity, event: &Event) {
    if let Some((_, line)) = event_line(verbosity, event) {
        eprintln!("{line}");
    }
}

/// The human line for `event` and the stream it belongs on, or `None` where `verbosity`
/// hides it.
fn event_line(verbosity: Verbosity, event: &Event) -> Option<(Stream, String)> {
    if !verbosity.shows(event) {
        return None;
    }
    let line = match event {
        Event::StepStarted { step } => format!("==> [{step}] started"),
        Event::Progress { step, pct } => format!("--> [{step}] {pct}%"),
        Event::Log { stream, line, .. } => return Some((*stream, format!("    {line}"))),
        // The outcome, not the duration: the per-step time is the timing summary's
        // job, and repeating it on every boundary would put it twice on one screen.
        Event::StepFinished { step, outcome, .. } => {
            format!("==> [{step}] done ({})", outcome.as_str())
        }
        Event::Artifact { role, path, .. } => {
            format!("{role:<width$}: {path}", width = LABEL_WIDTH)
        }
        Event::Credential { .. } => format!(
            "{:<width$}: {}",
            "first-boot pw",
            describe_credential(event).unwrap_or_default(),
            width = LABEL_WIDTH
        ),
        Event::Error { step, context } => {
            return Some((Stream::Stderr, format!("==> [{step}] error: {context}")))
        }
    };
    Some((Stream::Stdout, line))
}

/// The human half of a [`Event::Credential`] line, after its label: the document a
/// generated password is in, or the fingerprint of a supplied one, then the account and
/// what the first login does. `None` for any other event.
fn describe_credential(event: &Event) -> Option<String> {
    let Event::Credential {
        user,
        expires,
        path,
        group,
        hash_fingerprint,
        ..
    } = event
    else {
        return None;
    };
    Some(match (path, hash_fingerprint) {
        (Some(path), _) => format!(
            "{path} (user {user}, readable by {}; {})",
            group
                .as_deref()
                .map(|g| format!("you and group {g}"))
                .unwrap_or_else(|| "you only".into()),
            if *expires {
                "the password is expired — change it at first login"
            } else {
                "the password does not expire"
            }
        ),
        (None, fingerprint) => format!(
            "supplied{} (user {user}), {}",
            fingerprint
                .as_deref()
                .map(|fp| format!(" ({fp})"))
                .unwrap_or_default(),
            boot2deb_core::model::expiry_phrase(*expires)
        ),
    })
}

/// Width of the label column on every line a build labels.
///
/// Set by `packaging-manifest`, the longest role [`emit_artifact`] is called with. A
/// build's closing lines mix artifact roles with the first-boot credential, so they share
/// one width rather than each stepping in and out by the length of its own label.
pub(crate) const LABEL_WIDTH: usize = 18;

/// Emit one event as a line of NDJSON on stdout — the `--json` wire form
/// ([`Event`]'s serde tagging is the schema).
pub(crate) fn print_event_json(event: &Event) {
    // Event serialization cannot fail (string/enum fields only).
    println!(
        "{}",
        serde_json::to_string(event).expect("event serializes")
    );
}

/// Report one produced artifact on the build stream ([`Event::Artifact`]): the
/// human sink renders it as a `role : path` summary line, the `--json` sink as
/// a structured event — either way the location is part of the one stdout
/// contract rather than a stray print.
pub(crate) fn emit_artifact(sink: &dyn EventSink, step: &str, role: &str, path: &Path) {
    sink.emit(Event::Artifact {
        step: step.to_string(),
        role: role.to_string(),
        path: path.display().to_string(),
    });
}

/// Report where an assembled image's first-boot password is ([`Event::Credential`]):
/// `path`, the private document a generated password was written to, or for a supplied
/// one, the hash's fingerprint from `password`. The group that can also read the
/// document is read from the file itself
/// ([`document_group`](boot2deb_engine::secret::document_group)). The human sink renders
/// it as the `first-boot pw` line and the `--json` sink as a structured event, so
/// automation that hands the document on reads its path rather than rebuilding it from
/// the naming rule.
pub(crate) fn emit_credential(
    sink: &dyn EventSink,
    step: &str,
    user: &str,
    password: &boot2deb_core::model::PasswordRecord,
    path: Option<&Path>,
) {
    sink.emit(Event::Credential {
        step: step.to_string(),
        source: password.source,
        user: user.to_string(),
        expires: password.expires,
        path: path.map(|p| p.display().to_string()),
        group: path.and_then(boot2deb_engine::secret::document_group),
        hash_fingerprint: password.hash_fingerprint.clone(),
    });
}

/// Say what this command waits for before it does.
///
/// On stderr, since it is about the run rather than its result. Under `--json` it is an
/// [`Event::Log`] on the event stream, where a consumer can tell a wait from a stall.
/// `--quiet` does not silence it: a command that waits for another one can take as long
/// as that one does.
pub(crate) fn waiting(json: bool, line: String) {
    if json {
        print_event_json(&Event::Log {
            step: "lock".to_string(),
            stream: Stream::Stderr,
            origin: LogOrigin::Stage,
            line,
        });
    } else {
        eprintln!("{line}");
    }
}

/// A build status line: printed for a human, or written to the `--json` stream
/// as a stdout-tagged [`Event::Log`] under `step` — scripted consumers see the
/// same facts without stdout mixing plain text into the NDJSON.
///
/// `verbosity` gates the human side only; the `--json` stream contains the line
/// regardless, since it is part of the record of the build. Tagged
/// [`LogOrigin::Stage`], because it is the command speaking rather than a subprocess.
pub(crate) fn note(
    json: bool,
    verbosity: Verbosity,
    sink: &dyn EventSink,
    step: &str,
    line: String,
) {
    if json {
        sink.emit(Event::Log {
            step: step.to_string(),
            stream: Stream::Stdout,
            origin: LogOrigin::Stage,
            line,
        });
    } else if verbosity != Verbosity::Quiet {
        println!("{line}");
    }
}

/// Print `rows` as aligned columns, each width taken from the widest cell in it.
///
/// Every column but the last is padded and separated by two spaces; the last is
/// written bare, so no line passes trailing whitespace into a reader's terminal or
/// their copy-paste. A row shorter than the widest is padded with empty cells rather
/// than truncating the table.
///
/// Widths come from the data because names do not fit a constant: a hardcoded
/// `{:<24}` renders `asus-chromebit-cs10/forky` and `turing-rk1/media-accel-forky`
/// pushed out of their column, which is precisely when a listing is hardest to read.
///
/// Character counts rather than byte lengths, so a description with a non-ASCII
/// character still aligns.
pub(crate) fn print_columns(rows: &[Vec<String>]) {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (w, c) in widths.iter_mut().zip(row) {
            *w = (*w).max(c.chars().count());
        }
    }
    for row in rows {
        let mut line = String::new();
        for i in 0..row.len() {
            let cell = &row[i];
            if i + 1 == row.len() {
                line.push_str(cell);
            } else {
                let pad = widths[i].saturating_sub(cell.chars().count());
                line.push_str(cell);
                line.extend(std::iter::repeat_n(' ', pad + 2));
            }
        }
        println!("{}", line.trim_end());
    }
}

/// Print `value` as the one JSON document that a command writes to stdout under `--json`.
pub(crate) fn print_json(value: &impl serde::Serialize) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// The `result` of a gate in its JSON document.
pub(crate) fn verdict(passed: bool) -> &'static str {
    if passed {
        "pass"
    } else {
        "fail"
    }
}

/// Tell the operator, on stderr, that something is probably wrong while the command
/// continues.
pub(crate) fn warn(line: impl std::fmt::Display) {
    eprintln!("warning: {line}");
}

/// Tell the operator, on stderr, a fact that needs no action.
pub(crate) fn advise(line: impl std::fmt::Display) {
    eprintln!("note: {line}");
}

/// Render a feature compatibility list for `list-features`: the values comma-joined,
/// or `"any"` when empty — an empty `requires_soc`/`requires_arch` means the feature
/// imposes no constraint, which reads better as "any" than as a blank.
pub(crate) fn constraint<T: std::fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        "any".to_string()
    } else {
        items
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbosity_splits_the_stream_on_who_wrote_the_line() {
        let stage = Event::Log {
            step: "kernel".into(),
            stream: Stream::Stdout,
            origin: LogOrigin::Stage,
            line: "reusing kernel tree".into(),
        };
        let subprocess = Event::Log {
            step: "kernel".into(),
            stream: Stream::Stdout,
            origin: LogOrigin::Subprocess,
            line: "  CC drivers/foo.o".into(),
        };
        let started = Event::StepStarted {
            step: "kernel".into(),
        };
        let artifact = Event::Artifact {
            step: "image".into(),
            role: "compressed".into(),
            path: "/out/x.img.xz".into(),
        };
        let error = Event::Error {
            step: "kernel".into(),
            context: "make failed".into(),
        };

        // The default is the whole build minus the compile chatter — which is the
        // distinction the level exists to draw.
        assert!(Verbosity::Normal.shows(&stage));
        assert!(!Verbosity::Normal.shows(&subprocess));
        assert!(Verbosity::Normal.shows(&started));

        // Verbose adds the relayed output and takes nothing away.
        for e in [&stage, &subprocess, &started, &artifact, &error] {
            assert!(Verbosity::Verbose.shows(e), "{e:?}");
        }

        // Quiet keeps exactly what the command produced and why it stopped: an
        // artifact path is the reason it was run, and an error is why it failed.
        assert!(Verbosity::Quiet.shows(&artifact));
        assert!(Verbosity::Quiet.shows(&error));
        for e in [&stage, &subprocess, &started] {
            assert!(!Verbosity::Quiet.shows(e), "{e:?}");
        }
    }

    #[test]
    fn every_labelled_line_puts_its_colon_in_one_column() {
        // A build's closing block mixes artifact roles with the first-boot credential,
        // and the getting-started page shows them aligned. The longest role sets the
        // column, so adding a longer one has to move it rather than break the block.
        for label in [
            "compressed",
            "first-boot pw",
            "cross-manifest",
            "packaging-manifest",
            "sandbox-manifest",
            "provenance",
        ] {
            let line = format!("{label:<width$}: path", width = LABEL_WIDTH);
            assert_eq!(
                line.find(':'),
                Some(LABEL_WIDTH),
                "{label} misses the shared column"
            );
        }
        assert_eq!(LABEL_WIDTH, "packaging-manifest".len());
    }

    /// The credential line gives the document for a generated password and the
    /// fingerprint for a supplied one, says what the first login does, and passes at
    /// every verbosity like an artifact.
    #[test]
    fn the_credential_line_says_where_the_password_is() {
        use boot2deb_core::model::PasswordSourceKind;
        let generated = Event::Credential {
            step: "image".into(),
            source: PasswordSourceKind::Generated,
            user: "debian".into(),
            expires: true,
            path: Some("/out/b.credentials.toml".into()),
            group: None,
            hash_fingerprint: None,
        };
        assert_eq!(
            describe_credential(&generated).unwrap(),
            "/out/b.credentials.toml (user debian, readable by you only; the password is \
             expired — change it at first login)"
        );
        let shared = Event::Credential {
            step: "image".into(),
            source: PasswordSourceKind::Generated,
            user: "debian".into(),
            expires: true,
            path: Some("/out/b.credentials.toml".into()),
            group: Some("flashers".into()),
            hash_fingerprint: None,
        };
        assert_eq!(
            describe_credential(&shared).unwrap(),
            "/out/b.credentials.toml (user debian, readable by you and group flashers; the \
             password is expired — change it at first login)"
        );
        let supplied = Event::Credential {
            step: "image".into(),
            source: PasswordSourceKind::Supplied,
            user: "debian".into(),
            expires: false,
            path: None,
            group: None,
            hash_fingerprint: Some("sha256:0123456789abcdef".into()),
        };
        assert_eq!(
            describe_credential(&supplied).unwrap(),
            "supplied (sha256:0123456789abcdef) (user debian), does not expire"
        );
        assert!(Verbosity::Quiet.shows(&supplied));
        assert!(describe_credential(&Event::StepStarted { step: "x".into() }).is_none());
    }

    #[test]
    fn the_two_flags_resolve_to_one_level() {
        assert_eq!(Verbosity::from_flags(false, false), Verbosity::Normal);
        assert_eq!(Verbosity::from_flags(true, false), Verbosity::Quiet);
        assert_eq!(Verbosity::from_flags(false, true), Verbosity::Verbose);
        // clap rejects both, so this pairing never gets here; resolving it to the
        // quieter level keeps the function total rather than panicking.
        assert_eq!(Verbosity::from_flags(true, true), Verbosity::Quiet);
    }

    #[test]
    fn constraint_renders_an_empty_list_as_any() {
        assert_eq!(constraint::<String>(&[]), "any");
        assert_eq!(
            constraint(&["arm64".to_string(), "riscv64".to_string()]),
            "arm64,riscv64"
        );
    }
}
