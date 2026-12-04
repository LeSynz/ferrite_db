use std::fs;
use std::path::{ Path, PathBuf };
use std::sync::{ Arc, RwLock };
use std::thread;
use std::time::{ Duration, SystemTime };

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{ CertificateDer, CertificateRevocationListDer, PrivateKeyDer };
use rustls::server::WebPkiClientVerifier;
use rustls::crypto::CryptoProvider;
use rustls::{ ClientConfig, RootCertStore, ServerConfig };

const RELOAD_EVERY: Duration = Duration::from_secs(10);

// a renewal writes the cert and then the key, so a mismatch may be a pair caught in between
const RETRY_AFTER: Duration = Duration::from_millis(500);

// what new connections get, swapped by the watcher. open connections keep theirs
#[derive(Debug)]
pub struct Tls(RwLock<Arc<ServerConfig>>);

impl Tls {
    pub fn current(&self) -> Arc<ServerConfig> {
        let current = self.0.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&current)
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn read_identity(
    cert_path: &Path,
    key_path: &Path
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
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
    Ok((certs, key))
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

fn read_crls(path: &Path) -> Result<Vec<CertificateRevocationListDer<'static>>, String> {
    let crls = CertificateRevocationListDer::pem_file_iter(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    if crls.is_empty() {
        return Err(format!("there is no revocation list in {}", path.display()));
    }
    Ok(crls)
}

struct Files {
    cert: PathBuf,
    key: PathBuf,
    client_ca: Option<PathBuf>,
    crl: Option<PathBuf>,
}

impl Files {
    fn build(&self, provider: &Arc<CryptoProvider>) -> Result<Arc<ServerConfig>, String> {
        let (certs, key) = read_identity(&self.cert, &self.key)?;
        let roots = self.client_ca.as_deref().map(read_roots).transpose()?;
        let crls = self.crl.as_deref().map(read_crls).transpose()?.unwrap_or_default();
        config_from(certs, key, roots, crls, provider)
    }

    fn stamp(&self) -> Vec<Option<(SystemTime, u64)>> {
        let of = |path: &PathBuf| {
            let meta = fs::metadata(path).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        };
        [Some(&self.cert), Some(&self.key), self.client_ca.as_ref(), self.crl.as_ref()]
            .into_iter()
            .flatten()
            .map(of)
            .collect()
    }
}

// TLS 1.3 only: no weak suites, no renegotiation
fn config_from(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    client_ca: Option<RootCertStore>,
    crls: Vec<CertificateRevocationListDer<'static>>,
    provider: &Arc<CryptoProvider>
) -> Result<Arc<ServerConfig>, String> {
    let builder = ServerConfig::builder_with_provider(Arc::clone(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?;
    let builder = match client_ca {
        Some(roots) => {
            let verifier = WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots),
                Arc::clone(provider)
            )
                .with_crls(crls)
                .build()
                .map_err(|e| format!("cannot use the client certificate authorities: {}", e))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    builder
        .with_single_cert(certs, key)
        .map(Arc::new)
        .map_err(|e| format!("the certificate and the key don't go together: {}", e))
}

pub fn load(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>,
    crl: Option<&Path>
) -> Result<Arc<Tls>, String> {
    load_every(cert_path, key_path, client_ca, crl, RELOAD_EVERY)
}

fn load_every(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>,
    crl: Option<&Path>,
    every: Duration
) -> Result<Arc<Tls>, String> {
    if crl.is_some() && client_ca.is_none() {
        return Err(String::from("FERRITE_TLS_CRL needs FERRITE_TLS_CLIENT_CA"));
    }
    let files = Files {
        cert: cert_path.to_path_buf(),
        key: key_path.to_path_buf(),
        client_ca: client_ca.map(Path::to_path_buf),
        crl: crl.map(Path::to_path_buf),
    };
    let provider = provider();
    let tls = Arc::new(Tls(RwLock::new(files.build(&provider)?)));
    watch(&tls, files, every);
    Ok(tls)
}

fn watch(tls: &Arc<Tls>, files: Files, every: Duration) {
    let tls = Arc::downgrade(tls);
    let provider = provider();
    let mut seen = files.stamp();
    thread::spawn(move || {
        loop {
            thread::sleep(every);
            let Some(tls) = tls.upgrade() else {
                return;
            };
            let now = files.stamp();
            if now == seen {
                continue;
            }
            seen = now;

            let mut built = files.build(&provider);
            if built.is_err() {
                thread::sleep(RETRY_AFTER);
                seen = files.stamp();
                built = files.build(&provider);
            }
            match built {
                Ok(config) => {
                    *tls.0.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
                    eprintln!("loaded the changed TLS files, new connections use them");
                }
                Err(e) => {
                    eprintln!("the TLS files changed but do not load, new connections still use the ones loaded before: {}", e);
                }
            }
        }
    });
}

// for a server that connects to another: it trusts the authority in `ca`, and shows `identity` if the other one asks for a certificate
pub fn client_config(ca: &Path, identity: Option<(&Path, &Path)>) -> Result<Arc<ClientConfig>, String> {
    let builder = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_root_certificates(read_roots(ca)?);
    let config = match identity {
        Some((cert, key)) => {
            let (certs, key) = read_identity(cert, key)?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("the certificate and the key don't go together: {}", e))?
        }
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

#[cfg(test)]
pub fn config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>
) -> Result<Arc<Tls>, String> {
    let config = config_from(certs, key, None, Vec::new(), &provider())?;
    Ok(Arc::new(Tls(RwLock::new(config))))
}

#[cfg(test)]
pub fn load_often(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>,
    crl: Option<&Path>
) -> Result<Arc<Tls>, String> {
    load_every(cert_path, key_path, client_ca, crl, Duration::from_millis(50))
}
