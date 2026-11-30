//! TLS setup and the local identity files.
//!
//! The handshake accepts any peer certificate (KDE Connect devices are
//! self-signed). Trust is decided after the handshake: the peer's certificate
//! common name must equal its device ID, and a paired device must present the
//! exact certificate stored in `trusted_devices` (see `trust.rs`).

use std::{path::Path, sync::Arc};

use anyhow::Context as _;
use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, SerialNumber};
use rustls::{
    ClientConfig, DigitallySignedStruct, ServerConfig,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        CryptoProvider, aws_lc_rs::default_provider, verify_tls12_signature, verify_tls13_signature,
    },
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use time::{Duration, OffsetDateTime};

use crate::qsettings::Ini;

#[derive(Debug)]
pub struct KeyStore {
    pub client_config: Arc<ClientConfig>,
    pub server_config: Arc<ServerConfig>,
    /// Our own certificate (DER).
    pub certificate: CertificateDer<'static>,
}

impl KeyStore {
    pub fn load(cert_pem: &[u8], key_pem: &[u8]) -> anyhow::Result<Self> {
        let certificate =
            CertificateDer::from_pem_slice(cert_pem).context("decoding certificate.pem")?;
        let key = PrivateKeyDer::from_pem_slice(key_pem).context("decoding privateKey.pem")?;
        let verifier = Arc::new(AcceptAnyCertificate(default_provider()));

        let client_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_client_auth_cert(vec![certificate.clone()], key.clone_key())?;
        let server_config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![certificate.clone()], key)?;

        Ok(Self {
            client_config: Arc::new(client_config),
            server_config: Arc::new(server_config),
            certificate,
        })
    }
}

/// Common name of a DER certificate. KDE Connect puts the device ID there.
pub fn common_name(der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let cn = cert.subject().iter_common_name().next()?.as_str().ok()?;
    Some(cn.to_owned())
}

pub fn to_pem(der: &[u8]) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(line));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// A new device ID, EC key and self-signed certificate, the way KDE Connect
/// makes them (32 hex digit ID, CN=ID, O=KDE, OU=KDE Connect, 1 year back,
/// 10 years ahead). Writes `privateKey.pem` and `certificate.pem` (mode 0600)
/// and `keyAlgorithm=EC` in `config`, which KDE Connect needs to read the key.
/// Only called when neither file exists.
pub async fn generate_identity_files(dir: &Path) -> anyhow::Result<()> {
    let device_id = uuid::Uuid::new_v4().simple().to_string();
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;

    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params
        .distinguished_name
        .push(DnType::CommonName, &device_id);
    params
        .distinguished_name
        .push(DnType::OrganizationName, "KDE");
    params
        .distinguished_name
        .push(DnType::OrganizationalUnitName, "KDE Connect");
    params.serial_number = Some(SerialNumber::from(1u64));
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(365);
    params.not_after = now + Duration::days(3650);
    let cert = params.self_signed(&key)?;

    tokio::fs::create_dir_all(dir).await?;
    // rcgen writes CRLF on Windows; KDE Connect's files use LF everywhere.
    let key_pem = key.serialize_pem().replace("\r\n", "\n");
    write_private(&dir.join("privateKey.pem"), key_pem.as_bytes())?;
    write_private(&dir.join("certificate.pem"), to_pem(cert.der()).as_bytes())?;

    let mut config = Ini::read(&dir.join("config"))?;
    config.set("General", "keyAlgorithm", "EC");
    config.write()?;
    tracing::info!("[identity] created device {device_id}");
    Ok(())
}

/// Create a new file readable only by the user. Fails if it already exists.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

#[derive(Debug)]
struct AcceptAnyCertificate(CryptoProvider);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl ClientCertVerifier for AcceptAnyCertificate {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn generated_identity_matches_kde_format_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        generate_identity_files(dir.path()).await.unwrap();
        let cert_pem = std::fs::read(dir.path().join("certificate.pem")).unwrap();
        let key_pem = std::fs::read(dir.path().join("privateKey.pem")).unwrap();
        let store = KeyStore::load(&cert_pem, &key_pem).unwrap();
        let id = common_name(&store.certificate).unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(to_pem(&store.certificate).as_bytes(), cert_pem.as_slice());
        let config = Ini::read(&dir.path().join("config")).unwrap();
        assert_eq!(config.get("General", "keyAlgorithm").as_deref(), Some("EC"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.path().join("privateKey.pem"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(generate_identity_files(dir.path()).await.is_err());
        assert_eq!(
            std::fs::read(dir.path().join("certificate.pem")).unwrap(),
            cert_pem
        );
    }
}
