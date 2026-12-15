use crate::Error;
use axum_server::tls_rustls::RustlsConfig;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use std::borrow::Cow;
use std::env;
use std::ops::{Add, Sub};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use time::OffsetDateTime;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tracing::info;

static KEY_PAIR: OnceLock<rcgen::KeyPair> = OnceLock::new();

/// The rustls crypto provider selected by the `ring` / `aws_lc_rs` feature.
#[must_use]
pub fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    // rustls 0.23.48 deprecated the `ring` provider because it has no post-quantum key exchange.
    // `ring` stays an explicit opt-in; `aws_lc_rs` is the post-quantum capable choice.
    #[cfg(feature = "ring")]
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    #[cfg(feature = "aws_lc_rs")]
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
}

/// `TlsAutoCertificates` will generate self-signed TLS certificates. Clients do not validate
/// them: the traffic is encrypted, but no peer is authenticated by its certificate.
///
/// WebSocket streams authenticate both sides with a challenge-response on the shared secret,
/// which never sends the secret itself. Plain HTTP API requests send the API secret as-is in the
/// `Authorization` header though. Whoever can spoof a node or sit between two nodes can read the
/// API secret from such a request, and the traffic they relay. Auto certificates only protect
/// against passive eavesdropping; use real certificates where peer authentication matters.
///
/// If you want to handle certificates yourself, your can use the `Specific` variant.
#[derive(Debug, Clone)]
pub enum ServerTlsConfig {
    TlsAutoCertificates,
    Specific(ServerTlsConfigCerts),
}

#[derive(Debug, Clone)]
pub struct ServerTlsConfigCerts {
    pub key: Cow<'static, str>,
    pub cert: Cow<'static, str>,
    pub danger_tls_no_verify: bool,
}

impl ServerTlsConfigCerts {
    pub fn new<S: Into<Cow<'static, str>>>(key: S, cert: S) -> Self {
        Self {
            key: key.into(),
            cert: cert.into(),
            danger_tls_no_verify: false,
        }
    }
}

impl ServerTlsConfig {
    #[must_use]
    pub fn danger_tls_no_verify(&self) -> bool {
        match self {
            ServerTlsConfig::TlsAutoCertificates => true,
            ServerTlsConfig::Specific(s) => s.danger_tls_no_verify,
        }
    }

    ///
    /// # Errors
    ///
    /// [`Error::Config`] when only one of `HQL_TLS_{variant}_KEY` and `HQL_TLS_{variant}_CERT`
    /// is set - a certificate is useless without its key.
    ///
    /// # Panics
    ///
    /// If `HQL_TLS_AUTO_CERTS` or `HQL_TLS_{variant}_NO_VERIFY` is set to a value that does not
    /// parse as a bool. A typo must never quietly start a node without the TLS it asked for.
    pub fn from_env(variant: &str) -> Result<Option<Self>, Error> {
        let tls_auto_certificates = Self::env_bool("HQL_TLS_AUTO_CERTS").unwrap_or(false);

        let key = env::var(format!("HQL_TLS_{variant}_KEY")).ok();
        let cert = env::var(format!("HQL_TLS_{variant}_CERT")).ok();
        let no_verify = Self::env_bool(&format!("HQL_TLS_{variant}_NO_VERIFY"));

        match (key, cert) {
            (Some(key), Some(cert)) => Ok(Some(Self::Specific(ServerTlsConfigCerts {
                key: key.into(),
                cert: cert.into(),
                danger_tls_no_verify: no_verify.unwrap_or(false),
            }))),
            (Some(_), None) | (None, Some(_)) => Err(Error::Config(
                format!(
                    "You must provide at least both HQL_TLS_{variant}_KEY + HQL_TLS_{variant}_CERT"
                )
                .into(),
            )),
            (None, None) if tls_auto_certificates => Ok(Some(Self::TlsAutoCertificates)),
            (None, None) => Ok(None),
        }
    }

    /// The bool value of the env var `name`, `None` when it is not set.
    ///
    /// # Panics
    ///
    /// If the value does not parse as a bool.
    fn env_bool(name: &str) -> Option<bool> {
        env::var(name).ok().map(|value| {
            value
                .parse::<bool>()
                .unwrap_or_else(|_| panic!("Cannot parse {name} to bool"))
        })
    }

    ///
    /// # Panics
    ///
    /// If the configured certificate and key files cannot be loaded, and on the
    /// auto-certificate variant everything [`Self::server_config_self_signed`] panics on.
    pub async fn server_config(&self, url: &str) -> axum_server::tls_rustls::RustlsConfig {
        match self {
            ServerTlsConfig::TlsAutoCertificates => Self::server_config_self_signed(url).await,
            ServerTlsConfig::Specific(s) => RustlsConfig::from_pem_file(
                PathBuf::from(s.cert.as_ref()),
                PathBuf::from(s.key.as_ref()),
            )
            .await
            .expect("valid TLS certificate"),
        }
    }

