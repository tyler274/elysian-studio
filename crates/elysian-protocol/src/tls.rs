//! TLS verification for cloud (WebPKI) and LAN Bambu printers (BBL CA + leaf pin + CN=serial).
//!
//! - Cloud HTTPS & Cloud MQTT use [`cloud_client_config`], verifying against system root CAs.
//! - LAN MQTT / FTPS / `:6000` / RTSPS `:322` use [`lan_pinned_client_config`], verifying the
//!   printer's `CN=<serial>` against `printer.cer` roots and/or the harvested device leaf PEM.
//! - [`lan_client_config`] stays available for TOFU bootstrap (`peek_peer_leaf`) and legacy callers.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once, OnceLock};
use std::time::Duration;

use base64::Engine;
use rsa::{BigUint, Pkcs1v15Sign, RsaPublicKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore};
use sha2::{Digest, Sha256, Sha384, Sha512};
use thiserror::Error;
use x509_parser::prelude::*;
use x509_parser::public_key::PublicKey;

use crate::credentials::{candidate_import_dirs, default_config_dir};

#[derive(Debug, Error)]
pub enum TlsError {
    #[error("tls: {0}")]
    Message(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

static INSTALL: Once = Once::new();

pub fn install_ring_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// True when the user explicitly disabled LAN TLS verification via environment variable.
pub fn lan_tls_skip_verify_env() -> bool {
    for var in ["OBN_SKIP_TLS_VERIFY", "ELYSIAN_SKIP_TLS_VERIFY"] {
        if let Ok(val) = std::env::var(var) {
            let v = val.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "1" | "true" | "yes") {
                return true;
            }
        }
    }
    false
}

/// Parse all PEM `CERTIFICATE` blocks from `pem_bytes` into DER certificates.
pub fn parse_pem_certs(pem_bytes: &[u8]) -> Vec<CertificateDer<'static>> {
    let mut out = Vec::new();
    let mut rest = pem_bytes;
    while !rest.is_empty() {
        let Some(pos) = find_subslice(rest, b"-----BEGIN ") else {
            break;
        };
        rest = &rest[pos..];
        match parse_x509_pem(rest) {
            Ok((remaining, pem)) => {
                rest = remaining;
                if pem.label.contains("CERTIFICATE") && !pem.label.contains("X509 CRL") {
                    out.push(CertificateDer::from(pem.contents));
                }
            }
            Err(_) => {
                // Skip past this header to avoid spinning on malformed blocks.
                rest = &rest[11..];
            }
        }
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Discover system root CA bundle paths for WebPKI cloud TLS verification.
fn candidate_system_ca_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(file) = std::env::var("SSL_CERT_FILE") {
        let f = file.trim();
        if !f.is_empty() {
            paths.push(PathBuf::from(f));
        }
    }
    for p in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/ssl/certs/ca-bundle.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
        "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    ] {
        paths.push(PathBuf::from(p));
    }
    paths
}

fn load_system_root_store() -> Result<RootCertStore, TlsError> {
    let mut store = RootCertStore::empty();
    for path in candidate_system_ca_paths() {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let certs = parse_pem_certs(&bytes);
        if certs.is_empty() {
            continue;
        }
        let (added, _ignored) = store.add_parsable_certificates(certs);
        if added > 0 {
            tracing::debug!(
                target: "elysian_protocol::tls",
                path = %path.display(),
                added,
                "loaded system root CAs"
            );
            break;
        }
    }
    if store.is_empty() {
        if let Ok(dir) = std::env::var("SSL_CERT_DIR") {
            load_ca_dir(&mut store, Path::new(&dir));
        }
    }
    if store.is_empty() {
        for dir in ["/etc/ssl/certs", "/system/etc/security/cacerts"] {
            load_ca_dir(&mut store, Path::new(dir));
            if !store.is_empty() {
                break;
            }
        }
    }
    if store.is_empty() {
        return Err(TlsError::Message(
            "no system root CA certificates found (set SSL_CERT_FILE)".into(),
        ));
    }
    Ok(store)
}

fn load_ca_dir(store: &mut RootCertStore, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let certs = parse_pem_certs(&bytes);
        if !certs.is_empty() {
            let _ = store.add_parsable_certificates(certs);
        }
    }
}

