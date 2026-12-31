//! The labels of a launch screen and their fonts, as `UIKit` stores them. Recorded like the views
//! in [`crate::storyboard_views`].

use crate::storyboard_colors::to_f32;
use crate::storyboard_nib::{NibProps, NibRef, NibValue};
use crate::storyboard_views::{ViewEncoder, position, whole};
use crate::storyboard_xml::XmlTree;

/// `NSLineBreakMode`, in its numeric order.
const LINE_BREAK_MODES: [&str; 6] = [
    "wordWrap",
    "characterWrap",
    "clip",
    "headTruncation",
    "tailTruncation",
    "middleTruncation",
];
const LINE_BREAK_DEFAULT: i64 = 4;
/// `NSTextAlignment`, in its numeric order.
const TEXT_ALIGNMENTS: [&str; 5] = ["left", "center", "right", "justified", "natural"];

const FONT_SIZE: f64 = 17.0;
/// The size beside a text style. iOS takes the style's own.
const STYLE_SIZE: f64 = 14.0;
const ITALIC: i64 = 1;
const BOLD: i64 = 2;
/// Options of a font descriptor: found by its use, or by its name.
const SYSTEM_OPTIONS: i64 = 0x8000_8404;
const NAMED_OPTIONS: i64 = 0x8000_0000;

/// A weight of the system font.
#[derive(Debug)]
struct Weight {
    /// In Interface Builder.
    name: &'static str,
    font: &'static str,
    usage: &'static str,
    traits: i64,
}

const fn weight(
    name: &'static str,
    font: &'static str,
    usage: &'static str,
    traits: i64,
) -> Weight {
    Weight {
        name,
        font,
        usage,
        traits,
    }
}

const REGULAR: Weight = weight("regular", ".SFUI-Regular", "CTFontRegularUsage", 0);
const SEMIBOLD: Weight = weight("semibold", ".SFUI-Semibold", "CTFontDemiUsage", BOLD);
const BOLD_SYSTEM: Weight = weight("bold", ".SFUI-Bold", "CTFontEmphasizedUsage", BOLD);
const ITALIC_SYSTEM: Weight = weight("", ".SFUI-RegularItalic", "CTFontObliqueUsage", ITALIC);
const WEIGHTS: [Weight; 8] = [
    SEMIBOLD,
    BOLD_SYSTEM,
    weight("light", ".SFUI-Light", "CTFontLightUsage", 8),
    weight("medium", ".SFUI-Medium", "CTFontMediumUsage", 0),
    weight("heavy", ".SFUI-Heavy", "CTFontHeavyUsage", BOLD),
    weight("thin", ".SFUI-Thin", "CTFontThinUsage", 4),
    weight(
        "ultraLight",
        ".SFUI-Ultralight",
        "CTFontUltraLightUsage",
        16,
    ),
    weight("black", ".SFUI-Black", "CTFontBlackUsage", BOLD),
];

