//! Variable references. A value may point at another service's variable with
//! `${{service.KEY}}`, so a web service can read `${{postgres.DATABASE_URL}}`.

/// Replace every `${{service.KEY}}` in `value` using `lookup(service, key)`.
/// A reference that cannot be resolved is left in place, so the mistake is
/// visible in the running app instead of silently becoming an empty string.
/// Substituted text is not scanned again, so references cannot recurse.
pub fn interpolate(value: &str, lookup: &dyn Fn(&str, &str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let whole = &rest[start..start + 3 + end + 2];
        let resolved = after[..end]
            .trim()
            .split_once('.')
            .and_then(|(service, key)| lookup(service.trim(), key.trim()));
        match resolved {
            Some(v) => out.push_str(&v),
            None => out.push_str(whole),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(service: &str, key: &str) -> Option<String> {
        match (service, key) {
            ("db", "URL") => Some("postgres://db:5432".into()),
            ("db", "LOOP") => Some("${{db.URL}}".into()),
            _ => None,
        }
    }

    #[test]
    fn resolves_references() {
        assert_eq!(
            interpolate("${{db.URL}}/app", &lookup),
            "postgres://db:5432/app"
        );
        assert_eq!(
            interpolate("a ${{ db.URL }} b ${{db.URL}}", &lookup)
                .matches("postgres")
                .count(),
            2
        );
    }

    #[test]
    fn leaves_unknown_and_malformed_text_alone() {
        assert_eq!(interpolate("${{nope.X}}", &lookup), "${{nope.X}}");
        assert_eq!(interpolate("${{db}}", &lookup), "${{db}}");
        assert_eq!(interpolate("open ${{db.URL", &lookup), "open ${{db.URL");
        assert_eq!(interpolate("plain $HOME ${x}", &lookup), "plain $HOME ${x}");
        assert_eq!(interpolate("", &lookup), "");
    }

    #[test]
    fn does_not_recurse() {
        assert_eq!(interpolate("${{db.LOOP}}", &lookup), "${{db.URL}}");
    }
}
