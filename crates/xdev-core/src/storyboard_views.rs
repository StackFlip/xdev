//! Compiles the views of a launch screen: backgrounds, images, labels, stacks and their
//! constraints. Every property was recorded from the output of Xcode 26.6's `ibtool` for
//! storyboards of our own, which are the fixtures of the tests.
//!
//! Launch screens allow no code and no custom classes, so the other elements of Interface Builder
//! (buttons, web views and so on) are left out, with the constraints that name them.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::XdevError;
use crate::storyboard_nib::{NibBuilder, NibProps, NibRef, NibValue};
use crate::storyboard_xml::XmlTree;

const VIEW_CLASSES: [(&str, &str); 4] = [
    ("view", "UIView"),
    ("imageView", "UIImageView"),
    ("label", "UILabel"),
    ("stackView", "UIStackView"),
];

const CONTENT_MODES: [&str; 13] = [
    "scaleToFill",
    "scaleAspectFit",
    "scaleAspectFill",
    "redraw",
    "center",
    "top",
    "bottom",
    "left",
    "right",
    "topLeft",
    "topRight",
    "bottomLeft",
    "bottomRight",
];

/// `NSLayoutConstraint.Attribute`, from 1.
const LAYOUT_ATTRIBUTES: [&str; 20] = [
    "left",
    "right",
    "top",
    "bottom",
    "leading",
    "trailing",
    "width",
    "height",
    "centerX",
    "centerY",
    "baseline",
    "firstBaseline",
    "leftMargin",
    "rightMargin",
    "topMargin",
    "bottomMargin",
    "leadingMargin",
    "trailingMargin",
    "centerXWithinMargins",
    "centerYWithinMargins",
];

/// The order in which `ibtool` writes the constraints of one view: sizes, centres, then edges.
const ATTRIBUTE_ORDER: [i64; 8] = [7, 8, 9, 10, 6, 5, 4, 3];

/// `UIView.AutoresizingMask`, one bit each.
const AUTORESIZING: [&str; 6] = [
    "flexibleMinX",
    "widthSizable",
    "flexibleMaxX",
    "flexibleMinY",
    "heightSizable",
    "flexibleMaxY",
];
/// What Interface Builder means when it writes no mask: fixed size at the upper left.
const AUTORESIZING_DEFAULT: i64 = 0b10_0100;

const GUIDE_NAME: &str = "UIViewSafeAreaLayoutGuide";
const TOP: i64 = 3;
const BOTTOM: i64 = 4;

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
/// `NSTextAlignment`. `natural` is what a label has anyway.
const TEXT_ALIGNMENTS: [&str; 4] = ["left", "center", "right", "justified"];
const FONT_SIZE: f64 = 17.0;

fn position(names: &[&str], name: &str) -> Option<i64> {
    let index = names.iter().position(|known| *known == name)?;
    i64::try_from(index).ok()
}

struct LaunchView {
    element: usize,
    object: NibRef,
    subviews: Vec<NibRef>,
    constraints: Vec<NibRef>,
    /// The safe area, when a constraint uses it.
    guide: Option<NibRef>,
}

struct Constraint {
    /// The view that holds it.
    view: usize,
    order: ((bool, usize), Option<usize>),
    object: NibRef,
}

/// A view or guide that constraints name, and what its edges mean there.
#[derive(Clone, Copy)]
enum LayoutItem {
    Object(NibRef),
    /// The bars of an old storyboard: the lower edge of the top guide is the safe area's top.
    Bar(NibRef, i64),
}

pub(crate) struct ViewEncoder<'a> {
    tree: &'a XmlTree,
    nib: NibBuilder,
    views: Vec<LaunchView>,
    items: BTreeMap<&'a str, LayoutItem>,
    /// Equal colours and fonts are one object.
    shared: BTreeMap<String, NibRef>,
}

