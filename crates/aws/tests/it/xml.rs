//! XML parser correctness, entity handling, and bounded denial-of-service protection tests.

#[path = "../../src/xml.rs"]
#[expect(
    dead_code,
    reason = "test exercises xml.rs directly without crate imports"
)]
mod parser;

use parser::{MAX_XML_DEPTH, MAX_XML_NODES, parse};

#[test]
fn parses_valid_aws_xml_features() {
    let doc = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\
        <!-- aws response -->\r\
        <ns:DescribeInstancesResponse\n xmlns:ns=\"http://ec2.amazonaws.com/doc/2016-11-15/\" \
        attr=\"a>b\">\r\n\
          <tagSet/>\r\n\
          <value />\r\n\
          <text>  keep spaces &amp;lt; &lt;&gt;&quot;&apos; &#65; &#x42; </text>\r\n\
          <cdata><![CDATA[raw &amp; <not-a-tag>]]></cdata>\r\n\
          <blank>   \t\n</blank>\r\n\
        </ns:DescribeInstancesResponse >\n";
    let root = parse(doc).unwrap();
    assert_eq!(root.name, "DescribeInstancesResponse");
    assert_eq!(root.text_of("tagSet"), Some(""));
    assert_eq!(root.text_of("value"), Some(""));
    assert_eq!(root.non_empty_text_of("value"), None);
    assert_eq!(root.non_empty_text_of("blank"), None);
    assert_eq!(root.text_of("text"), Some("  keep spaces &lt; <>\"' A B "));
    assert_eq!(root.text_of("cdata"), Some("raw &amp; <not-a-tag>"));
    assert!(root.require_text("blank").is_err());
    assert!(root.require_text("missing").is_err());
}

#[test]
fn rejects_malformed_document_structures_and_tags() {
    let bad_docs = [
        "",
        "   \n\t ",
        "junk<root/>",
        "<root/>junk",
        "<![CDATA[x]]><root/>",
        "<root/><![CDATA[x]]>",
        "<a/><b/>",
        "<a>",
        "<></a>",
        "<a></></a>",
        "<:foo/>",
        "<foo:/>",
        "<a:b></a:>",
        "<a:x></b:x>",
        "<a / b>",
        "<a/b>",
        "<!-- bad -- comment --><a/>",
        "<!-- bad ---><a/>",
        "<!-- unterminated",
        "<?xml unterminated",
        "<a><![CDATA[unterminated</a>",
        "<a><b</a>",
        "<!DOCTYPE x><a/>",
        "<!ENTITY x \"y\"><a/>",
        "<!ELEMENT a EMPTY><a/>",
    ];
    for doc in bad_docs {
        assert!(parse(doc).is_err(), "expected rejection for `{doc}`");
    }
}

#[test]
fn rejects_invalid_entities_and_disallowed_chars() {
    let bad_docs = [
        "<a>&amp</a>",
        "<a>&unknown;</a>",
        "<a>&#;</a>",
        "<a>&#x;</a>",
        "<a>&#X41;</a>",
        "<a>&#0;</a>",
        "<a>&#1;</a>",
        "<a>&#x1f;</a>",
        "<a>&#xD800;</a>",
        "<a>&#xDFFF;</a>",
        "<a>&#xFFFE;</a>",
        "<a>&#xFFFF;</a>",
        "<a>&#x110000;</a>",
        "<a>&#99999999999999999999999999;</a>",
        "<a>\u{0000}</a>",
        "<a>\u{000b}</a>",
        "<a>\u{fffe}</a>",
        "<a>\u{ffff}</a>",
    ];
    for doc in bad_docs {
        assert!(
            parse(doc).is_err(),
            "expected rejection for `{}`",
            doc.escape_debug()
        );
    }
}

#[test]
fn enforces_depth_and_node_count_limits_including_self_closing() {
    // Exactly MAX_XML_DEPTH open elements succeeds; one deeper fails (including self-closing).
    let at_depth = format!(
        "{}{}",
        "<a>".repeat(MAX_XML_DEPTH),
        "</a>".repeat(MAX_XML_DEPTH)
    );
    assert!(parse(&at_depth).is_ok());

    let over_depth = format!(
        "{}<b/>{}",
        "<a>".repeat(MAX_XML_DEPTH),
        "</a>".repeat(MAX_XML_DEPTH)
    );
    assert!(parse(&over_depth).is_err());

    let mut over_nodes = String::with_capacity(MAX_XML_NODES * 4 + 16);
    over_nodes.push_str("<r>");
    for _ in 0..MAX_XML_NODES {
        over_nodes.push_str("<i/>");
    }
    over_nodes.push_str("</r>");
    assert!(parse(&over_nodes).is_err());
}
