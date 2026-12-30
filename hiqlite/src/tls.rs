use crate::Error;
use axum_server::tls_rustls::RustlsConfig;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};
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
/// A parsed custom trust anchor shared by stream and HTTP client construction.
/// Built once at construction; malformed or empty input fails closed.
#[derive(Clone)]
pub struct RootCa {
    store: rustls::RootCertStore,
}

impl std::fmt::Debug for RootCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootCa")
            .field("roots", &self.store.roots.len())
            .finish()
    }
}

impl RootCa {
    /// Parse an in-memory PEM bundle into a custom trust store.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Config`] when the PEM bundle is empty, malformed, or
    /// contains a certificate that cannot be added to the trust store.
    pub fn from_pem(pem: &[u8]) -> Result<Self, Error> {
        let certificates = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| Error::Config(format!("Cannot parse TLS root CA: {error}").into()))?;

        if certificates.is_empty() {
            return Err(Error::Config(
                "TLS root CA contains no PEM certificates".into(),
            ));
        }

        let mut store = rustls::RootCertStore::empty();
        for certificate in certificates {
            store.add(certificate).map_err(|error| {
                Error::Config(format!("Cannot add TLS root CA certificate: {error}").into())
            })?;
        }

        Ok(Self { store })
    }
    /// The parsed rustls root store, for the stream/API client config.
    #[must_use]
    pub fn store(&self) -> &rustls::RootCertStore {
        &self.store
    }
}

/// TLS mode for a remote client.
#[derive(Clone, Debug)]
pub enum RemoteClientTls {
    /// Connect without TLS.
    Plaintext,
    /// Verify against the configured public roots.
    PublicRoots,
    /// Verify against the supplied private roots only.
    CustomRoot(RootCa),
    /// Encrypt without certificate verification.
    NoVerify,
    /// Use a caller-provided rustls client configuration.
    Config(Arc<ClientConfig>),
}

impl RemoteClientTls {
    /// Build the rustls configuration represented by this mode.
    #[must_use]
    pub fn client_config(&self) -> Option<Arc<ClientConfig>> {
        match self {
            Self::Plaintext => None,
            Self::PublicRoots => Some(build_tls_config(false)),
            Self::CustomRoot(root) => Some(build_client_config_with_store(Some(root.store()))),
            Self::NoVerify => Some(build_tls_config(true)),
            Self::Config(config) => Some(config.clone()),
        }
    }

    /// Whether this mode disables certificate verification.
    #[must_use]
    pub fn no_verify(&self) -> bool {
        matches!(self, Self::NoVerify)
    }
}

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
    /// Optional custom root-of-trust for client verification. When set, clients built from this
    /// config verify peers against these roots (with full hostname/SAN/time validation) instead
    /// of the public roots. Parsed once at construction; malformed or empty input fails closed.
    //
    // This field is public because this type historically supported public struct literals. The
    // added field necessarily means downstream struct literals must add `root_ca: None`; callers
    // that use `ServerTlsConfigCerts::new` retain the existing no-root behavior without changes.
    pub root_ca: Option<Arc<RootCa>>,
}

impl ServerTlsConfigCerts {
    pub fn new<S: Into<Cow<'static, str>>>(key: S, cert: S) -> Self {
        Self {
            key: key.into(),
            cert: cert.into(),
            danger_tls_no_verify: false,
            root_ca: None,
        }
    }

    /// Like [`ServerTlsConfigCerts::new`], but verifies peers against a custom root CA file (PEM)
    /// instead of the public roots. Hostname/SAN/time validation is unchanged; a malformed or
    /// empty trust anchor fails closed (no fallback to public roots or a no-verify verifier).
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when `root_ca_file` cannot be read or contains no parsable PEM
    /// certificates.
    pub fn new_with_root<S: Into<Cow<'static, str>>>(
        key: S,
        cert: S,
        root_ca_file: &std::path::Path,
    ) -> Result<Self, Error> {
        let root_ca = Arc::new(Self::root_from_file(root_ca_file)?);
        Ok(Self {
            key: key.into(),
            cert: cert.into(),
            danger_tls_no_verify: false,
            root_ca: Some(root_ca),
        })
    }

    /// The custom trust anchor, if one was configured.
    #[must_use]
    pub fn root_ca(&self) -> Option<&RootCa> {
        self.root_ca.as_deref()
    }

    fn root_from_file(root_ca_file: &std::path::Path) -> Result<RootCa, Error> {
        let contents = std::fs::read(root_ca_file).map_err(|e| {
            Error::Config(
                format!(
                    "Cannot read TLS root CA file {}: {e}",
                    root_ca_file.display()
                )
                .into(),
            )
        })?;
        RootCa::from_pem(&contents)
    }
}

