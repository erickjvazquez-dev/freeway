//! Printing that copes with a reader that has gone. The standard `println!`
//! panics then, which is no way for `freeway logs | head -1` to end, and
//! would take a server down with whatever was collecting its output.

use std::{
    fmt::Arguments,
    io::{ErrorKind, Result, Write},
};

/// The exit code of a command whose reader left: what a shell reports for a
/// program ended by a closed pipe (128 + SIGPIPE).
const READER_LEFT: i32 = 141;

/// Print a line of a command's output.
#[macro_export]
macro_rules! say {
    () => { $crate::out::print(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::out::print(format_args!("{}\n", format_args!($($arg)*))) };
}

/// Print a line about what the server is doing. Not being able to is no
/// reason to stop.
#[macro_export]
macro_rules! note {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// As `note!`, for what went wrong.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// Print a command's output. Ends the program if nobody can read it.
pub fn print(text: Arguments) {
    let mut out = std::io::stdout().lock();
    let done = out.write_fmt(text).and_then(|_| out.flush());
    if let Some(code) = give_up(&done) {
        if let Err(e) = done {
            if code != READER_LEFT {
                crate::warn!("error: the output could not be written: {e}");
            }
        }
        std::process::exit(code);
    }
}

/// The exit code to end with after printing, or `None` to go on.
fn give_up(done: &Result<()>) -> Option<i32> {
    match done {
        Ok(()) => None,
        // The reader has what it wanted. Nothing to report.
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Some(READER_LEFT),
        // Output that is lost (a full disk) is an error.
        Err(_) => Some(1),
    }
}

/// Standard output for code that writes to any writer, ending the program in
/// the same way.
pub struct Output;

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        let done = std::io::stdout().write(bytes);
        if matches!(&done, Err(e) if e.kind() == ErrorKind::BrokenPipe) {
            std::process::exit(READER_LEFT);
        }
        done
    }

    fn flush(&mut self) -> Result<()> {
        let done = std::io::stdout().flush();
        if matches!(&done, Err(e) if e.kind() == ErrorKind::BrokenPipe) {
            std::process::exit(READER_LEFT);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_reader_that_left_is_passed_over() {
        let failed = |kind: ErrorKind| Err(kind.into());
        assert_eq!(give_up(&Ok(())), None);
        assert_eq!(give_up(&failed(ErrorKind::BrokenPipe)), Some(141));
        assert_eq!(give_up(&failed(ErrorKind::StorageFull)), Some(1));
        // What Windows says when the other end of a pipe is closed.
        #[cfg(windows)]
        for code in [109, 232] {
            assert_eq!(
                give_up(&Err(std::io::Error::from_raw_os_error(code))),
                Some(141)
            );
        }
    }
}