    ///
    /// # Panics
    ///
    /// If no self-signed key pair can be generated, and for certificate parameters that cannot
    /// be built or signed.
    pub async fn server_config_self_signed(url: &str) -> axum_server::tls_rustls::RustlsConfig {
        let key_pair = if let Some(kp) = KEY_PAIR.get() {
            kp
        } else {
            info!("Generating new self-signed TLS certificates");
            let key_pair = tokio::task::spawn_blocking(|| rcgen::KeyPair::generate().unwrap())
                .await
                .unwrap();
            // Multiple test nodes can race here: if another task wins the `set`,
            // it hands our key pair back and we simply use the winner's.
            #[cfg(debug_assertions)]
            let _ = KEY_PAIR.set(key_pair);
            #[cfg(not(debug_assertions))]
            KEY_PAIR.set(key_pair).unwrap();

            KEY_PAIR.get().unwrap()
        };

        let name = if let Some((name, _)) = url.rsplit_once(':') {
            name
        } else {
            url
        };

        let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        // params.use_authority_key_identifier_extension = true;
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ClientAuth);
        let now = OffsetDateTime::now_utc();
        params.not_before = now.sub(Duration::from_secs(60));
        // The certificate will be valid for 3 years. We don't really need to care here. It will
        // not be verified anyway. We only want to take advantage of the encryption at this point:
        // WebSocket streams authenticate client and server with the secret handshake once the
        // connection is established, while plain HTTP requests carry the API secret as a bearer
        // token over this unverified connection.
        let exp = now.add(Duration::from_hours(24 * 365 * 3));
        params.not_after = exp;

        let iss = Issuer::from_params(&params, &key_pair);
        let cert = params.signed_by(&key_pair, &iss).unwrap();

        let pem_key = key_pair.serialize_pem();
        let pem_cert = cert.pem();

        RustlsConfig::from_pem(pem_cert.as_bytes().to_vec(), pem_key.as_bytes().to_vec())
            .await
            .expect("Cannot build self-signed TLS certificates")
    }

    #[must_use]
    pub fn client_config(&self) -> Arc<ClientConfig> {
        match self {
            ServerTlsConfig::TlsAutoCertificates => build_tls_config(true),
            ServerTlsConfig::Specific(s) => build_tls_config(s.danger_tls_no_verify),
        }
    }
}

/// A client config builder on the crypto provider selected by the `ring` / `aws_lc_rs` feature.
///
/// rustls 0.23.48 deprecated `ClientConfig::builder()`, which relies on a process-wide default
/// provider, so every client config names its provider explicitly.
fn client_config_builder()
-> tokio_rustls::rustls::ConfigBuilder<ClientConfig, tokio_rustls::rustls::WantsVerifier> {
    ClientConfig::builder_with_provider(Arc::new(default_crypto_provider()))
        .with_safe_default_protocol_versions()
        .expect("the default protocol versions are supported by the default crypto provider")
}

///
/// # Panics
///
/// When the `webpki-roots` feature is off and the platform verifier is not available.
#[must_use]
pub fn build_tls_config(tls_no_verify: bool) -> Arc<ClientConfig> {
    let config = if tls_no_verify {
        client_config_builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoTlsVerifier {}))
            .with_no_client_auth()
    } else {
        #[cfg(feature = "webpki-roots")]
        let config = {
            let mut root_store = tokio_rustls::rustls::RootCertStore::empty();
            root_store.add_parsable_certificates(
                webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
            );
            client_config_builder()
                .with_root_certificates(root_store)
                .with_no_client_auth()
        };

        #[cfg(not(feature = "webpki-roots"))]
        let config = {
            use rustls_platform_verifier::BuilderVerifierExt;

            client_config_builder()
                .with_platform_verifier()
                .expect("Cannot build Hiqlite TLS client with platform verifier. If not available, you can use the `webpki-roots` feature")
                .with_no_client_auth()
        };

        config
    };

    Arc::new(config)
}

///
/// # Errors
///
/// [`Error::Error`] when the TLS handshake on the given stream fails.
///
/// # Panics
///
/// If `host` is not a valid DNS name.
pub async fn into_tls_stream(
    host: &str,
    stream: TcpStream,
    config: Arc<ClientConfig>,
) -> Result<TlsStream<TcpStream>, Error> {
    let dnsname = ServerName::try_from(host.to_string()).expect("invalid host address");
    let connector = tokio_rustls::TlsConnector::from(config);
    let tls_stream = connector.connect(dnsname, stream).await?;
    Ok(tls_stream)
}

#[derive(Debug)]
struct NoTlsVerifier {}

impl ServerCertVerifier for NoTlsVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::ED448,
        ]
    }
}
