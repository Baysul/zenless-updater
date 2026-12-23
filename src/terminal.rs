//! A progress bar that survives resizing the terminal.
//!
//! When a terminal gets narrower, it wraps a line that no longer fits onto more rows. By
//! default indicatif leaves the cursor at the end of its line, so it would then clear only
//! the last of those rows and leave the others behind. Here the cursor waits at the start
//! of the line, which stays the start however the line is wrapped.
use console::Term;
use indicatif::{ProgressDrawTarget, TermLike};
use std::{
    io::{self, IsTerminal},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Clear what follows on this row and every row below it. The space keeps the cursor away
/// from the top left corner, where tmux would save the cleared screen to its history, and
/// from the last character of a line that exactly fills the row.
const CLEAR_REST: &str = " \x1b[J";

#[derive(Debug)]
struct BarLine {
    terminal: Term,
    /// Collected until the bar is complete, so that it is drawn in one piece.
    text: Mutex<String>,
}

impl BarLine {
    fn text(&self) -> MutexGuard<'_, String> {
        self.text.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Draw `text` in place of the previous bar. Wrapping is off meanwhile, because the
/// terminal may have become narrower since `text` was made to fit.
fn frame(text: &str) -> String {
    format!("\x1b[?7l\r{text}{CLEAR_REST}\r\x1b[?7h")
}

/// A single bar never takes more than one row, so there are no other rows to move to.
impl TermLike for BarLine {
    fn width(&self) -> u16 {
        // One column stays free for `CLEAR_REST`.
        self.terminal.size().1.saturating_sub(1)
    }

    fn height(&self) -> u16 {
        self.terminal.size().0
    }

    fn move_cursor_up(&self, _: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_down(&self, _: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_right(&self, _: usize) -> io::Result<()> {
        Ok(())
    }

    fn move_cursor_left(&self, _: usize) -> io::Result<()> {
        Ok(())
    }

    fn write_line(&self, text: &str) -> io::Result<()> {
        self.write_str(text)
    }

    fn write_str(&self, text: &str) -> io::Result<()> {
        self.text().push_str(text);
        Ok(())
    }

    fn clear_line(&self) -> io::Result<()> {
        self.text().clear();
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let text = std::mem::take(&mut *self.text());
        self.terminal.write_str(&frame(&text))?;
        self.terminal.flush()
    }
}

/// Where progress bars go: the terminal, or nowhere if the output is not one.
pub fn bar_target() -> ProgressDrawTarget {
    let terminal = Term::stderr();
    if !terminal.is_term() {
        return ProgressDrawTarget::hidden();
    }
    let line = BarLine {
        terminal,
        text: Mutex::default(),
    };
    ProgressDrawTarget::term_like_with_hz(Box::new(line), 20)
}

/// Print a message on its own line, even while a bar is showing.
pub fn message(text: std::fmt::Arguments<'_>) {
    if io::stderr().is_terminal() {
        eprintln!("\r{text}{CLEAR_REST}");
    } else {
        eprintln!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_replaces_the_last_one_and_leaves_the_cursor_at_its_start() {
        let drawn = frame("[==  ] 50%");
        assert_eq!(drawn, "\x1b[?7l\r[==  ] 50% \x1b[J\r\x1b[?7h");
    }
}