/// WebPKI TLS client config for public cloud HTTPS (`api.bambulab.*`) and cloud MQTT
/// (`*.mqtt.bambulab.com`). Fails closed if system root CAs cannot be loaded.
pub fn cloud_client_config() -> Result<Arc<ClientConfig>, TlsError> {
    static CLOUD_CFG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let res = CLOUD_CFG.get_or_init(|| {
        install_ring_provider();
        let roots = load_system_root_store().map_err(|e| e.to_string())?;
        let provider = rustls::crypto::ring::default_provider();
        let mut config = ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::in_memory_sessions(128);
        Ok(Arc::new(config))
    });
    match res {
        Ok(cfg) => Ok(cfg.clone()),
        Err(msg) => Err(TlsError::Message(msg.clone())),
    }
}

/// Discover Bambu's `printer.cer` CA bundle from env vars or local Studio/OBN/Elysian dirs.
pub fn discover_printer_ca_pem() -> Option<String> {
    let mut candidates = Vec::new();
    for var in ["OBN_LAN_TLS_CA_FILE", "BAMBU_PRINTER_CA_FILE"] {
        if let Ok(p) = std::env::var(var) {
            let p = p.trim();
            if !p.is_empty() {
                candidates.push(PathBuf::from(p));
            }
        }
    }
    candidates.push(default_config_dir().join("printer.cer"));
    for dir in candidate_import_dirs() {
        candidates.push(dir.join("printer.cer"));
        candidates.push(dir.join("cert/printer.cer"));
        candidates.push(dir.join("resources/cert/printer.cer"));
    }
    for path in [
        "/usr/share/BambuStudio/resources/cert/printer.cer",
        "/usr/local/share/BambuStudio/resources/cert/printer.cer",
        "/opt/BambuStudio/resources/cert/printer.cer",
    ] {
        candidates.push(PathBuf::from(path));
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join("BambuStudio/resources/cert/printer.cer"));
        }
    }
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if text.contains("BEGIN CERTIFICATE") {
                return Some(text);
            }
        }
    }
    None
}

#[derive(Debug)]
struct SkipVerify(Arc<CryptoProvider>);

impl SkipVerify {
    fn new() -> Arc<Self> {
        Arc::new(Self(Arc::new(rustls::crypto::ring::default_provider())))
    }
}