/// Compiles `root` and the views in it. `size` is the size of the root view if it names none.
///
/// # Errors
///
/// Returns [`XdevError`] for a document beyond the limits of the format.
pub(crate) fn encode_view_nib(
    tree: &XmlTree,
    root: usize,
    size: (f64, f64),
) -> Result<Vec<u8>, XdevError> {
    let mut encoder = ViewEncoder {
        tree,
        nib: NibBuilder::default(),
        views: Vec::new(),
        items: BTreeMap::new(),
        shared: BTreeMap::new(),
    };
    let archive = encoder.nib.reserve("NSObject");
    encoder.collect_views(root);
    encoder.collect_guides();
    encoder.encode_constraints();
    for index in 0..encoder.views.len() {
        encoder.encode_view(index, size);
    }
    encoder.finish(archive);
    encoder.nib.encode()
}

impl ViewEncoder<'_> {
    fn collect_views(&mut self, root: usize) {
        self.add_view(root);
        let mut next = 0;
        while let Some(element) = self.views.get(next).map(|view| view.element) {
            let subviews = self.tree.child(element, "subviews");
            let found: Vec<usize> =
                subviews.map_or_else(Vec::new, |list| self.tree.children(list).collect());
            for child in found {
                if let Some(object) = self.add_view(child)
                    && let Some(view) = self.views.get_mut(next)
                {
                    view.subviews.push(object);
                }
            }
            next = next.saturating_add(1);
        }
    }

    fn add_view(&mut self, element: usize) -> Option<NibRef> {
        let name = self.tree.name(element);
        let (_, class) = VIEW_CLASSES.iter().find(|(known, _)| *known == name)?;
        let object = self.nib.reserve(class);
        if let Some(id) = self.tree.attr(element, "id") {
            self.items.insert(id, LayoutItem::Object(object));
        }
        self.views.push(LaunchView {
            element,
            object,
            subviews: Vec::new(),
            constraints: Vec::new(),
            guide: None,
        });
        Some(object)
    }

    /// Adds the safe areas that constraints refer to.
    fn collect_guides(&mut self) {
        let tree = self.tree;
        let used: BTreeSet<&str> = tree
            .all("constraint")
            .flat_map(|c| [tree.attr(c, "firstItem"), tree.attr(c, "secondItem")])
            .flatten()
            .collect();
        for index in 0..self.views.len() {
            let Some(view) = self.views.get(index) else {
                continue;
            };
            let id = tree
                .keyed(view.element, "viewLayoutGuide", "safeArea")
                .and_then(|guide| tree.attr(guide, "id"))
                .filter(|id| used.contains(id));
            if let Some(id) = id {
                let guide = self.guide(index);
                self.items.insert(id, LayoutItem::Object(guide));
            }
        }
        for bar in tree.all("viewControllerLayoutGuide") {
            let edge = match tree.attr(bar, "type") {
                Some("top") => TOP,
                Some("bottom") => BOTTOM,
                _ => continue,
            };
            if let Some(id) = tree.attr(bar, "id").filter(|id| used.contains(id)) {
                let guide = self.guide(0);
                self.items.insert(id, LayoutItem::Bar(guide, edge));
            }
        }
    }

    fn guide(&mut self, view: usize) -> NibRef {
        if let Some(known) = self.views.get(view).and_then(|view| view.guide) {
            return known;
        }
        let guide = self.nib.reserve("UILayoutGuide");
        if let Some(view) = self.views.get_mut(view) {
            view.guide = Some(guide);
        }
        guide
    }

    fn encode_constraints(&mut self) {
        let tree = self.tree;
        let mut encoded = Vec::new();
        for (index, view) in self.views.iter().enumerate() {
            let Some(list) = tree.child(view.element, "constraints") else {
                continue;
            };
            encoded.extend(tree.children(list).map(|element| (index, element)));
        }
        let mut encoded: Vec<Constraint> = encoded
            .into_iter()
            .filter_map(|(view, element)| self.constraint(element, view))
            .collect();
        // `ibtool`'s order, so that its output can be compared with this.
        encoded.sort_by_key(|constraint| constraint.order);
        for constraint in encoded {
            if let Some(view) = self.views.get_mut(constraint.view) {
                view.constraints.push(constraint.object);
            }
        }
    }

    /// The position of a view or guide among all, guides first.
    fn item_order(&self, item: NibRef) -> (bool, usize) {
        let index = self.views.iter().position(|view| view.object == item);
        (index.is_some(), index.unwrap_or_default())
    }

    /// One side of a constraint: the item and its attribute.
    fn side(&self, element: usize, item: &str, attribute: &str) -> Option<(NibRef, i64)> {
        let item = *self.items.get(item)?;
        let name = self.tree.attr(element, attribute)?;
        let number = position(&LAYOUT_ATTRIBUTES, name)?.checked_add(1)?;
        Some(match item {
            LayoutItem::Object(object) => (object, number),
            LayoutItem::Bar(guide, edge) if number == TOP || number == BOTTOM => (guide, edge),
            LayoutItem::Bar(guide, _) => (guide, number),
        })
    }

    /// The constraint, unless it names an element that isn't compiled.
    fn constraint(&mut self, element: usize, view: usize) -> Option<Constraint> {
        let tree = self.tree;
        let owner = self.views.get(view)?.object;
        let (first, first_attribute) = if let Some(item) = tree.attr(element, "firstItem") {
            self.side(element, item, "firstAttribute")?
        } else {
            let name = tree.attr(element, "firstAttribute")?;
            (owner, position(&LAYOUT_ATTRIBUTES, name)?.checked_add(1)?)
        };
        let mut props = vec![
            ("NSFirstItem", NibValue::Object(first)),
            ("NSFirstAttributeV2", NibValue::Int(first_attribute)),
            ("NSFirstAttribute", NibValue::Int(first_attribute)),
        ];
        match tree.attr(element, "relation") {
            Some("lessThanOrEqual") => props.push(("NSRelation", NibValue::Int(-1))),
            Some("greaterThanOrEqual") => props.push(("NSRelation", NibValue::Int(1))),
            _ => {}
        }
        if let Some(multiplier) = tree.attr(element, "multiplier").and_then(parse_ratio) {
            let multiplier = f64::from(to_f32(multiplier));
            props.push(("NSMultiplier", NibValue::Double(multiplier)));
        }
        if let Some(item) = tree.attr(element, "secondItem") {
            let (second, attribute) = self.side(element, item, "secondAttribute")?;
            props.extend([
                ("NSSecondItem", NibValue::Object(second)),
                ("NSSecondAttributeV2", NibValue::Int(attribute)),
                ("NSSecondAttribute", NibValue::Int(attribute)),
            ]);
        }
        let constant = tree.number(element, "constant").filter(|c| *c != 0.0);
        if let Some(constant) = constant {
            props.push(("NSConstantV2", NibValue::Double(constant)));
        }
        if tree.flag(element, "symbolic") == Some(true) {
            let space = self.nib.string("NSSpace");
            props.push(("NSSymbolicConstant", NibValue::Object(space)));
        }
        props.push(("NSShouldBeArchived", NibValue::Bool(true)));
        if let Some(constant) = constant {
            props.push(("NSConstant", NibValue::Double(constant)));
        }
        if let Some(priority) = tree.number(element, "priority") {
            props.push(("NSPriority", NibValue::Double(priority)));
        }
        let item = self.item_order(first);
        // A size of its own belongs to the view itself, wherever the document has it.
        let alone = tree.attr(element, "secondItem").is_none() && item.0;
        let rank = ATTRIBUTE_ORDER.iter().position(|a| *a == first_attribute);
        Some(Constraint {
            view: if alone { item.1 } else { view },
            order: (item, rank),
            object: self.nib.object("NSLayoutConstraint", props),
        })
    }
}

