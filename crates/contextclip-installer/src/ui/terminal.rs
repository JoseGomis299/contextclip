use std::io::{self, StderrLock, Write};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};

use super::{Line, Session, Tone, View};

pub(super) struct Terminal<'a> {
    out: StderrLock<'a>,
    raw: bool,
    alternate: bool,
    hidden: bool,
}

impl<'a> Terminal<'a> {
    pub(super) fn enter(out: StderrLock<'a>) -> io::Result<Self> {
        let mut screen = Self { out, raw: false, alternate: false, hidden: false };
        if !terminal::is_raw_mode_enabled()? {
            terminal::enable_raw_mode()?;
            screen.raw = true;
        }
        // An escape sequence can succeed before its final flush fails. Arm its
        // inverse before attempting the write so early returns also restore it.
        screen.alternate = true;
        execute!(screen.out, EnterAlternateScreen)?;
        screen.hidden = true;
        execute!(screen.out, Hide)?;
        Ok(screen)
    }

    pub(super) fn draw(&mut self, session: &Session<'_>) -> io::Result<View> {
        let (width, height) = terminal::size()?;
        let frame = session.frame(width, height);
        queue!(self.out, Clear(ClearType::All))?;
        let margin = if frame.view.active { 2 } else { 0 };
        for (row, line) in frame.lines.iter().enumerate() {
            self.write_line(margin, row as u16, line)?;
        }
        if let Some(footer) = &frame.footer {
            self.write_line(margin, height - 1, footer)?;
        }
        self.out.flush()?;
        Ok(frame.view)
    }

    fn write_line(&mut self, col: u16, row: u16, line: &Line) -> io::Result<()> {
        queue!(self.out, MoveTo(col, row))?;
        match line.tone {
            Tone::Normal => {}
            Tone::Accent => queue!(self.out, SetForegroundColor(Color::Cyan))?,
            Tone::Title => queue!(self.out, SetAttribute(Attribute::Bold))?,
            Tone::Focus => queue!(self.out, SetForegroundColor(Color::Cyan), SetAttribute(Attribute::Bold))?,
            Tone::Warning => queue!(self.out, SetForegroundColor(Color::Yellow))?,
            Tone::Footer => queue!(self.out, SetAttribute(Attribute::Reverse))?,
        }
        queue!(self.out, Print(&line.text), SetAttribute(Attribute::Reset), ResetColor)
    }

    pub(super) fn restore(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        // Attempt each inverse even if an earlier write fails; raw mode must
        // never be stranded by an error while restoring the screen.
        if self.hidden {
            match execute!(self.out, Show) {
                Ok(()) => self.hidden = false,
                Err(error) => result = Err(error),
            }
        }
        if self.alternate {
            let style = execute!(self.out, SetAttribute(Attribute::Reset), ResetColor);
            let leave = execute!(self.out, LeaveAlternateScreen);
            if leave.is_ok() {
                self.alternate = false;
            }
            result = result.and(style).and(leave);
        }
        if self.raw {
            let raw = terminal::disable_raw_mode();
            if raw.is_ok() {
                self.raw = false;
            }
            result = result.and(raw);
        }
        result
    }
}

impl Drop for Terminal<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}
