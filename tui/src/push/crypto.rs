// push/crypto.rs — What Web Push needs: the key that signs orchestra's
// requests to the push services (VAPID, RFC 8292), and the encryption of a
// message for one browser (RFC 8291), so that the services cannot read it.

use std::collections::HashMap;
use std::io::{Error, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};
use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, ECDH_P256};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::json;

/// Whom a push service may write to about our requests. Neutral on purpose:
/// it goes to other companies. Apple refuses `.invalid` and `localhost`
/// (tested 2026-12-27).
const CONTACT: &str = "mailto:orchestra@example.com";
/// How long a signature is good, and how long it is used. Apple wants at most
/// one new signature per hour.
const JWT_SECS: u64 = 12 * 3600;
const JWT_REUSE_SECS: u64 = 6 * 3600;
/// The longest message. The services take 4096 bytes, encrypted.
const MAX_PLAIN: usize = 3000;
/// The record size in the header: one record holds every message.
const RECORD: u32 = 4096;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding.
pub fn b64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for part in bytes.chunks(3) {
        let n = part
            .iter()
            .chain(&[0, 0])
            .take(3)
            .fold(0u32, |n, b| n << 8 | u32::from(*b));
        for i in 0..=part.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// The bytes of base64url without padding; None when it is something else.
pub fn unb64url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for part in text.as_bytes().chunks(4) {
        if part.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for i in 0..4 {
            let six = match part.get(i) {
                Some(c) => ALPHABET.iter().position(|a| a == c)?,
                None => 0,
            };
            n = n << 6 | six as u32;
        }
        out.extend_from_slice(&n.to_be_bytes()[1..part.len()]);
    }
    Some(out)
}

/// The key that names this orchestra to the push services. A browser's
/// subscription belongs to it: with another key every device must subscribe
/// again.
pub struct Vapid(EcdsaKeyPair);

impl Vapid {
    pub fn load() -> std::io::Result<Self> {
        Self::load_or_create(&crate::paths::push_dir().join("vapid.pk8"))
    }

    fn load_or_create(path: &Path) -> std::io::Result<Self> {
        match Self::read(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            read => return read,
        }
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng())
            .map_err(|_| Error::other("no key could be made"))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let tmp = path.with_extension(uuid::Uuid::new_v4().simple().to_string());
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(doc.as_ref()).and_then(|()| f.sync_all()));
        // Another process may have made one meanwhile: a link never replaces it.
        let made = written.and_then(|()| std::fs::hard_link(&tmp, path));
        let _ = std::fs::remove_file(&tmp);
        match made {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
            _ => Self::read(path),
        }
    }

    fn read(path: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        if std::fs::metadata(path)?.permissions().mode() & 0o177 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &bytes, &rng())
            .map(Self)
            .map_err(|_| Error::other(format!("{} is not a key", path.display())))
    }

    /// The public key, as the page gives it to `subscribe`.
    pub fn public(&self) -> String {
        b64url(self.0.public_key().as_ref())
    }

    /// The `Authorization` header of a request to `origin`.
    pub fn header(&self, origin: &str, now: u64) -> Result<String, String> {
        /// By public key and origin: the header and when it was made.
        type Made = HashMap<(String, String), (String, u64)>;
        static MADE: Mutex<Option<Made>> = Mutex::new(None);
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        let made = made.get_or_insert_with(HashMap::new);
        let key = (self.public(), origin.to_string());
        if let Some((header, at)) = made.get(&key) {
            if now.abs_diff(*at) < JWT_REUSE_SECS {
                return Ok(header.clone());
            }
        }
        let header = format!("vapid t={}, k={}", self.jwt(origin, now)?, key.0);
        made.insert(key, (header.clone(), now));
        Ok(header)
    }

    fn jwt(&self, origin: &str, now: u64) -> Result<String, String> {
        let head = json!({"typ": "JWT", "alg": "ES256"});
        let claims = json!({"aud": origin, "exp": now + JWT_SECS, "sub": CONTACT});
        let part = |v: serde_json::Value| b64url(v.to_string().as_bytes());
        let signed = format!("{}.{}", part(head), part(claims));
        let signature = self
            .0
            .sign(&rng(), signed.as_bytes())
            .map_err(|_| "the request could not be signed")?;
        Ok(format!("{signed}.{}", b64url(signature.as_ref())))
    }
}

fn rng() -> SystemRandom {
    SystemRandom::new()
}

/// Length of an HKDF output.
struct Len(usize);

impl KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf<const N: usize>(salt: &[u8], secret: &[u8], info: &[&[u8]]) -> [u8; N] {
    let mut out = [0; N];
    Salt::new(HKDF_SHA256, salt)
        .extract(secret)
        .expand(info, Len(N))
        .and_then(|okm| okm.fill(&mut out))
        .expect("at most 32 bytes are asked for");
    out
}

/// The content encryption key and nonce, of the secret both sides agreed on.
fn derive(
    secret: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8],
) -> ([u8; 16], [u8; 12]) {
    let ikm: [u8; 32] = hkdf(auth, secret, &[b"WebPush: info\0", ua_public, as_public]);
    (
        hkdf(salt, &ikm, &[b"Content-Encoding: aes128gcm\0"]),
        hkdf(salt, &ikm, &[b"Content-Encoding: nonce\0"]),
    )
}

