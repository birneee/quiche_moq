//! Certificates for the examples and tests.

use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

/// A certificate for localhost and 127.0.0.1 a browser takes by its hash: ECDSA P-256, valid for at most 14 days
/// (W3C WebTransport `serverCertificateHashes`).
pub fn self_signed() -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let mut params = rcgen::CertificateParams::new(["localhost".to_string(), "127.0.0.1".to_string()]).expect("names");
    let date = |days: i64| {
        let date = (chrono::Utc::now() + chrono::Duration::days(days)).date_naive();
        rcgen::date_time_ymd(chrono::Datelike::year(&date), chrono::Datelike::month(&date) as u8, chrono::Datelike::day(&date) as u8)
    };
    (params.not_before, params.not_after) = (date(-1), date(10));
    let key_pair = rcgen::KeyPair::generate().expect("key");
    let cert = params.self_signed(&key_pair).expect("certificate");
    let key = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
    (vec![cert.der().clone()], key.into())
}

/// The SHA-256 hash of a certificate.
pub fn hash(cert: &CertificateDer) -> [u8; 32] {
    Sha256::digest(cert).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
