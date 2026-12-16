//! MQTT command signing & HTTP PoP matching ClusterM/open-bamboo-networking `signing.cpp`.
//!
//! MQTT envelope:
//! `{"header":{"cert_id","payload_len","sign_alg":"RSA_SHA256","sign_string","sign_ver":"v1.0"},"<family>":{...}[,<siblings>]}`
//! where `<family>` is `"print"`, `"upgrade"`, or `"liveview"` (`"command":"prepare"` only).
//!
//! HTTP PoP (`x-bbl-device-security-sign`):
//! Raw RSA PKCS#1 v1.5 private-key signature (no hash / no DigestInfo) over the
//! 13-digit Unix millisecond timestamp string.

use base64::Engine;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::{BigUint, Pkcs1v15Encrypt, RsaPrivateKey, RsaPublicKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use x509_parser::prelude::*;
use x509_parser::public_key::PublicKey;

use crate::credentials::SlicerCredentials;

#[derive(Debug, Error)]
pub enum SigningError {
    #[error("no slicer_key.pem loaded")]
    MissingKey,
    #[error("rsa: {0}")]
    Rsa(String),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Message(String),
}

pub fn load_private_key(pem: &str) -> Result<RsaPrivateKey, SigningError> {
    RsaPrivateKey::from_pkcs8_pem(pem)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(pem))
        .map_err(|err| SigningError::Rsa(err.to_string()))
}

/// Format an X.509 ASN.1 serial integer matching OpenSSL `BN_bn2hex` (lowercase,
/// even length, stripping any ASN.1 positive-integer leading `0x00` sign byte).
pub(crate) fn format_serial_hex_lower(raw_serial: &[u8]) -> String {
    let trimmed = match raw_serial.iter().position(|&b| b != 0) {
        Some(idx) => &raw_serial[idx..],
        None => &[0u8][..],
    };
    let mut out = String::with_capacity(trimmed.len() * 2);
    for b in trimmed {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn cert_serial_and_issuer(cert_pem: &str) -> Result<(String, String), SigningError> {
    let (_, pem) = parse_x509_pem(cert_pem.as_bytes())
        .map_err(|err| SigningError::Message(format!("cert pem: {err}")))?;
    let (_, cert) = parse_x509_certificate(&pem.contents)
        .map_err(|err| SigningError::Message(format!("x509: {err}")))?;
    let serial = format_serial_hex_lower(cert.raw_serial());
    Ok((serial, rfc2253_name(cert.issuer())))
}

/// MQTT `cert_id` = lowercase hex serial + issuer RFC2253, no separator.
pub fn slicer_cert_id(cert_pem: &str) -> Result<String, SigningError> {
    let (serial, issuer) = cert_serial_and_issuer(cert_pem)?;
    Ok(serial + &issuer)
}

/// ClusterM #47 HTTP `x-bbl-app-certification-id` = `issuer + ":" + serial.lower()`.
pub fn http_app_certification_id(cert_pem: &str) -> Result<String, SigningError> {
    let (serial, issuer) = cert_serial_and_issuer(cert_pem)?;
    Ok(format!("{issuer}:{serial}"))
}

/// Raw RSA PKCS#1 v1.5 private-key signature over `data` (NO hash, NO DigestInfo):
/// block format `00 01 FF..FF 00 || data`, Base64-encoded.
/// Matches OBN `rsa_pkcs1_sign_raw_b64` (`EVP_PKEY_sign` + `RSA_PKCS1_PADDING`).
pub fn rsa_pkcs1_sign_raw_b64(key: &RsaPrivateKey, data: &[u8]) -> Result<String, SigningError> {
    let sig = key
        .sign(rsa::Pkcs1v15Sign::new_unprefixed(), data)
        .map_err(|err| SigningError::Rsa(err.to_string()))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sig))
}

/// `x-bbl-device-security-sign` = Base64 raw RSA PKCS#1 v1.5 signature (no hash)
/// of the 13-digit UTF-8 Unix millisecond timestamp string.
pub fn http_device_security_sign(key_pem: &str, unix_ms: u64) -> Result<String, SigningError> {
    let key = load_private_key(key_pem)?;
    rsa_pkcs1_sign_raw_b64(&key, unix_ms.to_string().as_bytes())
}

