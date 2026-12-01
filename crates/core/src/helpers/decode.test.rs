use super::*;
#[cfg(feature = "json-helpers")]
use std::ptr;

#[cfg(feature = "json-helpers")]
#[test]
fn loaders_borrow_unchanged_input_and_retain_decoded_output_when_needed() {
    let quoted = br#""Goethe""#;
    let raw: &str = json_from_slice(quoted).unwrap();
    assert_eq!(raw.as_ptr(), quoted[1..].as_ptr());
    assert!(matches!(json_string(quoted),Ok(Cow::Borrowed(s)) if ptr::eq(s,raw)));
    assert!(matches!(json_unescape(b"ger"), Ok(Cow::Borrowed("ger"))));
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

#[cfg(feature = "json-helpers")]
#[test]
fn json_helpers_require_one_exact_string_and_agree_on_its_contents() {
    for text in [
        "",
        "é",
        "a\0b",
        "a\rb",
        "\\",
        "\"quote\"",
        "before 📚 after",
    ] {
        let token = serde_json::to_vec(text).unwrap();
        assert_eq!(json_string(&token).unwrap(), text);
        assert_eq!(json_unescape(&token[1..token.len() - 1]).unwrap(), text);
    }
    for bad in [
        &br#""x" "y""#[..],
        br#" "x""#,
        br#""x" "#,
        br#"""#,
        br#""\uD800""#,
    ] {
        assert_eq!(
            json_string(bad).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    for bad in [&br#"a" "b"#[..], br#"trailing\"#, br#"\uDC00"#, b"\x1f"] {
        assert_eq!(
            json_unescape(bad).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

#[cfg(feature = "xml-helpers")]
#[test]
fn xml_decodes_valid_entities_and_rejects_invalid_references() {
    assert!(matches!(xml_text("Goethe"), Ok(Cow::Borrowed(_))));
    assert_eq!(
        xml_text("&lt;&amp;&quot;&apos;&gt;&#x1f642;&#65;").unwrap(),
        "<&\"'>🙂A"
    );
    assert_eq!(
        xml_text("&amp;lt;&#9;&#10;&#13;&#xFFFD;").unwrap(),
        "&lt;\t\n\r�"
    );
    for bad in [
        "&copy;",
        "&amp",
        "&#0;",
        "&#8;",
        "&#xB;",
        "&#31;",
        "&#xD800;",
        "&#xFFFE;",
        "&#xFFFF;",
        "&#x110000;",
        "&#-1;",
        "&#+65;",
    ] {
        assert_eq!(
            xml_text(bad).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData,
            "{bad}"
        );
    }
}

#[cfg(feature = "html-helpers")]
#[test]
fn html_text_decodes_character_references() {
    assert!(matches!(html_text("Goethe & unknown"), Cow::Borrowed(_)));
    assert_eq!(
        html_text("&copy &NotEqualTilde; &amp;lt; &#x80 &#0; &#x110000; &#xD800;"),
        "© ≂̸ &lt; € � � �"
    );
    assert_eq!(html_text("&notin; &notit; &unknown;"), "∉ ¬it; &unknown;");
}

#[cfg(feature = "html-helpers")]
#[test]
fn html_attributes_preserve_ambiguous_legacy_names() {
    assert!(matches!(
        html_attribute("x&notit;=&copy=value"),
        Cow::Borrowed(_)
    ));
    assert_eq!(html_attribute("&copy;=&#x41;&copy!"), "©=A©!");
}
