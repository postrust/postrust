//! A public key out of a PEM block, as a JWK.
//!
//! Hasura's `key` holds a public key or an X.509 certificate in PEM. It is
//! taken apart here into the numbers a JWK carries, and then checked and built
//! by the same code a JWK is ([`crate::KeySet`]), so there is one set of rules
//! for what a key may be and may verify.
//!
//! The reader knows three shapes and nothing else: a SubjectPublicKeyInfo
//! (`PUBLIC KEY`), a PKCS#1 RSA key (`RSA PUBLIC KEY`) and a certificate
//! (`CERTIFICATE`), of which it reads the subject's key by its position, never
//! by looking for something key-shaped. A private key is refused: verifying
//! does not need it, and it should not be here.
//!
//! A certificate is a container for a key and no more. Its dates, its issuer
//! and its signature are not checked, as Hasura does not check them: the
//! operator who put it in the configuration is who vouches for it.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::json;

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const NULL: u8 = 0x05;
const OID: u8 = 0x06;
const SEQUENCE: u8 = 0x30;
/// `[0]`, constructed: a certificate's version.
const VERSION: u8 = 0xa0;

/// 1.2.840.113549.1.1.1, `rsaEncryption`. Not RSASSA-PSS's own identifier,
/// whose keys are restricted to parameters nothing here would check.
const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
/// 1.2.840.10045.2.1, `id-ecPublicKey`.
const EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// 1.2.840.10045.3.1.7
const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// 1.3.132.0.34
const P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
/// 1.3.101.112
const ED25519: &[u8] = &[0x2b, 0x65, 0x70];

/// The first PEM block in `text`: its label and what it holds.
fn first_block(text: &str) -> Result<(&str, Vec<u8>), String> {
    let none = || "it has no PEM block (-----BEGIN PUBLIC KEY-----)".to_string();
    let (_, after) = text.split_once("-----BEGIN ").ok_or_else(none)?;
    let (label, after) = after.split_once("-----").ok_or_else(none)?;
    let (body, _) = after
        .split_once(&format!("-----END {label}-----"))
        .ok_or("its PEM block has no matching END line")?;
    if label.contains("PRIVATE KEY") {
        return Err(
            "it is a private key; give the public key, which is all verifying needs".into(),
        );
    }
    let body: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let der = STANDARD
        .decode(body)
        .map_err(|_| "its PEM block is not valid base64".to_string())?;
    Ok((label, der))
}

/// The JWK of the first public key or certificate in `text`, without an
/// `alg`. Errors name no part of the key.
pub(crate) fn public_jwk(text: &str) -> Result<serde_json::Value, String> {
    let (label, der) = first_block(text)?;
    match label {
        "PUBLIC KEY" => whole(&der, public_key_info),
        "RSA PUBLIC KEY" => whole(&der, rsa_public_key),
        "CERTIFICATE" => whole(&der, certificate),
        other => {
            let label: String = other.chars().take(40).collect();
            Err(format!(
                "a PEM {label:?} is not a public key or a certificate"
            ))
        }
    }
}

type Read = Result<serde_json::Value, String>;

