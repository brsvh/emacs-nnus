// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! OPML 1.0 / 2.0 subscription list parser and serializer.

use std::collections::{BTreeMap, HashSet};

use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, Event};
use quick_xml::{Reader, Writer};

use crate::FeedError;

/// One feed subscription entry parsed from or written to OPML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpmlEntry {
    /// Feed XML/JSON URL (`xmlUrl` attribute).
    pub url: String,
    /// Optional human-readable feed title (`title` or `text`).
    pub title: Option<String>,
    /// Optional website URL (`htmlUrl` attribute).
    pub html_url: Option<String>,
    /// Nested `<outline>` folder path enclosing this feed.
    pub folder_path: Vec<String>,
}

/// Parse an OPML 1.0 or 2.0 XML document into feed entries.
///
/// Container `<outline>` elements without an `xmlUrl` attribute
/// build [`OpmlEntry::folder_path`]; duplicate `xmlUrl` values are
/// deduplicated while preserving first-seen order.
///
/// # Errors
///
/// Returns [`FeedError::Opml`] on malformed XML.
pub fn parse_opml(xml: &[u8]) -> Result<Vec<OpmlEntry>, FeedError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);

    let mut entries = Vec::new();
    let mut seen_urls = HashSet::<String>::new();
    let mut folder_stack: Vec<Option<String>> = Vec::new();
    let mut buf = Vec::new();

    loop {
        buf.clear();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e))
                if e.local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                let attrs = extract_outline_attrs(&e, &reader)?;
                if let Some(url) = attrs.xml_url {
                    push_entry(
                        &mut entries,
                        &mut seen_urls,
                        url,
                        attrs.title,
                        attrs.html_url,
                        &folder_stack,
                    );
                    folder_stack.push(None);
                } else {
                    folder_stack.push(attrs.title);
                }
            }
            Ok(Event::Empty(e))
                if e.local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                let attrs = extract_outline_attrs(&e, &reader)?;
                if let Some(url) = attrs.xml_url {
                    push_entry(
                        &mut entries,
                        &mut seen_urls,
                        url,
                        attrs.title,
                        attrs.html_url,
                        &folder_stack,
                    );
                }
            }
            Ok(Event::End(e))
                if e.local_name()
                    .as_ref()
                    .eq_ignore_ascii_case(b"outline") =>
            {
                let _ = folder_stack.pop();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(FeedError::Opml(format!(
                    "XML parse error at byte {}: {err}",
                    reader.error_position()
                )));
            }
        }
    }
    Ok(entries)
}

/// Serialize feed entries into a canonical UTF-8 OPML 2.0 document.
///
/// Entries with a non-empty [`OpmlEntry::folder_path`] are grouped
/// inside nested folder `<outline>` elements.
///
/// # Errors
///
/// Returns [`FeedError::Opml`] if XML generation fails.
pub fn write_opml(
    title: &str,
    entries: &[OpmlEntry],
) -> Result<String, FeedError> {
    let mut root = FolderNode::default();
    for entry in entries {
        root.insert(&entry.folder_path, entry);
    }

    let mut writer = Writer::new_with_indent(Vec::new(), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new(
            "1.0",
            Some("UTF-8"),
            None,
        )))
        .map_err(xml_err)?;

    let mut opml = BytesStart::new("opml");
    opml.push_attribute(("version", "2.0"));
    writer.write_event(Event::Start(opml)).map_err(xml_err)?;

    writer
        .write_event(Event::Start(BytesStart::new("head")))
        .map_err(xml_err)?;
    writer
        .write_event(Event::Start(BytesStart::new("title")))
        .map_err(xml_err)?;
    writer
        .write_event(Event::Text(quick_xml::events::BytesText::new(
            title,
        )))
        .map_err(xml_err)?;
    writer
        .write_event(Event::End(BytesEnd::new("title")))
        .map_err(xml_err)?;
    writer
        .write_event(Event::End(BytesEnd::new("head")))
        .map_err(xml_err)?;

    writer
        .write_event(Event::Start(BytesStart::new("body")))
        .map_err(xml_err)?;
    write_folder_node(&mut writer, &root)?;
    writer
        .write_event(Event::End(BytesEnd::new("body")))
        .map_err(xml_err)?;
    writer
        .write_event(Event::End(BytesEnd::new("opml")))
        .map_err(xml_err)?;

    let mut bytes = writer.into_inner();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    String::from_utf8(bytes)
        .map_err(|err| FeedError::Opml(err.to_string()))
}

#[derive(Default)]
struct OutlineAttrs {
    xml_url: Option<String>,
    title: Option<String>,
    html_url: Option<String>,
}

