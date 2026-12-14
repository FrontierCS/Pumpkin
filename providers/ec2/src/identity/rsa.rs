use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY, UnparsedPublicKey};

use super::{Documents, IDENTITY_CERTIFICATES};

// The sizes of key that `ring`'s check of this signature takes, in bits of the modulus.
const KEY_BITS: std::ops::RangeInclusive<usize> = 1024..=8192;

impl Documents {
    /// The documents that AWS's key for `region` signs ([`IDENTITY_CERTIFICATES`]), of `account`.
    pub(crate) fn of_region(region: &str, account: String) -> Result<Self, String> {
        let certificate = (IDENTITY_CERTIFICATES.iter())
            .find(|(named, _)| *named == region)
            .map(|(_, certificate)| *certificate);
        let Some(certificate) = certificate else {
            return Err(format!(
                "the provider holds no AWS certificate for region `{region}`, whose key signs \
                 the identity documents of its instances: `cargo xtask aws-certificates` adds \
                 it to `IDENTITY_CERTIFICATES`, from \
                 https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/regions-certs.html"
            ));
        };
        Self::of(certificate, account, region.to_owned())
    }

    /// The documents that `certificate`'s key signs, of `account` and `region`.
    pub(crate) fn of(certificate: &str, account: String, region: String) -> Result<Self, String> {
        let key = rsa_key(certificate).map_err(|why| {
            format!(
                "AWS's certificate for region `{region}` holds no RSA key that can be read: \
                 {why}: expected one in PEM, as AWS publishes it"
            )
        })?;
        let key = UnparsedPublicKey::new(&RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY, key);
        Ok(Self::new(region, account, move |document, signature| {
            key.verify(document, signature).is_ok()
        }))
    }
}

/// The RSA key that a certificate in PEM holds, as PKCS#1's `RSAPublicKey`, in DER.
fn rsa_key(certificate: &str) -> Result<Vec<u8>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    // The OID of `rsaEncryption` and its NULL parameters, the algorithm of an RSA key's
    // `SubjectPublicKeyInfo`: https://www.rfc-editor.org/rfc/rfc3279.html#section-2.3.1
    const RSA_ENCRYPTION: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\x00";
    let base64 = (certificate.trim())
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.strip_suffix(END))
        .ok_or("it isn't one certificate in PEM")?;
    let base64: String = base64.split_ascii_whitespace().collect();
    let der = STANDARD
        .decode(base64)
        .map_err(|error| format!("its base64 can't be read: {error}"))?;
    // The certificate's `tbsCertificate` (https://www.rfc-editor.org/rfc/rfc5280.html#section-4.1):
    // optional version (for all but version 1), serial number, signature algorithm, issuer,
    // validity, and subject, then the key's `SubjectPublicKeyInfo`.
    let (certificate, _) = Der(&der).take(SEQUENCE)?;
    let (tbs, _) = certificate.take(SEQUENCE)?;
    let tbs = tbs.skip(VERSION).unwrap_or(tbs);
    let fields = [INTEGER, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE];
    let tbs = fields.into_iter().try_fold(tbs, Der::skip)?;
    let (key_info, _) = tbs.take(SEQUENCE)?;
    let (algorithm, rest) = key_info.take(SEQUENCE)?;
    if algorithm.0 != RSA_ENCRYPTION {
        return Err("its key isn't RSA's".to_owned());
    }
    let (bits, _) = rest.take(BIT_STRING)?;
    // A key's bit string has no unused bits.
    let [0, key @ ..] = bits.0 else {
        return Err("its key's bits don't fill whole bytes".to_owned());
    };
    // `RSAPublicKey`, the modulus then the public exponent:
    // https://www.rfc-editor.org/rfc/rfc8017.html#appendix-A.1.1
    let (fields, _) = Der(key).take(SEQUENCE)?;
    let (modulus, _) = fields.take(INTEGER)?;
    let significant = (modulus.0.iter()).position(|&byte| byte != 0);
    let bits = significant.map_or(0, |at| {
        let leading = modulus.0[at].leading_zeros() as usize;
        (modulus.0.len() - at) * 8 - leading
    });
    if !KEY_BITS.contains(&bits) {
        return Err(format!(
            "its key's modulus is {bits} bits: expected {} to {}",
            KEY_BITS.start(),
            KEY_BITS.end()
        ));
    }
    Ok(key.to_vec())
}

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const SEQUENCE: u8 = 0x30;
// `[0] EXPLICIT`, a version's tag.
const VERSION: u8 = 0xa0;

/// Bytes of DER, of which [`take`](Self::take) reads the first value.
#[derive(Clone, Copy)]
struct Der<'d>(&'d [u8]);

impl Der<'_> {
    /// The contents of the first value, which must have `tag`, and what follows it.
    fn take(self, tag: u8) -> Result<(Self, Self), String> {
        let malformed = || format!("its DER doesn't hold a value of tag {tag:#04x} where expected");
        let [found, first, rest @ ..] = self.0 else {
            return Err(malformed());
        };
        if *found != tag {
            return Err(malformed());
        }
        // A length of one byte below 128, or of one or two bytes that the first one counts, which
        // is all that a certificate of under 64 KiB takes.
        let (len, rest) = match (*first, rest) {
            (len @ 0..=0x7f, rest) => (usize::from(len), rest),
            (0x81, [len, rest @ ..]) => (usize::from(*len), rest),
            (0x82, [high, low, rest @ ..]) => {
                (usize::from(u16::from_be_bytes([*high, *low])), rest)
            }
            _ => return Err(malformed()),
        };
        if rest.len() < len {
            return Err(malformed());
        }
        let (contents, rest) = rest.split_at(len);
        Ok((Self(contents), Self(rest)))
    }

    /// What follows the first value, which must have `tag`.
    fn skip(self, tag: u8) -> Result<Self, String> {
        self.take(tag).map(|(_, rest)| rest)
    }
}
