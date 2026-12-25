//! Certificates for the MITM proxy (`src/x509.js`): a local CA and a leaf, RSA 2048 and SHA-256, encoded by hand
//! exactly as the sample does, so files written by either version serve the other. Reading a certificate back
//! (Node's `X509Certificate`) is here too.
//!
//! Generating a key takes a noticeable part of a second; on the server do it through `spawn_blocking`.

use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, UnparsedPublicKey};
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::rand_core::{TryCryptoRng, TryRng};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use crate::crypto::{base64, random_bytes};
use crate::error::{Error, Result};
use crate::js::date::{self, utc_fields};
use crate::{clock, js};

// ── DER writing ──────────────────────────────────────────────

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes: Vec<u8> = len.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

fn seq(items: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &items.concat())
}

/// A positive INTEGER.
fn integer(bytes: &[u8]) -> Vec<u8> {
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len().saturating_sub(1));
    let mut content = bytes[start..].to_vec();
    if content.first().is_some_and(|b| b & 0x80 != 0) {
        content.insert(0, 0);
    }
    tlv(0x02, &content)
}

fn oid(parts: &[u32]) -> Vec<u8> {
    let mut out = vec![(40 * parts[0] + parts[1]) as u8];
    for &part in &parts[2..] {
        let mut group = vec![(part & 0x7f) as u8];
        let mut v = part >> 7;
        while v > 0 {
            group.insert(0, (v & 0x7f) as u8 | 0x80);
            v >>= 7;
        }
        out.extend(group);
    }
    tlv(0x06, &out)
}

fn utc_time(ms: f64) -> Vec<u8> {
    let text = utc_fields(ms).map_or_else(String::new, |f| {
        format!("{:02}{:02}{:02}{:02}{:02}{:02}Z", f.year.rem_euclid(100), f.month, f.day, f.hour, f.minute, f.second)
    });
    tlv(0x17, text.as_bytes())
}

/// A BIT STRING with no unused bits.
fn bit_string(bytes: &[u8]) -> Vec<u8> {
    tlv(0x03, &[&[0], bytes].concat())
}

fn pem(der: &[u8], label: &str) -> String {
    let encoded = base64(der);
    let lines: Vec<&str> = encoded.as_bytes().chunks(64).filter_map(|c| std::str::from_utf8(c).ok()).collect();
    format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
}

// ── Certificate pieces ───────────────────────────────────────

fn sha256_with_rsa() -> Vec<u8> {
    seq(&[oid(&[1, 2, 840, 113_549, 1, 1, 11]), vec![0x05, 0x00]])
}

fn common_name(cn: &str) -> Vec<u8> {
    seq(&[tlv(0x31, &seq(&[oid(&[2, 5, 4, 3]), tlv(0x0c, cn.as_bytes())]))])
}

fn extension(id: &[u32], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut items = vec![oid(id)];
    if critical {
        items.push(tlv(0x01, &[0xff]));
    }
    items.push(tlv(0x04, value));
    seq(&items)
}

struct CertSpec<'a> {
    subject: &'a str,
    issuer: &'a str,
    spki: &'a [u8],
    signer: &'a RsaKeyPair,
    is_ca: bool,
    dns_names: &'a [String],
    days: f64,
}

fn build_cert(spec: &CertSpec<'_>) -> Result<String> {
    let now = clock::now_ms();
    // An hour back, for clock skew.
    let not_before = now - 3_600_000.0;
    let not_after = now + spec.days * 86_400_000.0;
    // Key usage bits, then the count of unused bits in front: digitalSignature, keyCertSign, cRLSign for a CA;
    // digitalSignature, keyEncipherment for a leaf.
    let key_usage: &[u8] = if spec.is_ca { &[1, 0b1000_0110] } else { &[5, 0b1010_0000] };
    let constraints = if spec.is_ca { seq(&[tlv(0x01, &[0xff])]) } else { seq(&[]) };
    let mut extensions =
        vec![extension(&[2, 5, 29, 19], true, &constraints), extension(&[2, 5, 29, 15], true, &tlv(0x03, key_usage))];
    if !spec.is_ca {
        extensions.push(extension(&[2, 5, 29, 37], false, &seq(&[oid(&[1, 3, 6, 1, 5, 5, 7, 3, 1])])));
        if !spec.dns_names.is_empty() {
            let names: Vec<Vec<u8>> = spec.dns_names.iter().map(|n| tlv(0x82, n.as_bytes())).collect();
            extensions.push(extension(&[2, 5, 29, 17], false, &seq(&names)));
        }
    }
    let tbs = seq(&[
        tlv(0xa0, &integer(&[2])),
        integer(&random_bytes(16)),
        sha256_with_rsa(),
        common_name(spec.issuer),
        seq(&[utc_time(not_before), utc_time(not_after)]),
        common_name(spec.subject),
        spec.spki.to_vec(),
        tlv(0xa3, &seq(&extensions)),
    ]);
    let mut signature = vec![0; spec.signer.public().modulus_len()];
    spec.signer
        .sign(&RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), &tbs, &mut signature)
        .map_err(|_| Error::new("could not sign the certificate"))?;
    Ok(pem(&seq(&[tbs, sha256_with_rsa(), bit_string(&signature)]), "CERTIFICATE"))
}