/// `plain` for the browser with these keys, as the body of a push request.
pub fn encrypt(p256dh: &[u8], auth: &[u8], plain: &[u8]) -> Result<Vec<u8>, String> {
    if plain.len() > MAX_PLAIN {
        return Err(format!(
            "a notification of {} bytes is too long",
            plain.len()
        ));
    }
    let failed = |_| "the notification could not be encrypted".to_string();
    let rng = rng();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(failed)?;
    let mine = EphemeralPrivateKey::generate(&ECDH_P256, &rng).map_err(failed)?;
    let as_public = mine.compute_public_key().map_err(failed)?;
    let as_public = as_public.as_ref();
    let theirs = UnparsedPublicKey::new(&ECDH_P256, p256dh);
    let (key, nonce) = agree_ephemeral(mine, &theirs, |secret| {
        derive(secret, auth, p256dh, as_public, &salt)
    })
    .map_err(|_| "the device's key is not valid".to_string())?;

    let mut sealed = plain.to_vec();
    sealed.push(2); // the last record
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).map_err(failed)?);
    let nonce = Nonce::assume_unique_for_key(nonce);
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed)
        .map_err(failed)?;

    let mut body = salt.to_vec();
    body.extend(RECORD.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend(as_public);
    body.extend(sealed);
    Ok(body)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey as Verifier, ECDSA_P256_SHA256_FIXED};

    /// Keys of a made-up browser: `p256dh` and `auth` as it sends them.
    pub fn browser_keys() -> (String, String) {
        let key = EphemeralPrivateKey::generate(&ECDH_P256, &rng()).unwrap();
        let public = key.compute_public_key().unwrap();
        (b64url(public.as_ref()), b64url(&[7; 16]))
    }

    #[test]
    fn base64url() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"\xfb\xff\xfe", "-__-"),
        ] {
            assert_eq!(b64url(bytes), text);
            assert_eq!(unb64url(text).unwrap(), bytes);
        }
        for bad in ["Z", "Zg==", "Zm9+", "Zm 9", "é"] {
            assert_eq!(unb64url(bad), None, "{bad}");
        }
    }

    /// The example of RFC 8291, Appendix A.
    #[test]
    fn derives_the_keys_of_the_rfc() {
        let b = |t: &str| unb64url(t).unwrap();
        let (key, nonce) = derive(
            &b("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &b("BTBZMqHH6r4Tts7J_aSIgg"),
            &b("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"),
            &b("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"),
            &b("DGv6ra1nlYgDCS1FRnbzlw"),
        );
        assert_eq!(b64url(&key), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(b64url(&nonce), "4h_95klXJ5E_qnoN");
    }

    #[test]
    fn the_browser_can_read_it() {
        let browser = EphemeralPrivateKey::generate(&ECDH_P256, &rng()).unwrap();
        let public = browser.compute_public_key().unwrap();
        let body = encrypt(public.as_ref(), &[7; 16], b"hello").unwrap();
        let (salt, rest) = body.split_at(16);
        assert_eq!(rest[..5], [0, 0, 16, 0, 65]);
        let (as_public, sealed) = rest[5..].split_at(65);
        let theirs = UnparsedPublicKey::new(&ECDH_P256, as_public);
        let (key, nonce) = agree_ephemeral(browser, &theirs, |secret| {
            derive(secret, &[7; 16], public.as_ref(), as_public, salt)
        })
        .unwrap();
        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).unwrap());
        let mut sealed = sealed.to_vec();
        let nonce = Nonce::assume_unique_for_key(nonce);
        let plain = key.open_in_place(nonce, Aad::empty(), &mut sealed).unwrap();
        assert_eq!(plain, b"hello\x02");

        assert!(encrypt(public.as_ref(), &[7; 16], &[b'x'; MAX_PLAIN + 1]).is_err());
        assert!(encrypt(&[4; 65], &[7; 16], b"x").is_err(), "no such point");
    }

    #[test]
    fn a_signature_names_nobody() {
        let tmp = tempfile::tempdir().unwrap();
        let vapid = Vapid::load_or_create(&tmp.path().join("k")).unwrap();
        let header = vapid.header("https://web.push.apple.com", 1000).unwrap();
        let (jwt, key) = header
            .strip_prefix("vapid t=")
            .and_then(|h| h.split_once(", k="))
            .unwrap();
        assert_eq!(key, vapid.public());
        let (signed, signature) = jwt.rsplit_once('.').unwrap();
        Verifier::new(&ECDSA_P256_SHA256_FIXED, unb64url(key).unwrap())
            .verify(signed.as_bytes(), &unb64url(signature).unwrap())
            .unwrap();
        let claims = unb64url(signed.split_once('.').unwrap().1).unwrap();
        let claims = String::from_utf8(claims).unwrap();
        assert_eq!(
            claims,
            format!(r#"{{"aud":"https://web.push.apple.com","exp":44200,"sub":"{CONTACT}"}}"#)
        );
        assert!(!claims.contains("rohan") && !claims.contains("sonecha"));
        // Kept for hours, for this origin only.
        let at = |origin: &str, now| vapid.header(origin, now).unwrap();
        assert_eq!(at("https://web.push.apple.com", 1000 + 3600), header);
        assert_ne!(at("https://web.push.apple.com", 1000 + 7 * 3600), header);
        assert_ne!(at("https://fcm.googleapis.com", 1000), header);
    }

    #[test]
    fn the_key_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("push/vapid.pk8");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let first = Vapid::load_or_create(&path).unwrap().public();
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(Vapid::load_or_create(&path).unwrap().public(), first);
        assert_eq!(mode(&path), 0o600);
        // A broken one is not replaced: every device would have to subscribe again.
        std::fs::write(&path, "broken").unwrap();
        assert!(Vapid::load_or_create(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"broken");
    }
}
