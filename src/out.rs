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
    ($($arg:tt)*) => { $crate::out::tell(std::io::stdout(), format_args!($($arg)*)) };
}

/// As `note!`, for what went wrong.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::out::tell(std::io::stderr(), format_args!($($arg)*)) };
}

/// A file that gets what `note!` and `warn!` say as well.
static LOG: std::sync::OnceLock<LogFile> = std::sync::OnceLock::new();

/// From now on, also write what the server says to this file.
pub fn also_to(path: std::path::PathBuf) -> Result<()> {
    let log = LogFile::open(path, 5 * 1024 * 1024)?;
    let _ = LOG.set(log);
    Ok(())
}

pub fn tell(mut to: impl Write, text: Arguments) {
    let _ = writeln!(to, "{text}");
    if let Some(log) = LOG.get() {
        log.add(&format!("{} {text}\n", crate::out::now()));
    }
}

fn now() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    crate::schedule::utc(now.map_or(0, |d| d.as_secs() as i64))
}

/// Full, it becomes `<name>.old` in place of the one before.
struct LogFile {
    path: std::path::PathBuf,
    limit: u64,
    file: std::sync::Mutex<std::fs::File>,
}

impl LogFile {
    fn open(path: std::path::PathBuf, limit: u64) -> Result<LogFile> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let file = std::sync::Mutex::new(Self::append(&path)?);
        Ok(LogFile { path, limit, file })
    }

    fn append(path: &std::path::Path) -> Result<std::fs::File> {
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
    }

    fn add(&self, line: &str) {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if file.metadata().is_ok_and(|m| m.len() >= self.limit) {
            let mut old = self.path.clone().into_os_string();
            old.push(".old");
            if std::fs::rename(&self.path, old).is_ok() {
                if let Ok(new) = Self::append(&self.path) {
                    *file = new;
                }
            }
        }
        let _ = file.write_all(line.as_bytes());
    }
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
    fn a_full_log_file_makes_room_and_keeps_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("server.log");
        let log = LogFile::open(path.clone(), 10).unwrap();
        for line in ["one\n", "two, long\n", "three\n"] {
            log.add(line);
        }
        let read =
            |name: &str| std::fs::read_to_string(dir.path().join("logs").join(name)).unwrap();
        assert_eq!(read("server.log"), "three\n");
        assert_eq!(read("server.log.old"), "one\ntwo, long\n");
        // Opened again, it goes on where it was.
        LogFile::open(path, 10).unwrap().add("four\n");
        assert_eq!(read("server.log"), "three\nfour\n");
        assert!(LogFile::open(dir.path().to_path_buf(), 10).is_err());
    }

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
