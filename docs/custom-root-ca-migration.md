# Custom Root CA Migration

The custom-root client API is a breaking change from the original PR
prototype. `Client::remote` now takes one `tls::RemoteClientTls` value instead
of separate `tls` and `tls_no_verify` booleans. The removed path-based
`remote_with_root_ca` constructor must be migrated by loading the root PEM at
the caller boundary and passing a parsed `tls::RootCa`:

```rust
let root = hiqlite::tls::RootCa::from_pem(&std::fs::read("roots.pem")?)?;
let client = hiqlite::Client::remote(
    nodes,
    hiqlite::tls::RemoteClientTls::CustomRoot(root),
    api_secret,
    false,
    None,
)
.await?;
```

Use `RemoteClientTls::Plaintext` for an unencrypted client,
`RemoteClientTls::PublicRoots` for normal certificate verification, and
`RemoteClientTls::NoVerify` only for an intentional trust-all test or legacy
deployment. `RemoteClientTls::Config` accepts a caller-owned rustls
configuration and uses that verifier for both stream and HTTP clients.

Custom roots replace public roots. Hostname, SAN, and certificate validity
checks remain enabled. The root PEM is parsed before the async remote client is
created; callers should perform file I/O before entering async construction.

`ServerTlsConfigCerts` now has the optional `root_ca` field. Existing complete
struct literals must initialize it with `None`; struct-update expressions from
an existing value continue to work. A custom root and `danger_tls_no_verify`
must not be treated as independent policies: the resolved client configuration
is authoritative for streams, initialization, membership, management, proxy,
and shutdown requests.