impl ServerCertVerifier for SkipVerify {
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

/// Custom LAN verifier for Bambu printers:
/// - Connects by IP, verifies leaf `CN == expected_serial` (printers omit IP/DNS SANs).
/// - Accepts exact DER match against pinned device leaf (required for N7/P2S/H2C where
///   the printer sends leaf-only without the Device CA intermediate).
/// - Otherwise verifies the RSA X.509 signature chain through peer + harvested intermediates
///   up to a trusted CA in `printer.cer`.
/// - Only allows unpinned TOFU bootstrap when neither pinned leaf nor CA anchors are available
///   and `allow_tofu_fallback` is true (or `OBN_SKIP_TLS_VERIFY=1`).
#[derive(Debug)]
struct LanPinnedVerifier {
    provider: Arc<CryptoProvider>,
    expected_serial: String,
    pinned_leaves: Vec<Vec<u8>>,
    extra_intermediates: Vec<Vec<u8>>,
    ca_certs: Vec<Vec<u8>>,
    allow_tofu_fallback: bool,
}

impl LanPinnedVerifier {
    fn verify_chain_against_cas(
        &self,
        end_entity: &[u8],
        peer_intermediates: &[CertificateDer<'_>],
    ) -> bool {
        if self.ca_certs.is_empty() {
            return false;
        }
        let Ok((_, leaf)) = parse_x509_certificate(end_entity) else {
            return false;
        };
        let mut pool: Vec<&[u8]> = Vec::new();
        for c in peer_intermediates {
            pool.push(c.as_ref());
        }
        for c in &self.extra_intermediates {
            pool.push(c.as_slice());
        }
        verify_cert_to_roots(&leaf, &pool, &self.ca_certs, 4)
    }
}

fn verify_cert_to_roots(
    cert: &X509Certificate<'_>,
    intermediates: &[&[u8]],
    roots: &[Vec<u8>],
    depth_left: usize,
) -> bool {
    // 1. Check direct signature by any trusted root CA.
    for root_der in roots {
        if let Ok((_, root)) = parse_x509_certificate(root_der) {
            if cert.issuer() == root.subject() && verify_x509_rsa_sig(cert, &root) {
                return true;
            }
        }
    }
    if depth_left == 0 {
        return false;
    }
    // 2. Try chaining through an intermediate CA.
    for inter_der in intermediates {
        let Ok((_, inter)) = parse_x509_certificate(inter_der) else {
            continue;
        };
        if inter.subject() == cert.subject() {
            continue;
        }
        if cert.issuer() == inter.subject()
            && inter.is_ca()
            && verify_x509_rsa_sig(cert, &inter)
            && verify_cert_to_roots(&inter, intermediates, roots, depth_left - 1)
        {
            return true;
        }
    }
    false
}

/// Verify `cert`'s signature using `issuer`'s RSA public key (PKCS#1 v1.5 SHA-256/384/512).
fn verify_x509_rsa_sig(cert: &X509Certificate<'_>, issuer: &X509Certificate<'_>) -> bool {
    let Ok(PublicKey::RSA(rsa_pk)) = issuer.public_key().parsed() else {
        return false;
    };
    let n = BigUint::from_bytes_be(rsa_pk.modulus);
    let e = BigUint::from_bytes_be(rsa_pk.exponent);
    let Ok(pub_key) = RsaPublicKey::new(n, e) else {
        return false;
    };
    let tbs = cert.tbs_certificate.as_ref();
    let sig = cert.signature_value.as_ref();
    let alg = cert.signature_algorithm.algorithm.to_id_string();
    match alg.as_str() {
        // sha256WithRSAEncryption
        "1.2.840.113549.1.1.11" => {
            let digest = Sha256::digest(tbs);
            pub_key
                .verify(Pkcs1v15Sign::new::<Sha256>(), &digest, sig)
                .is_ok()
        }
        // sha384WithRSAEncryption
        "1.2.840.113549.1.1.12" => {
            let digest = Sha384::digest(tbs);
            pub_key
                .verify(Pkcs1v15Sign::new::<Sha384>(), &digest, sig)
                .is_ok()
        }
        // sha512WithRSAEncryption
        "1.2.840.113549.1.1.13" => {
            let digest = Sha512::digest(tbs);
            pub_key
                .verify(Pkcs1v15Sign::new::<Sha512>(), &digest, sig)
                .is_ok()
        }
        _ => false,
    }
}

impl ServerCertVerifier for LanPinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if lan_tls_skip_verify_env() {
            return Ok(ServerCertVerified::assertion());
        }

        // 1. Always verify CN == expected_serial when a serial is known.
        if !self.expected_serial.is_empty() {
            let cn = cert_common_name(end_entity.as_ref()).map_err(|_| {
                rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
            })?;
            if !cn.eq_ignore_ascii_case(&self.expected_serial) {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForName,
                ));
            }
        }

        // 2. Exact pinned leaf DER match (handles leaf-only N7/P2S/H2C printers).
        if self
            .pinned_leaves
            .iter()
            .any(|pin| pin.as_slice() == end_entity.as_ref())
        {
            return Ok(ServerCertVerified::assertion());
        }

        // 3. Chain verification against Bambu printer.cer roots + harvested intermediates.
        if self.verify_chain_against_cas(end_entity.as_ref(), intermediates) {
            return Ok(ServerCertVerified::assertion());
        }

        // 4. Bootstrap fallback ONLY when no pinned leaf is harvested yet and explicitly permitted.
        if self.allow_tofu_fallback && self.pinned_leaves.is_empty() {
            tracing::debug!(
                target: "elysian_protocol::tls",
                serial = %self.expected_serial,
                "LAN TLS unpinned TOFU bootstrap (no harvested device cert yet)"
            );
            return Ok(ServerCertVerified::assertion());
        }

        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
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
            &self.provider.signature_verification_algorithms,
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
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// LAN TLS client config verifying `CN=<serial>` against discovered `printer.cer` roots
/// and/or `pinned_leaf` (device certificate PEM harvested via `app_cert_install` or TOFU).
///
/// When `pinned_leaf` is `None` (not yet harvested), permits bootstrap TOFU after verifying
/// `CN=<serial>` if `serial` is non-empty; once `pinned_leaf` is provided, verification is strict.
pub fn lan_pinned_client_config(
    serial: &str,
    pinned_leaf: Option<&str>,
) -> Result<Arc<ClientConfig>, TlsError> {
    let ca_pem = discover_printer_ca_pem();
    lan_pinned_client_config_with_ca(
        serial,
        pinned_leaf,
        ca_pem.as_deref(),
        pinned_leaf.is_none(),
    )
}

