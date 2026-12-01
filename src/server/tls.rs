use std::fs;
use std::path::{ Path, PathBuf };
use std::sync::{ Arc, RwLock };
use std::thread;
use std::time::{ Duration, SystemTime };

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{ CertificateDer, PrivateKeyDer };
use rustls::server::{ ClientHello, ResolvesServerCert, WebPkiClientVerifier };
use rustls::sign::CertifiedKey;
use rustls::crypto::CryptoProvider;
use rustls::{ RootCertStore, ServerConfig };

const RELOAD_EVERY: Duration = Duration::from_secs(10);

// what new connections get, swapped by the watcher. open connections keep theirs
#[derive(Debug)]
struct Current(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for Current {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let current = self.0.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(Arc::clone(&current))
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn read_identity(
    cert_path: &Path,
    key_path: &Path,
    provider: &CryptoProvider
) -> Result<Arc<CertifiedKey>, String> {
    let certs = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| format!("cannot read {}: {}", cert_path.display(), e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot read {}: {}", cert_path.display(), e))?;
    if certs.is_empty() {
        return Err(format!("there is no certificate in {}", cert_path.display()));
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|e|
        format!("cannot read the key in {}: {}", key_path.display(), e)
    )?;
    certified(certs, key, provider)
}

fn certified(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    provider: &CryptoProvider
) -> Result<Arc<CertifiedKey>, String> {
    CertifiedKey::from_der(certs, key, provider)
        .map(Arc::new)
        .map_err(|e| format!("the certificate and the key don't go together: {}", e))
}

fn read_roots(path: &Path) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    let certs = CertificateDer::pem_file_iter(path).map_err(|e|
        format!("cannot read {}: {}", path.display(), e)
    )?;
    for cert in certs {
        let cert = cert.map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
        roots.add(cert).map_err(|e| format!("{} is not a certificate: {}", path.display(), e))?;
    }
    if roots.is_empty() {
        return Err(format!("there is no certificate in {}", path.display()));
    }
    Ok(roots)
}

fn build(
    first: Arc<CertifiedKey>,
    client_ca: Option<RootCertStore>,
    provider: &Arc<CryptoProvider>
) -> Result<(Arc<ServerConfig>, Arc<Current>), String> {
    let current = Arc::new(Current(RwLock::new(first)));
    let builder = ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let builder = match client_ca {
        Some(roots) => {
            let verifier = WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                Arc::clone(provider)
            )
                .build()
                .map_err(|e| format!("cannot use the client certificate authorities: {}", e))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let config = builder.with_cert_resolver(Arc::clone(&current) as Arc<dyn ResolvesServerCert>);
    Ok((Arc::new(config), current))
}

// reloads when the cert or key file changes, checked every 10 seconds
pub fn load(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>
) -> Result<Arc<ServerConfig>, String> {
    load_every(cert_path, key_path, client_ca, RELOAD_EVERY)
}

fn load_every(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>,
    every: Duration
) -> Result<Arc<ServerConfig>, String> {
    let provider = provider();
    let first = read_identity(cert_path, key_path, &provider)?;
    let roots = client_ca.map(read_roots).transpose()?;
    let (config, current) = build(first, roots, &provider)?;
    watch(&current, cert_path.to_path_buf(), key_path.to_path_buf(), provider, every);
    Ok(config)
}

fn stamp(cert: &Path, key: &Path) -> [Option<SystemTime>; 2] {
    let modified = |path: &Path|
        fs
            ::metadata(path)
            .and_then(|m| m.modified())
            .ok();
    [modified(cert), modified(key)]
}

// a change that doesn't load is reported and the old certificate stays
// ends when the config it works for is dropped
fn watch(
    current: &Arc<Current>,
    cert: PathBuf,
    key: PathBuf,
    provider: Arc<CryptoProvider>,
    every: Duration
) {
    let current = Arc::downgrade(current);
    let mut seen = stamp(&cert, &key);
    thread::spawn(move || {
        loop {
            thread::sleep(every);
            let Some(current) = current.upgrade() else {
                return;
            };
            let now = stamp(&cert, &key);
            if now == seen {
                continue;
            }
            seen = now;
            match read_identity(&cert, &key, &provider) {
                Ok(new) => {
                    *current.0.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = new;
                    eprintln!("loaded the new certificate from {}", cert.display());
                }
                Err(e) => eprintln!("the certificate was not reloaded, the old one stays: {}", e),
            }
        }
    });
}

#[cfg(test)]
pub fn config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>
) -> Result<Arc<ServerConfig>, String> {
    let provider = provider();
    let first = certified(certs, key, &provider)?;
    build(first, None, &provider).map(|(config, _)| config)
}

#[cfg(test)]
pub fn load_often(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>
) -> Result<Arc<ServerConfig>, String> {
    load_every(cert_path, key_path, client_ca, Duration::from_millis(50))
}
