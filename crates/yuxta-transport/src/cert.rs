//! The self-signed certificate, kept in `$XDG_DATA_HOME/yuxta` so the
//! device trusts it once instead of on every start. A new local address
//! gets a new certificate.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

fn dir() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("neither XDG_DATA_HOME nor HOME is set")?;
    Ok(base.join("yuxta"))
}

/// TLS settings for `ip`, creating the certificate on first use.
pub fn server_config(ip: IpAddr) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    let dir = dir()?;
    let (cert_path, key_path) = (dir.join(format!("cert-{ip}.pem")), dir.join(format!("key-{ip}.pem")));
    if !cert_path.exists() || !key_path.exists() {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let generated = rcgen::generate_simple_self_signed(vec![ip.to_string(), "localhost".to_string()]).context("creating the certificate")?;
        write_private(&key_path, generated.signing_key.serialize_pem().as_bytes())?;
        std::fs::write(&cert_path, generated.cert.pem()).with_context(|| format!("writing {}", cert_path.display()))?;
    }
    let certs = vec![CertificateDer::from_pem_file(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?];
    let key = PrivateKeyDer::from_pem_file(&key_path).with_context(|| format!("reading {}", key_path.display()))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config =
        rustls::ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_no_client_auth().with_single_cert(certs, key)?;
    Ok(Arc::new(config))
}

/// Writes a file only its owner can read. An existing file keeps its
/// permissions, so remove it first when they may differ.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file =
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).with_context(|| format!("writing {}", path.display()))?;
    file.write_all(data)?;
    Ok(())
}
