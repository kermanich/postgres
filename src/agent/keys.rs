//! What engine and copies derive from one shared `Secret`: the key for orders, and the authority that
//! signs the certificates of this one database. The same secret always gives the same authority, so no
//! copy has to ask another for it, and none runs out while OpenBao is away.
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SerialNumber,
};
use ring::hmac;
use std::io;

/// Certificates are made anew at each start and each month.
const LIVES: time::Duration = time::Duration::days(730);

pub struct Keys(hmac::Key);

fn bad(e: rcgen::Error) -> io::Error {
    io::Error::other(e)
}
impl Keys {
    /// From the key `agent` of the `Secret`.
    pub fn new(secret: &[u8]) -> io::Result<Keys> {
        let secret = secret.trim_ascii();
        if secret.len() < 32 {
            return Err(io::Error::other("the secret of the copies is too short"));
        }
        Ok(Keys(hmac::Key::new(hmac::HMAC_SHA256, secret)))
    }
    fn derive(&self, what: &str) -> [u8; 32] {
        hmac::sign(&self.0, format!("kermanich postgres 1 {what}").as_bytes())
            .as_ref()
            .try_into()
            .expect("32")
    }
    pub fn orders(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.derive("orders"))
    }

    fn authority(&self) -> io::Result<(CertificateParams, KeyPair)> {
        // RFC 8410, section 7: a fixed beginning, then the 32 bytes of an Ed25519 key.
        let mut der = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20".to_vec();
        der.extend(self.derive("authority"));
        let pair = KeyPair::try_from(&rustls::pki_types::PrivatePkcs8KeyDer::from(der)).map_err(bad)?;
        let mut p = CertificateParams::new(vec![]).map_err(bad)?;
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, "kermanich database");
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        // Fixed, so that every copy makes the same bytes.
        p.serial_number = Some(SerialNumber::from(1));
        p.not_before = rcgen::date_time_ymd(2026, 1, 1);
        p.not_after = rcgen::date_time_ymd(2099, 1, 1);
        Ok((p, pair))
    }
    /// What programs check the server with.
    pub fn authority_pem(&self) -> io::Result<String> {
        let (p, pair) = self.authority()?;
        Ok(p.self_signed(&pair).map_err(bad)?.pem())
    }
    /// Certificate with its chain, and private key for these names, both as PEM.
    ///
    /// libpq ties the password to the certificate (`tls-server-end-point`) and cannot log in at all if that is
    /// signed with Ed25519, because this names no digest. Only Ed25519 gives a key and a signature that are always
    /// the same, so the authority has it, and a P-256 key in between that nobody keeps signs the certificate.
    pub fn server(&self, names: Vec<String>) -> io::Result<(String, String)> {
        let (ca, ca_key) = self.authority()?;
        let until = time::OffsetDateTime::now_utc() + LIVES;
        let between_key = KeyPair::generate().map_err(bad)?;
        let mut between = ca.clone();
        between.distinguished_name = rcgen::DistinguishedName::new();
        between.distinguished_name.push(DnType::CommonName, "kermanich database copy");
        between.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        between.serial_number = None;
        between.not_after = until;
        let link = between.signed_by(&between_key, &Issuer::new(ca, ca_key)).map_err(bad)?;
        let pair = KeyPair::generate().map_err(bad)?;
        let name = names.first().cloned().unwrap_or_default();
        let mut p = CertificateParams::new(names).map_err(bad)?;
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, name);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.not_before = rcgen::date_time_ymd(2026, 1, 1);
        p.not_after = until;
        let cert = p.signed_by(&pair, &Issuer::new(between, between_key)).map_err(bad)?;
        Ok((cert.pem() + &link.pem(), pair.serialize_pem()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_secret_is_one_authority() {
        let a = Keys::new(&[b'a'; 44]).unwrap();
        let b = Keys::new(&[b'b'; 44]).unwrap();
        let again = Keys::new(format!("{}\n", "a".repeat(44)).as_bytes()).unwrap();
        assert_eq!(a.authority_pem().unwrap(), again.authority_pem().unwrap());
        assert_ne!(a.authority_pem().unwrap(), b.authority_pem().unwrap());
        assert!(Keys::new(b"short").is_err());
    }
    /// Programs keep the authority and check every later certificate with it. If its bytes change, for example with
    /// another version of `rcgen`, programs may no longer get in after an update. So that is never a side effect.
    #[test]
    fn the_authority_stays_the_same_from_release_to_release() {
        let pem = Keys::new(&[b'a'; 44]).unwrap().authority_pem().unwrap();
        let sum = ring::digest::digest(&ring::digest::SHA256, pem.as_bytes());
        let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "f09da26c5786a7dd8bc3e214a4d5f64985147c1fcbafdd02bce098f7ef19bd92", "{pem}");
    }
    /// With the library that our engine connects with.
    #[test]
    fn programs_can_check_the_server() {
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};
        let k = Keys::new(&[b'a'; 44]).unwrap();
        let (cert, _) = k.server(vec!["orders-pg.shop.laptop.internal".into()]).unwrap();
        let chain: Vec<_> = CertificateDer::pem_slice_iter(cert.as_bytes()).map(Result::unwrap).collect();
        let (der, link) = (&chain[0], &chain[1..]);
        let ed25519 = |c: &CertificateDer| c.windows(5).any(|w| w == b"\x06\x03\x2b\x65\x70");
        assert!(ed25519(&link[0]) && !ed25519(der), "libpq cannot log in with such a certificate");
        let ok = |k: &Keys, name: &str| {
            let mut roots = rustls::RootCertStore::empty();
            let ca = k.authority_pem().unwrap();
            roots.add(CertificateDer::from_pem_slice(ca.as_bytes()).unwrap()).unwrap();
            #[allow(deprecated)]
            let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
            let v = rustls::client::WebPkiServerVerifier::builder_with_provider(roots.into(), provider);
            use rustls::client::danger::ServerCertVerifier;
            let name = ServerName::try_from(name.to_owned()).unwrap();
            v.build().unwrap().verify_server_cert(der, link, &name, &[], UnixTime::now()).is_ok()
        };
        assert!(ok(&k, "orders-pg.shop.laptop.internal"));
        assert!(!ok(&k, "other-pg.shop.laptop.internal"));
        assert!(!ok(&Keys::new(&[b'b'; 44]).unwrap(), "orders-pg.shop.laptop.internal"));
    }
}