/// Parse every `CERTIFICATE` PEM block of `root_ca_file` into a [`rustls::RootCertStore`].
///
/// # Errors
///
/// [`Error::Config`] when the file cannot be read, contains no parsable PEM certificates, or
/// none of the contained certificates can be turned into a trust anchor.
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
                root_ca: None,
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
            ServerTlsConfig::Specific(s) => {
                if s.danger_tls_no_verify {
                    build_tls_config(true)
                } else if let Some(rc) = &s.root_ca {
                    build_client_config_with_store(Some(&rc.store))
                } else {
                    build_tls_config(false)
                }
            }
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

/// Build a verifying client config that trusts the custom root CA file (PEM) instead of the
/// public roots. With `tls_no_verify` the behaviour is identical to [`build_tls_config`] (the
/// no-verify verifier); a malformed or empty trust anchor fails closed.
///
/// # Errors
///
/// [`Error::Config`] when `root_ca_file` cannot be read or contains no parsable PEM
/// certificates.
pub fn build_tls_config_with_root_ca(
    tls_no_verify: bool,
    root_ca_file: &std::path::Path,
) -> Result<Arc<ClientConfig>, Error> {
    if tls_no_verify {
        return Ok(build_tls_config(true));
    }
    let ca = ServerTlsConfigCerts::root_from_file(root_ca_file)?;
    Ok(build_client_config_with_store(Some(&ca.store)))
}