/// The font of a label.
#[derive(Debug)]
enum Font<'a> {
    System(Weight, f64),
    /// A font by its `PostScript` name.
    Named(&'a str, f64),
    /// A text style, whose size the person who uses the device chooses.
    Style(&'a str),
}

impl<'a> Font<'a> {
    fn read(tree: &'a XmlTree, label: usize) -> Self {
        let description = tree.keyed(label, "fontDescription", "fontDescription");
        let read = |name| description.and_then(|element| tree.attr(element, name));
        if let Some(style) = read("style") {
            return Self::Style(style);
        }
        let size = description.and_then(|element| tree.number(element, "pointSize"));
        let size = size.filter(|size| *size > 0.0).unwrap_or(FONT_SIZE);
        if let Some(name) = read("name") {
            return Self::Named(name, size);
        }
        let by_name = |name| WEIGHTS.into_iter().find(|weight| weight.name == name);
        let weight = match read("type") {
            Some("boldSystem") => BOLD_SYSTEM,
            Some("italicSystem") => ITALIC_SYSTEM,
            _ => read("weight").and_then(by_name).unwrap_or(REGULAR),
        };
        Self::System(weight, size)
    }

    const fn size(&self) -> f64 {
        match self {
            Self::System(_, size) | Self::Named(_, size) => *size,
            Self::Style(_) => FONT_SIZE,
        }
    }
}

/// What the name of a font says about it.
fn traits_of(name: &str) -> i64 {
    let has = |word| name.contains(word);
    let italic = if has("Italic") || has("Oblique") {
        ITALIC
    } else {
        0
    };
    if has("Bold") { italic | BOLD } else { italic }
}

impl ViewEncoder<'_> {
    pub(crate) fn label(&mut self, element: usize) -> NibProps {
        let tree = self.tree;
        let mut props = Vec::new();
        if let Some(text) = tree.attr(element, "text") {
            props.push(("UIText", NibValue::Object(self.nib.string(text))));
        }
        let font = Font::read(tree, element);
        props.push(("UIFont", NibValue::Object(self.font(&font))));
        let color = self
            .color_of(element, "textColor")
            .unwrap_or_else(|| self.label_color());
        props.push(("UITextColor", NibValue::Object(color)));
        if let Some(color) = self.color_of(element, "shadowColor") {
            props.push(("UIShadowColor", NibValue::Object(color)));
        }
        let shadow = tree.keyed(element, "size", "shadowOffset");
        let shadow = shadow.map_or([0.0, -1.0], |size| {
            ["width", "height"].map(|side| tree.number(size, side).unwrap_or(0.0))
        });
        props.push(("UIShadowOffset", NibValue::doubles(&shadow)));
        props.extend(self.text_layout(element, font.size()));
        let key = "UIDisableUpdateTextColorOnTraitCollectionChange";
        props.push((key, NibValue::Bool(true)));
        props
    }

    /// How the text fills its label.
    fn text_layout(&self, element: usize, font_size: f64) -> NibProps {
        let tree = self.tree;
        let mut props = Vec::new();
        if let Some(lines) = tree.number(element, "numberOfLines").and_then(whole) {
            props.push(("UINumberOfLines", NibValue::Int(lines)));
        }
        if tree.flag(element, "adjustsFontSizeToFit") != Some(false) {
            props.push(("UIAdjustsFontSizeToFit", NibValue::Bool(true)));
        }
        let smallest = tree.number(element, "minimumFontSize");
        if let Some(smallest) = smallest {
            props.push(("UIMinimumFontSize", NibValue::Float(to_f32(smallest))));
        }
        let mode = tree.attr(element, "lineBreakMode");
        if let Some(mode) = mode
            .and_then(|mode| position(&LINE_BREAK_MODES, mode))
            .filter(|mode| *mode != LINE_BREAK_DEFAULT)
        {
            props.push(("UILineBreakMode", NibValue::Int(mode)));
        }
        let alignment = tree.attr(element, "textAlignment");
        let alignment = alignment.and_then(|name| position(&TEXT_ALIGNMENTS, name));
        props.push(("UITextAlignment", NibValue::Int(alignment.unwrap_or(0))));
        if let Some(width) = tree.number(element, "preferredMaxLayoutWidth") {
            let width = NibValue::Float(to_f32(width));
            props.push(("UIPreferredMaxLayoutWidth", width));
        }
        if let Some(smallest) = smallest {
            let scale = to_f32(smallest / font_size);
            props.push(("UIMinimumScaleFactor", NibValue::Float(scale)));
        }
        props
    }

    /// Equal fonts are one object.
    fn font(&mut self, font: &Font<'_>) -> NibRef {
        let key = format!("{font:?}");
        if let Some(&known) = self.shared.get(&key) {
            return known;
        }
        let object = self.new_font(font);
        self.shared.insert(key, object);
        object
    }

    fn new_font(&mut self, font: &Font<'_>) -> NibRef {
        match font {
            Font::System(weight, size) => {
                let class = if weight.name == BOLD_SYSTEM.name {
                    "NSMutableDictionary"
                } else {
                    "NSDictionary"
                };
                let entries = self.system_attributes(weight, *size);
                let descriptor = self.descriptor(class, &entries, SYSTEM_OPTIONS);
                let traits = weight.traits;
                self.font_object(weight.font, descriptor, [*size; 2], traits, true)
            }
            Font::Named(name, size) => {
                let mut entries = vec![self.nib.string("NSFontNameAttribute")];
                entries.push(self.nib.string(name));
                entries.extend(self.size_attribute(*size));
                let descriptor = self.descriptor("NSDictionary", &entries, NAMED_OPTIONS);
                self.font_object(name, descriptor, [*size; 2], traits_of(name), false)
            }
            Font::Style(style) => {
                let weight = if *style == "UICTFontTextStyleHeadline" {
                    SEMIBOLD
                } else {
                    REGULAR
                };
                let style = ("UIIBTextStyle", NibValue::Object(self.nib.string(style)));
                let sizes = [0.0, STYLE_SIZE];
                self.font_object(weight.font, style, sizes, weight.traits, true)
            }
        }
    }

    /// Keys and values in turn.
    fn system_attributes(&mut self, weight: &Weight, size: f64) -> Vec<NibRef> {
        let mut entries = Vec::new();
        if weight.traits == ITALIC {
            let italic = self.share("NSNumber", vec![("NS.intval", NibValue::Int(ITALIC))]);
            let traits = [self.nib.string("NSCTFontSymbolicTrait"), italic];
            entries.push(self.nib.string("NSCTFontTraitsAttribute"));
            entries.push(self.nib.collection("NSDictionary", &traits));
        }
        entries.push(self.nib.string("NSCTFontUIUsageAttribute"));
        entries.push(self.nib.string(weight.usage));
        if weight.name == BOLD_SYSTEM.name {
            entries.push(self.nib.string("NSCTFontUIUsageOverrideAttribute"));
            entries.push(self.nib.string("CTFontBoldUsage"));
        }
        entries.extend(self.size_attribute(size));
        entries
    }

    fn size_attribute(&mut self, size: f64) -> [NibRef; 2] {
        let number = self.share("NSNumber", vec![("NS.dblval", NibValue::Double(size))]);
        [self.nib.string("NSFontSizeAttribute"), number]
    }

    fn descriptor(
        &mut self,
        class: &'static str,
        entries: &[NibRef],
        options: i64,
    ) -> (&'static str, NibValue) {
        let attributes = self.nib.collection(class, entries);
        let props = vec![
            ("UIFontDescriptorAttributes", NibValue::Object(attributes)),
            ("UIFontDescriptorOptions", NibValue::Int(options)),
        ];
        let descriptor = self.nib.object("UIFontDescriptor", props);
        ("UIFontDescriptor", NibValue::Object(descriptor))
    }

    fn font_object(
        &mut self,
        name: &str,
        source: (&'static str, NibValue),
        [size, shown_size]: [f64; 2],
        traits: i64,
        system: bool,
    ) -> NibRef {
        let name = self.nib.string(name);
        let props = vec![
            ("UIFontName", NibValue::Object(name)),
            source,
            ("UIFontPointSize", NibValue::Double(size)),
            ("UIFontTextStyleForScaling", NibValue::Nil),
            ("UIFontPointSizeForScaling", NibValue::Double(0.0)),
            ("UIFontMaximumPointSizeAfterScaling", NibValue::Double(0.0)),
            ("UIFontTraits", NibValue::Int(traits)),
            ("UISystemFont", NibValue::Bool(system)),
            ("NSName", NibValue::Object(name)),
            ("NSSize", NibValue::Double(shown_size)),
        ];
        self.nib.object("UIFont", props)
    }
}