fn extract_outline_attrs(
    elem: &BytesStart<'_>,
    reader: &Reader<&[u8]>,
) -> Result<OutlineAttrs, FeedError> {
    let mut out = OutlineAttrs::default();
    let mut text_fallback: Option<String> = None;
    for attr_res in elem.attributes() {
        let attr = attr_res.map_err(|err| {
            FeedError::Opml(format!("invalid OPML attribute: {err}"))
        })?;
        let val = attr
            .decoded_and_normalized_value(
                quick_xml::XmlVersion::Implicit1_0,
                reader.decoder(),
            )
            .map_err(|err| {
                FeedError::Opml(format!(
                    "failed decoding OPML attribute: {err}"
                ))
            })?;
        let trimmed = val.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = attr.key.as_ref();
        if key.eq_ignore_ascii_case(b"xmlUrl") {
            out.xml_url = Some(trimmed.to_owned());
        } else if key.eq_ignore_ascii_case(b"title") {
            out.title = Some(trimmed.to_owned());
        } else if key.eq_ignore_ascii_case(b"text") {
            text_fallback = Some(trimmed.to_owned());
        } else if key.eq_ignore_ascii_case(b"htmlUrl") {
            out.html_url = Some(trimmed.to_owned());
        }
    }
    if out.title.is_none() {
        out.title = text_fallback;
    }
    Ok(out)
}

fn push_entry(
    entries: &mut Vec<OpmlEntry>,
    seen_urls: &mut HashSet<String>,
    url: String,
    title: Option<String>,
    html_url: Option<String>,
    folder_stack: &[Option<String>],
) {
    if !seen_urls.insert(url.clone()) {
        return;
    }
    let folder_path =
        folder_stack.iter().filter_map(|opt| opt.clone()).collect();
    entries.push(OpmlEntry {
        url,
        title,
        html_url,
        folder_path,
    });
}

#[derive(Default)]
struct FolderNode<'a> {
    entries: Vec<&'a OpmlEntry>,
    children: BTreeMap<String, FolderNode<'a>>,
}

impl<'a> FolderNode<'a> {
    fn insert(&mut self, path: &[String], entry: &'a OpmlEntry) {
        if let Some((head, tail)) = path.split_first() {
            self.children
                .entry(head.clone())
                .or_default()
                .insert(tail, entry);
        } else {
            self.entries.push(entry);
        }
    }
}

fn write_folder_node(
    writer: &mut Writer<Vec<u8>>,
    node: &FolderNode<'_>,
) -> Result<(), FeedError> {
    for entry in &node.entries {
        let mut el = BytesStart::new("outline");
        let label = entry.title.as_deref().unwrap_or(&entry.url);
        el.push_attribute(("type", "rss"));
        el.push_attribute(("text", label));
        el.push_attribute(("title", label));
        el.push_attribute(("xmlUrl", entry.url.as_str()));
        if let Some(ref html) = entry.html_url {
            el.push_attribute(("htmlUrl", html.as_str()));
        }
        writer.write_event(Event::Empty(el)).map_err(xml_err)?;
    }
    for (folder, child) in &node.children {
        let mut el = BytesStart::new("outline");
        el.push_attribute(("text", folder.as_str()));
        el.push_attribute(("title", folder.as_str()));
        writer.write_event(Event::Start(el)).map_err(xml_err)?;
        write_folder_node(writer, child)?;
        writer
            .write_event(Event::End(BytesEnd::new("outline")))
            .map_err(xml_err)?;
    }
    Ok(())
}

fn xml_err(err: std::io::Error) -> FeedError {
    FeedError::Opml(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_nested_opml_folders_and_deduplicates()
    -> Result<(), FeedError> {
        let doc = br#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
    <head><title>Subscriptions</title></head>
    <body>
        <outline text="Top Feed" type="rss"
            xmlUrl="https://example.org/top.xml" />
        <outline text="Tech" title="Tech">
            <outline text="Emacs">
                <outline text="Planet" title="Planet Emacslife"
                    xmlUrl="https://planet.emacslife.com/atom.xml"
                    htmlUrl="https://planet.emacslife.com/" />
                <outline text="Duplicate"
                    xmlUrl="https://planet.emacslife.com/atom.xml" />
            </outline>
        </outline>
    </body>
</opml>"#;
        let parsed = parse_opml(doc)?;
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].url, "https://example.org/top.xml");
        assert!(parsed[0].folder_path.is_empty());
        assert_eq!(
            parsed[1].title.as_deref(),
            Some("Planet Emacslife")
        );
        assert_eq!(parsed[1].folder_path, vec!["Tech", "Emacs"]);

        let rendered = write_opml("nnus Feeds", &parsed)?;
        let reparsed = parse_opml(rendered.as_bytes())?;
        assert_eq!(reparsed, parsed);
        Ok(())
    }
}