/// Strict/explicit LAN TLS config with caller-provided `ca_pem` and TOFU toggle.
pub fn lan_pinned_client_config_with_ca(
    serial: &str,
    pinned_leaf: Option<&str>,
    ca_pem: Option<&str>,
    allow_tofu_fallback: bool,
) -> Result<Arc<ClientConfig>, TlsError> {
    install_ring_provider();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut pinned_leaves = Vec::new();
    let mut extra_intermediates = Vec::new();
    if let Some(pem) = pinned_leaf {
        let certs = parse_pem_certs(pem.as_bytes());
        for (i, cert) in certs.into_iter().enumerate() {
            if i == 0 {
                pinned_leaves.push(cert.as_ref().to_vec());
            } else {
                // Additional PEM blocks (e.g. H2C Device CA in app_cert_install reply).
                extra_intermediates.push(cert.as_ref().to_vec());
            }
        }
    }
    let ca_certs = ca_pem
        .map(|pem| {
            parse_pem_certs(pem.as_bytes())
                .into_iter()
                .map(|c| c.as_ref().to_vec())
                .collect()
        })
        .unwrap_or_default();

    let verifier = Arc::new(LanPinnedVerifier {
        provider: provider.clone(),
        expected_serial: serial.trim().to_string(),
        pinned_leaves,
        extra_intermediates,
        ca_certs,
        allow_tofu_fallback,
    });
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| TlsError::Message(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::in_memory_sessions(128);
    Ok(Arc::new(config))
}

/// rustls client config that accepts the printer's self-signed certificate (TOFU / legacy).
pub fn lan_client_config() -> Result<Arc<ClientConfig>, TlsError> {
    install_ring_provider();
    let provider = rustls::crypto::ring::default_provider();
    let mut config = ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|err| TlsError::Message(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(SkipVerify::new())
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::in_memory_sessions(128);
    Ok(Arc::new(config))
}

pub fn server_name(host: &str) -> Result<ServerName<'static>, TlsError> {
    ServerName::try_from(host.to_string())
        .map_err(|err| TlsError::Message(format!("server name {host}: {err}")))
}

/// Handshake MQTT/FTPS and return the leaf certificate CN (usually the serial).
pub fn peek_peer_cn(host: &str, port: u16) -> Result<String, TlsError> {
    Ok(peek_peer_leaf(host, port)?.cn)
}

#[derive(Debug, Clone)]
pub struct PeerLeaf {
    pub cn: String,
    pub pem: String,
}

/// TLS TOFU: leaf PEM used for `url_enc` / `param_enc` (device-cert public key).
pub fn peek_peer_leaf(host: &str, port: u16) -> Result<PeerLeaf, TlsError> {
    peek_peer_leaf_with_timeout(host, port, Duration::from_secs(8))
}

/// Like [`peek_peer_leaf`], but bounds TCP connect and TLS handshake IO by `timeout`.
pub fn peek_peer_leaf_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<PeerLeaf, TlsError> {
    let config = lan_client_config()?;
    let name = server_name(host)?;
    let mut tcp = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        TcpStream::connect_timeout(&std::net::SocketAddr::new(ip, port), timeout)?
    } else {
        TcpStream::connect((host, port))?
    };
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let mut conn =
        ClientConnection::new(config, name).map_err(|err| TlsError::Message(err.to_string()))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)
            .map_err(|err| TlsError::Message(err.to_string()))?;
    }
    let der = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or_else(|| TlsError::Message("no peer certificate".into()))?;
    let cn = cert_common_name(der.as_ref())?;
    Ok(PeerLeaf {
        cn,
        pem: der_to_pem(der.as_ref()),
    })
}

