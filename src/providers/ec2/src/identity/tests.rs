use std::net::IpAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ec2_boot::Identity;
use expect_test::expect;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use schema::sandbox::Attestation;

use super::{Documents, IDENTITY_CERTIFICATES};

// A key pair made for these tests alone, by `openssl req -x509 -newkey rsa:2048`: its private key,
// in PKCS #8, and its certificate. It is of 2048 bits, the fewest that `ring` signs with, where
// AWS's keys have 1024.
const TEST_KEY: &str = "
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDdxdpXe2s9nTLf
3cLrhtV7TlEN7+wQqiTKiLvFbkCUmf5//agkjif9rqDvfQmy7xfUxtucbMfof/ks
EokKgTz+lf7xnQ6ZI+ksT26YYdjcDpexP5rKh2Mg+LZK7JUzYXgdgRLeL8jdEC0L
tP/+EReocW9jq5AY3dVmSDScfsYwM6om6jNGifHr6rFaG8FbgdyB++fWcogUTz1P
pFux47wmBhzZnSau1iHxzUF4mXvp+/KP2bete7vSjIwpnNT4jCv4kdPw7GMaTCjS
1jpiFelByAN4QgwpTBkvSXkDZivwNshAxZr0KeJ9xpbovQe3TL2z1U/4343S+IbL
yWLKNHgbAgMBAAECggEAKsa7+73JjKPiqT2cGFP0n4kWp0qMzRYUbKB9H3LJsCAX
79YcdZiZ7Buf3THQChyGCzukJoLw+E6e4DpfBpCxFCYYe8AgjbdYhXx4x5mv+5ow
9jZfhAsjOrveZYtGqBd31LEN05+B7ent1mE+M2JWnt3qb14rODCptcXdqAXn8mnY
qTxIiA4hxMhT/pfeQr3boWC2HUkxNWDskjcPXTjuqPnWVZoeWMsjMY2IESEvO11k
Wa96tn45z7OuBMhuLeRk04J0TaPtNQJ0fY8FdvZ1v18K9GFGbXCpYxpvSZEG0zMH
5XCbLdSWiRmMeWK600MTKC5HN9ylgK9RQ0PdshF1+QKBgQD8Tt2O1EgDAclcGPpc
kZ9XzkJhSqDq/GVXoGwjCS3S/HhxOe8e8k0/+vCHtPQ/dJp8FKFoOP5hJ2miLDOI
h/G7c49yk4s4yA1GTum65HuoGD0VFmHODLOIo/5xF25fkR8jRm4JaOlPbkcUoQln
4NRvzfUJmfYuVTZTOvDouRjjRQKBgQDhBJqcTF+qhtrnETfQrTTK/Y4TdONIguZl
CzB+ZlHpNGXuOOTaLBc7Lb/f9y47DM8r2k3zg3TxkHmyl626uSxblNcgdOMP2pDV
MIR8SozF2ps6IoY/oucK/WTdMOCu8PzPJwHACF8BUP1r50ejhhLBJPib83Wl8JF/
WwjbzVzz3wKBgCifqhytIUsapoklnGn7KGTC2P1BPteW+9o4AjFB8Rbff6T7Zvzc
loOOq9utzwXIiHch+zsEsjCCYAe0hjeda9Z6rMYN64Sg8UI4wnlNAHv4Kx2SFP1Q
HjgJ75XV5/eLLjBHzr/FHIulfdxccV9AW/QEfUemenTLU4vjGZbe9prhAoGBAMH8
iRnj0bmeZss7kcXJ/LBfJQPrCiIyD1Pe8KCXr1f/vzw/OjRIPILdLwRzAR0RLu1c
V0Vu9/tlFTV9A93s06vkRg4KFtJNF/1ixWStlGzhyF628subsdlMmI8EGz9WLGyd
8SlPTjBBVSiYC6+S30o5iEZR/gPfwF9t6NYtVkw7AoGAa7w5LILfAFt5rM4IuaPM
lxPyKlbKIoF1bc/wyjYv5CrwtAtcstn4Us5Het0VA0MVOm49Xfi26+4ZJkYAjm6l
/RUvk2JLvOjg4VEoxVx1v6XDMMSXvw6fv6mY8BDskYnSWSwTv0kAPOOJTVfEfSta
aMzz6q3cGEiPe7i2OwpdVNc=";

