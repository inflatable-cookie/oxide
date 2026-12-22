//! Post-build summary formatting, `OXIDE_VERBOSE=1` opt-in and stderr colour policy.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write};
use std::path::Path;
use std::time::Duration;

/// Environment variable that enables full internal detail in post-build summaries.
pub(crate) const VERBOSE_ENV: &str = "OXIDE_VERBOSE";

/// Whether `OXIDE_VERBOSE=1` is active in the current process environment.
pub(crate) fn is_verbose() -> bool {
    verbose_from(std::env::var_os(VERBOSE_ENV).as_deref())
}

pub(crate) fn verbose_from(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

/// Whether ANSI colour should be emitted to stderr for this process.
pub(crate) fn use_color() -> bool {
    should_color_with(
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("CLICOLOR_FORCE").as_deref(),
        std::env::var_os("CLICOLOR").as_deref(),
        std::env::var_os("CARGO_TERM_COLOR").as_deref(),
        std::io::stderr().is_terminal(),
    )
}

/// Evaluate colour rules with explicit inputs:
/// 1. `NO_COLOR` (non-empty) disables colour.
/// 2. `CLICOLOR_FORCE=1` (non-empty and not `0`) or `CARGO_TERM_COLOR=always` forces colour.
/// 3. `CARGO_TERM_COLOR=never` or `CLICOLOR=0` disables colour.
/// 4. Otherwise colour only when `stderr_is_terminal` is true.
pub(crate) fn should_color_with(
    no_color: Option<&OsStr>,
    clicolor_force: Option<&OsStr>,
    clicolor: Option<&OsStr>,
    cargo_term_color: Option<&OsStr>,
    stderr_is_terminal: bool,
) -> bool {
    if no_color.is_some_and(|value| !value.is_empty()) {
        return false;
    }
    if clicolor_force.is_some_and(|value| !value.is_empty() && value != "0")
        || cargo_term_color.is_some_and(|value| value == "always")
    {
        return true;
    }
    if cargo_term_color.is_some_and(|value| value == "never")
        || clicolor.is_some_and(|value| value == "0")
    {
        return false;
    }
    stderr_is_terminal
}

#[derive(Clone, Copy)]
struct Painter {
    color: bool,
}

impl Painter {
    /// Keep the literal `oxide:` prefix at byte 0 so coloured lines stay greppable
    /// with `^oxide`, and apply colour to subsequent fields instead.
    fn tag(self) -> &'static str {
        let _ = self;
        "oxide:"
    }

    fn sep(self) -> &'static str {
        if self.color {
            "\x1b[2m·\x1b[0m"
        } else {
            "·"
        }
    }

    fn label(self, text: &str) -> String {
        self.paint("\x1b[2m", text)
    }

    fn section_label(self, text: &str) -> String {
        self.paint("\x1b[36m", text)
    }

    fn accent_bold(self, text: &str) -> String {
        self.paint("\x1b[1;36m", text)
    }

    fn ok(self, text: &str) -> String {
        self.paint("\x1b[32m", text)
    }

    fn warn(self, text: &str) -> String {
        self.paint("\x1b[33m", text)
    }

    fn warn_bold(self, text: &str) -> String {
        self.paint("\x1b[1;33m", text)
    }

    fn err_bold(self, text: &str) -> String {
        self.paint("\x1b[1;31m", text)
    }

    fn dim(self, text: &str) -> String {
        self.paint("\x1b[2m", text)
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.color {
            format!("{code}{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

/// Format an `oxide:` warning line, preserving any existing `warning:` / `WARNING:` prefix.
pub(crate) fn format_warning(message: &str, color: bool) -> String {
    let message = message.strip_prefix("oxide: ").unwrap_or(message);
    let painter = Painter { color };
    if let Some(rest) = message.strip_prefix("WARNING: ") {
        format!("{} {} {rest}", painter.tag(), painter.warn_bold("WARNING:"))
    } else if let Some(rest) = message.strip_prefix("warning: ") {
        format!("{} {} {rest}", painter.tag(), painter.warn_bold("warning:"))
    } else {
        format!(
            "{} {} {message}",
            painter.tag(),
            painter.warn_bold("warning:")
        )
    }
}

pub(crate) fn format_kache_detail(
    program: &Path,
    store: &Path,
    retried_after: Option<&str>,
) -> String {
    let retry = retried_after.map_or_else(String::new, |reason| {
        format!("; daemon start retried after {reason}")
    });
    format!(
        "kache ({}, store {}{retry})",
        program.display(),
        store.display()
    )
}

/// Format an `oxide:` error line, preserving any existing `error:` prefix.
pub(crate) fn format_error(message: &str, color: bool) -> String {
    let message = message.strip_prefix("oxide: ").unwrap_or(message);
    let painter = Painter { color };
    if let Some(rest) = message.strip_prefix("error: ") {
        format!("{} {} {rest}", painter.tag(), painter.err_bold("error:"))
    } else {
        format!("{} {} {message}", painter.tag(), painter.err_bold("error:"))
    }
}

/// Format a routine/informational `oxide:` notice line.
pub(crate) fn format_note(message: &str, color: bool) -> String {
    let message = message.strip_prefix("oxide: ").unwrap_or(message);
    let painter = Painter { color };
    format!("{} {}", painter.tag(), painter.section_label(message))
}

pub(crate) fn eprint_warning(message: &str) {
    eprintln!("{}", format_warning(message, use_color()));
}

pub(crate) fn eprint_error(message: &str) {
    eprintln!("{}", format_error(message, use_color()));
}

pub(crate) fn eprint_note(message: &str) {
    eprintln!("{}", format_note(message, use_color()));
}

pub(crate) fn write_warning(writer: &mut impl Write, message: &str) {
    let _ = writeln!(writer, "{}", format_warning(message, use_color()));
}

pub(crate) fn write_error(writer: &mut impl Write, message: &str) {
    let _ = writeln!(writer, "{}", format_error(message, use_color()));
}

/// Compiler cache outcome for the post-build summary.
pub(crate) enum CacheSummary<'a> {
    /// Isolated Kache wrapper is active.
    Kache {
        program: &'a Path,
        store: &'a Path,
        retried_after: Option<&'a str>,
    },
    /// Disabled intentionally by configuration or environment.
    Off {
        reason: &'a str,
        wrapper_note: Option<&'a str>,
    },
    /// Kache executable is not installed on `PATH`.
    NotInstalled { wrapper_note: Option<&'a str> },
    /// Inherited wrapper kept via `OXIDE_ALLOW_RUSTC_WRAPPER=1`.
    Unqualified {
        name: Option<String>,
        warning: String,
    },
    /// Fail-closed or bypassed due to an unexpected or actionable condition.
    Disabled {
        reason: &'a str,
        wrapper_note: Option<&'a str>,
    },
}

/// Where final build outputs landed for the post-build summary.
pub(crate) enum OutputsSummary<'a> {
    /// Outputs went to `<workspace>/target/`.
    TargetDir { verbose_note: Option<&'a str> },
    /// Test binaries stayed inside the leased slot.
    LeasedSlot,
    /// Outputs went to an owned or fallback directory outside `target/`.
    External {
        root: &'a Path,
        tag: Option<&'a str>,
        verbose_note: &'a str,
    },
}

/// Removable-volume flush outcome for the post-build summary.
#[derive(Clone, Copy)]
pub(crate) enum FlushSummary {
    Flushed { micros: u64 },
    Lost,
    Failed,
}

/// Post-build summary for a local leased invocation.
pub(crate) struct LocalSummary<'a> {
    pub profile: &'a str,
    pub no_dep_debug: bool,
    pub strategy: &'static str,
    pub slot: &'a str,
    pub warm: bool,
    pub elapsed: Duration,
    pub wait: Option<&'a str>,
    pub cache: CacheSummary<'a>,
    pub outputs: OutputsSummary<'a>,
    pub freshness_note: Option<&'a str>,
    pub zigbuild_glibc: Option<&'a str>,
    pub requested_platform: Option<&'a str>,
    pub slot_size: &'a str,
    pub budget_mib: u64,
    pub backend_tag: &'static str,
    pub removable_payload: Option<&'a Path>,
    pub temp_note: &'a str,
    pub temp_warning: Option<&'a str>,
    pub permanent_fallback: Option<&'a str>,
    pub admission_cost: Option<&'a str>,
    pub flush: Option<FlushSummary>,
}

/// Post-run summary for a remote `--platform` invocation.
pub(crate) struct RemoteSummary<'a> {
    pub profile: &'a str,
    pub no_dep_debug: bool,
    pub strategy: &'static str,
    pub platform: &'a str,
    pub machine: &'a str,
    pub slot: u32,
    pub outcome: &'a str,
    pub outcome_ok: bool,
    pub elapsed: Duration,
    pub wake: Option<Duration>,
    pub waited: Option<Duration>,
    pub cwd: &'a str,
    pub tree: &'a str,
    pub toolchain: &'a str,
    pub image: Option<&'a str>,
    pub log: &'a str,
}

fn profile_label(profile: &str, no_dep_debug: bool) -> String {
    if no_dep_debug {
        format!("{profile} (no-dep-debug)")
    } else {
        profile.to_owned()
    }
}

fn join_fields(painter: Painter, fields: &[String]) -> String {
    let sep = format!(" {} ", painter.sep());
    format!("{} {}", painter.tag(), fields.join(&sep))
}

/// Render a local post-build summary into lines.
pub(crate) fn render_local(summary: &LocalSummary<'_>, verbose: bool, color: bool) -> Vec<String> {
    let painter = Painter { color };
    let mut lines = Vec::new();

    let mut core = Vec::new();
    core.push(painter.accent_bold(&profile_label(summary.profile, summary.no_dep_debug)));
    let warmth = if summary.warm {
        painter.ok("warm")
    } else {
        painter.warn("cold")
    };
    core.push(format!("slot {} {warmth}", summary.slot));
    core.push(format!("{:.1}s", summary.elapsed.as_secs_f64()));
    if let Some(wait) = summary.wait {
        core.push(painter.warn(wait));
    }

    let cache_field = match &summary.cache {
        CacheSummary::Kache { .. } => {
            format!("{} {}", painter.label("cache:"), painter.ok("kache"))
        }
        CacheSummary::Off { .. } => {
            format!("{} {}", painter.label("cache:"), painter.dim("off"))
        }
        CacheSummary::NotInstalled { .. } => {
            format!("{} {}", painter.label("cache:"), painter.dim("none"))
        }
        CacheSummary::Unqualified { name, .. } => {
            let label = name.as_deref().unwrap_or("inherited");
            format!(
                "{} {}",
                painter.label("cache:"),
                painter.warn(&format!("{label} (unqualified)"))
            )
        }
        CacheSummary::Disabled { .. } => {
            format!("{} {}", painter.label("cache:"), painter.warn("disabled"))
        }
    };
    core.push(cache_field);

    if matches!(summary.outputs, OutputsSummary::LeasedSlot) {
        core.push(format!("{} leased slot", painter.label("outputs:")));
    }
    if let Some(glibc) = summary.zigbuild_glibc {
        core.push(format!("glibc {glibc}"));
    }
    if let Some(platform) = summary.requested_platform {
        core.push(format!("platform {platform}"));
    }

    lines.push(join_fields(painter, &core));

    // Outputs outside `target/` stay visible by default on a second short line.
    if let OutputsSummary::External {
        root,
        tag,
        verbose_note,
    } = summary.outputs
    {
        if verbose {
            lines.push(format!(
                "{} {} {verbose_note}",
                painter.tag(),
                painter.section_label("outputs:")
            ));
        } else {
            let suffix = tag.map_or_else(String::new, |tag| format!(" ({tag})"));
            lines.push(format!(
                "{} {} {}{suffix}",
                painter.tag(),
                painter.section_label("outputs:"),
                root.display()
            ));
        }
    } else if verbose {
        match summary.outputs {
            OutputsSummary::TargetDir { verbose_note } => {
                lines.push(format!(
                    "{} {} {}",
                    painter.tag(),
                    painter.section_label("outputs:"),
                    verbose_note.unwrap_or("target/")
                ));
            }
            OutputsSummary::LeasedSlot => {
                lines.push(format!(
                    "{} {} test outputs: leased slot",
                    painter.tag(),
                    painter.section_label("outputs:")
                ));
            }
            OutputsSummary::External { .. } => {}
        }
    }

    // Actionable cache/wrapper notices stay visible by default as warnings.
    match &summary.cache {
        CacheSummary::Unqualified { warning, .. } => {
            lines.push(format_warning(warning, color));
        }
        // Verbose mode names the reason once in the `cache:` detail line below.
        CacheSummary::Disabled {
            reason,
            wrapper_note,
        } if !verbose => {
            let mut detail = format!("compiler cache: {reason}");
            if let Some(note) = wrapper_note {
                let _ = write!(detail, "; {note}");
            }
            lines.push(format_warning(&detail, color));
        }
        CacheSummary::Off {
            wrapper_note: Some(note),
            ..
        }
        | CacheSummary::NotInstalled {
            wrapper_note: Some(note),
        } if note.contains("OXIDE_ALLOW_RUSTC_WRAPPER") || note.contains("unknown") => {
            lines.push(format_warning(note, color));
        }
        _ => {}
    }

    if let Some(note) = summary.freshness_note {
        if note.starts_with("freshness gate off:") {
            lines.push(format_warning(note, color));
        } else {
            lines.push(format_note(note, color));
        }
    }

    if let Some(warning) = summary.temp_warning {
        lines.push(format_warning(warning, color));
    }

    if verbose {
        let pool = match summary.removable_payload {
            Some(payload) => format!(
                "{} (budget-only, removable {})",
                summary.backend_tag,
                payload.display()
            ),
            None => format!("{} (budget-only)", summary.backend_tag),
        };
        let detail = [
            format!("strategy {}", summary.strategy),
            summary.slot_size.to_owned(),
            format!("{} MiB budget", summary.budget_mib),
            format!("pool {pool}"),
        ];
        lines.push(format!(
            "{} {} {}",
            painter.tag(),
            painter.section_label("detail:"),
            detail.join(&format!(" {} ", painter.sep()))
        ));

        let cache_detail = match &summary.cache {
            CacheSummary::Kache {
                program,
                store,
                retried_after,
            } => format_kache_detail(program, store, *retried_after),
            CacheSummary::Off {
                reason,
                wrapper_note,
            }
            | CacheSummary::Disabled {
                reason,
                wrapper_note,
            } => format_reason_with_wrapper(reason, *wrapper_note),
            CacheSummary::NotInstalled { wrapper_note } => {
                format_reason_with_wrapper("not installed", *wrapper_note)
            }
            CacheSummary::Unqualified { warning, .. } => warning.clone(),
        };
        lines.push(format!(
            "{} {} {cache_detail}",
            painter.tag(),
            painter.section_label("cache:")
        ));

        lines.push(format!(
            "{} {}",
            painter.tag(),
            style_prefixed_label(painter, summary.temp_note, "temp:")
        ));

        if let Some(fallback) = summary.permanent_fallback {
            lines.push(format_warning(
                &format!("permanent removable fallback to internal pool: {fallback}"),
                color,
            ));
        }

        if let Some(admission_cost) = summary.admission_cost {
            lines.push(format_note(admission_cost, color));
        }
    }

    // Flush outcomes: timings stay behind OXIDE_VERBOSE=1; lost/failed stay visible and coloured.
    match summary.flush {
        Some(FlushSummary::Flushed { micros }) if verbose => {
            #[allow(
                clippy::cast_precision_loss,
                reason = "Flush timing is displayed in rounded milliseconds"
            )]
            let ms = micros as f64 / 1000.0;
            lines.push(format!(
                "{} {} flushed the removable volume before releasing slot {} in {ms:.1} ms",
                painter.tag(),
                painter.section_label("flush:"),
                summary.slot
            ));
        }
        Some(FlushSummary::Lost) => {
            lines.push(format_warning(
                &format!(
                    "slot {} was lost with the removable volume; the next command uses the internal pool until it returns",
                    summary.slot
                ),
                color,
            ));
        }
        Some(FlushSummary::Failed) => {
            lines.push(format_error(
                &format!("slot {} is retired: its flush failed", summary.slot),
                color,
            ));
        }
        _ => {}
    }

    lines
}

