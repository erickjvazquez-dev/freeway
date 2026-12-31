//! Variable references. A value may point at another service's variable with
//! `${{service.KEY}}`, so a web service can read `${{postgres.DATABASE_URL}}`,
//! or at one of its own with `${{KEY}}`.

/// How much text the references of one value may bring in. Without a limit a
/// few values that each name the next one twice would fill the memory.
const MOST: usize = 256 * 1024;

/// How many references may lead on from one to the next.
const DEEPEST: usize = 32;

/// Replace every reference in `value`, a variable of `home`, using
/// `lookup(service, key)`. What is found may hold references too, which are
/// those of the service it was found in. A reference that cannot be resolved,
/// or that leads back to itself, is left in place, so the mistake is visible
/// in the running app instead of silently becoming an empty string.
pub fn interpolate(
    value: &str,
    home: &str,
    lookup: &dyn Fn(&str, &str) -> Option<String>,
) -> String {
    let mut within = Within {
        lookup,
        path: Vec::new(),
        left: MOST,
    };
    within.expand(value, home)
}

struct Within<'a> {
    lookup: &'a dyn Fn(&str, &str) -> Option<String>,
    /// The references being followed right now.
    path: Vec<(String, String)>,
    /// How much more text may come in.
    left: usize,
}

impl Within<'_> {
    fn expand(&mut self, value: &str, home: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(start) = rest.find("${{") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 3..];
            let Some(end) = after.find("}}") else {
                out.push_str(&rest[start..]);
                return out;
            };
            let name = after[..end].trim();
            let (service, key) = name.split_once('.').unwrap_or((home, name));
            match self.follow(service.trim(), key.trim()) {
                Some(v) => out.push_str(&v),
                None => out.push_str(&rest[start..start + 3 + end + 2]),
            }
            rest = &after[end + 2..];
        }
        out.push_str(rest);
        out
    }

    fn follow(&mut self, service: &str, key: &str) -> Option<String> {
        let here = (service.to_string(), key.to_string());
        if self.path.len() == DEEPEST || self.path.contains(&here) {
            return None;
        }
        let found = (self.lookup)(service, key)?;
        // One more, so that empty values come to an end as well.
        self.left = self.left.checked_sub(found.len() + 1)?;
        self.path.push(here);
        let whole = self.expand(&found, service);
        self.path.pop();
        Some(whole)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(service: &str, key: &str) -> Option<String> {
        let value = match (service, key) {
            ("db", "URL") => "postgres://${{USER}}:${{ shared.PW }}@db:5432",
            ("db", "USER") => "ann",
            ("web", "USER") => "bob",
            ("shared", "PW") => "pw",
            ("web", "ME") => "me:${{ME}}",
            ("web", "PING") => "${{db.PONG}}",
            ("db", "PONG") => "${{web.PING}}!",
            // Each names the next one.
            ("chain", key) => {
                let n: u32 = key.parse().ok()?;
                return Some(format!("${{{{{}}}}}", n + 1));
            }
            // And each of these twice.
            ("big", key) => {
                let n: u32 = key.parse().ok()?;
                return Some(format!("${{{{{0}}}}}${{{{{0}}}}}", n + 1));
            }
            _ => return None,
        };
        Some(value.into())
    }

    fn of_web(value: &str) -> String {
        interpolate(value, "web", &lookup)
    }

    #[test]
    fn resolves_references() {
        assert_eq!(of_web("${{db.USER}}/app"), "ann/app");
        assert_eq!(of_web("a ${{ db.USER }} b ${{db.USER}}"), "a ann b ann");
        assert_eq!(of_web("${{USER}} ${{ USER }}"), "bob bob", "its own");
    }

    #[test]
    fn a_reference_in_what_was_found_is_that_services_own() {
        assert_eq!(of_web("${{db.URL}}/app"), "postgres://ann:pw@db:5432/app");
    }

    #[test]
    fn leaves_unknown_and_malformed_text_alone() {
        for text in [
            "${{nope.X}}",
            "${{db}}",
            "${{}}",
            "open ${{db.URL",
            "plain $HOME ${x}",
            "",
        ] {
            assert_eq!(of_web(text), text);
        }
    }

    #[test]
    fn a_circle_ends_where_it_closes() {
        assert_eq!(of_web("${{ME}}"), "me:${{ME}}");
        assert_eq!(of_web("${{PING}}"), "${{web.PING}}!");
    }

    #[test]
    fn a_chain_without_end_is_cut_off() {
        assert_eq!(of_web("${{chain.0}}"), format!("${{{{{DEEPEST}}}}}"));
    }

    #[test]
    fn values_that_double_without_end_are_cut_off() {
        assert!(of_web("${{big.0}}").len() < 4 * MOST);
    }
}