const TEST_CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----
MIIDDzCCAfegAwIBAgIUSrwjo0hVjYHUkq/0XyOCmUeuKPgwDQYJKoZIhvcNAQEL
BQAwFzEVMBMGA1UEAwwMcHVtcGtpbi10ZXN0MB4XDTI2MTEyMTIwMTY1NVoXDTI2
MTEyMjIwMTY1NVowFzEVMBMGA1UEAwwMcHVtcGtpbi10ZXN0MIIBIjANBgkqhkiG
9w0BAQEFAAOCAQ8AMIIBCgKCAQEA3cXaV3trPZ0y393C64bVe05RDe/sEKokyoi7
xW5AlJn+f/2oJI4n/a6g730Jsu8X1MbbnGzH6H/5LBKJCoE8/pX+8Z0OmSPpLE9u
mGHY3A6XsT+ayodjIPi2SuyVM2F4HYES3i/I3RAtC7T//hEXqHFvY6uQGN3VZkg0
nH7GMDOqJuozRonx6+qxWhvBW4Hcgfvn1nKIFE89T6RbseO8JgYc2Z0mrtYh8c1B
eJl76fvyj9m3rXu70oyMKZzU+Iwr+JHT8OxjGkwo0tY6YhXpQcgDeEIMKUwZL0l5
A2Yr8DbIQMWa9CnifcaW6L0Ht0y9s9VP+N+N0viGy8liyjR4GwIDAQABo1MwUTAd
BgNVHQ4EFgQUPChKp9t9vwFUe4DqrdhmHgLg7O0wHwYDVR0jBBgwFoAUPChKp9t9
vwFUe4DqrdhmHgLg7O0wDwYDVR0TAQH/BAUwAwEB/zANBgkqhkiG9w0BAQsFAAOC
AQEANeWGycDxz9jNaTVqHE2BdHhw713tXKEn7wm1XlAWUXVXlOkMqcqOPqQvs2ij
eVaQgRmVk8WIIfmUehDxNJ0DW0aGbi+QBJnQGhOPFwa4a2EShzGD9s5jhlNyASWb
dshx1CJpiWBFBcz9xXigt8tObom6SW5mtX0mbeh5b1mJr3d8+DwF30XcL6PGiVcL
XfFSwnNOibtet0gj0GceQdZw565MQ9Aj66M8bp+kyPfGAvdPUwABq8+RtblbJTwN
67zeAfHT7a4XF77Uy49voT2Co+GOx3n8gkL3+AKAjEah92SAizcDLS3t4U0Cm4Gf
NezZMkR3LgbUGE2sV9OPmPCUww==
-----END CERTIFICATE-----";

const ACCOUNT: &str = "123456789012";
const REGION: &str = "us-west-1";
const INSTANCE: &str = "i-0123456789abcdef0";
const PRIVATE_IP: &str = "10.0.1.5";

/// An identity document as AWS writes one, of `account`, `region` and `instance`, at `PRIVATE_IP`.
fn document(account: &str, region: &str, instance: &str) -> String {
    let fields = [
        ("accountId", account),
        ("architecture", "x86_64"),
        ("instanceId", instance),
        ("privateIp", PRIVATE_IP),
        ("region", region),
        ("version", "2017-09-30"),
    ];
    let fields: Vec<String> = (fields.iter())
        .map(|(name, value)| format!("  \"{name}\" : \"{value}\""))
        .collect();
    format!("{{\n{}\n}}", fields.join(",\n"))
}

/// The base64 of `document`'s signature by the test key, in lines of 64, as an instance's metadata
/// serves a signature.
fn signed(document: &str) -> String {
    let der: String = TEST_KEY.split_ascii_whitespace().collect();
    let key = RsaKeyPair::from_pkcs8(&STANDARD.decode(der).unwrap()).unwrap();
    let mut signature = vec![0; key.public().modulus_len()];
    let random = SystemRandom::new();
    (key.sign(
        &RSA_PKCS1_SHA256,
        &random,
        document.as_bytes(),
        &mut signature,
    ))
    .unwrap();
    let base64 = STANDARD.encode(signature);
    let lines: Vec<&str> = (base64.as_bytes().chunks(64))
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    lines.join("\n")
}

fn attestation(document: &str, signature: &str) -> Attestation {
    let identity = Identity {
        document: document.to_owned(),
        signature: signature.to_owned(),
    };
    Attestation::try_from(serde_json::to_vec(&identity).unwrap()).unwrap()
}

