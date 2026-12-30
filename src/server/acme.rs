//! Gets certificates for the apps' host names from an ACME certificate
//! authority (Let's Encrypt, or any other), and renews them before they run
//! out. The authority checks that this server answers for a name by asking it
//! for a file over plain HTTP (the HTTP-01 challenge), which the proxy serves.
//!
//! Certificates land in the same folder the HTTPS listener reads, so one that
//! is put there by hand is used, and renewed, the same way.

use super::AppState;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt,
    NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

/// How often the names are gone through.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// A name whose certificate could not be got is left alone for this long.
/// Authorities limit failed attempts per name, and trying again at once
/// rarely helps.
const RETRY_AFTER: Duration = Duration::from_secs(3600);
/// One order may take this long, start to finish.
const ORDER_LIMIT: Duration = Duration::from_secs(180);

/// The directory address for what `--acme` was given: a known authority by
/// name, or the address itself. `None` when certificates are not wanted.
pub fn directory_url(setting: &str) -> Result<Option<String>, String> {
    match setting.trim() {
        "" | "off" => Ok(None),
        "letsencrypt" => Ok(Some(LetsEncrypt::Production.url().to_string())),
        "letsencrypt-staging" => Ok(Some(LetsEncrypt::Staging.url().to_string())),
        url if url.starts_with("https://") => Ok(Some(url.to_string())),
        other => Err(format!(
            "--acme takes letsencrypt, letsencrypt-staging, off, or an https:// directory address, not {other:?}"
        )),
    }
}

/// True for a host name an authority could vouch for: a real name, not this
/// machine's own, and not a bare address.
pub fn wants_certificate(host: &str) -> bool {
    crate::validate::domain(host).is_ok()
        && host.contains('.')
        && host != "localhost"
        && !host.ends_with(".localhost")
        && host.parse::<std::net::IpAddr>().is_err()
        && !host
            .split('.')
            .all(|label| label.bytes().all(|b| b.is_ascii_digit()))
}

/// True if there is no usable certificate at `crt`, or less than a third of
/// its lifetime is left.
pub fn due(crt: &Path, now: SystemTime) -> bool {
    let Ok(bytes) = std::fs::read(crt) else {
        return true;
    };
    let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(&bytes) else {
        return true;
    };
    let Ok(cert) = pem.parse_x509() else {
        return true;
    };
    let (from, until) = (
        cert.validity().not_before.timestamp(),
        cert.validity().not_after.timestamp(),
    );
    let now = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    until - now < (until - from) / 3
}