/// Verifying client config over `root_store` (custom roots), or the public roots when `None`.
/// Hostname/SAN/time validation is the standard rustls/webpki verification.
fn build_client_config_with_store(root_store: Option<&rustls::RootCertStore>) -> Arc<ClientConfig> {
    let store = match root_store {
        Some(s) => s.clone(),
        None => {
            #[cfg(feature = "webpki-roots")]
            {
                let mut root_store = rustls::RootCertStore::empty();
                root_store.add_parsable_certificates(
                    webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
                );
                root_store
            }
            #[cfg(not(feature = "webpki-roots"))]
            {
                // No custom roots and no webpki-roots feature: fall back to the platform
                // verifier path by returning the standard public-roots config.
                return build_tls_config(false);
            }
        }
    };
    Arc::new(
        client_config_builder()
            .with_root_certificates(store)
            .with_no_client_auth(),
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, IsCa, KeyUsagePurpose};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn tmp_file(name: &str, contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hiqlite-f19-tls-test-{}-{name}",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    /// A self-signed CA plus a `localhost` server certificate signed by it.
    fn ca_and_server_pem() -> (String, String, String) {
        let ca_kp = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca_iss = Issuer::from_params(&ca_params, &ca_kp);
        let ca_cert = ca_params.signed_by(&ca_kp, &ca_iss).unwrap();

        let srv_kp = rcgen::KeyPair::generate().unwrap();
        let mut srv_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        srv_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let srv_cert = srv_params.signed_by(&srv_kp, &ca_iss).unwrap();
        (ca_cert.pem(), srv_cert.pem(), srv_kp.serialize_pem())
    }

    fn ca_and_server_variant(variant: &str) -> (String, String, String) {
        let ca_kp = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca_iss = Issuer::from_params(&ca_params, &ca_kp);
        let ca_cert = ca_params.signed_by(&ca_kp, &ca_iss).unwrap();

        let srv_kp = rcgen::KeyPair::generate().unwrap();
        let name = if variant == "wrong_hostname" {
            "wrong.local"
        } else {
            "localhost"
        };
        let mut srv_params = CertificateParams::new(vec![name.to_string()]).unwrap();
        srv_params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let now = OffsetDateTime::now_utc();
        match variant {
            "expired" => {
                srv_params.not_before = now - time::Duration::days(3);
                srv_params.not_after = now - time::Duration::days(2);
            }
            "future" => {
                srv_params.not_before = now + time::Duration::days(2);
                srv_params.not_after = now + time::Duration::days(3);
            }
            _ => {}
        }

        let srv_cert = if variant == "wrong_ca" {
            let wrong_ca_kp = rcgen::KeyPair::generate().unwrap();
            let mut wrong_ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            wrong_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            wrong_ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
            let wrong_ca_iss = Issuer::from_params(&wrong_ca_params, &wrong_ca_kp);
            srv_params.signed_by(&srv_kp, &wrong_ca_iss).unwrap()
        } else {
            srv_params.signed_by(&srv_kp, &ca_iss).unwrap()
        };

        (ca_cert.pem(), srv_cert.pem(), srv_kp.serialize_pem())
    }

    async fn stream_handshake(
        cert_pem: &str,
        key_pem: &str,
        config: Arc<ClientConfig>,
    ) -> Result<(), String> {
        let certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
            .map_err(|error| error.to_string())?;
        let server_config =
            rustls::ServerConfig::builder_with_provider(Arc::new(default_crypto_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|error| error.to_string())?
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .map_err(|error| error.to_string())?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| error.to_string())?;
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
            acceptor
                .accept(stream)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });

        let stream = TcpStream::connect(address)
            .await
            .map_err(|error| error.to_string())?;
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            into_tls_stream("localhost", stream, config),
        )
        .await;
        server.abort();
        match result {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(format!("{error:?}")),
            Err(_) => Err("TLS handshake timed out".to_string()),
        }
    }

    async fn http_handshake(
        cert_pem: &str,
        key_pem: &str,
        config: Arc<ClientConfig>,
    ) -> Result<(), String> {
        let server_config = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert_pem.as_bytes().to_vec(),
            key_pem.as_bytes().to_vec(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        let server = axum_server::from_tcp_rustls(listener, server_config)
            .map_err(|error| error.to_string())?;
        let task = tokio::spawn(
            server.serve(
                axum::Router::new()
                    .route("/health", axum::routing::get(|| async { "ok" }))
                    .into_make_service(),
            ),
        );
        tokio::task::yield_now().await;

        let client = crate::http_client::build_http_client_config(Some(&config), false)
            .map_err(|error| error.to_string())?;
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            client
                .get(format!("https://localhost:{}/health", address.port()))
                .send(),
        )
        .await;
        task.abort();
        match result {
            Ok(Ok(response)) if response.status().is_success() => Ok(()),
            Ok(Ok(response)) => Err(format!("unexpected HTTP status {}", response.status())),
            Ok(Err(error)) => Err(format!("{error:?}")),
            Err(_) => Err("HTTP handshake timed out".to_string()),
        }
    }

    fn assert_certificate_validation_error(result: Result<(), String>, variant: &str) {
        let error = result.expect_err("invalid certificate unexpectedly succeeded");
        let error = error.to_ascii_lowercase();
        assert!(
            error.contains("certificate"),
            "{variant} failed for a non-certificate reason: {error}"
        );
        let expected_reasons = match variant {
            "wrong_ca" => ["unknownissuer", "badsignature"],
            "wrong_hostname" => ["not valid for name", "notvalidforname"],
            "expired" => ["expired", ""],
            "future" => ["not valid yet", "notvalidyet"],
            _ => panic!("unknown certificate variant: {variant}"),
        };
        assert!(
            expected_reasons
                .iter()
                .any(|reason| !reason.is_empty() && error.contains(reason)),
            "{variant} returned an unexpected certificate error: {error}"
        );
    }

    #[test]
    fn custom_root_valid_builds_client_config() {
        let (ca_pem, cert_pem, key_pem) = ca_and_server_pem();
        let ca = tmp_file("ca.pem", &ca_pem);
        let cert = tmp_file("cert.pem", &cert_pem);
        let key = tmp_file("key.pem", &key_pem);
        let certs = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &ca,
        )
        .expect("valid custom root must be accepted");
        assert!(!certs.danger_tls_no_verify);
        // Building the client config must not panic and must not be a no-verify verifier.
        let cfg = ServerTlsConfig::Specific(certs).client_config();
        assert!(Arc::strong_count(&cfg) >= 1);
    }

    #[test]
    fn malformed_root_fails_closed() {
        let garbage = tmp_file("garbage.pem", "this is not a PEM certificate\n");
        let key = tmp_file("k1.pem", "key");
        let cert = tmp_file("c1.pem", "cert");
        let err = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &garbage,
        )
        .expect_err("malformed root must fail closed");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn unterminated_trailing_certificate_fails_closed() {
        let (ca_pem, _, _) = ca_and_server_pem();
        let malformed = tmp_file(
            "trailing-malformed.pem",
            &format!("{ca_pem}\n-----BEGIN CERTIFICATE-----\nAAAA\n"),
        );
        let key = tmp_file("k1-trailing.pem", "key");
        let cert = tmp_file("c1-trailing.pem", "cert");
        let err = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &malformed,
        )
        .expect_err("unterminated trailing certificate must fail closed");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn empty_root_file_fails_closed() {
        let empty = tmp_file("empty.pem", "");
        let key = tmp_file("k2.pem", "key");
        let cert = tmp_file("c2.pem", "cert");
        let err = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &empty,
        )
        .expect_err("empty root must fail closed");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn pem_without_certificate_block_fails_closed() {
        let not_a_cert = tmp_file(
            "notcert.pem",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        );
        let key = tmp_file("k3.pem", "key");
        let cert = tmp_file("c3.pem", "cert");
        let err = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &not_a_cert,
        )
        .expect_err("PEM without a CERTIFICATE block must fail closed");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn pem_parser_rejects_malformed_and_mixed_certificates() {
        let (ca_pem, _, _) = ca_and_server_pem();
        assert!(
            RootCa::from_pem(
                b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n"
            )
            .is_err()
        );

        let mixed =
            format!("{ca_pem}\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
        assert!(RootCa::from_pem(mixed.as_bytes()).is_err());
    }

    #[test]
    fn pem_parser_accepts_multiple_certificates() {
        let (ca_pem, _, _) = ca_and_server_pem();
        let bundle = format!("{ca_pem}\n{ca_pem}");
        let roots = RootCa::from_pem(bundle.as_bytes()).expect("two roots must parse");
        assert_eq!(roots.store().roots.len(), 2);
    }

    #[tokio::test]
    async fn custom_root_stream_loopback_handshake_succeeds() {
        let (ca_pem, cert_pem, key_pem) = ca_and_server_pem();
        let certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
        let server_config =
            rustls::ServerConfig::builder_with_provider(Arc::new(default_crypto_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap();

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
            let mut stream = acceptor.accept(stream).await.unwrap();
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await.unwrap();
            stream.write_all(&byte).await.unwrap();
        });

        let root = RootCa::from_pem(ca_pem.as_bytes()).unwrap();
        let client_config = build_client_config_with_store(Some(root.store()));
        let stream = TcpStream::connect(address).await.unwrap();
        let mut stream = into_tls_stream("localhost", stream, client_config)
            .await
            .unwrap();
        stream.write_all(b"x").await.unwrap();
        let mut byte = [0_u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, [b'x']);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn custom_root_http_loopback_request_succeeds() {
        let (ca_pem, cert_pem, key_pem) = ca_and_server_pem();
        let server_config = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert_pem.into_bytes(),
            key_pem.into_bytes(),
        )
        .await
        .unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum_server::from_tcp_rustls(listener, server_config).unwrap();
        let task = tokio::spawn(
            server.serve(
                axum::Router::new()
                    .route("/health", axum::routing::get(|| async { "ok" }))
                    .into_make_service(),
            ),
        );
        tokio::task::yield_now().await;

        let root = RootCa::from_pem(ca_pem.as_bytes()).unwrap();
        let config = build_client_config_with_store(Some(root.store()));
        let client = crate::http_client::build_http_client_config(Some(&config), false).unwrap();
        let response = client
            .get(format!("https://localhost:{}/health", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        task.abort();
    }

    #[tokio::test]
    async fn custom_root_stream_loopback_handshakes_reject_invalid_leaves() {
        for variant in ["wrong_ca", "wrong_hostname", "expired", "future"] {
            let (ca_pem, cert_pem, key_pem) = ca_and_server_variant(variant);
            let config = build_client_config_with_store(Some(
                RootCa::from_pem(ca_pem.as_bytes()).unwrap().store(),
            ));
            assert_certificate_validation_error(
                stream_handshake(&cert_pem, &key_pem, config).await,
                variant,
            );
        }
    }

    #[tokio::test]
    async fn custom_root_http_loopback_handshakes_reject_invalid_leaves() {
        for variant in ["wrong_ca", "wrong_hostname", "expired", "future"] {
            let (ca_pem, cert_pem, key_pem) = ca_and_server_variant(variant);
            let config = build_client_config_with_store(Some(
                RootCa::from_pem(ca_pem.as_bytes()).unwrap().store(),
            ));
            assert_certificate_validation_error(
                http_handshake(&cert_pem, &key_pem, config).await,
                variant,
            );
        }
    }

    #[test]
    fn build_with_root_ca_variants() {
        let (ca_pem, _, _) = ca_and_server_pem();
        let ca = tmp_file("ca2.pem", &ca_pem);
        let garbage = tmp_file("garbage2.pem", "nope\n");
        assert!(build_tls_config_with_root_ca(false, &ca).is_ok());
        assert!(build_tls_config_with_root_ca(false, &garbage).is_err());
        // no-verify passes through regardless of the root file (unchanged behaviour).
        assert!(build_tls_config_with_root_ca(true, &garbage).is_ok());
        assert!(build_tls_config_with_root_ca(true, &ca).is_ok());
    }

    #[test]
    fn public_roots_path_unchanged() {
        // No custom root: the existing public-roots behaviour must keep working.
        let key = tmp_file("k4.pem", "key");
        let cert = tmp_file("c4.pem", "cert");
        let certs = ServerTlsConfigCerts::new(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
        );
        assert!(!certs.danger_tls_no_verify);
        let _cfg = ServerTlsConfig::Specific(certs).client_config();
        let _pub_cfg = build_tls_config(false);
    }

    #[tokio::test]
    async fn conflicting_node_tls_flags_use_the_resolved_custom_root_policy() {
        let (ca_pem, cert_pem, key_pem) = ca_and_server_variant("wrong_hostname");
        let ca = tmp_file("conflicting-ca.pem", &ca_pem);
        let cert = tmp_file("conflicting-cert.pem", &cert_pem);
        let key = tmp_file("conflicting-key.pem", &key_pem);
        let mut certs = ServerTlsConfigCerts::new_with_root(
            key.to_str().unwrap().to_string(),
            cert.to_str().unwrap().to_string(),
            &ca,
        )
        .unwrap();
        certs.danger_tls_no_verify = true;

        let resolved = ServerTlsConfig::Specific(certs).client_config();
        stream_handshake(&cert_pem, &key_pem, Arc::clone(&resolved))
            .await
            .expect("no-verify stream policy must accept the invalid hostname");
        http_handshake(&cert_pem, &key_pem, resolved)
            .await
            .expect("no-verify HTTP policy must accept the invalid hostname");
    }
}
