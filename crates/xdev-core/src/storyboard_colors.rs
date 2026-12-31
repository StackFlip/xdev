//! The colours of a launch screen, as `UIKit` stores them. Recorded like the views in
//! [`crate::storyboard_views`].

use crate::storyboard_nib::{NibProps, NibRef, NibValue};
use crate::storyboard_views::ViewEncoder;
use crate::storyboard_xml::XmlTree;

/// Parts of a colour below a millionth are zero in its text.
const SHORT_DIGITS_MAX: usize = 8;

impl ViewEncoder<'_> {
    /// The colour in the role `key` of an element.
    pub(crate) fn color_of(&mut self, element: usize, key: &str) -> Option<NibRef> {
        let color = self.tree.keyed(element, "color", key)?;
        self.color(color)
    }

    /// A colour, with its name if it comes from iOS or from the asset catalog. The numbers beside a
    /// name are those that Interface Builder shows.
    fn color(&mut self, element: usize) -> Option<NibRef> {
        let tree = self.tree;
        let system = tree.attr(element, "systemColor");
        let named = tree.attr(element, "name");
        let shown = match (system, named) {
            (Some(name), _) => self.resource_color("systemColor", name),
            (None, Some(name)) => self.resource_color("namedColor", name),
            (None, None) => Some(element),
        };
        let mut props = Vec::new();
        if let Some(name) = system {
            props.push(("UISystemColorName", NibValue::Object(self.nib.string(name))));
        } else if let Some(name) = named {
            let name = self.nib.string(name);
            props.push(("UIDynamicCatalogName", NibValue::Object(name)));
            props.push(("UIDynamicCatalogUseNibBundle", NibValue::Bool(true)));
        } else if is_black(tree, element) {
            let name = self.nib.string("blackColor");
            props.push(("UISystemColorName", NibValue::Object(name)));
        }
        let components = shown.and_then(|shown| components(tree, shown, shown != element));
        props.extend(match (components, props.is_empty()) {
            (Some(components), _) => components,
            // A colour of iOS needs no numbers, an unknown one can't be drawn.
            (None, true) => return None,
            (None, false) => white(1.0, 1.0, false),
        });
        Some(self.share("UIColor", props))
    }

    fn resource_color(&self, kind: &str, name: &str) -> Option<usize> {
        let tree = self.tree;
        let resource = tree
            .all("resources")
            .flat_map(|resources| tree.children(resources))
            .find(|&r| tree.name(r) == kind && tree.attr(r, "name") == Some(name))?;
        tree.child(resource, "color")
    }

    pub(crate) fn label_color(&mut self) -> NibRef {
        let name = self.nib.string("labelColor");
        let mut props = vec![("UISystemColorName", NibValue::Object(name))];
        props.extend(white(0.0, 1.0, false));
        self.share("UIColor", props)
    }
}

/// `UIKit` has an object of its own for black, which keeps its name.
fn is_black(tree: &XmlTree, color: usize) -> bool {
    tree.number(color, "white") == Some(0.0) && tree.number(color, "alpha").unwrap_or(1.0) >= 1.0
}

/// The numbers of a `<color>` element.
fn components(tree: &XmlTree, color: usize, exact: bool) -> Option<NibProps> {
    let alpha = tree.number(color, "alpha").unwrap_or(1.0);
    if let Some(level) = tree.number(color, "white") {
        return Some(white(level, alpha, exact));
    }
    let [red, green, blue] = ["red", "green", "blue"].map(|name| tree.number(color, name));
    let (mut red, mut green, mut blue) = (red?, green?, blue?);
    let wide = tree.attr(color, "customColorSpace") == Some("displayP3");
    let exact = exact || wide;
    if wide {
        [red, green, blue] = srgb_of_p3([red, green, blue]).map(|part| f64::from(to_f32(part)));
    }
    let mut props = vec![("UIColorComponentCount", NibValue::Int(4))];
    push_component(&mut props, ("UIRed", "UIRed-Double"), red, exact);
    push_component(&mut props, ("UIGreen", "UIGreen-Double"), green, exact);
    push_component(&mut props, ("UIBlue", "UIBlue-Double"), blue, exact);
    push_component(&mut props, ("UIAlpha", "UIAlpha-Double"), alpha, exact);
    let text = short_numbers(&[red, green, blue], alpha);
    props.push(("NSRGB", NibValue::Data(text.into_bytes())));
    props.push(("NSColorSpace", NibValue::Int(2)));
    Some(props)
}