struct RingRng;

impl TryRng for RingRng {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut b = [0; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut b = [0; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        dst.copy_from_slice(&random_bytes(dst.len()));
        Ok(())
    }
}

impl TryCryptoRng for RingRng {}

struct Key {
    pem: String,
    spki: Vec<u8>,
    pair: RsaKeyPair,
}

fn new_rsa_key() -> Result<Key> {
    let failed = |e: &dyn std::fmt::Display| Error::new(format!("could not generate an RSA key: {e}"));
    let private = rsa::PrivateKey::new(&mut RingRng, 2048).map_err(|e| failed(&e))?;
    let der = private.to_pkcs8_der().map_err(|e| failed(&e))?;
    Ok(Key {
        pem: private.to_pkcs8_pem(LineEnding::LF).map_err(|e| failed(&e))?.to_string(),
        spki: private.to_public_key().to_public_key_der().map_err(|e| failed(&e))?.into_vec(),
        pair: RsaKeyPair::from_pkcs8(der.as_bytes()).map_err(|e| failed(&e))?,
    })
}

// ── Public API ───────────────────────────────────────────────

pub const CA_DAYS: f64 = 3650.0;
pub const LEAF_DAYS: f64 = 825.0;
pub const DEFAULT_CA_NAME: &str = "TeamRouter Local CA";

/// A CA that can still sign.
pub struct Ca {
    pub cn: String,
    pub cert_pem: String,
    pub key_pem: String,
    key: RsaKeyPair,
}

pub fn create_ca(cn: &str, days: f64) -> Result<Ca> {
    let key = new_rsa_key()?;
    let cert_pem = build_cert(&CertSpec {
        subject: cn,
        issuer: cn,
        spki: &key.spki,
        signer: &key.pair,
        is_ca: true,
        dns_names: &[],
        days,
    })?;
    Ok(Ca { cn: cn.to_string(), cert_pem, key_pem: key.pem, key: key.pair })
}

pub struct Leaf {
    pub cert_pem: String,
    pub key_pem: String,
}

/// A server certificate for `hosts`; the first is its subject.
pub fn create_leaf(hosts: &[String], ca: &Ca, days: f64) -> Result<Leaf> {
    let key = new_rsa_key()?;
    let cert_pem = build_cert(&CertSpec {
        subject: hosts.first().map_or("", String::as_str),
        issuer: &ca.cn,
        spki: &key.spki,
        signer: &ca.key,
        is_ca: false,
        dns_names: hosts,
        days,
    })?;
    Ok(Leaf { cert_pem, key_pem: key.pem })
}

pub struct CertChain {
    pub ca_cert_pem: String,
    pub ca_key_pem: String,
    pub leaf_cert_pem: String,
    pub leaf_key_pem: String,
}

/// A fresh CA and a leaf covering `hosts`.
pub fn generate_cert_chain(hosts: &[String]) -> Result<CertChain> {
    generate_cert_chain_for(hosts, CA_DAYS, LEAF_DAYS)
}

/// `generate_cert_chain` with other lifetimes.
pub fn generate_cert_chain_for(hosts: &[String], ca_days: f64, leaf_days: f64) -> Result<CertChain> {
    let ca = create_ca(DEFAULT_CA_NAME, ca_days)?;
    let leaf = create_leaf(hosts, &ca, leaf_days)?;
    Ok(CertChain {
        ca_cert_pem: ca.cert_pem,
        ca_key_pem: ca.key_pem,
        leaf_cert_pem: leaf.cert_pem,
        leaf_key_pem: leaf.key_pem,
    })
}

// ── Reading ──────────────────────────────────────────────────

/// What the sample reads from `new X509Certificate(pem)`.
#[derive(Clone, Debug)]
pub struct Certificate {
    /// The common names.
    pub subject: String,
    pub issuer: String,
    /// Epoch ms; NaN when unreadable.
    pub valid_from: f64,
    pub valid_to: f64,
    /// The DNS names of the subjectAltName.
    pub dns_names: Vec<String>,
    pub is_ca: bool,
    signed: Vec<u8>,
    signature: Vec<u8>,
    public_key: Vec<u8>,
}

/// One element: its tag, its content, and what follows it.
fn read_tlv(der: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = der.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 {
            return None;
        }
        (rest.get(..n)?.iter().fold(0, |acc, b| acc << 8 | usize::from(*b)), rest.get(n..)?)
    };
    Some((tag, rest.get(..len)?, rest.get(len..)?))
}

