//! The elements of a `.storyboard` or `.xib` document.

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::error::{ErrorCode, XdevError};

const XML_BYTES_MAX: usize = 16 * 1024 * 1024;
const XML_ELEMENTS_MAX: usize = 50_000;
const XML_DEPTH_MAX: usize = 128;

#[derive(Debug, Default)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<usize>,
}

/// Elements in document order, without the text between them.
#[derive(Debug, Default)]
pub(crate) struct XmlTree {
    elements: Vec<XmlElement>,
}

fn invalid(detail: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("cannot read the storyboard: {detail}"),
    )
}

impl XmlTree {
    /// # Errors
    ///
    /// Returns [`XdevError`] for XML that isn't well-formed or is beyond the limits.
    pub(crate) fn parse(xml: &str) -> Result<Self, XdevError> {
        if xml.len() > XML_BYTES_MAX {
            return Err(invalid(&format!("larger than {XML_BYTES_MAX} bytes")));
        }
        let mut reader = Reader::from_str(xml.trim_start_matches('\u{feff}'));
        let mut tree = Self::default();
        let mut open: Vec<usize> = Vec::new();
        loop {
            match reader
                .read_event()
                .map_err(|err| invalid(&err.to_string()))?
            {
                Event::Start(tag) => {
                    if open.len() >= XML_DEPTH_MAX {
                        return Err(invalid("nested too deeply"));
                    }
                    let element = tree.add_tag(&tag, open.last().copied())?;
                    open.push(element);
                }
                Event::Empty(tag) => {
                    tree.add_tag(&tag, open.last().copied())?;
                }
                Event::End(_) => {
                    open.pop();
                }
                Event::Eof => break,
                _ => {}
            }
        }
        if let Some(element) = open.last().and_then(|&index| tree.elements.get(index)) {
            return Err(invalid(&format!("<{}> has no end", element.name)));
        }
        Ok(tree)
    }

    fn add_tag(&mut self, tag: &BytesStart<'_>, parent: Option<usize>) -> Result<usize, XdevError> {
        if self.elements.len() >= XML_ELEMENTS_MAX {
            return Err(invalid("too many elements"));
        }
        let mut attrs = Vec::new();
        for attr in tag.attributes() {
            let attr = attr.map_err(|err| invalid(&err.to_string()))?;
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| invalid(&err.to_string()))?;
            attrs.push((attr.key.as_ref().to_owned(), value.into_owned()));
        }
        Ok(self.add(tag.name().as_ref(), attrs, parent))
    }

    /// Adds an element at the end of `parent`.
    pub(crate) fn add(
        &mut self,
        name: &str,
        attrs: Vec<(String, String)>,
        parent: Option<usize>,
    ) -> usize {
        let index = self.elements.len();
        self.elements.push(XmlElement {
            name: name.to_owned(),
            attrs,
            children: Vec::new(),
        });
        if let Some(parent) = parent.and_then(|parent| self.elements.get_mut(parent)) {
            parent.children.push(index);
        }
        index
    }

    pub(crate) fn name(&self, element: usize) -> &str {
        self.elements.get(element).map_or("", |e| e.name.as_str())
    }

    pub(crate) fn attr(&self, element: usize, name: &str) -> Option<&str> {
        let attrs = &self.elements.get(element)?.attrs;
        let found = attrs.iter().find(|(key, _)| key == name)?;
        Some(found.1.as_str())
    }

    /// Xcode writes `YES` and `NO`, tools that build on XML libraries `true` and `false`.
    pub(crate) fn flag(&self, element: usize, name: &str) -> Option<bool> {
        match self.attr(element, name)? {
            "YES" | "true" => Some(true),
            "NO" | "false" => Some(false),
            _ => None,
        }
    }

    pub(crate) fn number(&self, element: usize, name: &str) -> Option<f64> {
        let number = self.attr(element, name)?.trim().parse::<f64>().ok()?;
        number.is_finite().then_some(number)
    }

    pub(crate) fn children(&self, element: usize) -> impl Iterator<Item = usize> + '_ {
        let children = self.elements.get(element).map(|e| e.children.as_slice());
        children.unwrap_or_default().iter().copied()
    }

    pub(crate) fn child(&self, element: usize, name: &str) -> Option<usize> {
        self.children(element)
            .find(|&child| self.name(child) == name)
    }

    /// The child with this role: `<color key="backgroundColor" …>`.
    pub(crate) fn keyed(&self, element: usize, name: &str, key: &str) -> Option<usize> {
        self.children(element)
            .find(|&child| self.name(child) == name && self.attr(child, "key") == Some(key))
    }

    pub(crate) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = usize> + 'a {
        let elements = self.elements.iter().enumerate();
        elements.filter_map(move |(index, element)| (element.name == name).then_some(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_attributes_and_children() {
        let tree = XmlTree::parse(
            "\u{feff}<?xml version=\"1.0\"?><!-- a > b --><a x='1 &lt; 2&#10;3'><b key=\"k\" on=\"YES\" n=\"0.5\"/>text<b off=\"false\"/></a>",
        )
        .unwrap();
        let root = tree.all("a").next().unwrap();
        assert_eq!(tree.attr(root, "x"), Some("1 < 2\n3"));
        let keyed = tree.keyed(root, "b", "k").unwrap();
        assert_eq!(tree.flag(keyed, "on"), Some(true));
        assert_eq!(tree.number(keyed, "n"), Some(0.5));
        assert_eq!(tree.children(root).count(), 2);
        let last = tree.all("b").last().unwrap();
        assert_eq!(tree.flag(last, "off"), Some(false));
        assert_eq!(tree.flag(last, "key"), None);
        assert_eq!(tree.name(9), "");
    }

    #[test]
    fn refuses_broken_and_endless_documents() {
        for broken in ["<a><b></a>", "<a>", "<a x=1/>", "<a x=\"&other;\"/>"] {
            assert!(XmlTree::parse(broken).is_err(), "{broken}");
        }
        let deep = "<a>".repeat(XML_DEPTH_MAX + 1);
        let message = XmlTree::parse(&deep).unwrap_err();
        assert!(message.message().contains("too deeply"));
        let many = format!("<a>{}</a>", "<b/>".repeat(XML_ELEMENTS_MAX));
        assert!(XmlTree::parse(&many).is_err());
    }

    #[test]
    fn numbers_are_finite() {
        let tree = XmlTree::parse("<a x='nan' y='inf' z=' 2 ' w='-1.5'/>").unwrap();
        assert_eq!(tree.number(0, "x"), None);
        assert_eq!(tree.number(0, "y"), None);
        assert_eq!(tree.number(0, "z"), Some(2.0));
        assert_eq!(tree.number(0, "w"), Some(-1.5));
    }
}