fn hellos() -> Vec<(&'static str, Attestation, IpAddr)> {
    let launched = document(ACCOUNT, REGION, INSTANCE);
    let signature = signed(&launched);
    let other = |account, region, instance| {
        let document = document(account, region, instance);
        attestation(&document, &signed(&document))
    };
    let ip: IpAddr = PRIVATE_IP.parse().unwrap();
    let elsewhere: IpAddr = "10.0.1.6".parse().unwrap();
    let mapped: IpAddr = format!("::ffff:{PRIVATE_IP}").parse().unwrap();
    let flipped = launched.replace("x86_64", "x86_65");
    let cases = [
        (
            "the launched instance's",
            attestation(&launched, &signature),
            ip,
        ),
        ("a byte flipped", attestation(&flipped, &signature), ip),
        (
            "another instance's",
            other(ACCOUNT, REGION, "i-0fedcba9876543210"),
            ip,
        ),
        (
            "another account's",
            other("210987654321", REGION, INSTANCE),
            ip,
        ),
        (
            "another region's",
            other(ACCOUNT, "us-east-1", INSTANCE),
            ip,
        ),
        (
            "from another address",
            attestation(&launched, &signature),
            elsewhere,
        ),
        (
            "from its address, IPv4-mapped",
            attestation(&launched, &signature),
            mapped,
        ),
        ("a signature not in base64", attestation(&launched, "%"), ip),
        (
            "no identity",
            Attestation::try_from(b"{}".to_vec()).unwrap(),
            ip,
        ),
    ];
    cases.into()
}

#[test]
fn identity_documents() {
    let cases = hellos();
    let ip: IpAddr = PRIVATE_IP.parse().unwrap();
    let documents = Documents::of(TEST_CERTIFICATE, ACCOUNT.to_owned(), REGION.to_owned());
    let admits = documents.unwrap().admits(INSTANCE.to_owned());
    let aws = Documents::of_region(REGION, ACCOUNT.to_owned()).unwrap();
    let aws = aws.admits(INSTANCE.to_owned());
    let lines = (cases.iter())
        .map(|(case, attestation, peer)| format!("{case}: {:?}", admits(attestation, *peer)))
        .chain([format!(
            "signed by a key other than AWS's: {:?}",
            aws(&cases[0].1, ip)
        )]);
    let lines: Vec<String> = lines.collect();
    expect![[r#"
        the launched instance's: Ok(())
        a byte flipped: Err("the identity document's signature doesn't verify with the key of AWS's certificate for us-west-1: expected a document that AWS signed, of an instance there, by the key of the certificate that the provider holds")
        another instance's: Err("the identity document names an instance that no start awaits: expected that of an instance launched for a sandbox")
        another account's: Err("the identity document names an account other than the envelope's: expected an instance of the envelope's account")
        another region's: Err("the identity document names region `us-east-1`: expected us-west-1, the envelope's")
        from another address: Err("the connection comes from 10.0.1.6, not 10.0.1.5, the private address that its identity document names: expected it from its instance's own address, with no network address translation between")
        from its address, IPv4-mapped: Err("the connection comes from ::ffff:10.0.1.5, not 10.0.1.5, the private address that its identity document names: expected it from its instance's own address, with no network address translation between")
        a signature not in base64: Err("the document's signature isn't base64: Invalid symbol 37, offset 0.")
        no identity: Err("the attestation isn't an EC2 instance's identity document and its signature, as JSON: expected them as `ec2-boot` reads them")
        signed by a key other than AWS's: Err("the identity document's signature doesn't verify with the key of AWS's certificate for us-west-1: expected a document that AWS signed, of an instance there, by the key of the certificate that the provider holds")"#]]
    .assert_eq(&lines.join("\n"));
}

#[test]
fn each_regions_certificate_holds_a_key() {
    let regions: Vec<&str> = (IDENTITY_CERTIFICATES.iter())
        .map(|(region, _)| *region)
        .collect();
    assert!(
        regions.is_sorted_by(|a, b| a < b),
        "the regions, each once, in order"
    );
    for region in regions {
        Documents::of_region(region, ACCOUNT.to_owned()).unwrap();
    }
    let unheld = Documents::of_region("mars-1", ACCOUNT.to_owned()).unwrap_err();
    assert!(
        unheld.contains("holds no AWS certificate for region `mars-1`"),
        "{unheld}"
    );
}
