use super::*;
use std::{borrow::Cow, ptr};

#[test]
fn loaders_borrow_unchanged_input_and_retain_decoded_output_when_needed() {
    let quoted = br#""Goethe""#;
    let raw: &str = json_from_slice(quoted).unwrap();
    assert_eq!(raw.as_ptr(), quoted[1..].as_ptr());
    assert!(matches!(json_string(quoted),Ok(Cow::Borrowed(s)) if ptr::eq(s,raw)));
    assert!(matches!(json_unescape(b"ger"), Ok(Cow::Borrowed("ger"))));
    assert!(matches!(html_text("Goethe & unknown"), Cow::Borrowed(_)));
    assert!(matches!(xml_text("Goethe"), Ok(Cow::Borrowed(_))));
    assert!(matches!(json_unescape(br"g\u0065r"),Ok(Cow::Owned(s)) if s=="ger"));
    assert_eq!(
        json_string(br#""\uD834\uDD1E\/\n\t\"\\""#).unwrap(),
        "𝄞/\n\t\"\\"
    );
    for bad in [
        &b"\xff"[..],
        br"\uDEAD",
        br"\uD800",
        br"\u0x00",
        br"\q",
        b"a\n",
    ] {
        assert!(json_unescape(bad).is_err());
    }
    assert!(json_string(b"unquoted").is_err());
}

#[test]
fn xml_and_html_follow_their_respective_character_reference_rules() {
    assert_eq!(
        xml_text("&lt;&amp;&quot;&apos;&gt;&#x1f642;&#65;").unwrap(),
        "<&\"'>🙂A"
    );
    for bad in ["&copy;", "&amp", "&#0;", "&#xD800;", "&#xFFFF;", "&#-1;"] {
        assert!(xml_text(bad).is_err());
    }
    assert_eq!(
        html_text("&copy &NotEqualTilde; &amp;lt; &#x80 &#0; &#x110000; &#xD800;"),
        "© ≂̸ &lt; € � � �"
    );
    assert_eq!(html_text("&notin; &notit; &unknown;"), "∉ ¬it; &unknown;");
}

#[test]
fn html_attributes_preserve_ambiguous_legacy_names() {
    assert!(matches!(
        html_attribute("x&notit;=&copy=value"),
        Cow::Borrowed(_)
    ));
    assert_eq!(html_attribute("&copy;=&#x41;&copy!"), "©=A©!");
}
