//! Terminal coloring and logger setup, replacing the `colog` (LGPL-3.0)
//! and `colored` (MPL-2.0) crates with hand-rolled ANSI escapes.
//!
//! Color enablement follows `colored` 3.x: `CLICOLOR_FORCE` wins, then
//! `NO_COLOR`, then `CLICOLOR` and stdout being a terminal. When colors
//! are off, every function returns its input unchanged.

use log::{Level, LevelFilter};
use std::env;
use std::io::IsTerminal;
use std::io::Write;
use std::sync::LazyLock;

/// Whether output should be colorized; decided once, the way `colored` did.
static SHOULD_COLORIZE: LazyLock<bool> = LazyLock::new(|| {
    if env::var("CLICOLOR_FORCE").is_ok_and(|value| value != "0") {
        return true;
    }
    if env::var("NO_COLOR").is_ok() {
        return false;
    }
    env::var("CLICOLOR").map_or(true, |value| value != "0") && std::io::stdout().is_terminal()
});

/// Wraps `text` in an SGR sequence, or returns it unchanged.
fn paint(sgr: &str, text: &str) -> String {
    if *SHOULD_COLORIZE {
        format!("\x1b[{sgr}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

/// Colors `text` yellow.
pub fn yellow(text: &str) -> String {
    paint("33", text)
}

/// Colors `text` green.
pub fn green(text: &str) -> String {
    paint("32", text)
}

/// Makes `text` bold.
pub fn bold(text: &str) -> String {
    paint("1", text)
}

/// Colors `text` red and bold (the `E` log token).
pub fn red_bold(text: &str) -> String {
    paint("1;31", text)
}

/// Colors `text` yellow and bold (the `W` log token).
pub fn yellow_bold(text: &str) -> String {
    paint("1;33", text)
}

/// Colors `text` green and bold (the `*` and `D` log tokens).
pub fn green_bold(text: &str) -> String {
    paint("1;32", text)
}

/// Colors `text` blue and bold (the log brackets).
pub fn blue_bold(text: &str) -> String {
    paint("1;34", text)
}

/// Colors `text` magenta and bold (the `T` log token).
pub fn magenta_bold(text: &str) -> String {
    paint("1;35", text)
}

/// Colors `text` white and bold (the multi-line log separator).
pub fn white_bold(text: &str) -> String {
    paint("1;37", text)
}

/// RGB values of the 16 standard colors, with the SGR code of each.
const ANSI16: [((u8, u8, u8), &str); 16] = [
    ((0, 0, 0), "30"),
    ((205, 0, 0), "31"),
    ((0, 205, 0), "32"),
    ((205, 205, 0), "33"),
    ((0, 0, 238), "34"),
    ((205, 0, 205), "35"),
    ((0, 205, 205), "36"),
    ((229, 229, 229), "37"),
    ((127, 127, 127), "90"),
    ((255, 0, 0), "91"),
    ((0, 255, 0), "92"),
    ((255, 255, 0), "93"),
    ((92, 92, 255), "94"),
    ((255, 0, 255), "95"),
    ((0, 255, 255), "96"),
    ((255, 255, 255), "97"),
];

/// The SGR code of the standard color closest to `(r, g, b)`, as `colored` computed it.
fn closest_ansi16(r: u8, g: u8, b: u8) -> &'static str {
    let squared = |channel: u8, reference: u8| u32::from(channel.abs_diff(reference)).pow(2);
    ANSI16
        .iter()
        .min_by_key(|&&((red, green, blue), _)| {
            squared(r, red) + squared(g, green) + squared(b, blue)
        })
        .map_or("37", |&(_, code)| code)
}

/// Colors `text` with a 24-bit RGB foreground color; without
/// `COLORTERM=truecolor`/`24bit`, the nearest of the 16 standard colors.
pub fn truecolor(text: &str, r: u8, g: u8, b: u8) -> String {
    let truecolor_terminal =
        env::var("COLORTERM").is_ok_and(|term| term == "truecolor" || term == "24bit");

    let sgr = if truecolor_terminal {
        format!("38;2;{r};{g};{b}")
    } else {
        closest_ansi16(r, g, b).to_owned()
    };

    paint(&sgr, text)
}

/// Initialize logging with the `colog` output format: `[<token>] <message>`,
/// token colored and bold per level, bold blue brackets, multi-line messages
/// continuing with a bold white `" | "` prefix. Default level `info`,
/// `RUST_LOG` overrides, output to stderr.
pub(crate) fn init_logger() {
    let mut builder = env_logger::Builder::new();

    builder.format(|buf, record| {
        let token = match record.level() {
            Level::Error => red_bold("E"),
            Level::Warn => yellow_bold("W"),
            Level::Info => green_bold("*"),
            Level::Debug => green_bold("D"),
            Level::Trace => magenta_bold("T"),
        };

        let prefix = format!("{}{token}{}", blue_bold("["), blue_bold("]"));
        let separator = format!("\n{} ", white_bold(" | "));

        writeln!(
            buf,
            "{prefix} {}",
            record.args().to_string().replace('\n', &separator)
        )
    });

    builder.filter(None, LevelFilter::Info);
    if let Ok(rust_log) = env::var("RUST_LOG") {
        builder.parse_filters(&rust_log);
    }

    builder.init();
}
