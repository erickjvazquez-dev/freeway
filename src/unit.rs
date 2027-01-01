//! Writing what makes a system run the server from its start on, for
//! `server --print-unit`: a systemd unit, a launchd agent or a Windows task.

/// One word of a systemd command line.
pub fn quote(arg: &str) -> Result<String, String> {
    // A newline would let a value add its own lines to the unit.
    if arg.chars().any(char::is_control) {
        return Err(format!(
            "a setting contains a control character, which a unit file cannot hold: {arg:?}"
        ));
    }
    let mut word = String::from("\"");
    for c in arg.chars() {
        match c {
            '\\' => word.push_str("\\\\"),
            '"' => word.push_str("\\\""),
            '%' => word.push_str("%%"),
            '$' => word.push_str("$$"),
            other => word.push(other),
        }
    }
    word.push('"');
    Ok(word)
}

/// A systemd unit that runs `exe server <flags>`.
pub fn systemd(exe: &str, user: Option<&str>, flags: &[String]) -> Result<String, String> {
    if !exe.starts_with('/') {
        return Err(format!(
            "the path of the freeway program is not absolute: {exe}"
        ));
    }
    // What systemd does with a `$` in the program's own path differs between
    // its versions, so such a path is not written at all.
    if exe.contains('$') {
        return Err(format!(
            "the path of the freeway program holds a `$`, which a unit file cannot hold safely: {exe}"
        ));
    }
    if let Some(name) = user {
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        if name.is_empty() || !name.chars().all(plain) {
            return Err(format!("not a user name a unit file can hold: {name:?}"));
        }
    }
    let mut command = vec![quote(exe)?, "server".to_string()];
    for flag in flags {
        command.push(quote(flag)?);
    }
    let command = command.join(" ");
    let user_line = match user {
        Some(name) if name != "root" => format!("User={name}\n"),
        _ => String::new(),
    };
    Ok(format!(
        "[Unit]\n\
         Description=freeway deploy server\n\
         After=network-online.target docker.service\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={command}\n\
         {user_line}\
         Restart=always\n\
         RestartSec=2\n\
         AmbientCapabilities=CAP_NET_BIND_SERVICE\n\
         Delegate=cpu memory\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ))
}

/// Text between two XML tags. Anything beyond ASCII is written as a number, so
/// it survives a console with another character set.
fn xml(text: &str) -> Result<String, String> {
    if text.chars().any(char::is_control) {
        return Err(format!(
            "a setting contains a control character, which this file cannot hold: {text:?}"
        ));
    }
    let mut safe = String::new();
    for c in text.chars() {
        match c {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            c if c.is_ascii() => safe.push(c),
            c => safe.push_str(&format!("&#{};", c as u32)),
        }
    }
    Ok(safe)
}

/// A launchd agent that runs `exe server <flags>` while its user is logged in.
/// launchd gives a program a short PATH without the container command, so the
/// present one goes in.
pub fn launchd(exe: &str, path: &str, flags: &[String]) -> Result<String, String> {
    let mut words = String::new();
    for word in [exe, "server"]
        .into_iter()
        .chain(flags.iter().map(String::as_str))
    {
        words.push_str(&format!("    <string>{}</string>\n", xml(word)?));
    }
    let path = xml(path)?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>freeway</string>
  <key>ProgramArguments</key>
  <array>
{words}  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    ))
}

