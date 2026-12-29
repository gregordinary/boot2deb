//! Output rendering: the one stdout contract for every command.
//!
//! A build streams [`Event`]s, rendered either for a human ([`print_event_at`], at the
//! caller's [`Verbosity`]) or as NDJSON under `--json` ([`print_event_json`]).
//! Artifact locations travel on that same stream ([`emit_artifact`]) rather than as
//! stray prints. Status lines go through [`note`], so both modes contain the same
//! facts. The
//! remaining helpers format the non-streaming commands' output — [`print_columns`]
//! sizing every `list-*` table from its own data.

use boot2deb_core::hex::short;
use boot2deb_core::model::{
    Bl31, BootMethodLayer, LoaderLayer, ResolvedBoot, ResolvedBuild, ResolvedKernel,
    ResolvedLoader, SocLayer,
};
use boot2deb_core::{ConfigError, ConfigRoot};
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

/// Finish one `list-*` command: under `--json`, print the collected rows as one
/// JSON array (unreadable entries ride along as `{name, error}` objects); in
/// human mode, surface unreadable entries via [`warn_unreadable`].
pub(crate) fn finish_listing(
    json: bool,
    rows: Vec<serde_json::Value>,
    kind: &str,
    broken: &[(String, String)],
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        warn_unreadable(kind, broken);
    }
    Ok(())
}

/// After a `list-*` render, surface unreadable entries on stderr so a corrupt
/// layer file is not lost in a long listing. The listing itself stays
/// usable and the exit code stays 0 — a warning, not a failure.
pub(crate) fn warn_unreadable(kind: &str, broken: &[(String, String)]) {
    if broken.is_empty() {
        return;
    }
    let plural = if broken.len() == 1 { "y" } else { "ies" };
    eprintln!("warning: {} {kind} entr{plural} unreadable:", broken.len());
    for (name, err) in broken {
        eprintln!("  {name}: {err}");
    }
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

/// Render a byte count as a short human string (`1.5 GiB`, `812 MiB`, `4.0 KiB`).
pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut unit = 0;
    while val >= 1024.0 && unit < UNITS.len() - 1 {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{val:.1} {}", UNITS[unit])
    }
}

/// A resolved first-boot password in a phrase, for the `access` line: the generated
/// length, or a supplied hash's scheme and fingerprint, then what the first login does.
/// Never the hash.
fn describe_first_boot_password(password: &boot2deb_core::model::FirstBootPassword) -> String {
    use boot2deb_core::model::PasswordSource;
    let source = match &password.source {
        PasswordSource::Generated { length } => {
            format!("{length}-char generated first-boot password")
        }
        PasswordSource::Supplied { hash } => format!(
            "supplied first-boot password ({}, {})",
            hash.scheme(),
            hash.fingerprint()
        ),
    };
    format!(
        "{source}, {}",
        boot2deb_core::model::expiry_phrase(password.expire)
    )
}

/// The layers [`print_build`] describes a build's hardware with. A resolved build names
/// each, and only the layer has its description.
pub(crate) struct Described {
    soc: SocLayer,
    boot_method: BootMethodLayer,
    /// `None` where the build has no loader.
    loader: Option<LoaderLayer>,
}

impl Described {
    /// The layers `build` was resolved from.
    pub(crate) fn load(root: &ConfigRoot, build: &ResolvedBuild) -> Result<Self, ConfigError> {
        let loader = build.image.as_ref().and_then(|i| i.loader.as_ref());
        Ok(Described {
            soc: root.soc(build.soc)?,
            boot_method: root.boot_method(build.boot_method)?,
            loader: loader.map(|l| root.loader(l.loader())).transpose()?,
        })
    }
}

