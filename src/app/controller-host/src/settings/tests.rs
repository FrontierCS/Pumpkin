use super::{ReleasePin, read};

const VALID_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn settings_of_another_major_or_with_a_wrong_drain_are_refused() {
    let drain = |text: &str| read(text).map(|settings| settings.drain.is_some());
    assert_eq!(drain("envelope = \"4.0\""), Ok(false));
    assert_eq!(drain("envelope = \"4.1\"\ndrain = {}"), Ok(true));
    for wrong in [
        "",
        "envelope = \"3.0\"",
        "envelope = \"5.0\"",
        "envelope = \"4.0\"\ndrain = true",
        "envelope = \"4.0\"\ndrain = { reasno = \"typo\" }",
    ] {
        assert!(drain(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn a_pin_is_an_https_url_and_a_checksum() {
    let url = "https://example.com/pumpkin.tar.xz?signature=a%2Fb&expires=1";
    let pin = ReleasePin::try_from(format!("{url} {VALID_SHA}")).unwrap();
    assert_eq!((&*pin.url, pin.sha256.hex()), (url, VALID_SHA));
    for wrong in [
        format!("v0.5.0 {VALID_COMMIT} {VALID_SHA}"),
        format!("http://example.com/pumpkin.tar.xz {VALID_SHA}"),
        format!("{url} {VALID_SHA} more"),
        url.to_owned(),
    ] {
        assert!(ReleasePin::try_from(wrong.clone()).is_err(), "{wrong}");
    }
}