/// One word of a Windows command line, as programs there take it apart.
fn windows_word(arg: &str) -> String {
    let mut word = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        // Backslashes count double only in front of a quote.
        if c == '"' {
            word.push_str(&"\\".repeat(slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        word.push(c);
    }
    word.push_str(&"\\".repeat(slashes));
    word.push('"');
    word
}

/// A Windows task that runs `exe server <flags>` as the user, without a
/// window and without a stored password. It starts with the machine and when
/// the user logs in: with fast startup, Windows may skip the first of these.
/// The third trigger comes every minute and does nothing while the server runs:
/// `RestartOnFailure` does not start a program again that ran and then died.
pub fn windows_task(exe: &str, user: &str, flags: &[String]) -> Result<String, String> {
    if user.is_empty() {
        return Err("cannot tell which user this is".into());
    }
    let words: Vec<String> = flags.iter().map(|f| windows_word(f)).collect();
    let (exe, user) = (xml(exe)?, xml(user)?);
    let words = xml(&words.join(" "))?;
    Ok(format!(
        r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>freeway deploy server</Description>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger />
    <LogonTrigger>
      <UserId>{user}</UserId>
    </LogonTrigger>
    <TimeTrigger>
      <Repetition>
        <Interval>PT1M</Interval>
      </Repetition>
      <StartBoundary>2020-01-01T00:00:00</StartBoundary>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>S4U</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>server {words}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launchd_agent_holds_each_word_and_the_path() {
        let agent = launchd(
            "/Users/me/.local/bin/freeway",
            "/usr/local/bin:/usr/bin",
            &flags(&["--data-dir=/Users/me/a & <b>", "--acme=off"]),
        )
        .unwrap();
        let words = "    <string>/Users/me/.local/bin/freeway</string>\n    <string>server</string>\n    \
                     <string>--data-dir=/Users/me/a &amp; &lt;b&gt;</string>\n    <string>--acme=off</string>\n  </array>";
        assert!(agent.contains(words), "{agent}");
        assert!(agent.contains("<string>/usr/local/bin:/usr/bin</string>"));
        for bad in ["a\nb", "a\0b"] {
            assert!(launchd("/f", "/bin", &flags(&[bad])).is_err());
            assert!(launchd("/f", bad, &[]).is_err());
        }
    }

    #[test]
    fn a_windows_task_runs_the_server_as_the_user() {
        let task = windows_task(
            r"C:\Program Files\freeway.exe",
            r"PC\José",
            &flags(&[r"--data-dir=C:\a b\", "--keep-http"]),
        )
        .unwrap();
        assert!(task.contains(r"<Command>C:\Program Files\freeway.exe</Command>"));
        assert!(
            task.contains(r#"<Arguments>server "--data-dir=C:\a b\\" "--keep-http"</Arguments>"#),
            "{task}"
        );
        assert_eq!(task.matches(r"<UserId>PC\Jos&#233;</UserId>").count(), 2);
        assert!(task.is_ascii());
        assert!(windows_task("f", "", &[]).is_err());
        assert!(windows_task("f", "me", &flags(&["a\nb"])).is_err());
        let sly = windows_task("f", "me", &flags(&["</Arguments><Command>x"])).unwrap();
        assert_eq!(sly.matches("<Command>").count(), 1);
    }

    #[test]
    fn a_windows_word_is_read_back_as_it_was() {
        for (arg, word) in [
            ("a b", r#""a b""#),
            (r"C:\x\", r#""C:\x\\""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r#"a\"b"#, r#""a\\\"b""#),
        ] {
            assert_eq!(windows_word(arg), word, "{arg}");
        }
    }

    const EXE: &str = "/usr/local/bin/freeway";

    fn flags(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_unit_runs_the_server_with_its_settings_as_the_user() {
        let unit = systemd(
            EXE,
            Some("me"),
            &flags(&["--data-dir=/home/me/.freeway/server", "--keep-http"]),
        )
        .unwrap();
        assert_eq!(
            unit,
            r#"[Unit]
Description=freeway deploy server
After=network-online.target docker.service
Wants=network-online.target

[Service]
ExecStart="/usr/local/bin/freeway" server "--data-dir=/home/me/.freeway/server" "--keep-http"
User=me
Restart=always
RestartSec=2
AmbientCapabilities=CAP_NET_BIND_SERVICE
Delegate=cpu memory

[Install]
WantedBy=multi-user.target
"#
        );
    }

    #[test]
    fn root_and_no_user_get_no_user_line() {
        for user in [None, Some("root")] {
            let unit = systemd(EXE, user, &[]).unwrap();
            assert!(!unit.contains("User="), "{unit}");
            assert!(unit.contains("\" server\nRestart=always\n"), "{unit}");
        }
    }

    #[test]
    fn words_are_quoted_so_systemd_reads_them_as_written() {
        for (arg, word) in [
            ("a b", r#""a b""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r"a\b", r#""a\\b""#),
            ("100%", r#""100%%""#),
            ("$HOME", r#""$$HOME""#),
            ("café", r#""café""#),
        ] {
            assert_eq!(quote(arg).unwrap(), word, "{arg:?}");
        }
    }

    #[test]
    fn control_characters_are_refused() {
        for bad in ["a\nb", "a\tb", "a\rb", "a\0b"] {
            let err = quote(bad).unwrap_err();
            assert!(err.contains("control character"), "{err}");
            assert!(systemd(EXE, None, &flags(&[bad])).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_value_cannot_add_a_line_of_its_own() {
        assert!(systemd(EXE, None, &flags(&["x\nUser=root"])).is_err());
        assert!(systemd("/bin/f\nUser=root", None, &[]).is_err());
    }

    #[test]
    fn a_relative_program_path_is_refused() {
        for bad in ["freeway", "./freeway", ""] {
            let err = systemd(bad, None, &[]).unwrap_err();
            assert!(err.contains("not absolute"), "{err}");
        }
        let err = systemd("/opt/$x/freeway", None, &[]).unwrap_err();
        assert!(err.contains("holds a `$`"), "{err}");
    }

    #[test]
    fn a_user_name_a_unit_cannot_hold_is_refused() {
        for bad in ["a b", "a\nb", ""] {
            let err = systemd(EXE, Some(bad), &[]).unwrap_err();
            assert!(err.contains("not a user name"), "{err}");
        }
    }
}
