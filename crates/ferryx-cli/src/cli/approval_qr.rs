//! The approve link of `ferryx-cli up` as a QR code, for the Ferryx phone app to scan.

use std::fmt::Write as _;
use std::io::IsTerminal as _;

use qrcode::{Color, EcLevel, QrCode};

/// Light modules around the code, which a scanner needs to find it.
const QUIET: usize = 4;
/// Black on white from the fixed part of the palette, whatever the terminal's theme is.
const PAPER: &str = "\x1b[38;5;16;48;5;231m";
/// The lines of the link and the code above, which must not scroll away.
const LINES_ABOVE: usize = 4;

struct Terminal {
    rows: usize,
    columns: usize,
}

/// The terminal a person looks at: none when any output is redirected or colors do not work.
fn terminal() -> Option<Terminal> {
    let error_output = console::Term::stderr();
    if !std::io::stdout().is_terminal() || !error_output.features().colors_supported() {
        return None;
    }
    let (rows, columns) = error_output.size_checked()?;
    Some(Terminal {
        rows: rows.into(),
        columns: columns.into(),
    })
}

/// Two modules per character, or nothing where the whole code has no room.
fn draw(link: &str, terminal: &Terminal) -> Option<String> {
    let code = QrCode::with_error_correction_level(link, EcLevel::L).ok()?;
    let side = code.width() + 2 * QUIET;
    if terminal.columns < side || terminal.rows < side.div_ceil(2) + LINES_ABOVE {
        return None;
    }
    let modules = QUIET..QUIET + code.width();
    let dark = |x: usize, y: usize| {
        modules.contains(&x) && modules.contains(&y) && code[(x - QUIET, y - QUIET)] == Color::Dark
    };
    let mut drawn = String::new();
    for y in (0..side).step_by(2) {
        drawn.push_str(PAPER);
        drawn.extend((0..side).map(|x| match (dark(x, y), dark(x, y + 1)) {
            (true, true) => '█',
            (true, false) => '▀',
            (false, true) => '▄',
            (false, false) => ' ',
        }));
        writeln!(drawn, "\x1b[0m").ok()?;
    }
    Some(drawn)
}

/// The code to print below the link, when a person at a terminal can scan it.
pub(super) fn for_person(link: &str) -> Option<String> {
    draw(link, &terminal()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://relay.ferryx.dev/approve?code=ABCD-EFGH";
    const WIDE: Terminal = Terminal {
        rows: 50,
        columns: 120,
    };

    /// What a camera sees: 4 pixels per module on a screen of the given brightness.
    fn scan(drawn: &str, screen: u8) -> String {
        let lines: Vec<Vec<char>> = drawn
            .lines()
            .map(|line| {
                line.strip_prefix(PAPER)
                    .and_then(|line| line.strip_suffix("\x1b[0m"))
                    .expect("every line has its own colors")
                    .chars()
                    .collect()
            })
            .collect();
        let (columns, modules) = (lines[0].len() + 20, lines.len() * 2 + 20);
        let mut picture =
            rqrr::PreparedImage::prepare_from_greyscale(columns * 4, modules * 4, |x, y| {
                let (x, y) = ((x / 4).wrapping_sub(10), (y / 4).wrapping_sub(10));
                match lines.get(y / 2).and_then(|line| line.get(x)) {
                    None => screen,
                    Some('█') => 0,
                    Some('▀') if y % 2 == 0 => 0,
                    Some('▄') if y % 2 == 1 => 0,
                    Some(_) => 255,
                }
            });
        let codes = picture.detect_grids();
        assert_eq!(codes.len(), 1);
        codes[0].decode().expect("readable").1
    }

    #[test]
    fn the_drawn_code_reads_as_the_link_on_dark_and_light_terminals() {
        let drawn = draw(LINK, &WIDE).expect("there is room");
        assert_eq!(scan(&drawn, 20), LINK);
        assert_eq!(scan(&drawn, 250), LINK);
    }

    #[test]
    fn a_code_without_room_is_left_out() {
        let side = draw(LINK, &WIDE).expect("there is room").lines().count() * 2 - 1;
        let fits = |rows, columns| draw(LINK, &Terminal { rows, columns }).is_some();
        let rows = side.div_ceil(2) + LINES_ABOVE;
        assert!(fits(rows, side));
        assert!(!fits(rows, side - 1));
        assert!(!fits(rows - 1, side));
    }

    /// Set for the copy of this test binary that stands in for `ferryx-cli up`.
    #[cfg(unix)]
    const EXPECTED: &str = "FERRYX_TEST_APPROVAL_QR_SHOWN";

    #[cfg(unix)]
    #[test]
    fn stand_in_for_up() {
        if let Ok(expected) = std::env::var(EXPECTED) {
            assert_eq!(for_person(LINK).is_some().to_string(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_person_at_a_terminal_gets_the_code() {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::process::{Command, Stdio};

        let shown = |stdout_piped: bool, stderr_piped: bool, term: &str| {
            let size = libc::winsize {
                ws_row: 50,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let (mut screen, mut shell) = (-1, -1);
            // SAFETY: both descriptors are valid out-pointers, the name and the modes are
            // optional, and the size outlives the call.
            let opened = unsafe {
                libc::openpty(
                    &raw mut screen,
                    &raw mut shell,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    (&raw const size).cast_mut(),
                )
            };
            assert_eq!(opened, 0);
            // SAFETY: openpty just returned both, and nothing else owns them.
            let (_screen, shell) =
                unsafe { (OwnedFd::from_raw_fd(screen), OwnedFd::from_raw_fd(shell)) };
            let output = |piped: bool| {
                if piped {
                    Stdio::piped()
                } else {
                    Stdio::from(shell.try_clone().expect("a second handle"))
                }
            };
            let run = |expected: &str| {
                Command::new(std::env::current_exe().expect("this binary"))
                    .args(["--exact", "cli::approval_qr::tests::stand_in_for_up"])
                    .env(EXPECTED, expected)
                    .env("TERM", term)
                    .env_remove("NO_COLOR")
                    .stdout(output(stdout_piped))
                    .stderr(output(stderr_piped))
                    .output()
                    .expect("the stand-in runs")
                    .status
                    .success()
            };
            // Exactly one of the two holds, so a stand-in that cannot run fails here.
            let (yes, no) = (run("true"), run("false"));
            assert_ne!(yes, no);
            yes
        };
        assert!(shown(false, false, "xterm-256color"));
        assert!(!shown(true, false, "xterm-256color"));
        assert!(!shown(false, true, "xterm-256color"));
        assert!(!shown(false, false, "dumb"));
    }
}
