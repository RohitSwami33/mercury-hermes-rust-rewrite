//! TLS termination for the gateway listener.
//!
//! Remote mode serves HTTPS and WSS directly; the gateway does not rely on a
//! plaintext loopback listener behind a proxy.

use anyhow::{Context, Result, ensure};
use axum_server::tls_rustls::RustlsConfig;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// On Unix the private key must be owner-only before it is loaded, mirroring
/// the `gateway.token` check in the owner CLI. Non-Unix platforms have no
/// mode bits to check.
fn check_key_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            std::fs::metadata(path)
                .with_context(|| format!("Could not read TLS key {}", path.display()))?
                .permissions()
                .mode()
                & 0o077
                == 0,
            "TLS key file permissions must be private (chmod 600 {})",
            path.display()
        );
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub(crate) async fn config(config: &TlsConfig) -> Result<RustlsConfig> {
    check_key_permissions(&config.key)?;
    RustlsConfig::from_pem_file(&config.cert, &config.key)
        .await
        .with_context(|| {
            format!(
                "Could not load TLS certificate {} and key {}",
                config.cert.display(),
                config.key.display()
            )
        })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn tls_key_must_be_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
        let tls = TlsConfig {
            cert: cert_path,
            key: key_path.clone(),
        };

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = config(&tls).await.unwrap_err();
        assert!(
            error.to_string().contains("must be private"),
            "{error}"
        );

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        config(&tls).await.unwrap();
    }
}