/// `16:9`, `1/3` or `0.5`.
fn parse_ratio(text: &str) -> Option<f64> {
    let (above, below) = text.split_once([':', '/']).unwrap_or((text, "1"));
    let above: f64 = above.trim().parse().ok()?;
    let below: f64 = below.trim().parse().ok()?;
    let ratio = above / below;
    (ratio.is_finite() && ratio.total_cmp(&1.0).is_ne()).then_some(ratio)
}

/// Properties and colours.
impl ViewEncoder<'_> {
    fn encode_view(&mut self, index: usize, size: (f64, f64)) {
        let Some(view) = self.views.get(index) else {
            return;
        };
        let (element, object) = (view.element, view.object);
        let (subviews, constraints) = (view.subviews.clone(), view.constraints.clone());
        let guide = view.guide;
        let name = self.tree.name(element);

        let mut props = self.frame(element, size);
        if !subviews.is_empty() && name != "stackView" {
            let list = self.nib.collection("NSMutableArray", &subviews);
            props.push(("UISubviews", NibValue::Object(list)));
        }
        if let Some(color) = self.color_of(element, "backgroundColor") {
            props.push(("UIBackgroundColor", NibValue::Object(color)));
        }
        props.extend(self.behaviour(element));
        if !constraints.is_empty() {
            let list = self.nib.collection("NSMutableArray", &constraints);
            props.push(("UIViewAutolayoutConstraints", NibValue::Object(list)));
        }
        if let Some(guide) = guide {
            self.fill_guide(guide, object);
            let list = self.nib.collection("NSMutableArray", &[guide]);
            props.push(("UIViewLayoutGuides", NibValue::Object(list)));
        }
        props.extend(self.priorities(element));
        if self.tree.flag(element, "insetsLayoutMarginsFromSafeArea") == Some(false) {
            props.push(("UIViewInsetsLayoutMarginsFromSafeArea", NibValue::Int(0)));
        }
        props.push(("UIViewSemanticContentAttribute", NibValue::Int(0)));
        props.push(("UIViewLargeContentStoredProperties", NibValue::Nil));
        match name {
            "imageView" => props.extend(self.image(element)),
            "label" => props.extend(self.label(element)),
            _ => {}
        }
        self.nib.fill(object, props);
    }

    fn frame(&self, element: usize, size: (f64, f64)) -> NibProps {
        let rect = self.tree.keyed(element, "rect", "frame");
        let read = |name| rect.and_then(|rect| self.tree.number(rect, name));
        let (x, y) = (read("x").unwrap_or(0.0), read("y").unwrap_or(0.0));
        let width = read("width").unwrap_or(size.0);
        let height = read("height").unwrap_or(size.1);
        vec![
            ("UIBounds", NibValue::doubles(&[0.0, 0.0, width, height])),
            (
                "UICenter",
                NibValue::doubles(&[x + width / 2.0, y + height / 2.0]),
            ),
        ]
    }

    fn behaviour(&self, element: usize) -> NibProps {
        let flag = |name| self.tree.flag(element, name);
        let mut props = vec![("UIDeepDrawRect", NibValue::Bool(true))];
        if flag("opaque") != Some(false) {
            props.push(("UIOpaque", NibValue::Bool(true)));
        }
        if flag("userInteractionEnabled") == Some(false) {
            props.push(("UIUserInteractionDisabled", NibValue::Bool(true)));
        }
        if flag("autoresizesSubviews") != Some(false) {
            props.push(("UIAutoresizeSubviews", NibValue::Bool(true)));
        }
        let mask = self.autoresizing(element);
        props.push(("UIAutoresizingMask", NibValue::Int(mask)));
        let mode = self.tree.attr(element, "contentMode");
        if let Some(mode) = mode
            .and_then(|mode| position(&CONTENT_MODES, mode))
            .filter(|mode| *mode != 0)
        {
            props.push(("UIContentMode", NibValue::Int(mode)));
        }
        if flag("clipsSubviews") == Some(true) {
            props.push(("UIClipsToBounds", NibValue::Bool(true)));
        }
        if flag("translatesAutoresizingMaskIntoConstraints") == Some(false) {
            let key = "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints";
            props.push((key, NibValue::Bool(true)));
        }
        props
    }

    fn autoresizing(&self, element: usize) -> i64 {
        let mask = self
            .tree
            .keyed(element, "autoresizingMask", "autoresizingMask");
        mask.map_or(AUTORESIZING_DEFAULT, |mask| {
            let bits = AUTORESIZING.iter().enumerate();
            bits.filter(|(_, name)| self.tree.flag(mask, name) == Some(true))
                .fold(0, |sum, (bit, _)| sum | (1 << bit))
        })
    }

    /// How firmly a view keeps to the size of its content.
    fn priorities(&mut self, element: usize) -> NibProps {
        let mut props = Vec::new();
        for (key, kind, default) in [
            ("UIViewContentHuggingPriority", "HuggingPriority", 250.0),
            (
                "UIViewContentCompressionResistancePriority",
                "CompressionResistancePriority",
                750.0,
            ),
        ] {
            let read = |axis: &str| self.tree.number(element, &format!("{axis}{kind}"));
            let (across, down) = (read("horizontal"), read("vertical"));
            if across.is_none() && down.is_none() {
                continue;
            }
            let (across, down) = (across.unwrap_or(default), down.unwrap_or(default));
            let text = self.nib.string(&format!("{{{across}, {down}}}"));
            props.push((key, NibValue::Object(text)));
        }
        props
    }

    fn fill_guide(&mut self, guide: NibRef, view: NibRef) {
        let sides = [
            (guide, view, TOP, "top"),
            (guide, view, 1, "left"),
            (view, guide, BOTTOM, "bottom"),
            (view, guide, 2, "right"),
        ];
        let rules = sides.map(|(first, second, attribute, side)| {
            let name = self.nib.string(&format!("{GUIDE_NAME}-{side}"));
            let props = vec![
                ("NSFirstItem", NibValue::Object(first)),
                ("NSFirstAttributeV2", NibValue::Int(attribute)),
                ("NSFirstAttribute", NibValue::Int(attribute)),
                ("NSSecondItem", NibValue::Object(second)),
                ("NSSecondAttributeV2", NibValue::Int(attribute)),
                ("NSSecondAttribute", NibValue::Int(attribute)),
                ("NSShouldBeArchived", NibValue::Bool(false)),
                ("NSLayoutIdentifier", NibValue::Object(name)),
            ];
            self.nib.object("NSLayoutConstraint", props)
        });
        let name = self.nib.string(GUIDE_NAME);
        let rules = self.nib.collection("NSArray", &rules);
        let mut props = guide_props(NibValue::Object(view), name, false);
        props.push(("UILayoutGuideSystemConstraints", NibValue::Object(rules)));
        self.nib.fill(guide, props);
    }

    /// The colour in the role `key` of an element.
    fn color_of(&mut self, element: usize, key: &str) -> Option<NibRef> {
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
        }
        let components = shown.and_then(|shown| components(tree, shown, named.is_some()));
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

    /// The image is found by its name when the view is read.
    fn image(&mut self, element: usize) -> NibProps {
        let Some(name) = self.tree.attr(element, "image") else {
            return Vec::new();
        };
        let name = self.nib.string(name);
        let props = vec![
            ("UIImageWidth", NibValue::Float(1.0)),
            ("UIImageHeight", NibValue::Float(1.0)),
            ("UIResourceName", NibValue::Object(name)),
            ("UISystemSymbolResourceName", NibValue::Nil),
            ("UISymbolImageConfiguration", NibValue::Nil),
            ("UIResourceCatalogName", NibValue::Nil),
        ];
        let image = self.nib.object("UIImageNibPlaceholder", props);
        vec![("UIImage", NibValue::Object(image))]
    }

    /// Everything that `UINib` expects around the views.
    fn finish(&mut self, archive: NibRef) {
        let Some(root) = self.views.first() else {
            return;
        };
        let (root, has_subviews) = (root.object, !root.subviews.is_empty());
        let owner = self.nib.proxy("IBFilesOwner");
        let responder = self.nib.proxy("IBFirstResponder");
        let top = self.nib.collection("NSArray", &[owner, responder, root]);
        let name = self.nib.string("");
        let props = guide_props(NibValue::Nil, name, true);
        let placeholder = self.nib.object("UILayoutGuide", props);
        let mut all = vec![owner, responder, root, placeholder];
        all.extend(self.views.iter().flat_map(|view| &view.constraints));
        all.extend(self.views.iter().skip(1).map(|view| view.object));
        let objects = self.nib.collection("NSArray", &all);
        let outlet = self.nib.outlet("view", owner, root);
        let connections = self.nib.collection("NSArray", &[outlet]);
        let empty = self.nib.collection("NSArray", &[]);
        let props = archive_props([top, objects, connections, empty], has_subviews);
        self.nib.fill(archive, props);
    }
}

