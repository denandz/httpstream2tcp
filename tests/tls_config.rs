//! Integration tests for `httpstream2tcp::build_tls_config`.

use httpstream2tcp::build_tls_config;
use rustls::server::ServerConnection;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

/// A `ServerConfig` built from a matching cert+key must be usable: this fails
/// if the key does not correspond to the certificate.
fn assert_config_usable(config: rustls::ServerConfig) {
    assert!(ServerConnection::new(Arc::new(config)).is_ok());
}

const CERT_PEM: &str = include_str!("fixtures/selfsigned.pem");
const KEY_PEM: &str = include_str!("fixtures/selfsigned.key");

/// Write `contents` to a uniquely-named temp file, returning its path.
/// The file is removed when the returned value is dropped.
struct TempPem(PathBuf);

impl TempPem {
    fn new(name: &str, contents: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "httpstream2tcp-test-{}-{}.pem",
            name,
            std::process::id()
        ));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempPem {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn combined(cert: &str, key: &str) -> String {
    format!("{cert}{key}")
}

#[test]
fn builds_config_from_separate_cert_and_key() {
    let cert = TempPem::new("cert", CERT_PEM);
    let key = TempPem::new("key", KEY_PEM);

    let config = build_tls_config(Some(cert.path()), Some(key.path()), None).unwrap();
    assert_config_usable(config);
}

#[test]
fn builds_config_from_combined_certkey_file() {
    let cert = TempPem::new("combined", &combined(CERT_PEM, KEY_PEM));

    let config = build_tls_config(None, None, Some(cert.path())).unwrap();
    assert_config_usable(config);
}

#[test]
fn errors_when_no_tls_arguments_given() {
    let err = build_tls_config(None, None, None).unwrap_err();
    assert!(
        err.to_string().contains("no TLS configuration provided"),
        "unexpected error: {err}"
    );
}

#[test]
fn errors_when_cert_file_missing() {
    let key = TempPem::new("missing-key", KEY_PEM);
    let err = build_tls_config(
        Some(&PathBuf::from("/nonexistent/cert.pem")),
        Some(key.path()),
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("failed to open"),
        "unexpected: {err}"
    );
}

#[test]
fn errors_when_key_file_missing() {
    let cert = TempPem::new("missing-cert", CERT_PEM);
    let err = build_tls_config(
        Some(cert.path()),
        Some(&PathBuf::from("/nonexistent/key.pem")),
        None,
    )
    .unwrap_err();
    // rustls-pki-types reports missing key files via its own message.
    assert!(!err.to_string().is_empty());
}

#[test]
fn errors_on_garbage_cert_file() {
    // No PEM blocks at all: the iterator yields nothing, so the config
    // build fails with "no certificate found".
    let cert = TempPem::new("garbage", "this is not a PEM file\n");
    let key = TempPem::new("garbage-key", KEY_PEM);
    let err = build_tls_config(Some(cert.path()), Some(key.path()), None).unwrap_err();
    assert!(
        err.to_string().contains("no certificate found"),
        "unexpected error: {err}"
    );
}

#[test]
fn errors_on_malformed_pem_block() {
    // A certificate block with invalid base64 body: this must fail parsing.
    let cert = TempPem::new(
        "malformed",
        "-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n",
    );
    let key = TempPem::new("malformed-key", KEY_PEM);
    let err = build_tls_config(Some(cert.path()), Some(key.path()), None).unwrap_err();
    assert!(
        err.to_string().contains("failed to parse certificates"),
        "unexpected error: {err}"
    );
}

#[test]
fn errors_when_cert_file_contains_no_certificates() {
    // A valid key in the "cert" file position: no X509 blocks at all.
    let cert = TempPem::new("key-as-cert", KEY_PEM);
    let key = TempPem::new("key-as-cert-key", KEY_PEM);
    let err = build_tls_config(Some(cert.path()), Some(key.path()), None).unwrap_err();
    assert!(
        err.to_string().contains("no certificate found"),
        "unexpected error: {err}"
    );
}