/// True when the X.509 DER certificate issuer mentions Bambu Lab / BBL.
pub(crate) fn cert_issuer_is_bambu(pem: &str) -> bool {
    for der in parse_pem_certs(pem.as_bytes()) {
        if let Ok((_, cert)) = parse_x509_certificate(der.as_ref()) {
            let issuer = cert.issuer().to_string().to_ascii_lowercase();
            if issuer.contains("bambu") || issuer.contains("bbl") {
                return true;
            }
        }
    }
    false
}

pub fn der_to_pem(der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

pub fn cert_common_name(der: &[u8]) -> Result<String, TlsError> {
    let (_, cert) = parse_x509_certificate(der)
        .map_err(|err| TlsError::Message(format!("peer x509: {err}")))?;
    for rdn in cert.subject().iter_rdn() {
        for attr in rdn.iter() {
            if attr.attr_type().to_id_string() == "2.5.4.3" {
                if let Ok(cn) = attr.as_str() {
                    if !cn.is_empty() {
                        return Ok(cn.to_string());
                    }
                }
            }
        }
    }
    Err(TlsError::Message("peer certificate has no CN".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_leaf_der() -> CertificateDer<'static> {
        let pem = include_str!("../tests/fixtures/test_slicer_cert.pem");
        parse_pem_certs(pem.as_bytes())
            .into_iter()
            .next()
            .expect("test cert")
    }

    #[test]
    fn cloud_client_config_loads_system_roots() {
        let cfg = cloud_client_config().expect("system root CAs must load on host");
        assert!(Arc::strong_count(&cfg) >= 1);
    }

    #[test]
    fn lan_pinned_verifier_accepts_matching_leaf_and_cn() {
        let pem = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let leaf = test_leaf_der();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = LanPinnedVerifier {
            provider,
            expected_serial: "bambu-studio-rs-test".into(),
            pinned_leaves: vec![leaf.as_ref().to_vec()],
            extra_intermediates: Vec::new(),
            ca_certs: Vec::new(),
            allow_tofu_fallback: false,
        };
        let sn = server_name("192.168.1.50").unwrap();
        assert!(verifier
            .verify_server_cert(&leaf, &[], &sn, &[], UnixTime::now())
            .is_ok());
        assert_eq!(parse_pem_certs(pem.as_bytes()).len(), 1);
    }

    #[test]
    fn lan_pinned_verifier_rejects_wrong_serial_cn() {
        let leaf = test_leaf_der();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = LanPinnedVerifier {
            provider,
            expected_serial: "31B000000000001".into(),
            pinned_leaves: vec![leaf.as_ref().to_vec()],
            extra_intermediates: Vec::new(),
            ca_certs: Vec::new(),
            allow_tofu_fallback: false,
        };
        let sn = server_name("192.168.1.50").unwrap();
        let err = verifier
            .verify_server_cert(&leaf, &[], &sn, &[], UnixTime::now())
            .unwrap_err();
        assert!(matches!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName)
        ));
    }

    #[test]
    fn lan_pinned_verifier_rejects_unpinned_unknown_issuer() {
        let leaf = test_leaf_der();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = LanPinnedVerifier {
            provider,
            expected_serial: "bambu-studio-rs-test".into(),
            pinned_leaves: vec![vec![0x30, 0x00]],
            extra_intermediates: Vec::new(),
            ca_certs: Vec::new(),
            allow_tofu_fallback: false,
        };
        let sn = server_name("192.168.1.50").unwrap();
        let err = verifier
            .verify_server_cert(&leaf, &[], &sn, &[], UnixTime::now())
            .unwrap_err();
        assert!(matches!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)
        ));
    }

    #[test]
    fn lan_pinned_verifier_accepts_self_signed_when_in_ca_bundle() {
        let leaf = test_leaf_der();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = LanPinnedVerifier {
            provider,
            expected_serial: "bambu-studio-rs-test".into(),
            pinned_leaves: Vec::new(),
            extra_intermediates: Vec::new(),
            ca_certs: vec![leaf.as_ref().to_vec()],
            allow_tofu_fallback: false,
        };
        let sn = server_name("192.168.1.50").unwrap();
        assert!(verifier
            .verify_server_cert(&leaf, &[], &sn, &[], UnixTime::now())
            .is_ok());
    }
}