async fn account(st: &AppState, directory: &str) -> Result<Account, String> {
    let builder = || match &st.cfg.acme_ca_file {
        Some(root) => Account::builder_with_root(root),
        None => Account::builder(),
    };
    let path = st.cfg.data_dir.join("acme-account.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let saved: Result<(String, AccountCredentials), _> = serde_json::from_str(&text);
        // An account belongs to one authority; another one needs its own.
        if let Ok((made_at, credentials)) = saved {
            if made_at == directory {
                return builder()
                    .map_err(|e| e.to_string())?
                    .from_credentials(credentials)
                    .await
                    .map_err(|e| format!("the saved account could not be used: {e}"));
            }
        }
    }
    let mailto = st.cfg.acme_email.as_ref().map(|m| format!("mailto:{m}"));
    let contact: Vec<&str> = mailto.iter().map(String::as_str).collect();
    let (account, credentials) = builder()
        .map_err(|e| e.to_string())?
        .create(
            &NewAccount {
                contact: &contact,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory.to_string(),
            None,
        )
        .await
        .map_err(|e| format!("could not open an account at {directory}: {e}"))?;
    let text = serde_json::to_string(&(directory, &credentials)).map_err(|e| e.to_string())?;
    crate::fsutil::write_private(&path, &text).map_err(|e| e.to_string())?;
    Ok(account)
}

/// Get a certificate for `host` and put it where the HTTPS listener reads.
pub async fn issue(st: &AppState, directory: &str, host: &str) -> Result<(), String> {
    let account = account(st, directory).await?;
    let names = [Identifier::Dns(host.to_string())];
    let mut order = account
        .new_order(&NewOrder::new(&names))
        .await
        .map_err(|e| format!("the order was refused: {e}"))?;

    let mut tokens = Vec::new();
    let answered = async {
        let mut authorizations = order.authorizations();
        while let Some(next) = authorizations.next().await {
            let mut authz = next.map_err(|e| e.to_string())?;
            match authz.status {
                AuthorizationStatus::Pending => {}
                AuthorizationStatus::Valid => continue,
                other => {
                    return Err(format!(
                        "the authority will not check this name ({other:?})"
                    ))
                }
            }
            let mut challenge = authz
                .challenge(ChallengeType::Http01)
                .ok_or("the authority offers no check over HTTP for this name")?;
            let token = challenge.token.clone();
            let answer = challenge.key_authorization().as_str().to_string();
            st.challenges.lock().unwrap().insert(token.clone(), answer);
            tokens.push(token);
            challenge.set_ready().await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    .await;
    let finished = match answered {
        Ok(()) => finish(&mut order).await,
        Err(e) => Err(e),
    };
    {
        let mut challenges = st.challenges.lock().unwrap();
        for token in &tokens {
            challenges.remove(token);
        }
    }
    let (key, chain) = finished?;

    let certs = st.cfg.data_dir.join("certs");
    std::fs::create_dir_all(&certs).map_err(|e| e.to_string())?;
    let (new_key, new_crt) = (
        certs.join(format!("{host}.key.new")),
        certs.join(format!("{host}.crt.new")),
    );
    crate::fsutil::write_private(&new_key, &key).map_err(|e| e.to_string())?;
    std::fs::write(&new_crt, chain).map_err(|e| e.to_string())?;
    // Checked before it replaces anything: a pair that cannot be served
    // must not take the place of one that can.
    super::tls::read_pair(&new_crt, &new_key)?;
    std::fs::rename(&new_key, certs.join(format!("{host}.key"))).map_err(|e| e.to_string())?;
    std::fs::rename(&new_crt, certs.join(format!("{host}.crt"))).map_err(|e| e.to_string())?;
    Ok(())
}

async fn finish(order: &mut instant_acme::Order) -> Result<(String, String), String> {
    let retry = RetryPolicy::default();
    let status = order
        .poll_ready(&retry)
        .await
        .map_err(|e| format!("the check of the name did not finish: {e}"))?;
    if status != OrderStatus::Ready {
        return Err(format!(
            "the authority could not confirm this server answers for the name ({status:?}). \
             The name must point at this server, and port 80 must reach it."
        ));
    }
    let key = order.finalize().await.map_err(|e| e.to_string())?;
    let chain = order
        .poll_certificate(&retry)
        .await
        .map_err(|e| e.to_string())?;
    Ok((key, chain))
}

/// The names being served that should have a certificate and lack a fresh one.
pub fn names_due(st: &AppState, now: SystemTime) -> Vec<String> {
    let certs = st.cfg.data_dir.join("certs");
    // A sleeping service keeps its certificate fresh: the request that
    // wakes it must not be met with an expired one.
    let asleep: Vec<String> = st.sleeping.read().unwrap().keys().cloned().collect();
    let mut hosts: Vec<String> = st
        .routes
        .read()
        .unwrap()
        .keys()
        .chain(asleep.iter())
        .chain(st.cfg.api_domain.iter())
        .filter(|host| wants_certificate(host))
        .filter(|host| due(&certs.join(format!("{host}.crt")), now))
        .cloned()
        .collect();
    hosts.sort();
    hosts
}

/// Keep every served name's certificate fresh, for as long as the server runs.
pub async fn run(st: Arc<AppState>, directory: String) {
    let mut failed: HashMap<String, Instant> = HashMap::new();
    loop {
        failed.retain(|_, at| at.elapsed() < RETRY_AFTER);
        for host in names_due(&st, SystemTime::now()) {
            if failed.contains_key(&host) {
                continue;
            }
            let got = tokio::time::timeout(ORDER_LIMIT, issue(&st, &directory, &host)).await;
            match got.unwrap_or_else(|_| Err("it took too long".into())) {
                Ok(()) => crate::note!("certificate: {host} is now served over HTTPS"),
                Err(e) => {
                    crate::warn!("certificate: none for {host} yet, trying again in an hour: {e}");
                    failed.insert(host, Instant::now());
                }
            }
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_acme_setting_names_an_authority_or_gives_its_address() {
        assert_eq!(directory_url("off"), Ok(None));
        assert_eq!(directory_url(""), Ok(None));
        assert!(directory_url("letsencrypt")
            .unwrap()
            .unwrap()
            .contains("acme-v02.api.letsencrypt.org"));
        assert!(directory_url("letsencrypt-staging")
            .unwrap()
            .unwrap()
            .contains("staging"));
        assert_eq!(
            directory_url("https://ca.internal/dir"),
            Ok(Some("https://ca.internal/dir".into()))
        );
        for bad in ["http://ca.internal/dir", "yes", "zerossl"] {
            assert!(directory_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_real_names_get_a_certificate() {
        for yes in ["app.example.com", "example.com", "web.shop.test"] {
            assert!(wants_certificate(yes), "{yes}");
        }
        for no in [
            "localhost",
            "web.shop.localhost",
            "intranet",
            "127.0.0.1",
            "10.0.0.300",
            "",
            "bad_name.com",
            "../x.com",
        ] {
            assert!(!wants_certificate(no), "{no}");
        }
    }

    fn cert_valid(
        dir: &Path,
        name: &str,
        from: (i32, u8, u8),
        until: (i32, u8, u8),
    ) -> std::path::PathBuf {
        let mut params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        params.not_before = rcgen::date_time_ymd(from.0, from.1, from.2);
        params.not_after = rcgen::date_time_ymd(until.0, until.1, until.2);
        let key = rcgen::KeyPair::generate().unwrap();
        let path = dir.join(format!("{name}.crt"));
        std::fs::write(&path, params.self_signed(&key).unwrap().pem()).unwrap();
        path
    }

    #[test]
    fn a_certificate_is_renewed_in_the_last_third_of_its_life() {
        let dir = tempfile::tempdir().unwrap();
        // Valid for 90 days from 2030-01-01.
        let crt = cert_valid(dir.path(), "a.example.com", (2030, 1, 1), (2030, 4, 1));
        let day = |n: u64| {
            // 2030-01-01T00:00:00Z
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_893_456_000 + n * 86_400)
        };
        assert!(!due(&crt, day(0)));
        assert!(!due(&crt, day(59)));
        assert!(due(&crt, day(61)));
        assert!(due(&crt, day(200)), "an expired one is due");
        assert!(
            due(&dir.path().join("none.crt"), day(0)),
            "a missing one is due"
        );
        std::fs::write(dir.path().join("junk.crt"), "not a certificate").unwrap();
        assert!(due(&dir.path().join("junk.crt"), day(0)));
    }

    #[test]
    fn names_that_need_a_certificate_are_the_served_public_ones_without_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let certs = dir.path().join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        cert_valid(&certs, "fresh.example.com", (2030, 1, 1), (2030, 4, 1));
        cert_valid(&certs, "old.example.com", (2029, 1, 1), (2030, 1, 10));
        {
            let mut routes = st.routes.write().unwrap();
            for host in [
                "fresh.example.com",
                "old.example.com",
                "new.example.com",
                "web.shop.localhost",
            ] {
                routes.insert(host.into(), 1);
            }
        }
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_893_456_000 + 86_400);
        assert_eq!(names_due(&st, now), ["new.example.com", "old.example.com"]);
    }
}