/// The elements inside a constructed one.
fn read_all(mut der: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut items = Vec::new();
    while !der.is_empty() {
        let (tag, content, rest) = read_tlv(der)?;
        items.push((tag, content));
        der = rest;
    }
    Some(items)
}

fn read_common_name(name: &[u8]) -> Option<String> {
    let cn = oid(&[2, 5, 4, 3]);
    for (_, rdn) in read_all(name)? {
        for (_, attribute) in read_all(rdn)? {
            if attribute.starts_with(&cn) {
                let (_, value, _) = read_tlv(&attribute[cn.len()..])?;
                return Some(String::from_utf8_lossy(value).into_owned());
            }
        }
    }
    None
}

fn read_time(tag: u8, content: &[u8]) -> f64 {
    let text = String::from_utf8_lossy(content);
    let (year, rest) = if tag == 0x17 {
        // UTCTime: two digits, 1950 to 2049.
        let year = js::parse_int(text.get(..2).unwrap_or(""), 10);
        (year + if year < 50.0 { 2000.0 } else { 1900.0 }, text.get(2..).unwrap_or(""))
    } else {
        (js::parse_int(text.get(..4).unwrap_or(""), 10), text.get(4..).unwrap_or(""))
    };
    let field = |i: usize| rest.get(i..i + 2).and_then(|s| s.parse::<i64>().ok());
    match (field(0), field(2), field(4), field(6), field(8)) {
        (Some(month), Some(day), Some(hour), Some(minute), Some(second)) if year.is_finite() => {
            date::utc(year as i64, month, day, hour, minute, second, 0)
        }
        _ => f64::NAN,
    }
}

impl Certificate {
    pub fn parse(cert_pem: &str) -> Result<Self> {
        let der = CertificateDer::from_pem_slice(cert_pem.as_bytes())
            .map_err(|e| Error::new(format!("not a PEM certificate: {e}")))?;
        Self::from_der(&der).ok_or_else(|| Error::new("not an X.509 certificate"))
    }

    fn from_der(der: &[u8]) -> Option<Self> {
        let (_, outer, _) = read_tlv(der)?;
        let (_, tbs, after_tbs) = read_tlv(outer)?;
        let signed = outer.get(..outer.len() - after_tbs.len())?.to_vec();
        let (_, _, after_algorithm) = read_tlv(after_tbs)?;
        let (_, signature, _) = read_tlv(after_algorithm)?;
        let mut fields = read_all(tbs)?.into_iter().peekable();
        if fields.peek().is_some_and(|(tag, _)| *tag == 0xa0) {
            fields.next();
        }
        let _serial = fields.next()?;
        let _algorithm = fields.next()?;
        let issuer = read_common_name(fields.next()?.1)?;
        let validity = read_all(fields.next()?.1)?;
        let subject = read_common_name(fields.next()?.1)?;
        let spki = read_all(fields.next()?.1)?;
        // The BIT STRING's first byte counts unused bits; an RSA key follows it.
        let public_key = spki.get(1)?.1.get(1..)?.to_vec();
        let mut cert = Self {
            subject,
            issuer,
            valid_from: validity.first().map_or(f64::NAN, |(tag, content)| read_time(*tag, content)),
            valid_to: validity.get(1).map_or(f64::NAN, |(tag, content)| read_time(*tag, content)),
            dns_names: Vec::new(),
            is_ca: false,
            signed,
            signature: signature.get(1..)?.to_vec(),
            public_key,
        };
        if let Some((_, extensions)) = fields.find(|(tag, _)| *tag == 0xa3) {
            let (_, list, _) = read_tlv(extensions)?;
            let (alt_names, constraints) = (oid(&[2, 5, 29, 17]), oid(&[2, 5, 29, 19]));
            for (_, extension) in read_all(list)? {
                let value = read_all(extension)?.last()?.1;
                let (_, inner, _) = read_tlv(value)?;
                if extension.starts_with(&alt_names) {
                    let names = read_all(inner)?.into_iter().filter(|(tag, _)| *tag == 0x82);
                    cert.dns_names = names.map(|(_, n)| String::from_utf8_lossy(n).into_owned()).collect();
                } else if extension.starts_with(&constraints) {
                    cert.is_ca = read_all(inner)?.first().is_some_and(|(tag, v)| *tag == 0x01 && *v != [0]);
                }
            }
        }
        Some(cert)
    }

