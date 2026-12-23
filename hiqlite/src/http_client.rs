use crate::Error;
use std::time::Duration;

// not really dead code
// It will be used in any (real) scenario. This is only to get rid of a warning during some
// `clippy` checks.
#[allow(dead_code)]
pub fn build_http_client(tls_no_verify: bool) -> reqwest::Client {
    #[allow(unused_mut)]
    let mut builder = reqwest::Client::builder()
        .http2_prior_knowledge()
        .tls_danger_accept_invalid_certs(tls_no_verify)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(30));

    #[cfg(feature = "webpki-roots")]
    {
        builder = builder.tls_certs_merge(
            webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|c| reqwest::Certificate::from_der(c).unwrap()),
        );
    }

    builder.build().unwrap()
}

/// Like [`build_http_client`], but trusts a custom root CA (PEM) in addition to the default roots,
/// so the reqwest HTTP-client path (init/membership, management, remote API) verifies against the
/// same trust anchor as the stream/API client path. Hostname/SAN/time validation is reqwest/rustls
/// default and unchanged; `tls_no_verify` keeps its existing meaning. A malformed or empty trust
/// anchor fails closed instead of silently downgrading.
///
/// # Errors
///
/// [`Error::Config`] when `root_pem` is supplied but contains no parsable PEM certificate, or the
/// client cannot be built.
pub fn build_http_client_with_root(
    tls_no_verify: bool,
    root_pem: Option<&[u8]>,
) -> Result<reqwest::Client, Error> {
    #[allow(unused_mut)]
    let mut builder = reqwest::Client::builder()
        .http2_prior_knowledge()
        .tls_danger_accept_invalid_certs(tls_no_verify)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(30));

    if let Some(pem) = root_pem {
        // Consistent trust scope with the stream/API path: trust ONLY the supplied custom root,
        // never the custom root plus the built-in public roots. `tls_certs_only` replaces the
        // built-in roots so a private trust configuration does not silently broaden trust to
        // public CAs.
        let text = std::string::String::from_utf8_lossy(pem);
        let mut certs: Vec<reqwest::Certificate> = Vec::new();
        let mut rest = &text[..];
        while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
            let after_begin = &rest[start..];
            let Some(end_rel) = after_begin.find("-----END CERTIFICATE-----") else {
                return Err(Error::Config(
                    "TLS root CA contains an unterminated PEM certificate".into(),
                ));
            };
            let end_abs = end_rel + "-----END CERTIFICATE-----".len();
            let section = &after_begin[..end_abs];
            match reqwest::Certificate::from_pem(section.as_bytes()) {
                Ok(cert) => certs.push(cert),
                Err(e) => {
                    return Err(Error::Config(
                        format!("Cannot parse PEM certificate in TLS root CA: {e}").into(),
                    ));
                }
            }
            rest = &after_begin[end_abs..];
        }
        if certs.is_empty() {
            return Err(Error::Config(
                "TLS root CA contains no PEM certificates".into(),
            ));
        }
        builder = builder.tls_certs_only(certs);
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
        .map_err(|e| Error::Config(format!("Cannot build HTTP client: {e}").into()))
}