fn guide_props(owner: NibValue, name: NibRef, placeholder: bool) -> NibProps {
    vec![
        ("UILayoutGuideOwningView", owner),
        ("UILayoutGuideIdentifier", NibValue::Object(name)),
        (
            "UILayoutGuideOwningViewIsLocked",
            NibValue::Bool(!placeholder),
        ),
        (
            "UILayoutGuideShouldBeArchived",
            NibValue::Bool(!placeholder),
        ),
        (
            "UILayoutGuideAllowsNegativeDimensions",
            NibValue::Bool(!placeholder),
        ),
    ]
}

/// The properties of the first object: the top level objects, all objects, the connections and an
/// empty list for everything that launch screens don't have.
pub(crate) fn archive_props(lists: [NibRef; 4], has_subviews: bool) -> NibProps {
    let [top, objects, connections, empty] = lists.map(NibValue::Object);
    let mut props = vec![
        ("UINibTopLevelObjectsKey", top),
        ("UINibObjectsKey", objects),
        ("UINibConnectionsKey", connections),
        ("UINibVisibleWindowsKey", empty.clone()),
        ("UINibAccessibilityConfigurationsKey", empty.clone()),
        ("UINibTraitStorageListsKey", empty.clone()),
        ("UINibKeyValuePairsKey", empty),
    ];
    if !has_subviews {
        props.push(("IBUINibLNEVersionKey", NibValue::Int(1)));
    }
    props
}