/// Plugin HTTP command-security headers when slicer cert/key are present.
pub fn http_security_headers(
    creds: &SlicerCredentials,
    unix_ms: u64,
) -> Result<Vec<(&'static str, String)>, SigningError> {
    let cert = creds
        .cert_pem
        .as_deref()
        .ok_or_else(|| SigningError::Message("no slicer_cert.pem loaded".into()))?;
    let key = creds.key_pem.as_deref().ok_or(SigningError::MissingKey)?;
    Ok(vec![
        (
            "x-bbl-app-certification-id",
            http_app_certification_id(cert)?,
        ),
        (
            "x-bbl-device-security-sign",
            http_device_security_sign(key, unix_ms)?,
        ),
    ])
}

/// RFC 2253 / OpenSSL `XN_FLAG_RFC2253` Distinguished Name serialization:
/// reverses the DER RDN sequence and escapes RFC 2253 special characters.
fn rfc2253_name(name: &x509_parser::x509::X509Name<'_>) -> String {
    let rdns: Vec<_> = name.iter_rdn().collect();
    rdns.into_iter()
        .rev()
        .map(|rdn| {
            rdn.iter()
                .map(|attr| {
                    let oid = attr.attr_type().to_id_string();
                    let tag = match oid.as_str() {
                        "2.5.4.3" => "CN",
                        "2.5.4.6" => "C",
                        "2.5.4.10" => "O",
                        "2.5.4.11" => "OU",
                        "2.5.4.7" => "L",
                        "2.5.4.8" => "ST",
                        "2.5.4.9" => "STREET",
                        "0.9.2342.19200300.100.1.25" => "DC",
                        "0.9.2342.19200300.100.1.1" => "UID",
                        _ => oid.as_str(),
                    };
                    let val = attr
                        .as_str()
                        .map(rfc2253_escape)
                        .unwrap_or_else(|_| String::new());
                    format!("{tag}={val}")
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn rfc2253_escape(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let chars: Vec<char> = val.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let is_leading_special = i == 0 && (c == ' ' || c == '#');
        let is_trailing_space = i + 1 == chars.len() && c == ' ';
        let is_special = matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';');
        if is_leading_special || is_trailing_space || is_special {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub fn rsa_sha256_sign_b64(key: &RsaPrivateKey, data: &[u8]) -> Result<String, SigningError> {
    let hash = Sha256::digest(data);
    // DigestInfo prefix for SHA-256 (RFC 8017).
    let mut digest_info = vec![
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ];
    digest_info.extend_from_slice(&hash);
    let sig = key
        .sign(rsa::Pkcs1v15Sign::new_unprefixed(), &digest_info)
        .map_err(|err| SigningError::Rsa(err.to_string()))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sig))
}

pub fn public_key_from_cert_pem(pem: &str) -> Result<RsaPublicKey, SigningError> {
    let mut rest = pem.as_bytes();
    while !rest.is_empty() {
        let (remaining, pem) = parse_x509_pem(rest)
            .map_err(|err| SigningError::Message(format!("cert pem: {err}")))?;
        rest = remaining;
        if !pem.label.contains("CERTIFICATE") {
            continue;
        }
        let (_, cert) = parse_x509_certificate(&pem.contents)
            .map_err(|err| SigningError::Message(format!("x509: {err}")))?;
        match cert.public_key().parsed() {
            Ok(PublicKey::RSA(rsa)) => {
                let n = BigUint::from_bytes_be(rsa.modulus);
                let e = BigUint::from_bytes_be(rsa.exponent);
                return RsaPublicKey::new(n, e).map_err(|err| SigningError::Rsa(err.to_string()));
            }
            Ok(_) => continue,
            Err(err) => return Err(SigningError::Message(format!("public key: {err}"))),
        }
    }
    Err(SigningError::Message(
        "no RSA certificate in device cert PEM".into(),
    ))
}

/// ClusterM `EncryptField`: PKCS#1 v1.5 blocks of `key_len - 11` bytes, concatenated, Base64.
pub fn encrypt_field(pub_key: &RsaPublicKey, plaintext: &[u8]) -> Result<String, SigningError> {
    let max_pt = pub_key.size().saturating_sub(11);
    if max_pt == 0 {
        return Err(SigningError::Rsa("RSA key too small".into()));
    }
    let mut rng = rand::rngs::OsRng;
    let mut out = Vec::new();
    for chunk in plaintext.chunks(max_pt) {
        let block = pub_key
            .encrypt(&mut rng, Pkcs1v15Encrypt, chunk)
            .map_err(|err| SigningError::Rsa(err.to_string()))?;
        out.extend_from_slice(&block);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(out))
}

/// Returns the privileged family key to sign under (`"print"`, `"upgrade"`, or
/// `"liveview"` for `"command":"prepare"` only). Matches OBN `signable_root_key`.
fn signable_root_key_from_value(root: &Map<String, Value>) -> Option<&'static str> {
    if root.get("print").is_some_and(Value::is_object) {
        return Some("print");
    }
    if root.get("upgrade").is_some_and(Value::is_object) {
        return Some("upgrade");
    }
    if let Some(lv) = root.get("liveview").and_then(Value::as_object) {
        if lv.get("command").and_then(Value::as_str) == Some("prepare") {
            return Some("liveview");
        }
    }
    None
}

/// True when `payload_json` belongs to a privileged MQTT family (`print`, `upgrade`,
/// or `liveview.prepare`) that requires signing on secured firmware.
pub fn is_signable_payload(payload_json: &str) -> bool {
    serde_json::from_str::<Value>(payload_json)
        .ok()
        .and_then(|v| v.as_object().and_then(signable_root_key_from_value))
        .is_some()
}

/// True when `payload_json` is signable and `creds` holds a signing key.
pub fn would_sign(payload_json: &str, creds: &SlicerCredentials) -> bool {
    creds.can_sign() && is_signable_payload(payload_json)
}

/// Sign a privileged MQTT payload (`print`, `upgrade`, `liveview.prepare`).
/// Unprivileged payloads (`info`, `pushing`, `system`, `security`, `liveview.stop`) pass through unchanged.
pub fn maybe_sign(payload_json: &str, creds: &SlicerCredentials) -> Result<String, SigningError> {
    maybe_sign_ex(payload_json, creds, None, false)
}

/// Sign a privileged MQTT payload (`print`, `upgrade`, `liveview.prepare`), encrypting
/// sensitive fields (`url`→`url_enc`, `param`→`param_enc`, `ttcode`→`ttcode_enc`)
/// when `secured` (`fun` bit 29 set, Developer Mode **off**) and `device_cert_pem` is available.
///
/// Preserves trailing top-level siblings (e.g. `user_id`) in both the signed pre-image
/// and the emitted wire envelope so `payload_len == signed_bytes == wire_bytes`.
pub fn maybe_sign_ex(
    payload_json: &str,
    creds: &SlicerCredentials,
    device_cert_pem: Option<&str>,
    secured: bool,
) -> Result<String, SigningError> {
    let Ok(mut root_val) = serde_json::from_str::<Value>(payload_json) else {
        return Ok(payload_json.to_string());
    };
    let Some(root_map) = root_val.as_object_mut() else {
        return Ok(payload_json.to_string());
    };
    let Some(root_key) = signable_root_key_from_value(root_map) else {
        return Ok(payload_json.to_string());
    };
    let Some(key_pem) = creds.key_pem.as_deref() else {
        return Ok(payload_json.to_string());
    };
    let key = load_private_key(key_pem)?;

    // Drop any caller-supplied "header" (ours is emitted fresh and excluded from pre-image).
    root_map.remove("header");

    let mut cmd_val = root_map
        .remove(root_key)
        .ok_or_else(|| SigningError::Message("missing signable root object".into()))?;
    if let Some(obj) = cmd_val.as_object_mut() {
        encrypt_command_fields(obj, device_cert_pem, secured)?;
    }

    let cmd_dump = serde_json::to_string(&cmd_val)?;

    // Preserve any trailing top-level siblings (e.g. "user_id") after the family key.
    let mut siblings = String::new();
    for (k, v) in root_map.iter() {
        siblings.push(',');
        siblings.push_str(&serde_json::to_string(k)?);
        siblings.push(':');
        siblings.push_str(&serde_json::to_string(v)?);
    }

    let body = format!("{cmd_dump}{siblings}");
    let to_sign = format!("{{\"{root_key}\":{body}}}");
    let cert_id = creds
        .cert_pem
        .as_deref()
        .map(slicer_cert_id)
        .transpose()?
        .unwrap_or_default();
    let sig = rsa_sha256_sign_b64(&key, to_sign.as_bytes())?;
    Ok(format!(
        "{{\"header\":{{\"cert_id\":\"{}\",\"payload_len\":{},\"sign_alg\":\"RSA_SHA256\",\"sign_string\":\"{}\",\"sign_ver\":\"v1.0\"}},\"{root_key}\":{body}}}",
        json_escape(&cert_id),
        to_sign.len(),
        json_escape(&sig)
    ))
}

fn encrypted_field_for(command: &str) -> Option<&'static str> {
    match command {
        "project_file" => Some("url"),
        "gcode_line" => Some("param"),
        "prepare" => Some("ttcode"),
        _ => None,
    }
}

fn encrypt_command_fields(
    obj: &mut Map<String, Value>,
    device_cert_pem: Option<&str>,
    secured: bool,
) -> Result<(), SigningError> {
    if !secured {
        return Ok(());
    }
    let command = obj.get("command").and_then(Value::as_str).unwrap_or("");
    let Some(field) = encrypted_field_for(command) else {
        return Ok(());
    };
    let enc_key = format!("{field}_enc");
    if obj.contains_key(&enc_key) {
        // Idempotent: already encrypted. Ensure cleartext is absent in secured mode.
        obj.remove(field);
        return Ok(());
    }
    let Some(plain) = obj.get(field).and_then(Value::as_str).map(str::to_string) else {
        return Ok(());
    };
    let Some(pem) = device_cert_pem else {
        return Err(SigningError::Message(format!(
            "secured mode requires device certificate to encrypt `{field}` for command `{command}`"
        )));
    };
    let pub_key = public_key_from_cert_pem(pem)?;
    let enc = encrypt_field(&pub_key, plain.as_bytes())?;
    obj.remove(field);
    obj.insert(enc_key, Value::String(enc));
    Ok(())
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_creds() -> SlicerCredentials {
        SlicerCredentials {
            cert_pem: Some(include_str!("../tests/fixtures/test_slicer_cert.pem").into()),
            key_pem: Some(include_str!("../tests/fixtures/test_slicer_key.pem").into()),
            crl_pem: None,
            ..SlicerCredentials::default()
        }
    }

    #[test]
    fn cert_id_matches_openssl_serial_and_issuer() {
        let pem = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let id = slicer_cert_id(pem).unwrap();
        assert_eq!(
            id,
            "13f91456aea791109e924ace8665c02bdad93045C=US,O=Test,CN=bambu-studio-rs-test"
        );
    }

    #[test]
    fn serial_hex_strips_asn1_sign_padding() {
        // High bit set in DER INTEGER: ASN.1 prepends 0x00, OpenSSL BN_bn2hex strips it.
        assert_eq!(
            format_serial_hex_lower(&[0x00, 0xa4, 0xe8, 0xfa, 0xaa]),
            "a4e8faaa"
        );
        assert_eq!(format_serial_hex_lower(&[0x00]), "00");
        assert_eq!(format_serial_hex_lower(&[0x00, 0x01, 0x02]), "0102");
    }

    #[test]
    fn http_certification_id_is_issuer_colon_serial() {
        let pem = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let mqtt = slicer_cert_id(pem).unwrap();
        let http = http_app_certification_id(pem).unwrap();
        let serial = "13f91456aea791109e924ace8665c02bdad93045";
        assert_eq!(
            http,
            format!("C=US,O=Test,CN=bambu-studio-rs-test:{serial}")
        );
        assert!(!mqtt.contains(':'), "{mqtt}");
        assert!(mqtt.starts_with(serial), "{mqtt}");
        let headers = http_security_headers(&test_creds(), 1_700_000_000_123).unwrap();
        assert_eq!(headers[0].0, "x-bbl-app-certification-id");
        assert_eq!(headers[0].1, http);
        assert_eq!(headers[1].0, "x-bbl-device-security-sign");
        assert!(headers[1].1.len() > 80);
    }

    #[test]
    fn http_device_security_sign_is_raw_pkcs1v15_no_hash() {
        let key_pem = test_creds().key_pem.unwrap();
        let key = load_private_key(&key_pem).unwrap();
        let unix_ms = 1_700_000_000_123u64;
        let ts = unix_ms.to_string();
        let b64 = http_device_security_sign(&key_pem, unix_ms).unwrap();
        let sig_bytes = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap();
        assert_eq!(sig_bytes.len(), key.size());

        // Recover EM = sig^e mod n and verify exact PKCS#1 v1.5 type-1 raw padding:
        // 00 01 FF..FF 00 <raw_ts_bytes> (NO SHA-256 DigestInfo!).
        let m = BigUint::from_bytes_be(&sig_bytes).modpow(key.e(), key.n());
        let raw_em = m.to_bytes_be();
        let mut em = vec![0u8; key.size()];
        let offset = key.size() - raw_em.len();
        em[offset..].copy_from_slice(&raw_em);

        assert_eq!(em[0], 0x00);
        assert_eq!(em[1], 0x01);
        let sep = em[2..].iter().position(|&b| b == 0x00).expect("0x00 sep") + 2;
        assert!(sep >= 10, "at least 8 bytes of 0xFF padding");
        assert!(em[2..sep].iter().all(|&b| b == 0xFF));
        assert_eq!(&em[sep + 1..], ts.as_bytes());

        // Must NOT equal RSA-SHA256 signature of the timestamp.
        let sha_b64 = rsa_sha256_sign_b64(&key, ts.as_bytes()).unwrap();
        assert_ne!(b64, sha_b64);
    }

    #[test]
    fn signs_print_payload() {
        let signed = maybe_sign(
            r#"{"print":{"command":"gcode_line","param":"G28","sequence_id":"1"}}"#,
            &test_creds(),
        )
        .unwrap();
        assert!(signed.contains("\"sign_alg\":\"RSA_SHA256\""));
        assert!(signed.contains("\"sign_ver\":\"v1.0\""));
        assert!(signed.contains("\"command\":\"gcode_line\""));
        let v: Value = serde_json::from_str(&signed).unwrap();
        assert!(v["header"]["sign_string"].as_str().unwrap().len() > 80);
        assert_eq!(
            v["header"]["payload_len"].as_u64().unwrap() as usize,
            format!(
                "{{\"print\":{}}}",
                serde_json::to_string(&v["print"]).unwrap()
            )
            .len()
        );
    }

    #[test]
    fn signs_upgrade_and_liveview_prepare_but_not_liveview_stop() {
        let creds = test_creds();
        let upg = r#"{"upgrade":{"command":"upgrade_confirm","sequence_id":"20013","src_id":1}}"#;
        assert!(would_sign(upg, &creds));
        let signed_upg = maybe_sign(upg, &creds).unwrap();
        let v: Value = serde_json::from_str(&signed_upg).unwrap();
        assert_eq!(v["header"]["sign_alg"], "RSA_SHA256");
        assert_eq!(v["upgrade"]["command"], "upgrade_confirm");
        let after_hdr = signed_upg.find(",\"upgrade\":").unwrap();
        let expected_preimage = format!("{{{}", &signed_upg[after_hdr + 1..]);
        assert_eq!(
            v["header"]["payload_len"].as_u64().unwrap() as usize,
            expected_preimage.len()
        );

        let cert = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let lv_prep = r#"{"liveview":{"authkey":"abc","command":"prepare","passwd":"123","region":"us","sequence_id":"21143","ttcode":"TOKEN123"}}"#;
        assert!(would_sign(lv_prep, &creds));
        let signed_lv = maybe_sign_ex(lv_prep, &creds, Some(cert), true).unwrap();
        let v: Value = serde_json::from_str(&signed_lv).unwrap();
        assert_eq!(v["header"]["sign_alg"], "RSA_SHA256");
        assert!(v["liveview"].get("ttcode").is_none());
        assert!(v["liveview"]["ttcode_enc"].as_str().unwrap().len() > 80);

        let lv_stop = r#"{"liveview":{"command":"stop","sequence_id":"21144"}}"#;
        assert!(!would_sign(lv_stop, &creds));
        assert_eq!(maybe_sign(lv_stop, &creds).unwrap(), lv_stop);
    }

    #[test]
    fn trailing_sibling_reconstruction_matches_wire() {
        let creds = test_creds();
        let payload =
            r#"{"user_id":"4242","print":{"command":"pause","param":"","sequence_id":"20001"}}"#;
        let signed = maybe_sign(payload, &creds).unwrap();
        let v: Value = serde_json::from_str(&signed).unwrap();
        assert_eq!(v["user_id"], "4242");
        assert_eq!(v["print"]["command"], "pause");

        // Reconstruct firmware's pre-image: "{" + everything from `"print"` to the final `}`.
        let idx = signed.find(",\"print\":").expect("print key after header");
        let reconstructed = format!("{{{}", &signed[idx + 1..]);
        assert!(reconstructed.contains("\"user_id\":\"4242\""));
        assert_eq!(
            v["header"]["payload_len"].as_u64().unwrap() as usize,
            reconstructed.len()
        );

        // Verify RSA-SHA256 signature over the exact reconstructed wire pre-image.
        let key = load_private_key(creds.key_pem.as_deref().unwrap()).unwrap();
        let expected_sig = rsa_sha256_sign_b64(&key, reconstructed.as_bytes()).unwrap();
        assert_eq!(v["header"]["sign_string"].as_str().unwrap(), expected_sig);
    }

    #[test]
    fn passthrough_without_key() {
        let json = r#"{"print":{"command":"gcode_line","param":"G28"}}"#;
        let out = maybe_sign(json, &SlicerCredentials::default()).unwrap();
        assert_eq!(out, json);
    }

    #[test]
    fn ignores_unprivileged_families() {
        for json in [
            r#"{"info":{"command":"get_version"}}"#,
            r#"{"pushing":{"command":"pushall","sequence_id":"20001"}}"#,
            r#"{"system":{"command":"ledctrl","led_node":"chamber_light","led_mode":"on"}}"#,
            r#"{"security":{"command":"app_cert_install","sequence_id":"20001"}}"#,
        ] {
            assert!(!is_signable_payload(json), "{json}");
            let out = maybe_sign(json, &test_creds()).unwrap();
            assert_eq!(out, json);
        }
    }

    #[test]
    fn encrypt_field_roundtrip_with_test_key() {
        let key = load_private_key(test_creds().key_pem.as_deref().unwrap()).unwrap();
        let pub_key = RsaPublicKey::from(&key);
        let plain = b"ftp://cube.gcode.3mf";
        let b64 = encrypt_field(&pub_key, plain).unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(raw.len(), pub_key.size());
        let dec = key.decrypt(Pkcs1v15Encrypt, &raw).unwrap();
        assert_eq!(dec, plain);
    }

    #[test]
    fn secured_gcode_line_drops_cleartext_param() {
        let cert = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let signed = maybe_sign_ex(
            r#"{"print":{"command":"gcode_line","param":"G28","sequence_id":"1"}}"#,
            &test_creds(),
            Some(cert),
            true,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&signed).unwrap();
        assert!(v["print"].get("param").is_none());
        assert!(v["print"]["param_enc"].as_str().unwrap().len() > 80);
    }

    #[test]
    fn secured_project_file_drops_cleartext_url() {
        let cert = include_str!("../tests/fixtures/test_slicer_cert.pem");
        let signed = maybe_sign_ex(
            r#"{"print":{"command":"project_file","url":"ftp://cube.gcode.3mf","sequence_id":"1"}}"#,
            &test_creds(),
            Some(cert),
            true,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&signed).unwrap();
        assert!(v["print"].get("url").is_none());
        assert!(v["print"]["url_enc"].as_str().unwrap().len() > 80);
    }
}