fn white(level: f64, alpha: f64, exact: bool) -> NibProps {
    let mut props = vec![("UIColorComponentCount", NibValue::Int(2))];
    push_component(&mut props, ("UIWhite", "UIWhite-Double"), level, exact);
    push_component(&mut props, ("UIAlpha", "UIAlpha-Double"), alpha, exact);
    let text = short_numbers(&[level], alpha);
    props.push(("NSWhite", NibValue::Data(text.into_bytes())));
    props.push(("NSColorSpace", NibValue::Int(4)));
    props
}

/// A component as a small number, and as a precise one where that says more.
fn push_component(
    props: &mut NibProps,
    (key, precise_key): (&'static str, &'static str),
    value: f64,
    exact: bool,
) {
    let small = to_f32(value);
    props.push((key, NibValue::Float(small)));
    // Interface Builder rounds the colours that it doesn't look up to ten places.
    let precise = if exact {
        value
    } else {
        format!("{value:.10}").parse().unwrap_or(value)
    };
    if f64::from(small).total_cmp(&precise).is_ne() {
        props.push((precise_key, NibValue::Double(precise)));
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the format stores a rounded copy beside the precise number"
)]
pub(crate) const fn to_f32(value: f64) -> f32 {
    value as f32
}

/// The components as text with three digits, the alpha only if it isn't 1.
fn short_numbers(components: &[f64], alpha: f64) -> String {
    let mut numbers: Vec<String> = components.iter().copied().map(short_number).collect();
    if alpha.total_cmp(&1.0).is_ne() {
        numbers.push(short_number(alpha));
    }
    numbers.join(" ")
}

/// Three digits from the first that isn't zero, as in C's `%.3g`.
fn short_number(number: f64) -> String {
    let (mut digits, mut edge) = (2, 1.0);
    while number.abs() < edge && digits < SHORT_DIGITS_MAX {
        (digits, edge) = (digits + 1, edge / 10.0);
    }
    let text = format!("{number:.digits$}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A Display P3 colour in sRGB, where parts below 0 and above 1 stand for what sRGB lacks. The
/// matrix follows from the primaries that both standards publish, for the same white (D65).
fn srgb_of_p3(color: [f64; 3]) -> [f64; 3] {
    let [red, green, blue] = color.map(linear);
    P3_TO_SRGB.map(|[r, g, b]| curved(b.mul_add(blue, r.mul_add(red, g * green))))
}

const P3_TO_SRGB: [[f64; 3]; 3] = [
    [1.224_940_18, -0.224_940_18, 0.0],
    [-0.042_056_95, 1.042_056_95, 0.0],
    [-0.019_637_55, -0.078_636_05, 1.098_273_6],
];

/// The transfer curve that sRGB and Display P3 share (IEC 61966-2-1).
fn linear(part: f64) -> f64 {
    if part <= 0.040_45 {
        part / 12.92
    } else {
        ((part + 0.055) / 1.055).powf(2.4)
    }
}

/// The inverse of [`linear`], mirrored for parts below 0.
fn curved(light: f64) -> f64 {
    let size = light.abs();
    let part = if size <= 0.003_130_8 {
        size * 12.92
    } else {
        1.055_f64.mul_add(size.powf(1.0 / 2.4), -0.055)
    };
    part.copysign(light)
}
