//! Input validation. Names, image references and URLs end up in hostnames,
//! file paths and command arguments, so each has a strict allowed shape.

type V = Result<(), String>;

/// Project, service and environment names: lowercase letters, digits and
/// hyphens, 1 to 40 characters, no hyphen at either end. Safe as a DNS label.
pub fn name(s: &str) -> V {
    let ok = !s.is_empty()
        && s.len() <= 40
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid name {s:?}: use 1-40 lowercase letters, digits or hyphens, with no hyphen at either end"
        ))
    }
}

pub fn env_key(s: &str) -> V {
    let mut bytes = s.bytes();
    let first_ok = matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_');
    if first_ok && s.len() <= 128 && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Ok(())
    } else {
        Err(format!(
            "invalid variable name {s:?}: use letters, digits and underscores, not starting with a digit"
        ))
    }
}

pub fn env_value(s: &str) -> V {
    if s.len() > 64 * 1024 {
        return Err("variable value is larger than 64 KiB".into());
    }
    if s.contains('\0') {
        return Err("variable value contains a NUL byte".into());
    }
    Ok(())
}

pub fn image_ref(s: &str) -> V {
    let ok = !s.is_empty()
        && s.len() <= 255
        && !s.starts_with('-')
        // Never valid in an image name, and it must not read as a path.
        && !s.contains("..")
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(format!("invalid image reference {s:?}"))
    }
}

/// Only network transports that cannot run a local program or read local files.
pub fn repo_url(s: &str) -> V {
    let scheme_ok = s.starts_with("https://") || s.starts_with("ssh://") || s.starts_with("git@");
    let ok = scheme_ok
        && s.len() <= 500
        && !s
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        && !s.contains("::");
    if !ok {
        return Err(format!(
            "invalid repository URL {s:?}: use an https://, ssh:// or git@ URL"
        ));
    }
    // The URL is stored and shown in logs as written, so it must not carry a
    // password or access token.
    let authority = s
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""));
    let has_secret = match authority {
        Some(a) if s.starts_with("https://") => a.contains('@'),
        Some(a) => a
            .split_once('@')
            .is_some_and(|(user, _)| user.contains(':')),
        None => false,
    };
    if has_secret {
        return Err("the repository URL must not contain a password or token".into());
    }
    Ok(())
}

pub fn branch(s: &str) -> V {
    let ok = !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid branch name {s:?}"))
    }
}

pub fn domain(s: &str) -> V {
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !s.is_empty() && s.len() <= 253 && s.split('.').all(label_ok) {
        Ok(())
    } else {
        Err(format!(
            "invalid domain {s:?}: use a lowercase hostname such as app.example.com"
        ))
    }
}

/// An absolute path inside a container, used as a volume mount point.
pub fn mount_path(s: &str) -> V {
    let ok = s.starts_with('/')
        && s.len() > 1
        && s.len() <= 200
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid volume path {s:?}: use an absolute path such as /data"
        ))
    }
}

/// When an app that ended is started again.
pub fn restart(s: &str) -> V {
    if matches!(s, "always" | "on-failure" | "never") {
        Ok(())
    } else {
        Err(format!(
            "invalid restart {s:?}: it is always, on-failure or never"
        ))
    }
}

/// A file or folder inside an app's source, from its top: `apps/web`.
pub fn source_path(s: &str) -> V {
    let ok = s.len() <= 200
        && s.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-@+ ".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid path {s:?}: use one inside the app's source, such as apps/web"
        ))
    }
}

pub fn http_path(s: &str) -> V {
    let ok = s.starts_with('/')
        && s.len() <= 200
        && !s
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid health check path {s:?}: it must start with /"
        ))
    }
}

/// A start or build command: one line, because it is written into a Dockerfile.
pub fn command(s: &str) -> V {
    if s.trim().is_empty() || s.len() > 1000 || s.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
        Err("invalid command: it must be a single line of at most 1000 characters".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(name("web").is_ok());
        assert!(name("my-api-2").is_ok());
        for bad in [
            "",
            "-web",
            "web-",
            "Web",
            "a b",
            "a_b",
            "a.b",
            "a/b",
            &"x".repeat(41),
        ] {
            assert!(name(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn env_keys() {
        assert!(env_key("DATABASE_URL").is_ok());
        assert!(env_key("_x1").is_ok());
        for bad in ["", "1A", "A-B", "A B", "A=B", "A\nB"] {
            assert!(env_key(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn images_cannot_be_flags() {
        assert!(image_ref("postgres:16").is_ok());
        assert!(image_ref("ghcr.io/acme/api@sha256:abc").is_ok());
        for bad in [
            "",
            "--privileged",
            "-v",
            "a b",
            "a;b",
            "a$(x)",
            "../../x",
            "a/../b",
        ] {
            assert!(image_ref(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn repos_only_use_network_transports() {
        assert!(repo_url("https://github.com/acme/app.git").is_ok());
        assert!(repo_url("git@github.com:acme/app.git").is_ok());
        assert!(repo_url("ssh://git@github.com/acme/app.git").is_ok());
        for secret in [
            "https://user:ghp_token@github.com/a/b",
            "https://ghp_token@github.com/a/b",
            "ssh://user:pw@host/a/b",
        ] {
            assert!(
                repo_url(secret).unwrap_err().contains("password"),
                "{secret}"
            );
        }
        assert!(
            repo_url("https://github.com/a/b@v1").is_ok(),
            "an @ in the path is fine"
        );
        for bad in [
            "file:///etc",
            "/etc/passwd",
            "ext::sh -c id",
            "https://x/ --upload-pack=id",
            "--upload-pack=id",
            "http://plain.example/app",
            "https://ext::sh",
        ] {
            assert!(repo_url(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn domains_paths_commands() {
        assert!(domain("app.example.com").is_ok());
        for bad in ["", "App.example.com", ".a", "a..b", "-a.com", "a/b", "a:80"] {
            assert!(domain(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(mount_path("/var/lib/data").is_ok());
        for bad in ["data", "/", "/a/../b", "/a b", "/a:/host"] {
            assert!(mount_path(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(command("npm start").is_ok());
        assert!(command("a\nRUN evil").is_err());
        assert!(branch("feature/x-1").is_ok());
        assert!(branch("--upload-pack=x").is_err());
        assert!(http_path("/health").is_ok());
        assert!(http_path("health").is_err());
    }
}