/// `read` over the one element `der` is, with nothing after it.
fn whole(der: &[u8], read: fn(&mut Der<'_>) -> Read) -> Read {
    let mut der = Der(der);
    let value = read(&mut der)?;
    der.end()?;
    Ok(value)
}

/// `SubjectPublicKeyInfo`.
fn public_key_info(der: &mut Der<'_>) -> Read {
    let mut info = Der(der.take(SEQUENCE)?);
    let mut algorithm = Der(info.take(SEQUENCE)?);
    let kind = algorithm.take(OID)?;
    let key = match info.take(BIT_STRING)?.split_first() {
        // How many bits of the last byte are unused: a key is whole bytes.
        Some((0, key)) => key,
        _ => return Err(malformed()),
    };
    info.end()?;

    match kind {
        RSA => {
            if !algorithm.0.is_empty() {
                algorithm.take(NULL)?;
            }
            algorithm.end()?;
            whole(key, rsa_public_key)
        }
        EC => {
            let (crv, size) = match algorithm.take(OID)? {
                P256 => ("P-256", 32),
                P384 => ("P-384", 48),
                _ => {
                    return Err("its curve is not P-256 or P-384, the ones this server \
                                verifies"
                        .into())
                }
            };
            algorithm.end()?;
            // 4 marks a point given in full; a compressed one is one
            // coordinate and a sign.
            let (x, y) = match key.split_first() {
                Some((4, point)) if point.len() == 2 * size => point.split_at(size),
                _ => return Err("its point is compressed or malformed".into()),
            };
            Ok(json!({"kty": "EC", "crv": crv, "x": b64(x), "y": b64(y)}))
        }
        ED25519 => {
            algorithm.end()?;
            Ok(json!({"kty": "OKP", "crv": "Ed25519", "x": b64(key)}))
        }
        _ => Err("it is not an RSA, EC or Ed25519 key".into()),
    }
}

/// PKCS#1 `RSAPublicKey`.
fn rsa_public_key(der: &mut Der<'_>) -> Read {
    let mut key = Der(der.take(SEQUENCE)?);
    let n = key.positive()?;
    let e = key.positive()?;
    key.end()?;
    Ok(json!({"kty": "RSA", "n": b64(n), "e": b64(e)}))
}

/// The subject's key in an X.509 `Certificate`.
fn certificate(der: &mut Der<'_>) -> Read {
    let mut signed = Der(der.take(SEQUENCE)?);
    let mut certificate = Der(signed.take(SEQUENCE)?);
    // Absent from a version 1 certificate.
    if certificate.0.first() == Some(&VERSION) {
        certificate.take(VERSION)?;
    }
    certificate.take(INTEGER)?; // serial number
    certificate.take(SEQUENCE)?; // signature algorithm
    certificate.take(SEQUENCE)?; // issuer
    certificate.take(SEQUENCE)?; // validity
    certificate.take(SEQUENCE)?; // subject
    public_key_info(&mut certificate)
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn malformed() -> String {
    "its contents are not a well-formed key".into()
}

/// DER, read element by element from the front.
struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    /// The contents of the next element, which must have this tag.
    fn take(&mut self, tag: u8) -> Result<&'a [u8], String> {
        let (found, rest) = self.0.split_first().ok_or_else(malformed)?;
        if *found != tag {
            return Err(malformed());
        }
        let (first, rest) = rest.split_first().ok_or_else(malformed)?;
        let (length, rest) = match *first {
            short @ 0..=0x7f => (usize::from(short), rest),
            // One to three bytes of length: 16 MiB is more than any key. 0x80
            // is an indefinite length, which DER does not have.
            long @ 0x81..=0x83 => {
                let (bytes, rest) = rest
                    .split_at_checked(usize::from(long & 0x7f))
                    .ok_or_else(malformed)?;
                let length = bytes
                    .iter()
                    .fold(0usize, |length, byte| length << 8 | usize::from(*byte));
                // DER writes a length the shortest way.
                if length < 0x80 || bytes.first() == Some(&0) {
                    return Err(malformed());
                }
                (length, rest)
            }
            _ => return Err(malformed()),
        };
        let (contents, rest) = rest.split_at_checked(length).ok_or_else(malformed)?;
        self.0 = rest;
        Ok(contents)
    }

    /// The bytes of a positive INTEGER, without the zero that only says it is
    /// not negative.
    fn positive(&mut self) -> Result<&'a [u8], String> {
        match self.take(INTEGER)? {
            [0, rest @ ..] if rest.first().is_some_and(|b| b & 0x80 != 0) => Ok(rest),
            bytes @ [first, ..] if (1..0x80).contains(first) => Ok(bytes),
            _ => Err(malformed()),
        }
    }

    /// Nothing is left.
    fn end(&self) -> Result<(), String> {
        match self.0.is_empty() {
            true => Ok(()),
            false => Err(malformed()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn pem(name: &str, form: &str) -> String {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/pem.json")).unwrap();
        all[name][form].as_str().unwrap().to_string()
    }

    /// The same key's JWK, generated apart from the PEM.
    fn jwk(name: &str) -> Value {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/keys.json")).unwrap();
        let mut jwk = all[name]["jwk"].clone();
        jwk.as_object_mut()
            .unwrap()
            .retain(|k, _| matches!(k.as_str(), "kty" | "n" | "e" | "crv" | "x" | "y"));
        jwk
    }

    #[test]
    fn every_form_is_the_key_it_holds() {
        for (name, forms) in [
            ("rsa_a", &["public", "certificate", "pkcs1"][..]),
            ("rsa_b", &["public", "certificate", "pkcs1"]),
            // Signed by an RSA authority: the subject's key is the EC one.
            ("ec_p256", &["public", "certificate", "certified_by_rsa"]),
            ("ec_p384", &["public", "certificate"]),
            ("ed25519", &["public", "certificate"]),
        ] {
            for form in forms {
                let text = pem(name, form);
                assert_eq!(public_jwk(&text).unwrap(), jwk(name), "{name} {form}");
                // Surrounded by other text, and with Windows line ends.
                let wrapped = format!("Bag Attributes\n{}\ntrailing", text.replace('\n', "\r\n"));
                assert_eq!(public_jwk(&wrapped).unwrap(), jwk(name), "{name} {form}");
            }
        }
    }

    #[test]
    fn what_is_not_a_public_key_is_refused() {
        for (text, reason) in [
            (pem("ec_p521", "public"), "curve"),
            (pem("ec_p256", "request"), "CERTIFICATE REQUEST"),
            (
                "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----".into(),
                "private key",
            ),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----".into(),
                "private key",
            ),
            ("not a key".into(), "no PEM block"),
            ("-----BEGIN PUBLIC KEY-----\nAAAA".into(), "END"),
            (
                "-----BEGIN PUBLIC KEY-----\n!!!!\n-----END PUBLIC KEY-----".into(),
                "base64",
            ),
            (
                "-----BEGIN PUBLIC KEY-----\n-----END PUBLIC KEY-----".into(),
                "well-formed",
            ),
        ] {
            let error = public_jwk(&text).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    /// Cut short anywhere, or with something added, it is not a key; and
    /// whatever byte is changed, reading it does not panic.
    #[test]
    fn a_damaged_key_is_refused_without_panicking() {
        for (name, form, read) in [
            (
                "rsa_a",
                "public",
                public_key_info as fn(&mut Der<'_>) -> Read,
            ),
            ("rsa_a", "pkcs1", rsa_public_key),
            ("ec_p256", "certificate", certificate),
        ] {
            let (_, der) = first_block(&pem(name, form))
                .map(|(label, der)| (label.to_string(), der))
                .unwrap();
            assert!(whole(&der, read).is_ok());
            for end in 0..der.len() {
                assert!(whole(&der[..end], read).is_err(), "{name} {form} {end}");
            }
            let mut longer = der.clone();
            longer.push(0);
            assert!(whole(&longer, read).is_err());
            for at in 0..der.len() {
                for byte in [0, 0x7f, 0x80, 0x84, 0xff] {
                    let mut changed = der.clone();
                    changed[at] = byte;
                    let _ = whole(&changed, read);
                }
            }
        }
    }
}
