//! A tiny element tree over quick-xml, enough to read WebDAV multistatus answers. Names are
//! local names (namespace prefixes dropped), which is how CalDAV servers vary.
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::model::{CalendarError, Result};

#[derive(Debug, Default, Clone)]
pub(crate) struct Node {
    pub name: String,
    pub children: Vec<Node>,
    pub text: String,
    /// The element's `name` attribute (`<c:comp name="VEVENT"/>`).
    pub name_attr: Option<String>,
}

impl Node {
    /// The first descendant (depth-first, self excluded) named `name`.
    pub fn find(&self, name: &str) -> Option<&Node> {
        for child in &self.children {
            if child.name == name {
                return Some(child);
            }
            if let Some(found) = child.find(name) {
                return Some(found);
            }
        }
        None
    }

    /// Every descendant named `name`, outermost first; a match's own descendants are not
    /// searched.
    pub fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a Node>) {
        for child in &self.children {
            if child.name == name {
                out.push(child);
            } else {
                child.find_all(name, out);
            }
        }
    }

    pub fn all(&self, name: &str) -> Vec<&Node> {
        let mut out = Vec::new();
        self.find_all(name, &mut out);
        out
    }

    pub fn text_of(&self, name: &str) -> Option<String> {
        self.find(name).map(|node| node.text.trim().to_owned())
    }
}

fn local(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

fn element(start: &quick_xml::events::BytesStart<'_>) -> Node {
    let name_attr = start
        .attributes()
        .flatten()
        .find(|attr| attr.key.local_name().as_ref() == b"name")
        .and_then(|attr| attr.unescape_value().ok().map(|value| value.into_owned()));
    Node {
        name: local(start.local_name().as_ref()),
        name_attr,
        ..Node::default()
    }
}

pub(crate) fn parse(xml: &str) -> Result<Node> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<Node> = vec![Node::default()];
    let bad = |error: quick_xml::Error| CalendarError::Parse(format!("XML: {error}"));
    loop {
        match reader.read_event().map_err(bad)? {
            Event::Start(start) => stack.push(element(&start)),
            Event::Empty(empty) => {
                let node = element(&empty);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                }
            }
            Event::Text(text) => {
                let value = text.unescape().map_err(bad)?;
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&value);
                }
            }
            Event::CData(data) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::End(_) => {
                if stack.len() > 1 {
                    let node = stack.pop().unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err(CalendarError::Parse("XML ended inside an element".into()));
    }
    Ok(stack.pop().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_prefixed_elements_entities_and_cdata() {
        let root = parse(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/a%20b/</d:href>
            <x:data xmlns:x="urn:x">A&amp;B</x:data><y><![CDATA[<raw>]]></y><d:empty/></d:response></d:multistatus>"#,
        )
        .unwrap();
        let response = root.find("response").unwrap();
        assert_eq!(response.text_of("href").as_deref(), Some("/a%20b/"));
        assert_eq!(response.text_of("data").as_deref(), Some("A&B"));
        assert_eq!(response.text_of("y").as_deref(), Some("<raw>"));
        assert!(response.find("empty").is_some());
        assert!(parse("<a><b></a>").is_err());
    }
}
