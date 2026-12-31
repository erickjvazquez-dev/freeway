//! A service's variables on this computer: a command run with them, and a
//! `.env` file read into them.

use anyhow::{bail, Context, Result};
use std::{collections::BTreeMap, process::Command};

/// The command as the system can start it: one argument is a line for the
/// shell, several are a program and what it is given.
fn command(args: &[String]) -> Command {
    if let [line] = args {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd");
            c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{line}\""));
            return c;
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.args(["-c", line]);
            return c;
        }
    }
    let mut c = Command::new(program(&args[0]));
    c.args(&args[1..]);
    c
}

/// Where a program is. Windows itself only looks for `.exe` files, and npm
/// and its like are `.cmd` files there.
fn program(name: &str) -> std::path::PathBuf {
    let bare = !name.contains(['/', '\\', '.']);
    if cfg!(windows) && bare {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            for ending in ["exe", "cmd", "bat"] {
                let file = dir.join(format!("{name}.{ending}"));
                if file.is_file() {
                    return file;
                }
            }
        }
    }
    name.into()
}

/// Run a command here with these variables added, and end as it ends.
pub fn run(args: &[String], variables: BTreeMap<String, String>) -> Result<()> {
    let mut c = command(args);
    c.envs(variables);
    let failed = || format!("could not run {}", args[0]);
    #[cfg(unix)]
    {
        // In this one's place: signals and the way it ends are then its own.
        use std::os::unix::process::CommandExt;
        Err(c.exec()).with_context(failed)
    }
    #[cfg(not(unix))]
    {
        outlast_interrupts();
        let status = c.status().with_context(failed)?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Ctrl+C reaches the command as well. It decides what to do with it, and
/// this program waits for that.
#[cfg(windows)]
fn outlast_interrupts() {
    unsafe extern "system" fn stay(_: u32) -> windows_sys::core::BOOL {
        1
    }
    // SAFETY: the handler touches nothing, and is there as long as the process.
    unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(stay), 1) };
}

/// Read a `.env` file: `KEY=value` lines, with `export` before them or not,
/// comments, and values in quotes, which can go over several lines.
pub fn read_env(text: &str) -> Result<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut line = 1;
    while !rest.is_empty() {
        let (now, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let entry = now.trim();
        if entry.is_empty() || entry.starts_with('#') {
            (rest, line) = (after, line + 1);
            continue;
        }
        let Some((key, _)) = now.split_once('=') else {
            bail!("line {line} is not KEY=value");
        };
        let value = &rest[key.len() + 1..];
        let key = key.trim();
        let key = key.strip_prefix("export ").unwrap_or(key).trim();
        crate::validate::env_key(key).map_err(|e| anyhow::anyhow!("line {line}: {e}"))?;
        let start = value.trim_start_matches([' ', '\t']);
        let quote = start
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\'' | '`'));
        let (value, after) = match quote {
            Some(quote) => {
                let Some((value, after)) = quoted(&start[1..], quote) else {
                    bail!("line {line}: the quote of {key} is not closed");
                };
                let (tail, after) = after.split_once('\n').unwrap_or((after, ""));
                let tail = tail.trim();
                if !tail.is_empty() && !tail.starts_with('#') {
                    bail!("line {line}: there is something after the quotes of {key}");
                }
                (value, after)
            }
            None => {
                let (value, after) = value.split_once('\n').unwrap_or((value, ""));
                // A # inside a word, as in a colour or a URL, is part of it.
                let end = value
                    .char_indices()
                    .find(|(at, c)| {
                        *c == '#'
                            && value[..*at]
                                .chars()
                                .next_back()
                                .is_none_or(char::is_whitespace)
                    })
                    .map_or(value.len(), |(at, _)| at);
                (value[..end].trim().to_string(), after)
            }
        };
        found.insert(key.to_string(), value);
        line += rest[..rest.len() - after.len()].matches('\n').count();
        rest = after;
    }
    Ok(found)
}

/// The text up to the closing quote, and what follows it. Only in double
/// quotes does a backslash mean anything.
fn quoted(text: &str, quote: char) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c == quote => return Some((value.replace("\r\n", "\n"), &text[at + 1..])),
            '\\' if quote == '"' => match chars.next()?.1 {
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                c @ ('"' | '\\' | '$') => value.push(c),
                c => value.extend(['\\', c]),
            },
            c => value.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_env_file_is_read_as_the_usual_libraries_read_it() {
        let text = "\u{feff}# first\r\nA=1\r\n\r\nexport B = two words  # why\r\n\
            URL=http://x/#top\nEMPTY=\nNONE= # nothing\n\
            D=\"a\\nb \\\"q\\\" \\d # in\" # out\nS='a\\nb'\nT=`it's \"so\"`\n\
            KEY=\"-----BEGIN\r\nabc\r\n-----END\"\nREF=${{db.URL}}\nEQ=a=b\nLAST=x";
        let found = read_env(text).unwrap();
        for (key, value) in [
            ("A", "1"),
            ("B", "two words"),
            ("URL", "http://x/#top"),
            ("EMPTY", ""),
            ("NONE", ""),
            ("D", "a\nb \"q\" \\d # in"),
            ("S", "a\\nb"),
            ("T", "it's \"so\""),
            ("KEY", "-----BEGIN\nabc\n-----END"),
            ("REF", "${{db.URL}}"),
            ("EQ", "a=b"),
            ("LAST", "x"),
        ] {
            assert_eq!(found[key], value, "{key}");
        }
        assert_eq!(found.len(), 12);
        assert!(read_env("").unwrap().is_empty());
    }

    #[test]
    fn a_mistake_in_an_env_file_is_named_by_its_line() {
        for (text, says) in [
            ("A=1\nnonsense\n", "line 2 is not"),
            ("A=\"1\n2\"\n\nB-C=1", "line 4: "),
            ("\nA=\"open\nB=1", "line 2: the quote of A"),
            ("A='x' y", "line 1: there is something after"),
        ] {
            let said = read_env(text).unwrap_err().to_string();
            assert!(said.starts_with(says), "{said}");
        }
    }
}