/// Render a [`ResolvedBuild`] as the `resolve` command's human report: every axis
/// of the build point, in the order a reader checks them (device, hardware, kernel,
/// rootfs, image, sources).
///
/// A u-boot-only build reports the axes it does not have once, in words, and then
/// omits their lines entirely. Resolution keeps device defaults in those fields
/// that no node ever reads, so printing them would show an image size and a hostname
/// for an artifact that has neither — and a blank locale line reads as a bug rather
/// than as an axis that does not exist here.
///
/// `layers` gives the SoC, the boot method and the loader their descriptions.
/// `kernel_config` is the digest of a compiled kernel's configuration inputs, which the
/// caller reads from the config tree, printed beside the fragments it covers. The u-boot
/// package's digest is computed here from the build alone, and printed after the boot
/// method's lines.
pub(crate) fn print_build(b: &ResolvedBuild, layers: &Described, kernel_config: Option<&str>) {
    let image = b.image.as_ref();
    println!("device       : {} — {}", b.device, b.description);
    println!(
        "arch / soc   : {} / {} — {}",
        b.arch, b.soc, layers.soc.description
    );
    println!(
        "boot method  : {} — {}",
        b.boot_method,
        layers.boot_method.description()
    );
    if image.is_none() {
        println!("deliverable  : u-boot only — no kernel, suite, rootfs, or image");
    }
    // A kernel prints only what it has: a compiled one is described by its source and
    // config inputs, a distro one by the package that installs it.
    match image.map(|i| &i.kernel) {
        Some(ResolvedKernel::Compiled(k)) => {
            println!(
                "kernel       : {} ({}, base {})",
                k.id, k.flavor, k.base_defconfig
            );
            println!("  track      : {}", k.track.as_deref().unwrap_or("-"));
            println!(
                "  series     : {}",
                if k.patch_series.is_empty() {
                    "none".to_string()
                } else {
                    k.patch_series.join(", ")
                }
            );
            println!("  fragments  : {}", k.config_fragments.join(", "));
            // The digest a lock records for these inputs, so a reader can hold the
            // config tree against `[kernel] config_sha256` without building.
            if let Some(digest) = kernel_config {
                println!("  config     : sha256 {digest}");
            }
            // The libre axis is a *subtraction* from the image — no nonfree firmware,
            // `main` alone in apt — so the resolve output is where a reader can see it
            // was applied. Printed only when it is on: the ordinary build is the one
            // that needs no remark.
            if k.libre {
                println!("  libre      : yes — no nonfree firmware; apt offers main only");
            }
        }
        Some(ResolvedKernel::Distro(k)) => {
            println!("kernel       : {} (distro-package)", k.id);
            println!(
                "  package    : {} (version pinned in the package manifest)",
                k.package
            );
        }
        // Stated once above; a second "(none)" here would be noise.
        None => {}
    }
    if let Some(i) = image {
        println!("suite        : {} ({})", i.suite, b.distro.name);
    }
    // The archive the cross and packaging roots provision from, only where it is not the
    // build's own: a distribution that publishes only the board's architecture.
    if b.host_distro != b.distro {
        println!(
            "host roots   : {} {} (the cross and packaging roots)",
            b.host_distro.name,
            b.host_distro.release().suite
        );
    }
    // Which suite's `dpkg` archives this build's `.deb`s. Printed only where it is not
    // the image's own — that is the common case and would just restate the line above.
    // Where it differs, it is the only suite this build has, and it decides both which
    // root gets provisioned and the artifact-cache key of every `.deb` archived in it.
    if image.map(|i| i.suite.as_str()) != Some(b.packaging_suite.as_str()) {
        println!(
            "packaged by  : {} (the device default — this deliverable resolves no suite \
             of its own)",
            b.packaging_suite
        );
    }
    if let Some(i) = image {
        println!(
            "features     : {}",
            if i.features.is_empty() {
                "-".to_string()
            } else {
                i.features.join(", ")
            }
        );
        println!("rootfs pkgs  : {}", i.rootfs_packages.join(", "));
        if !i.apt_sources.is_empty() {
            println!(
                "apt sources  : {}",
                i.apt_sources
                    .iter()
                    .map(|s| format!("{} ({})", s.name, s.uri))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !i.extra_debs.is_empty() {
            println!(
                "extra debs   : {}",
                i.extra_debs
                    .iter()
                    .map(|d| format!("{} ({})", d.locator_label(), short(&d.sha256)))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    // The layout is read on both paths: it decides whether the bootloader is written
    // into the image's raw gap or emitted as its own file.
    println!("layout       : {}", b.layout);
    if let Some(i) = image {
        // A board whose firmware loads the kernel itself has no loader, and prints none.
        if let Some(layer) = &layers.loader {
            println!(
                "loader       : {} — {}",
                layer.loader(),
                layer.description()
            );
        }
        if let Some(ResolvedLoader::Efi(efi)) = &i.loader {
            println!(
                "  esp        : {}, with GRUB at /EFI/BOOT/{} and the DTB at /dtb/{}",
                efi.esp_size, efi.arch.removable_file, efi.dtb
            );
        }
        println!("image size   : {}", i.image_size);
        // Printed only when the build declares one: a line reading "none" on every
        // other board would imply an axis most images have no opinion about. Each
        // entry shows the disk it looks for, so the operator can see what first boot
        // will and will not touch before flashing.
        for v in &i.data_volumes {
            let source = match &v.match_ {
                boot2deb_core::datavolume::VolumeMatch::Kind(k) => k.as_str().to_string(),
                boot2deb_core::datavolume::VolumeMatch::Device(d) => d.clone(),
            };
            let create = match v.create {
                boot2deb_core::datavolume::CreatePolicy::IfBlank => "create if blank",
                boot2deb_core::datavolume::CreatePolicy::Never => "never create",
            };
            println!(
                "data volume  : {} on {source} -> {} ({}, {create})",
                v.label,
                v.mount,
                v.fstype.fstab_type()
            );
        }
        println!("hostname     : {}", i.hostname);
        println!(
            "locale       : {} (generated: {})",
            i.locale,
            i.locales_generate.join(", ")
        );
        println!("timezone     : {}", i.timezone);
        // Naming the source on the empty case rather than printing nothing: "no servers
        // configured" and "no time source" look identical otherwise, and only the
        // first is true.
        println!(
            "ntp servers  : {}",
            if i.ntp_servers.is_empty() {
                format!("(distribution default, through {})", i.time_client)
            } else {
                i.ntp_servers.join(", ")
            }
        );
        // A headless board has no keymap and prints none — an empty line would suggest
        // the setting exists and was left blank, when in fact Debian's default is what
        // ships.
        if let Some(k) = &i.keymap {
            let mut km = k.layout.clone();
            if !k.variant.is_empty() {
                km.push_str(&format!(" ({})", k.variant));
            }
            println!("keymap       : {km} [{}]", k.model);
        }
        // Who can reach the finished image, on one line. The key count rather than the
        // keys: a single line stays scannable, and the keys themselves are in the
        // recipe the reader just resolved.
        let keys = match i.ssh_authorized_keys.len() {
            0 => "no ssh keys".to_string(),
            1 => "1 ssh key".to_string(),
            n => format!("{n} ssh keys"),
        };
        println!(
            "access       : sudo {}, {}, {keys}",
            i.sudo,
            describe_first_boot_password(&i.first_boot_password),
        );
        // The groups are the account's hardware reach, and unlike the keys they are a
        // union across the layers rather than something the reader can find in one
        // file — so print the resolved set itself, not a count.
        println!(
            "groups       : {}",
            if i.groups.is_empty() {
                "login group only".to_string()
            } else {
                i.groups.join(", ")
            }
        );
        println!("dtb          : {}", b.kernel_dtb);
        // Only a board with its own (not-yet-upstream) device tree has sources to
        // show; an upstream-DTB board would print an empty line for nothing.
        if !b.device_dts.is_empty() {
            println!("device dts   : {}", b.device_dts.join(", "));
        }
        // Extra kernel arguments only where the board declares them.
        if !b.kernel_cmdline.is_empty() {
            println!("cmdline extra: {}", b.kernel_cmdline);
        }
    }
    // The boot section is the boot method's, and the methods have nothing in common to
    // print: one compiles a bootloader out of blobs and writes it into a raw gap, one
    // signs a kernel into a partition the firmware picks by its bits, and one formats a
    // FAT volume the GPU firmware reads its configuration from.
    match &b.boot {
        ResolvedBoot::RockchipRkbin(boot) => {
            println!(
                "u-boot       : {} ({})",
                boot.uboot_ref, boot.uboot_defconfig
            );
            println!(
                "u-boot series: {}",
                boot.uboot_series.as_deref().unwrap_or("none (pristine)")
            );
            match &boot.bl31 {
                Bl31::Rkbin { file } => println!("bl31         : rkbin {file}"),
                Bl31::Tfa(src) => println!(
                    "bl31         : tf-a {} (PLAT={}, {})",
                    src.git_ref, src.plat, src.git
                ),
            }
            match &boot.rkbin.tpl {
                Some(tpl) => println!("ddr init     : rkbin {tpl}"),
                None => println!("ddr init     : u-boot's own TPL"),
            }
            if let Some(bl32) = &boot.rkbin.bl32 {
                println!("rkbin bl32   : {bl32}");
            }
            println!(
                "offsets      : idbloader {}, u-boot.itb {}, partitions {}",
                boot.offsets.idbloader, boot.offsets.uboot_itb, boot.offsets.partitions
            );
            // The digest a lock records for the u-boot package's configuration inputs,
            // so a reader can hold the config tree against `[uboot] config_sha256`
            // without building.
            if let Some(digest) = boot2deb_engine::build::uboot::config_digest(b) {
                println!("u-boot config: sha256 {digest}");
            }
        }
        ResolvedBoot::Depthcharge(boot) => {
            println!("board profile: {}", boot.board);
            println!(
                "kernel part  : {} @ {} (priority {} tries {} successful {} -> flags {:#018x})",
                boot.kpart.size,
                boot.kpart.offset,
                boot.kpart.priority,
                boot.kpart.tries,
                boot.kpart.successful,
                boot.kpart.flags
            );
            println!("cmdline      : {} (root= derived from fstab)", boot.cmdline);
            println!("offsets      : rootfs {}", boot.rootfs_offset);
            println!(
                "initramfs    : COMPRESS={} (the slot's budget chooses it)",
                boot.initramfs_compress.as_str()
            );
        }
        ResolvedBoot::RpiFirmware(boot) => {
            println!(
                "boot volume  : {} @ {} (MBR, mounted at {})",
                boot.boot_size,
                boot.partition_offset,
                boot2deb_core::model::FIRMWARE_MOUNT_POINT
            );
            println!(
                "gpu firmware : {} ({} {}, {}/)",
                boot.gpu_firmware.files.join(", "),
                boot.gpu_firmware.upstream.git,
                boot.gpu_firmware.upstream.git_ref,
                boot.gpu_firmware.upstream.dir
            );
            if !boot.config_txt.is_empty() {
                println!("config.txt   : {}", boot.config_txt.join("; "));
            }
        }
    }
    // The modules the initramfs must contain, SoC first and then the board's. A build
    // that lists none leaves the choice to initramfs-tools, and prints nothing here.
    if let Some(i) = image.filter(|i| !i.initramfs_modules.is_empty()) {
        println!(
            "initramfs    : {} module(s): {}",
            i.initramfs_modules.len(),
            i.initramfs_modules.join(", ")
        );
    }
    println!("cross-compile: {}", b.cross_compile);
    let Some(i) = image else {
        return;
    };
    // Media-accel source trees print only when the build compiles the stack; a base
    // build reports it plainly instead of empty source lines.
    match (i.userspace.is_empty(), &i.ffmpeg) {
        (false, Some(ff)) => {
            // One line per tree this build compiles — which trees appear is itself the
            // useful signal, since it says what this SoC's stack is made of and which
            // optional trees the build asked for.
            for tree in &i.userspace {
                println!("{:<13}: {} ({})", tree.name, tree.git, tree.git_ref);
            }
            println!("ffmpeg base  : {} ({})", ff.base.git, ff.base.git_ref);
            if let Some(rk) = &ff.rockchip {
                println!("ffmpeg rk    : {} ({})", rk.git, rk.git_ref);
            }
        }
        _ => println!("media-accel  : none (no feature builds the transcode stack)"),
    }
    // Each application a feature compiles from source, with what its build is made
    // from: the tree, the series, and for a `dotnet-deb` build the packaging tree and
    // the SDK. Nothing prints for a build that compiles none.
    for app in &i.apps {
        println!("app          : {} {} ({})", app.name, app.git, app.git_ref);
        if !app.patch_series.is_empty() {
            println!("  series     : {}", app.patch_series.join(", "));
        }
        let boot2deb_core::model::AppBuild::DotnetDeb(d) = &app.build;
        println!(
            "  packaging  : {} ({})",
            d.packaging.git, d.packaging.git_ref
        );
        println!("  sdk        : .NET {}", d.sdk.version);
        println!("  deb        : {} (replaces the archive's)", app.deb);
    }
    // The layers' selftest expectations, one count per declaring layer: the
    // checks themselves live on the image (`/etc/boot2deb/selftest.d/`), so the
    // resolve report says who expects how much rather than repeating every line.
    if !i.expectations.is_empty() {
        let groups = i
            .expectations
            .iter()
            .map(|g| format!("{}-{} ({})", g.scope.as_str(), g.name, g.expect.len()))
            .collect::<Vec<_>>()
            .join(", ");
        println!("expectations : {groups}");
    }
    // Last, and as sentences rather than a field: what this point does *not* do is
    // not an axis of the build, it is what the axes above add up to leaving out.
    if !b.caveats.is_empty() {
        println!("caveats      :");
        for c in &b.caveats {
            println!("  - {c}");
        }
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

    /// `resolve`'s access line gives the generated length, or the supplied hash's scheme
    /// and fingerprint, never the hash.
    #[test]
    fn the_access_line_describes_the_password_without_its_hash() {
        use boot2deb_core::crypthash::CryptHash;
        use boot2deb_core::model::{FirstBootPassword, PasswordSource};
        const HASH: &str =
            "$y$j9T$gvKlIol.znHQIkCtXFT1S0$.30Z0ypfuSvsVWCFep4UYIalkRvfBr.AlJ7HbK6P8a3";
        assert_eq!(
            describe_first_boot_password(&FirstBootPassword {
                source: PasswordSource::Generated { length: 12 },
                expire: true,
            }),
            "12-char generated first-boot password, expires at first login"
        );
        let hash = CryptHash::parse(HASH).unwrap();
        let line = describe_first_boot_password(&FirstBootPassword {
            source: PasswordSource::Supplied { hash: hash.clone() },
            expire: false,
        });
        assert_eq!(
            line,
            format!(
                "supplied first-boot password (yescrypt, {}), does not expire",
                hash.fingerprint()
            )
        );
        assert!(!line.contains("gvKlIol"), "{line}");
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
    fn human_size_scales_to_the_largest_fitting_unit() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(4096), "4.0 KiB");
        assert_eq!(human_size(1_610_612_736), "1.5 GiB");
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
