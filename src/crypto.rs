//! The few functions of `node:crypto` the sample uses.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};

/// `randomBytes(n)`.
///
/// # Panics
/// When the operating system gives no randomness, as in Node; there is nothing safe to go on with.
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut bytes = vec![0; n];
    #[expect(clippy::expect_used, reason = "see Panics")]
    SystemRandom::new().fill(&mut bytes).expect("the system's random number generator");
    bytes
}

/// `randomUUID()`.
pub fn random_uuid() -> String {
    let mut b = random_bytes(16);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex(&b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// `createHash('sha256').update(data).digest()`.
pub fn sha256(data: impl AsRef<[u8]>) -> Vec<u8> {
    digest::digest(&digest::SHA256, data.as_ref()).as_ref().to_vec()
}

/// `createHash('sha256').update(data).digest('hex')`.
pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    hex(&sha256(data))
}

/// `buffer.toString('hex')`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `buffer.toString('base64')`.
pub fn base64(bytes: impl AsRef<[u8]>) -> String {
    STANDARD.encode(bytes)
}

/// `buffer.toString('base64url')`.
pub fn base64url(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `timingSafeEqual(a, b)`; unequal lengths are simply unequal.
pub fn timing_safe_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y))) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(sha256_hex("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!((base64([0xfb, 0xff]), base64url([0xfb, 0xff])), ("+/8=".into(), "-_8".into()));
        let id = random_uuid();
        assert_eq!((id.len(), &id[14..15], id.split('-').count()), (36, "4", 5));
        assert!(timing_safe_equal(b"ab", b"ab") && !timing_safe_equal(b"ab", b"ac") && !timing_safe_equal(b"a", b"ab"));
    }
}
