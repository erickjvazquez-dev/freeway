//! HTTPS for the apps: certificates are read from a folder, one pair of files
//! per host name, and picked by the name the client asks for.
//!
//! `<host>.crt` holds the certificate chain and `<host>.key` the private key,
//! both as PEM. `_.example.com.crt` serves every name one level under
//! `example.com`. A pair that is replaced on disk is used from the next
//! connection on, so a renewal needs no restart.

use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
    ServerConfig,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// The most certificates kept in memory. Names come from clients, so without
/// a ceiling they could be used to fill it up.
const MAX_CACHED: usize = 2048;

/// What tells one version of a pair of files from the next.
type Stamp = (SystemTime, u64, SystemTime, u64);

#[derive(Debug)]
pub struct CertStore {
    dir: PathBuf,
    cache: Mutex<HashMap<String, (Stamp, Arc<CertifiedKey>)>>,
}

impl CertStore {
    pub fn new(dir: &Path) -> Self {
        CertStore {
            dir: dir.to_path_buf(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The certificate for a host name, if the folder has one.
    pub fn find(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        let host = host.to_ascii_lowercase();
        // The name ends up in a file path: only a plain host name gets that far.
        crate::validate::domain(&host).ok()?;
        self.load(&host).or_else(|| {
            let (_, parent) = host.split_once('.')?;
            self.load(&format!("_.{parent}"))
        })
    }

    fn load(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let (crt, key) = (
            self.dir.join(format!("{name}.crt")),
            self.dir.join(format!("{name}.key")),
        );
        let stamp = |path: &Path| {
            let meta = std::fs::metadata(path).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        };
        let (Some(c), Some(k)) = (stamp(&crt), stamp(&key)) else {
            self.cache.lock().unwrap().remove(name);
            return None;
        };
        let stamp: Stamp = (c.0, c.1, k.0, k.1);
        if let Some((seen, cert)) = self.cache.lock().unwrap().get(name) {
            if *seen == stamp {
                return Some(cert.clone());
            }
        }
        let Ok(cert) = read_pair(&crt, &key) else {
            // Caught halfway through being replaced, or replaced by something
            // unusable: what was served before is still better than nothing.
            return self.cache.lock().unwrap().get(name).map(|(_, c)| c.clone());
        };
        let cert = Arc::new(cert);
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(name.to_string(), (stamp, cert.clone()));
        Some(cert)
    }
}

/// Read a certificate chain and its key, and check that they are usable.
pub fn read_pair(crt: &Path, key: &Path) -> Result<CertifiedKey, String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(crt)
        .map_err(|e| format!("{}: {e}", crt.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", crt.display()))?;
    if chain.is_empty() {
        return Err(format!("{} holds no certificate", crt.display()));
    }
    let key_der =
        PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let signer = rustls::crypto::ring::sign::any_supported_type(&key_der)
        .map_err(|e| format!("{}: {e}", key.display()))?;
    let pair = CertifiedKey::new(chain, signer);
    pair.keys_match().map_err(|e| {
        format!(
            "{} does not belong to {}: {e}",
            key.display(),
            crt.display()
        )
    })?;
    Ok(pair)
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.find(hello.server_name()?)
    }
}

/// What the HTTPS listener needs to accept connections.
pub fn acceptor(store: Arc<CertStore>) -> Result<tokio_rustls::TlsAcceptor, String> {
    // The same cryptography the rest of the program already uses. rustls marks
    // it as dated because it has no post-quantum key exchange; the alternative
    // needs a C toolchain to build, which a single-binary project avoids.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_cert_resolver(store);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::listen::{self, Limits, Secure};
    use axum::{extract::Request, routing::get, Router};
    use std::time::Duration;

    /// Write a new self-signed certificate for `names` under `file`; returns it as PEM.
    fn issue(dir: &Path, file: &str, names: &[&str]) -> String {
        let made = rcgen::generate_simple_self_signed(
            names.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{file}.crt")), made.cert.pem()).unwrap();
        std::fs::write(
            dir.join(format!("{file}.key")),
            made.signing_key.serialize_pem(),
        )
        .unwrap();
        made.cert.pem()
    }

    #[test]
    fn certificates_are_found_by_name_and_only_by_a_plain_name() {
        let dir = tempfile::tempdir().unwrap();
        issue(dir.path(), "app.test", &["app.test"]);
        issue(dir.path(), "_.wild.test", &["*.wild.test"]);
        let store = CertStore::new(dir.path());
        assert!(store.find("app.test").is_some());
        assert!(store.find("APP.Test").is_some());
        assert!(store.find("one.wild.test").is_some());
        assert!(
            store.find("wild.test").is_none(),
            "a wildcard does not cover its parent"
        );
        assert!(store.find("a.b.wild.test").is_none(), "nor two levels down");
        for bad in [
            "",
            "other.test",
            "../app.test",
            "app.test/../app.test",
            "_.wild.test",
            "app.test\0",
        ] {
            assert!(store.find(bad).is_none(), "{bad:?}");
        }
        // A key that belongs to another certificate is refused, not served.
        issue(dir.path(), "mixed.test", &["mixed.test"]);
        std::fs::copy(
            dir.path().join("app.test.key"),
            dir.path().join("mixed.test.key"),
        )
        .unwrap();
        assert!(store.find("mixed.test").is_none());
        assert!(read_pair(
            &dir.path().join("mixed.test.crt"),
            &dir.path().join("mixed.test.key")
        )
        .unwrap_err()
        .contains("does not belong"));
        // Files that are not certificates.
        std::fs::write(dir.path().join("junk.test.crt"), "hello").unwrap();
        std::fs::write(dir.path().join("junk.test.key"), "hello").unwrap();
        assert!(store.find("junk.test").is_none());
        // A removed pair stops being served.
        std::fs::remove_file(dir.path().join("app.test.crt")).unwrap();
        assert!(store.find("app.test").is_none());
    }

    #[tokio::test]
    async fn https_is_served_with_the_certificate_for_the_name_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let first = issue(dir.path(), "app.test", &["app.test"]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            get(|req: Request| async move {
                format!("secure={}", req.extensions().get::<Secure>().is_some())
            }),
        );
        let limits = Limits {
            header_read: Duration::from_secs(5),
            max_connections: 16,
        };
        let tls = acceptor(Arc::new(CertStore::new(dir.path()))).unwrap();
        tokio::spawn(listen::serve_tls(listener, app, limits, tls));

        let get = |host: &'static str, trusted: String| async move {
            let client = reqwest::Client::builder()
                .tls_built_in_root_certs(false)
                .add_root_certificate(reqwest::Certificate::from_pem(trusted.as_bytes()).unwrap())
                .resolve(host, addr)
                .build()
                .unwrap();
            let res = client
                .get(format!("https://{host}:{}/", addr.port()))
                .send()
                .await;
            match res {
                Ok(res) => Ok((res.version(), res.text().await.unwrap())),
                Err(e) => Err(format!("{e:?}")),
            }
        };
        let (_, body) = get("app.test", first.clone()).await.unwrap();
        assert_eq!(body, "secure=true");
        // A name with no certificate gets no connection at all.
        assert!(get("other.test", first.clone()).await.is_err());

        // A renewed certificate is served without a restart.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = issue(dir.path(), "app.test", &["app.test"]);
        assert_ne!(first, second);
        assert_eq!(get("app.test", second).await.unwrap().1, "secure=true");
        assert!(
            get("app.test", first).await.is_err(),
            "the old certificate is still served"
        );
    }
}
