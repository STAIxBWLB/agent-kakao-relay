//! Terminal presentation only. Subprocess capture lives in command_output.
use crate::cli_views::{self, TOOL};
use staix_cli_output::{
    ascii_markers, error_spans, paint, resolve_color, stream_env, stream_width, terminal_text,
    ErrorOptions, MarkerName, Report, Span, Styles,
};
use std::io::{self, IsTerminal};
use std::sync::OnceLock;

struct Stream {
    tty: bool,
    color: bool,
    ascii: bool,
    width: Option<usize>,
}

struct Output {
    out: Stream,
    err: Stream,
}

static OUTPUT: OnceLock<Output> = OnceLock::new();

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

impl Stream {
    fn new(
        stream: impl IsTerminal + std::os::fd::AsFd,
        flag: Option<&str>,
        ascii: bool,
    ) -> Result<Self, String> {
        let tty = stream.is_terminal();
        let width = terminal_size::terminal_size_of(stream).map(|(w, _)| usize::from(w.0));
        Ok(Self {
            tty,
            color: resolve_color(flag, &stream_env(tty, env), TOOL)?,
            ascii: ascii_markers(env, ascii),
            width: stream_width(tty, width, env),
        })
    }

    fn report(&self) -> Report {
        Report::new(self.width, self.ascii, Default::default())
    }
}

impl Output {
    fn new(flag: Option<&str>, ascii: bool) -> Result<Self, String> {
        Ok(Self {
            out: Stream::new(io::stdout(), flag, ascii)?,
            err: Stream::new(io::stderr(), flag, ascii)?,
        })
    }
}

fn output() -> &'static Output {
    OUTPUT.get_or_init(|| Output::new(None, false).expect("auto color is valid"))
}

const COLOR_USAGE: &str = "expected --color=auto|always|never";

/// A title following `rooms add --` and each option value are literal.
/// `--kind` or `--priority` in the title position still names a room.
fn takes_literal_value(prefix: &[String], arg: &str) -> bool {
    match prefix {
        [cmd, ..] if cmd == "import-export" => {
            matches!(arg, "--room" | "--file" | "--since" | "--plan")
        }
        [cmd, action, rest @ ..] if cmd == "rooms" && action == "add" => {
            if rest.is_empty() {
                arg == "--"
            } else {
                matches!(arg, "--kind" | "--priority")
            }
        }
        _ => false,
    }
}

/// A help flag in the full command, excluding literal room titles and values.
pub fn wants_help(args: &[String]) -> bool {
    let mut iter = args.iter().enumerate();
    while let Some((i, arg)) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return true,
            "--root" | "--quarantine" | "--plan" => {
                iter.next();
            }
            _ if takes_literal_value(&args[..i], arg) => {
                iter.next();
            }
            _ => {}
        }
    }
    false
}

/// Strip presentation flags without consuming an option's value.
pub fn arguments(args: impl Iterator<Item = String>) -> Result<Vec<String>, String> {
    let mut remaining = Vec::new();
    let mut color = None;
    let mut ascii = false;
    // An error unless help was asked for: help runs nothing.
    let mut invalid = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            _ if takes_literal_value(&remaining, &arg) => {
                remaining.push(arg);
                if let Some(value) = args.next() {
                    remaining.push(value);
                }
            }
            "--root" | "--quarantine" | "--plan" => {
                if !matches!(
                    remaining.first().map(String::as_str),
                    Some("repair-messages" | "repair-senders" | "repair-engines")
                ) {
                    invalid.get_or_insert(format!("{arg} requires a repair command"));
                    if remaining.is_empty() {
                        // What follows is its value, not the command.
                        args.next();
                    }
                    continue;
                }
                remaining.push(arg);
                if let Some(value) = args.next() {
                    remaining.push(value);
                }
            }
            "--ascii" => ascii = true,
            "--color" => {
                invalid.get_or_insert(COLOR_USAGE.into());
            }
            _ if arg.starts_with("--color=") => {
                let value = &arg["--color=".len()..];
                if matches!(value, "always" | "never" | "auto") {
                    color = Some(value.to_owned());
                } else {
                    invalid.get_or_insert(COLOR_USAGE.into());
                }
            }
            _ => remaining.push(arg),
        }
    }
    if remaining.first().is_some_and(|arg| arg == "status")
        && remaining
            .iter()
            .any(|arg| arg == "--json" || arg.starts_with("--health"))
        && !wants_help(&remaining)
    {
        color = Some("never".into());
    }
    let settings = Output::new(color.as_deref(), ascii)?;
    let _ = OUTPUT.set(settings);
    if let Some(err) = invalid {
        let command = remaining.first().and_then(|name| cli_views::topic(name));
        if command.is_none() || !wants_help(&remaining) {
            return Err(err);
        }
    }
    Ok(remaining)
}

fn emit(report: &Report) {
    for line in report.render(output().out.color).expect("standard roles") {
        println!("{line}");
    }
}

/// Keep existing command content while sharing sanitization and cell wrapping.
pub fn line(text: &str) {
    let mut report = output().out.report();
    report
        .line(text.trim_end_matches('\n'))
        .expect("positive width");
    emit(&report);
}

/// Print a view (`cli_views`) on stdout in this terminal's width and color.
pub fn view<T>(fill: impl FnOnce(&mut Report) -> T) -> T {
    let mut report = output().out.report();
    // A path must stay copyable, so it overflows rather than breaks.
    report.options.keep_tokens_whole = true;
    let result = fill(&mut report);
    emit(&report);
    result
}

pub fn diagnostic(what: &str, why: &str, next: Option<&str>) {
    let err = &output().err;
    let options = ErrorOptions {
        tty: err.tty,
        ascii: err.ascii,
        next: next.map(str::to_owned),
    };
    let lines = error_spans(
        TOOL,
        &terminal_text(what, true),
        &terminal_text(why, true),
        &options,
        err.width,
    )
    .expect("positive width");
    stderr(&lines);
}

fn stderr(lines: &[Vec<Span>]) {
    let styles = Styles::new();
    for line in lines {
        eprintln!(
            "{}",
            paint(line, output().err.color, &styles).expect("standard roles")
        );
    }
}

pub fn warning(message: &str) {
    let err = &output().err;
    let mut report = err.report();
    let text = format!("{TOOL}: warning: {}", terminal_text(message, true));
    if err.tty {
        report.bullet(MarkerName::Warn, &text, false);
    } else {
        report.line(&text).expect("positive width");
    }
    stderr(report.lines());
}

/// A usage error, with the command's own usage line when it is known.
pub fn usage(command: Option<&str>, message: &str) -> std::process::ExitCode {
    let topic = command.and_then(cli_views::topic);
    let what = topic.map_or("invalid arguments", |topic| topic.name);
    diagnostic(what, message, None);
    let (usage, help) = topic.map_or_else(
        || (format!("{TOOL} [command] [options]"), "help".to_string()),
        |topic| (topic.usage(), format!("help {}", topic.name)),
    );
    let mut report = output().err.report();
    for text in [
        format!("Usage: {usage}"),
        format!("Run '{TOOL} {help}' for details."),
    ] {
        report.line(&text).expect("positive width");
    }
    stderr(report.lines());
    std::process::ExitCode::from(2)
}

/// The caller has validated the heartbeat. Preserve its fields and numbers.
pub fn json(raw: &str) {
    println!("{}", raw.trim_end());
}
