use std::path::Path;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{ CertificateDer, PrivateKeyDer };

// Reads a certificate chain and its private key, both as PEM files. These errors
// are for the start of the program, so they are plain text, like the token check.
pub fn load(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>, String> {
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
    config(certs, key)
}

pub fn config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>
) -> Result<Arc<ServerConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("the certificate and the key don't go together: {}", e))?;
    Ok(Arc::new(config))
}