    /// `cert.verify(issuer.publicKey)`: whether the issuer's key made this certificate's signature.
    pub fn is_signed_by(&self, issuer: &Certificate) -> bool {
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &issuer.public_key)
            .verify(&self.signed, &self.signature)
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tls::{self, TlsOptions};

    fn hosts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    // js: x509.test.js:9
    #[test]
    fn generated_ca_and_leaf_parse_and_form_a_valid_chain() {
        let chain = generate_cert_chain(&hosts(&["api.anthropic.com"])).unwrap();
        let ca = Certificate::parse(&chain.ca_cert_pem).unwrap();
        let leaf = Certificate::parse(&chain.leaf_cert_pem).unwrap();
        assert_eq!((ca.subject.as_str(), ca.is_ca), ("TeamRouter Local CA", true));
        assert_eq!((leaf.subject.as_str(), leaf.issuer.as_str()), ("api.anthropic.com", ca.subject.as_str()));
        assert_eq!(leaf.dns_names, ["api.anthropic.com"]);
        assert!(leaf.is_signed_by(&ca) && !leaf.is_ca);
        assert!(!ca.is_signed_by(&leaf));
        let days = |c: &Certificate| ((c.valid_to - c.valid_from) / 86_400_000.0).floor();
        assert_eq!((days(&ca), days(&leaf)), (3650.0, 825.0));
    }

    async fn handshake(cert: &str, key: &str, ca: Option<String>) -> Result<()> {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let config = tls::server_config(cert, key, &[]).unwrap();
        tokio::task::spawn_local(tls::accept(Box::new(server), config));
        tls::connect(Box::new(client), "api.anthropic.com", &TlsOptions { ca }).await.map(|_| ())
    }

    // js: x509.test.js:23
    // js: x509.test.js:38
    #[tokio::test(flavor = "local")]
    async fn a_client_trusts_the_leaf_exactly_when_it_trusts_the_ca() {
        let chain = generate_cert_chain(&hosts(&["api.anthropic.com"])).unwrap();
        handshake(&chain.leaf_cert_pem, &chain.leaf_key_pem, Some(chain.ca_cert_pem)).await.unwrap();
        let err = handshake(&chain.leaf_cert_pem, &chain.leaf_key_pem, None).await.unwrap_err();
        assert!(err.is("UNABLE_TO_VERIFY_LEAF_SIGNATURE"), "{err:?}");
    }

    // js: x509.test.js:55
    #[test]
    fn create_ca_and_create_leaf_compose_for_an_arbitrary_host() {
        let ca = create_ca("My CA", CA_DAYS).unwrap();
        let leaf = create_leaf(&hosts(&["example.test", "b.test"]), &ca, LEAF_DAYS).unwrap();
        let cert = Certificate::parse(&leaf.cert_pem).unwrap();
        assert_eq!(cert.dns_names, ["example.test", "b.test"]);
        assert!(cert.is_signed_by(&Certificate::parse(&ca.cert_pem).unwrap()));
    }

    #[test]
    fn a_chain_written_by_the_sample_is_read() {
        // Made by tmp/node/src/x509.js: generateCertChain(['api.anthropic.com', 'www.example.org']). Its key is not
        // here, since a key in the repository sets off secret scanners; PKCS#8 PEM either way.
        let ca = Certificate::parse(include_str!("../tests/fixtures/node-ca.pem")).unwrap();
        let leaf = Certificate::parse(include_str!("../tests/fixtures/node-leaf.pem")).unwrap();
        assert!(leaf.is_signed_by(&ca) && ca.is_ca);
        assert_eq!(leaf.dns_names, ["api.anthropic.com", "www.example.org"]);
        assert_eq!((leaf.valid_to - leaf.valid_from) / 3_600_000.0, 825.0 * 24.0 + 1.0);
    }

    #[test]
    fn garbage_is_an_error() {
        for text in ["", "x", "-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n"] {
            assert!(Certificate::parse(text).is_err());
        }
    }
}
