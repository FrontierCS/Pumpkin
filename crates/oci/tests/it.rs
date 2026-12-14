use oci::build::{lookup, parse_metadata_digest};
use schema::ir::Image;

#[test]
fn conflicting_manifests_take_precedence_over_missing_targets() -> Result<(), String> {
    let a = Image::try_from(format!("sha256:{}", "a".repeat(64)))?;
    let b = Image::try_from(format!("sha256:{}", "b".repeat(64)))?;
    let result = lookup(
        "tag",
        ["missing", "east", "west", "later"],
        |&target| match target {
            "missing" => Ok(None),
            "east" => Ok(Some(a.clone())),
            "west" => Ok(Some(b.clone())),
            _ => Err("queried another target after a conflict".into()),
        },
    );
    assert_eq!(
        result,
        Err(format!(
            "targets `east:tag` ({a}) and `west:tag` ({b}) hold different manifests \
             for the same build inputs: re-tag or remove one so both repositories agree"
        ))
    );
    Ok(())
}

#[test]
fn build_metadata_requires_an_image_digest() -> Result<(), String> {
    let image = Image::try_from(format!("sha256:{}", "a".repeat(64)))?;
    let metadata = format!(r#"{{"containerimage.digest":" {image} "}}"#);
    assert_eq!(parse_metadata_digest(metadata.as_bytes(), "out"), Ok(image));
    assert_eq!(
        parse_metadata_digest(b"{}", "out"),
        Err("the metadata `buildctl build` wrote to out has no `containerimage.digest`".into())
    );
    assert!(parse_metadata_digest(br#"{"containerimage.digest":"invalid"}"#, "out").is_err());
    Ok(())
}