/// Render a remote `--platform` summary into lines using the shared format.
pub(crate) fn render_remote(
    summary: &RemoteSummary<'_>,
    verbose: bool,
    color: bool,
) -> Vec<String> {
    let painter = Painter { color };
    let mut lines = Vec::new();

    let mut core = Vec::new();
    core.push(painter.accent_bold(&profile_label(summary.profile, summary.no_dep_debug)));
    core.push(format!(
        "remote {} on {} slot {}",
        summary.platform, summary.machine, summary.slot
    ));
    let outcome = if summary.outcome_ok {
        painter.ok(summary.outcome)
    } else {
        painter.err_bold(summary.outcome)
    };
    core.push(outcome);
    core.push(format!("{:.1}s", summary.elapsed.as_secs_f64()));
    if let Some(wake) = summary.wake {
        core.push(painter.warn(&format!("wake {:.1}s", wake.as_secs_f64())));
    }
    if let Some(waited) = summary.waited {
        core.push(painter.warn(&format!("waited {:.1}s", waited.as_secs_f64())));
    }

    lines.push(join_fields(painter, &core));

    if verbose {
        let mut detail = vec![
            format!("strategy {}", summary.strategy),
            format!("cwd {}", summary.cwd),
            format!("tree {}", summary.tree),
            format!("toolchain {}", summary.toolchain),
        ];
        if let Some(image) = summary.image {
            detail.push(format!("image {image}"));
        }
        lines.push(format!(
            "{} {} {}",
            painter.tag(),
            painter.section_label("detail:"),
            detail.join(&format!(" {} ", painter.sep()))
        ));
        lines.push(format!(
            "{} {} {}",
            painter.tag(),
            painter.section_label("log:"),
            summary.log
        ));
    }

    lines
}

