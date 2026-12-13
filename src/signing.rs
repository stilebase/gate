//! Site keys and signed calls to Stilebase (spec/SPEC.md sections 1 and 2; conformance `site_keys`, `signing`).

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::protocol::js_trim;

/// A site key, read: the gateway's id (as a UUID) and the signing secret (`sbsec_` + 64 hex).
#[derive(Clone, PartialEq, Eq)]
pub struct SiteKey {
    pub gateway_id: String,
    pub secret: String,
}

impl std::fmt::Debug for SiteKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // the secret never reaches a log line
        f.debug_struct("SiteKey")
            .field("gateway_id", &self.gateway_id)
            .finish_non_exhaustive()
    }
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `sbk_` + 32 lowercase hex (the gateway's id) + `_` + 64 lowercase hex; surrounding whitespace ignored.
pub fn parse_site_key(key: &str) -> Option<SiteKey> {
    let rest = js_trim(key).strip_prefix("sbk_")?;
    let (id, secret) = rest.split_once('_')?;
    if !lower_hex(id, 32) || !lower_hex(secret, 64) {
        return None;
    }
    let gateway_id = format!(
        "{}-{}-{}-{}-{}",
        &id[0..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..32]
    );
    Some(SiteKey {
        gateway_id,
        secret: format!("sbsec_{secret}"),
    })
}

/// Whether two secrets are the same, in time that doesn't depend on where they differ (their digests compared).
pub fn same_secret(given: &[u8], expected: &[u8]) -> bool {
    let (a, b) = (Sha256::digest(given), Sha256::digest(expected));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |diff, (x, y)| diff | (x ^ y))
        == 0
}

/// The canonical string a call is signed over (section 2).
pub fn canonical(timestamp: u64, method: &str, path: &str, body: &[u8]) -> String {
    format!(
        "v2\n{timestamp}\n{method}\n{path}\n{}",
        hex::encode(Sha256::digest(body))
    )
}

/// `Stilebase-Timestamp` and `Stilebase-Signature` for a call.
pub fn signed_headers(
    secret: &str,
    timestamp: u64,
    method: &str,
    path: &str,
    body: &[u8],
) -> [(String, String); 2] {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(canonical(timestamp, method, path, body).as_bytes());
    [
        ("Stilebase-Timestamp".into(), timestamp.to_string()),
        (
            "Stilebase-Signature".into(),
            format!("v2={}", hex::encode(mac.finalize().into_bytes())),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::vectors;

    #[test]
    fn signing() {
        for case in vectors()["signing"].as_array().unwrap() {
            let (secret, method, path) = (
                case["secret"].as_str().unwrap(),
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
            );
            let body = case["body"].as_str().unwrap().as_bytes();
            let at = case["timestamp"].as_u64().unwrap();
            assert_eq!(
                canonical(at, method, path, body),
                case["canonical"].as_str().unwrap()
            );
            let [timestamp, signature] = signed_headers(secret, at, method, path, body);
            assert_eq!(
                timestamp.1,
                case["headers"]["Stilebase-Timestamp"].as_str().unwrap()
            );
            assert_eq!(
                signature.1,
                case["headers"]["Stilebase-Signature"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn site_keys() {
        let keys = &vectors()["site_keys"];
        for case in keys["valid"].as_array().unwrap() {
            let key = parse_site_key(case["key"].as_str().unwrap()).unwrap();
            assert_eq!(key.gateway_id, case["gateway_id"].as_str().unwrap());
            assert_eq!(key.secret, case["secret"].as_str().unwrap());
        }
        for key in keys["invalid"].as_array().unwrap() {
            assert!(parse_site_key(key.as_str().unwrap()).is_none(), "{key}");
        }
    }
}
