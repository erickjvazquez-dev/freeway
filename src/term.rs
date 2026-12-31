//! This program's own terminal, for a shell elsewhere: while `Raw` lives,
//! each key is read as it is pressed, and nothing is done with it here.

use crate::server::engine::Size;

/// Puts the terminal back as it was when dropped.
pub struct Raw(imp::Before);

impl Raw {
    /// `None` when input or output is not a terminal.
    pub fn enter() -> Option<Self> {
        use std::io::IsTerminal;
        let both = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        both.then(imp::enter).flatten().map(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        imp::leave(&self.0);
    }
}

/// How large the terminal is; `None` if it cannot say.
pub fn size() -> Option<Size> {
    imp::size().filter(|(rows, cols)| *rows > 0 && *cols > 0)
}

#[cfg(unix)]
mod imp {
    pub type Before = libc::termios;

    pub fn enter() -> Option<Before> {
        // SAFETY: both calls get a valid pointer to a termios of this frame.
        unsafe {
            let mut before: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut before) != 0 {
                return None;
            }
            let mut raw = before;
            libc::cfmakeraw(&mut raw);
            (libc::tcsetattr(0, libc::TCSANOW, &raw) == 0).then_some(before)
        }
    }

    pub fn leave(before: &Before) {
        // SAFETY: `before` was filled by tcgetattr.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, before) };
    }

    pub fn size() -> Option<(u16, u16)> {
        // SAFETY: TIOCGWINSZ fills the winsize it is given.
        unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            (libc::ioctl(1, libc::TIOCGWINSZ, &mut size) == 0).then_some((size.ws_row, size.ws_col))
        }
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Console::*;

    /// The modes of the console's input and output.
    pub type Before = (u32, u32);

    pub fn enter() -> Option<Before> {
        // SAFETY: the handles are this process's own, and the modes are
        // written to locals.
        unsafe {
            let (input, output) = (
                GetStdHandle(STD_INPUT_HANDLE),
                GetStdHandle(STD_OUTPUT_HANDLE),
            );
            let mut before = (0, 0);
            if GetConsoleMode(input, &mut before.0) == 0
                || GetConsoleMode(output, &mut before.1) == 0
            {
                return None;
            }
            let raw = before.0 & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT)
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            let shown = before.1 | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if SetConsoleMode(input, raw) == 0 || SetConsoleMode(output, shown) == 0 {
                leave(&before);
                return None;
            }
            Some(before)
        }
    }

    pub fn leave(before: &Before) {
        // SAFETY: as above.
        unsafe {
            SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), before.0);
            SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), before.1);
        }
    }

    pub fn size() -> Option<(u16, u16)> {
        // SAFETY: the call fills the struct it is given.
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0 {
                return None;
            }
            let window = info.srWindow;
            let long = |from: i16, to: i16| u16::try_from(i32::from(to) - i32::from(from) + 1).ok();
            Some((
                long(window.Top, window.Bottom)?,
                long(window.Left, window.Right)?,
            ))
        }
    }
}
