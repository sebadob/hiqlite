use crate::Error;
use crate::tls::RootCa;
use rustls::ClientConfig;
use std::sync::Arc;
use std::time::Duration;

// not really dead code
// It will be used in any (real) scenario. This is only to get rid of a warning during some
// `clippy` checks.
#[allow(dead_code)]
pub fn build_http_client_config(
    tls_config: Option<&Arc<ClientConfig>>,
    tls_no_verify: bool,
) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .http2_prior_knowledge()
        .tls_danger_accept_invalid_certs(tls_no_verify)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(30));

    if let Some(config) = tls_config {
        let mut config = (**config).clone();
        config.alpn_protocols = vec![b"h2".to_vec()];
        builder = builder.tls_backend_preconfigured(config);
    } else {
        #[cfg(feature = "webpki-roots")]
        {
            builder = builder.tls_certs_merge(
                webpki_root_certs::TLS_SERVER_ROOT_CERTS
                    .iter()
                    .map(|c| reqwest::Certificate::from_der(c).unwrap()),
            );
        }
    }

    builder
        .build()
        .map_err(|error| Error::Config(format!("Cannot build HTTP client: {error}").into()))
}

/// Build the legacy HTTP client used by unrelated internal maintenance paths.
#[allow(dead_code)]
pub fn build_http_client(tls_no_verify: bool) -> reqwest::Client {
    build_http_client_config(None, tls_no_verify).expect("valid HTTP client configuration")
}

/// Build an HTTP client from an in-memory custom-root bundle.
pub fn build_http_client_with_root(
    tls_no_verify: bool,
    root_pem: Option<&[u8]>,
) -> Result<reqwest::Client, Error> {
    let tls_config = root_pem
        .map(RootCa::from_pem)
        .transpose()?
        .map(|root| crate::tls::build_client_config_for_root(&root));
    build_http_client_config(tls_config.as_ref(), tls_no_verify)
}
