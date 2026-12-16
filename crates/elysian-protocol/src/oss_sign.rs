//! Pure-Rust AWS SigV4 and Aliyun OSS V1 object-storage PUT request signing
//! matching ClusterM/open-bamboo-networking `src/oss_sign.cpp` & `tests/oss_sign_test.cpp`.

use std::collections::BTreeMap;

use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OssCredentials {
    pub ok: bool,
    pub endpoint: String,
    pub access_key_id: String,
    pub access_key_secret: String,
    pub security_token: String,
    pub expiration: String,
    pub bucket: String,
    pub cdn_url: String,
    pub region: String,
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

pub fn base64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// Pure-Rust HMAC-SHA256 (RFC 2104 / RFC 4231).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

/// Pure-Rust SHA-1 (RFC 3174) used solely for legacy Aliyun OSS V1 `Authorization` signing.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let (chunks, _) = msg.as_chunks::<64>();
    for chunk in chunks {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Pure-Rust HMAC-SHA1 (RFC 2202) for Aliyun OSS V1 `Authorization`.
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        key_block[..20].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let inner_hash = sha1_digest(&inner);

    let mut outer = Vec::with_capacity(84);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha1_digest(&outer)
}

/// Derive AWS SigV4 signing key (`kSigning = HMAC(HMAC(HMAC(HMAC("AWS4"+secret, date), region), service), "aws4_request")`).
pub fn aws_sigv4_signing_key(secret: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
    let k_secret = format!("AWS4{secret}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Parse Bambu Cloud `GET /v1/user-service/my/ossconfig` JSON response.
pub fn parse_oss_config(json_str: &str) -> OssCredentials {
    let Ok(v) = serde_json::from_str::<Value>(json_str) else {
        return OssCredentials::default();
    };
    let get = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let endpoint = get("endpoint");
    let access_key_id = get("accessKeyId");
    let access_key_secret = get("accessKeySecret");
    let security_token = get("securityToken");
    let expiration = get("expiration");
    let bucket = get("bucketName");
    let cdn_url = get("cdnUrl");
    let region = extract_aws_region(&endpoint);
    let ok = !endpoint.is_empty() && !access_key_id.is_empty() && !access_key_secret.is_empty();
    OssCredentials {
        ok,
        endpoint,
        access_key_id,
        access_key_secret,
        security_token,
        expiration,
        bucket,
        cdn_url,
        region,
    }
}

fn extract_aws_region(endpoint: &str) -> String {
    let host = endpoint
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("");
    let parts: Vec<&str> = host.split('.').collect();
    for (i, &p) in parts.iter().enumerate() {
        if p == "s3" {
            if let Some(&next) = parts.get(i + 1) {
                if next != "amazonaws" && !next.is_empty() {
                    return next.to_string();
                }
            }
        }
    }
    "us-east-1".to_string()
}

pub fn is_aliyun_oss(creds: &OssCredentials) -> bool {
    creds.endpoint.to_ascii_lowercase().contains("aliyuncs.com")
}

/// Build signed AWS SigV4 PUT headers matching OBN `aws_sigv4_put_headers`.
pub fn aws_sigv4_put_headers(
    creds: &OssCredentials,
    host: &str,
    canonical_uri: &str,
    content_type: &str,
    payload: &[u8],
    amz_date: &str,
    date_stamp: &str,
) -> BTreeMap<String, String> {
    let payload_hash = sha256_hex(payload);
    let region = if creds.region.is_empty() {
        "us-east-1"
    } else {
        creds.region.as_str()
    };

    let mut canonical_headers = String::new();
    let mut signed_headers = Vec::new();
    canonical_headers.push_str(&format!("host:{host}\n"));
    signed_headers.push("host");
    canonical_headers.push_str(&format!("x-amz-content-sha256:{payload_hash}\n"));
    signed_headers.push("x-amz-content-sha256");
    canonical_headers.push_str(&format!("x-amz-date:{amz_date}\n"));
    signed_headers.push("x-amz-date");
    if !creds.security_token.is_empty() {
        canonical_headers.push_str(&format!("x-amz-security-token:{}\n", creds.security_token));
        signed_headers.push("x-amz-security-token");
    }
    let signed_headers_str = signed_headers.join(";");

    let canonical_request = format!(
        "PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers_str}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signing_key = aws_sigv4_signing_key(&creds.access_key_secret, date_stamp, region, "s3");
    let signature = hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers_str}, Signature={signature}",
        creds.access_key_id
    );

    let mut out = BTreeMap::new();
    out.insert("Authorization".into(), authorization);
    out.insert("x-amz-content-sha256".into(), payload_hash);
    out.insert("x-amz-date".into(), amz_date.to_string());
    if !creds.security_token.is_empty() {
        out.insert("x-amz-security-token".into(), creds.security_token.clone());
    }
    if !content_type.is_empty() {
        out.insert("Content-Type".into(), content_type.to_string());
    }
    out
}

/// Build signed Aliyun OSS V1 PUT headers matching OBN `aliyun_oss_put_headers`.
pub fn aliyun_oss_put_headers(
    creds: &OssCredentials,
    canonical_resource: &str,
    content_type: &str,
    date_http: &str,
) -> BTreeMap<String, String> {
    let mut canonical_oss = String::new();
    if !creds.security_token.is_empty() {
        canonical_oss.push_str(&format!("x-oss-security-token:{}\n", creds.security_token));
    }
    let string_to_sign =
        format!("PUT\n\n{content_type}\n{date_http}\n{canonical_oss}{canonical_resource}");
    let mac = hmac_sha1(
        creds.access_key_secret.as_bytes(),
        string_to_sign.as_bytes(),
    );
    let sig = base64_encode(&mac);

    let mut out = BTreeMap::new();
    out.insert(
        "Authorization".into(),
        format!("OSS {}:{sig}", creds.access_key_id),
    );
    out.insert("Date".into(), date_http.to_string());
    if !content_type.is_empty() {
        out.insert("Content-Type".into(), content_type.to_string());
    }
    if !creds.security_token.is_empty() {
        out.insert("x-oss-security-token".into(), creds.security_token.clone());
    }
    out
}
