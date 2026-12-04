//! Reads the standard D-Bus introspection document as evidence of existence.

use quick_xml::{
    Reader,
    encoding::Decoder,
    events::{BytesStart, Event, attributes::Attribute},
};
use zbus::{
    names::{InterfaceName, MemberName},
    zvariant::{ObjectPath, Signature},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Element {
    Node,
    Interface,
    Method,
    Signal,
    Property,
    Arg,
    Annotation,
}

/// Only interfaces on the root describe the probed object. Read the whole
/// document before trusting that distinction, including any child nodes.
pub(super) fn root_has_interfaces(xml: &str) -> Option<bool> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    if !xml_chars(xml) {
        return None;
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().enable_all_checks(true);
    let mut parents = Vec::new();
    let mut root_seen = false;
    let mut doctype_seen = false;
    let mut has_interfaces = false;
    loop {
        let position = reader.buffer_position() as usize;
        let event = reader.read_event().ok()?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                let parent = parents.last().copied();
                if root_seen && parent.is_none() {
                    return None;
                }
                let element = validate_element(tag, parent, reader.decoder())?;
                root_seen = true;
                has_interfaces |= parents.len() == 1 && element == Element::Interface;
                if matches!(event, Event::Start(_)) {
                    parents.push(element);
                }
            }
            Event::End(_) => {
                parents.pop()?;
            }
            Event::Decl(decl) if position == 0 => {
                validate_declaration(std::str::from_utf8(decl).ok()?)?;
            }
            Event::DocType(_) if !root_seen && !doctype_seen => {
                // Accept the standard external identifier as a declaration.
                // No DTD is loaded and no custom entities are resolved.
                let end = reader.buffer_position() as usize;
                let declaration = xml[position..end]
                    .strip_prefix("<!DOCTYPE")?
                    .strip_suffix('>')?;
                validate_doctype(declaration)?;
                doctype_seen = true;
            }
            Event::Comment(_) => {}
            Event::Text(text) if text.iter().copied().all(xml_space) => {}
            Event::Eof => return (root_seen && parents.is_empty()).then_some(has_interfaces),
            _ => return None,
        }
    }
}

fn xml_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn xml_chars(text: &str) -> bool {
    text.chars().all(|ch| {
        matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
    })
}

fn validate_declaration(declaration: &str) -> Option<()> {
    let declaration = BytesStart::from_content(declaration, 3);
    let mut attributes = attributes_with_spacing(&declaration).peekable();
    let version = attributes.next()??;
    if version.key.0 != b"version" || version.value.as_ref() != b"1.0" {
        return None;
    }
    if matches!(attributes.peek(), Some(Some(attr)) if attr.key.0 == b"encoding") {
        let encoding = attributes.next()??;
        if !encoding.value.eq_ignore_ascii_case(b"utf-8") {
            return None;
        }
    }
    if let Some(standalone) = attributes.next() {
        let standalone = standalone?;
        if standalone.key.0 != b"standalone"
            || !matches!(standalone.value.as_ref(), b"yes" | b"no")
            || attributes.next().is_some()
        {
            return None;
        }
    }
    Some(())
}

fn validate_doctype(declaration: &str) -> Option<()> {
    const PUBLIC: &str = "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN";
    const SYSTEM: &str = "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd";

    if !declaration.starts_with(is_xml_space) {
        return None;
    }
    let (node, rest) = declaration
        .trim_start_matches(is_xml_space)
        .split_once(is_xml_space)?;
    if node != "node" {
        return None;
    }
    let rest = rest.trim_start_matches(is_xml_space);
    let (kind, rest) = rest.split_once(is_xml_space)?;
    let rest = match kind {
        "PUBLIC" => {
            let rest = quoted_identifier(rest.trim_start_matches(is_xml_space), PUBLIC)?;
            if !rest.starts_with(is_xml_space) {
                return None;
            }
            rest
        }
        "SYSTEM" => rest,
        _ => return None,
    };
    quoted_identifier(rest.trim_start_matches(is_xml_space), SYSTEM)?
        .trim_matches(is_xml_space)
        .is_empty()
        .then_some(())
}

fn is_xml_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

fn quoted_identifier<'a>(text: &'a str, identifier: &str) -> Option<&'a str> {
    let quote = text.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    text[1..].strip_prefix(identifier)?.strip_prefix(quote)
}