fn format_reason_with_wrapper(reason: &str, wrapper_note: Option<&str>) -> String {
    match wrapper_note {
        Some(note) => format!("{reason}; {note}"),
        None => reason.to_owned(),
    }
}

fn style_prefixed_label(painter: Painter, text: &str, prefix: &str) -> String {
    if let Some(rest) = text.strip_prefix(prefix) {
        format!("{}{rest}", painter.section_label(prefix))
    } else {
        text.to_owned()
    }
}

pub(crate) fn eprint_local(summary: &LocalSummary<'_>) {
    let verbose = is_verbose();
    let color = use_color();
    for line in render_local(summary, verbose, color) {
        eprintln!("{line}");
    }
}

pub(crate) fn write_remote_with_env<'a>(
    writer: &mut impl Write,
    summary: &RemoteSummary<'_>,
    env: impl Fn(&str) -> Option<&'a OsStr>,
) {
    let verbose = verbose_from(env(VERBOSE_ENV));
    let color = should_color_with(
        env("NO_COLOR"),
        env("CLICOLOR_FORCE"),
        env("CLICOLOR"),
        env("CARGO_TERM_COLOR"),
        std::io::stderr().is_terminal(),
    );
    for line in render_remote(summary, verbose, color) {
        let _ = writeln!(writer, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_local<'a>(
        outputs: OutputsSummary<'a>,
        cache: CacheSummary<'a>,
        flush: Option<FlushSummary>,
        wait: Option<&'a str>,
    ) -> LocalSummary<'a> {
        LocalSummary {
            profile: "release",
            no_dep_debug: false,
            strategy: "build",
            slot: "12890",
            warm: true,
            elapsed: Duration::from_secs(45),
            wait,
            cache,
            outputs,
            freshness_note: None,
            zigbuild_glibc: None,
            requested_platform: None,
            slot_size: "slot size unknown",
            budget_mib: 715_255,
            backend_tag: "apfs-volume-v1",
            removable_payload: Some(Path::new("/Volumes/Stash/builds/oxide/pool")),
            temp_note: "temp: inherited /Volumes/Stash/scratch/effigy/effigy/fxxcxwak",
            temp_warning: None,
            permanent_fallback: None,
            admission_cost: None,
            flush,
        }
    }

    #[test]
    fn color_decision_honours_no_color_force_and_tty() {
        let one = OsStr::new("1");
        let zero = OsStr::new("0");
        let empty = OsStr::new("");
        let always = OsStr::new("always");
        let never = OsStr::new("never");
        let auto = OsStr::new("auto");

        // Non-terminal defaults to plain; terminal defaults to colour.
        assert!(!should_color_with(None, None, None, None, false));
        assert!(should_color_with(None, None, None, None, true));

        // NO_COLOR disables colour even on a TTY or when forced.
        assert!(!should_color_with(Some(one), None, None, None, true));
        assert!(!should_color_with(
            Some(zero),
            Some(one),
            None,
            Some(always),
            true
        ));
        // Empty NO_COLOR does not disable per no-color.org.
        assert!(should_color_with(Some(empty), None, None, None, true));

        // CLICOLOR_FORCE=1 and CARGO_TERM_COLOR=always force colour even on non-TTY
        // or when CARGO_TERM_COLOR=never is also set.
        assert!(should_color_with(None, Some(one), None, None, false));
        assert!(should_color_with(None, None, None, Some(always), false));
        assert!(should_color_with(None, Some(one), None, Some(never), false));
        assert!(!should_color_with(None, Some(zero), None, None, false));
        assert!(!should_color_with(None, None, None, Some(auto), false));
        assert!(should_color_with(None, None, None, Some(auto), true));

        // CARGO_TERM_COLOR=never and CLICOLOR=0 disable colour on a TTY when not forced.
        assert!(!should_color_with(None, None, None, Some(never), true));
        assert!(!should_color_with(None, None, Some(zero), None, true));
    }

    #[test]
    fn verbose_flag_requires_exact_one() {
        assert!(!verbose_from(None));
        assert!(!verbose_from(Some(OsStr::new(""))));
        assert!(!verbose_from(Some(OsStr::new("0"))));
        assert!(!verbose_from(Some(OsStr::new("true"))));
        assert!(verbose_from(Some(OsStr::new("1"))));
    }

    #[test]
    fn default_summary_is_short_omits_internals_and_shows_external_outputs_only() {
        let program = PathBuf::from("/opt/homebrew/Cellar/kache/2.5.0/bin/kache");
        let store = PathBuf::from("/Volumes/Stash/builds/oxide/oxide-kache-cache-v1");
        let ext = PathBuf::from("/Volumes/Stash/builds/oxide/outputs/effigy-c7223b77");

        // 1. TargetDir outputs: one short line, no full paths, no internals.
        let target_summary = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: None,
            },
            Some(FlushSummary::Flushed { micros: 68_500 }),
            None,
        );
        let lines = render_local(&target_summary, false, false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(
            lines[0],
            "oxide: release · slot 12890 warm · 45.0s · cache: kache"
        );
        assert!(lines[0].len() < 100);

        // 2. External outputs: 2 short lines, no budget/backend/slot size/temp/flush timings.
        let external_summary = sample_local(
            OutputsSummary::External {
                root: &ext,
                tag: Some("release"),
                verbose_note: "owned outputs /Volumes/Stash/builds/oxide/outputs/effigy-c7223b77 through profile member links (release)",
            },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: None,
            },
            Some(FlushSummary::Flushed { micros: 68_500 }),
            None,
        );
        let lines = render_local(&external_summary, false, false);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "oxide: release · slot 12890 warm · 45.0s · cache: kache"
        );
        assert_eq!(
            lines[1],
            "oxide: outputs: /Volumes/Stash/builds/oxide/outputs/effigy-c7223b77 (release)"
        );
        for line in &lines {
            assert!(line.starts_with("oxide:"), "{line}");
            assert!(line.len() < 100, "{line}");
            assert!(!line.contains("715255 MiB"));
            assert!(!line.contains("apfs-volume-v1"));
            assert!(!line.contains("slot size unknown"));
            assert!(!line.contains("68.5 ms"));
            assert!(!line.contains("temp:"));
            assert!(!line.contains("/opt/homebrew"));
        }

        // 3. Verbose mode restores all internal details.
        let verbose_lines = render_local(&external_summary, true, false);
        let joined = verbose_lines.join("\n");
        assert!(verbose_lines.iter().all(|line| line.starts_with("oxide:")));
        assert!(joined.contains("strategy build"));
        assert!(joined.contains("slot size unknown"));
        assert!(joined.contains("715255 MiB budget"));
        assert!(joined.contains("apfs-volume-v1"));
        assert!(joined.contains("store /Volumes/Stash/builds/oxide/oxide-kache-cache-v1"));
        assert!(joined.contains("temp: inherited /Volumes/Stash/scratch/effigy/effigy/fxxcxwak"));
        assert!(joined.contains("68.5 ms"));
    }

    #[test]
    fn warnings_and_flush_failures_stay_visible_and_coloured_by_default() {
        let program = PathBuf::from("/usr/local/bin/kache");
        let store = PathBuf::from("/pool/oxide-kache-cache-v1");
        let lost = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: None,
            },
            Some(FlushSummary::Lost),
            Some("waited 1.4s"),
        );
        let plain = render_local(&lost, false, false);
        assert_eq!(plain.len(), 2, "{plain:?}");
        assert!(plain[0].contains("waited 1.4s"));
        assert!(plain[1].starts_with("oxide: warning: slot 12890 was lost"));

        let coloured = render_local(&lost, false, true);
        assert!(coloured.iter().all(|line| line.starts_with("oxide: ")));
        assert!(coloured[0].contains("\x1b[1;36mrelease\x1b[0m"));
        assert!(coloured[0].contains("\x1b[32mwarm\x1b[0m"));
        assert!(coloured[0].contains("\x1b[33mwaited 1.4s\x1b[0m"));
        assert!(coloured[1].starts_with("oxide: \x1b[1;33mwarning:\x1b[0m"));

        let mut with_temp_warning = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: None,
            },
            None,
            None,
        );
        with_temp_warning.temp_warning =
            Some("tests keep slot temp: a Cargo runner is configured or cannot be ruled out");
        let temp_warn_lines = render_local(&with_temp_warning, false, true);
        assert_eq!(temp_warn_lines.len(), 2, "{temp_warn_lines:?}");
        assert!(temp_warn_lines[1].starts_with("oxide: \x1b[1;33mwarning:\x1b[0m"));
        assert!(temp_warn_lines[1].contains("tests keep slot temp:"));

        let retired = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: None,
            },
            Some(FlushSummary::Failed),
            None,
        );
        let retired_coloured = render_local(&retired, false, true);
        assert!(retired_coloured[1].starts_with("oxide: \x1b[1;31merror:\x1b[0m"));
        assert!(retired_coloured[1].contains("retired: its flush failed"));
    }

    #[test]
    fn disabled_compiler_cache_names_its_reason_once_in_both_modes() {
        let reason =
            "disabled (cannot verify Kache store marker: No such file or directory (os error 2))";
        let disabled = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Disabled {
                reason,
                wrapper_note: None,
            },
            None,
            None,
        );
        let lines = render_local(&disabled, false, false);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "oxide: release · slot 12890 warm · 45.0s · cache: disabled"
        );
        assert_eq!(
            lines[1],
            format!("oxide: warning: compiler cache: {reason}")
        );

        let verbose = render_local(&disabled, true, false);
        let mentions = verbose.iter().filter(|line| line.contains(reason)).count();
        assert_eq!(mentions, 1, "{verbose:?}");
        assert!(
            verbose
                .iter()
                .any(|line| line.contains("cache: disabled (")),
            "{verbose:?}"
        );
    }

    #[test]
    fn retried_kache_daemon_start_stays_quiet_by_default_and_shows_in_verbose() {
        let program = PathBuf::from("/usr/local/bin/kache");
        let store = PathBuf::from("/pool/oxide-kache-cache-v1");
        let summary = sample_local(
            OutputsSummary::TargetDir { verbose_note: None },
            CacheSummary::Kache {
                program: &program,
                store: &store,
                retried_after: Some("exit status: 1: socket busy"),
            },
            None,
            None,
        );
        let plain = render_local(&summary, false, false);
        assert_eq!(
            plain,
            vec!["oxide: release · slot 12890 warm · 45.0s · cache: kache"]
        );
        let verbose = render_local(&summary, true, false);
        assert!(
            verbose.iter().any(|line| line.contains(
                "cache: kache (/usr/local/bin/kache, store /pool/oxide-kache-cache-v1; daemon start retried after exit status: 1: socket busy)"
            )),
            "{verbose:?}"
        );
    }

    #[test]
    fn remote_summary_matches_shared_format_and_verbose_detail() {
        let remote = RemoteSummary {
            profile: "quick",
            no_dep_debug: false,
            strategy: "build+execute",
            platform: "linux-x86_64",
            machine: "bazzite",
            slot: 0,
            outcome: "exited 0",
            outcome_ok: true,
            elapsed: Duration::from_millis(23_500),
            wake: Some(Duration::from_millis(4_100)),
            waited: None,
            cwd: ".",
            tree: "0123456789ab",
            toolchain: "1.100.0",
            image: Some("ghcr.io/example/rust-runner:1"),
            log: "/var/log/bazzite/0.log",
        };
        let plain = render_remote(&remote, false, false);
        assert_eq!(
            plain,
            ["oxide: quick · remote linux-x86_64 on bazzite slot 0 · exited 0 · 23.5s · wake 4.1s"]
        );
        let verbose = render_remote(&remote, true, false);
        assert_eq!(verbose.len(), 3);
        assert!(verbose[1].contains("strategy build+execute"));
        assert!(verbose[1].contains("toolchain 1.100.0"));
        assert!(verbose[1].contains("image ghcr.io/example/rust-runner:1"));
        assert_eq!(verbose[2], "oxide: log: /var/log/bazzite/0.log");
    }
}