/// The numbers of a `<color>` element.
fn components(tree: &XmlTree, color: usize, exact: bool) -> Option<NibProps> {
    let alpha = tree.number(color, "alpha").unwrap_or(1.0);
    if let Some(level) = tree.number(color, "white") {
        return Some(white(level, alpha, exact));
    }
    let [red, green, blue] = ["red", "green", "blue"].map(|name| tree.number(color, name));
    let (red, green, blue) = (red?, green?, blue?);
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
const fn to_f32(value: f64) -> f32 {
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

fn short_number(number: f64) -> String {
    let text = format!("{number:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Labels.
impl ViewEncoder<'_> {
    fn label(&mut self, element: usize) -> NibProps {
        let tree = self.tree;
        let mut props = Vec::new();
        if let Some(text) = tree.attr(element, "text") {
            props.push(("UIText", NibValue::Object(self.nib.string(text))));
        }
        let font = tree.keyed(element, "fontDescription", "fontDescription");
        let font = Font::read(tree, font);
        props.push(("UIFont", NibValue::Object(self.font(&font))));
        let color = self
            .color_of(element, "textColor")
            .unwrap_or_else(|| self.label_color());
        props.push(("UITextColor", NibValue::Object(color)));
        props.push(("UIShadowOffset", NibValue::doubles(&[0.0, -1.0])));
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
        if let Some(alignment) = alignment.and_then(|name| position(&TEXT_ALIGNMENTS, name)) {
            props.push(("UITextAlignment", NibValue::Int(alignment)));
        }
        if let Some(smallest) = smallest {
            let scale = to_f32(smallest / font.size);
            props.push(("UIMinimumScaleFactor", NibValue::Float(scale)));
        }
        let key = "UIDisableUpdateTextColorOnTraitCollectionChange";
        props.push((key, NibValue::Bool(true)));
        props
    }

    fn label_color(&mut self) -> NibRef {
        let name = self.nib.string("labelColor");
        let mut props = vec![("UISystemColorName", NibValue::Object(name))];
        props.extend(white(0.0, 1.0, false));
        self.share("UIColor", props)
    }

    /// The object with these properties. Equal colours and fonts are one object.
    fn share(&mut self, class: &'static str, props: NibProps) -> NibRef {
        let key = format!("{class} {props:?}");
        if let Some(&known) = self.shared.get(&key) {
            return known;
        }
        let object = self.nib.object(class, props);
        self.shared.insert(key, object);
        object
    }

    fn font(&mut self, font: &Font) -> NibRef {
        let name = self.nib.string(font.name);
        let usage = [
            ("NSCTFontUIUsageAttribute", font.usage),
            ("NSCTFontUIUsageOverrideAttribute", font.usage_override),
        ];
        let mut entries = Vec::new();
        for (key, value) in usage {
            if let Some(value) = value {
                entries.push(self.nib.string(key));
                entries.push(self.nib.string(value));
            }
        }
        entries.push(self.nib.string("NSFontSizeAttribute"));
        let size = NibValue::Double(font.size);
        entries.push(self.share("NSNumber", vec![("NS.dblval", size.clone())]));
        let class = if font.usage_override.is_some() {
            "NSMutableDictionary"
        } else {
            "NSDictionary"
        };
        let attributes = self.nib.collection(class, &entries);
        let descriptor = self.nib.object(
            "UIFontDescriptor",
            vec![
                ("UIFontDescriptorAttributes", NibValue::Object(attributes)),
                ("UIFontDescriptorOptions", NibValue::Int(font.options)),
            ],
        );
        let props = vec![
            ("UIFontName", NibValue::Object(name)),
            ("UIFontDescriptor", NibValue::Object(descriptor)),
            ("UIFontPointSize", size.clone()),
            ("UIFontTextStyleForScaling", NibValue::Nil),
            ("UIFontPointSizeForScaling", NibValue::Double(0.0)),
            ("UIFontMaximumPointSizeAfterScaling", NibValue::Double(0.0)),
            ("UIFontTraits", NibValue::Int(font.traits)),
            ("UISystemFont", NibValue::Bool(true)),
            ("NSName", NibValue::Object(name)),
            ("NSSize", size),
        ];
        self.nib.object("UIFont", props)
    }
}

/// A font as `UIKit` describes it.
struct Font {
    name: &'static str,
    usage: Option<&'static str>,
    usage_override: Option<&'static str>,
    options: i64,
    traits: i64,
    size: f64,
}

impl Font {
    fn read(tree: &XmlTree, description: Option<usize>) -> Self {
        let read = |name| description.and_then(|element| tree.attr(element, name));
        let size = description.and_then(|element| tree.number(element, "pointSize"));
        let size = size.filter(|size| *size > 0.0).unwrap_or(FONT_SIZE);
        let bold = read("type") == Some("boldSystem");
        Self {
            name: if bold { ".SFUI-Bold" } else { ".SFUI-Regular" },
            usage: Some(if bold {
                "CTFontEmphasizedUsage"
            } else {
                "CTFontRegularUsage"
            }),
            usage_override: bold.then_some("CTFontBoldUsage"),
            options: 0x8000_8404,
            traits: if bold { 2 } else { 0 },
            size,
        }
    }
}

fn whole(number: f64) -> Option<i64> {
    format!("{number:.0}").parse().ok()
}