fn validate_element(
    tag: &BytesStart<'_>,
    parent: Option<Element>,
    decoder: Decoder,
) -> Option<Element> {
    use Element::*;
    let (element, required, optional): (_, &[&[u8]], &[&[u8]]) = match (parent, tag.name().0) {
        (None, b"node") => (Node, &[], &[b"name"]),
        (Some(Node), b"node") => (Node, &[b"name"], &[]),
        (Some(Node), b"interface") => (Interface, &[b"name"], &[]),
        (Some(Interface), b"method") => (Method, &[b"name"], &[]),
        (Some(Interface), b"signal") => (Signal, &[b"name"], &[]),
        (Some(Interface), b"property") => (Property, &[b"name", b"type", b"access"], &[]),
        (Some(Method | Signal), b"arg") => (Arg, &[b"type"], &[b"name", b"direction"]),
        (Some(Interface | Method | Signal | Arg | Property), b"annotation") => {
            (Annotation, &[b"name", b"value"], &[])
        }
        _ => return None,
    };
    let mut required_seen = 0;
    for attr in attributes_with_spacing(tag) {
        let attr = attr?;
        let key = attr.key.0;
        if required.contains(&key) {
            required_seen += 1;
        } else if !optional.contains(&key) {
            return None;
        }

        if attr.value.contains(&b'<') {
            return None;
        }
        let value = attr.decode_and_unescape_value(decoder).ok()?;
        if !xml_chars(&value) {
            return None;
        }
        let valid = match (element, key) {
            (Node, b"name") if parent.is_none() => ObjectPath::try_from(value.as_ref()).is_ok(),
            (Node, b"name") => {
                !value.is_empty()
                    && !value.starts_with('/')
                    && ObjectPath::try_from(format!("/{value}")).is_ok()
            }
            (Interface | Annotation, b"name") => InterfaceName::try_from(value.as_ref()).is_ok(),
            (_, b"name") => MemberName::try_from(value.as_ref()).is_ok(),
            (_, b"access") => matches!(value.as_ref(), "read" | "write" | "readwrite"),
            (_, b"direction") => matches!(value.as_ref(), "in" | "out"),
            (_, b"type") => {
                !value.is_empty()
                    && value.len() <= 255
                    && Signature::from_bytes(value.as_bytes()).is_ok()
            }
            _ => true,
        };
        if !valid {
            return None;
        }
    }
    (required_seen == required.len()).then_some(element)
}

// quick-xml checks quoting and duplicate attributes but allows adjacent
// attributes. Each key borrows its bytes from the tag, so the preceding
// byte can be checked against XML's required separator.
fn attributes_with_spacing<'a>(
    tag: &'a BytesStart<'_>,
) -> impl Iterator<Item = Option<Attribute<'a>>> {
    tag.attributes().map(|attr| {
        let attr = attr.ok()?;
        let offset = (attr.key.0.as_ptr() as usize).checked_sub(tag.as_ptr() as usize)?;
        xml_space(*tag.get(offset.checked_sub(1)?)?).then_some(attr)
    })
}

#[cfg(test)]
mod tests {
    use super::root_has_interfaces;

    #[test]
    fn only_interfaces_on_the_probed_node_count() {
        let with_child =
            "<node><node name='child'><interface name='org.example.Child'/></node></node>";
        assert_eq!(root_has_interfaces(with_child), Some(false));
        assert_eq!(root_has_interfaces("<node/>"), Some(false));

        let registered = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
  "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node name="/org/example/Widget">
    <!-- a real interface on the probed node -->
    <interface name="org.a11y.atspi.Accessible">
        <method name="GetInterfaces">
            <arg direction="out" type="as"/>
        </method>
        <property name="AccessibleId" type="s" access="read">
            <annotation name="org.example.Description" value="Mark &amp; label"/>
        </property>
    </interface>
</node>
"#;
        assert_eq!(root_has_interfaces(registered), Some(true));
    }

    #[test]
    fn an_invalid_document_is_inconclusive_even_after_an_interface() {
        for xml in [
            "<node name=broken/>",
            "<node><interface/></node>",
            "<node><interface name=''/></node>",
            "<node><node name='child'><html/></node></node>",
            "<node><node name='child'><interface/></node></node>",
            "<node><interface name='org.example.Live'/><node name=broken/></node>",
            "<node><interface name='org.example.Live'/></node><node/>",
            "<node><interface name='org.example.Live'></node>",
            "<node><interface name='org.example.Live' name='org.example.Other'/></node>",
            "<node><interface name='org.example.Live'><arg type='s'/></interface></node>",
            "<node><interface name='org.example.Live'><property name='Value' type='s'access='read'/></interface></node>",
            "<node name='/&bogus;'/>",
            "<node name='/&#0;'/>",
            " <?xml version='1.0'?><node/>",
            "<?xml version='1.0' version='1.0'?><node/>",
            "<!DOCTYPE other><node/>",
            "<node><!-- un--closed --></node>",
        ] {
            assert_eq!(root_has_interfaces(xml), None, "{xml}");
        }
    }
}
