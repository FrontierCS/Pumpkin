#[test]
fn sections_follow_the_link_anchors() {
    let first = "## Using `check`\n\n```text\n## Example\n```\n\n### Notes\n\nA note.\n\n";
    let second = "Using check\n-----------\n\nAnother example.";
    let guide = format!("# Guide\n\n{first}{second}");
    assert_eq!(markdown::section(&guide, "using-check"), Some(first));
    assert_eq!(markdown::section(&guide, "using-check-1"), Some(second));
    assert_eq!(markdown::section(&guide, "example"), None);
}
