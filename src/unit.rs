//! Writing a systemd unit that runs the server, for `server --print-unit`.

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
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
