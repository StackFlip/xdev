//! Compiles the views of a launch screen: backgrounds, images, labels, stacks and their
//! constraints. Every property was recorded from the output of Xcode 26.6's `ibtool` for
//! storyboards of our own, which are the fixtures of the tests.
//!
//! Launch screens allow no code and no custom classes, so the other elements of Interface Builder
//! (buttons, web views and so on) are left out, with the constraints that name them.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::XdevError;
use crate::storyboard_colors::to_f32;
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

/// The margins: the attribute, its edge, and the usual distance between the two.
const MARGINS: [(i64, i64, f64); 8] = [
    (13, 1, 8.0),
    (14, 2, -8.0),
    (15, TOP, 8.0),
    (16, BOTTOM, -8.0),
    (17, 5, 8.0),
    (18, 6, -8.0),
    (19, 9, 0.0),
    (20, 10, 0.0),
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

/// `UIStackView.Distribution`, in its numeric order.
const DISTRIBUTIONS: [&str; 5] = [
    "fill",
    "fillEqually",
    "fillProportionally",
    "equalSpacing",
    "equalCentering",
];
/// `UIStackView.Alignment`, whose names depend on the axis.
const STACK_ALIGNMENTS: [(&str, i64); 8] = [
    ("fill", 0),
    ("leading", 1),
    ("top", 1),
    ("firstBaseline", 2),
    ("center", 3),
    ("trailing", 4),
    ("bottom", 4),
    ("lastBaseline", 5),
];

pub(crate) fn position(names: &[&str], name: &str) -> Option<i64> {
    let index = names.iter().position(|known| *known == name)?;
    i64::try_from(index).ok()
}

struct LaunchView {
    element: usize,
    /// Constraints or a stack give the view its place, not its frame.
    placed: bool,
    object: NibRef,
    subviews: Vec<NibRef>,
    constraints: Vec<NibRef>,
    /// The safe area, when a constraint uses it.
    guide: Option<NibRef>,
}

struct Constraint {
    /// The view that holds it.
    view: usize,
    order: ((bool, usize), bool, Option<usize>),
    items: [Option<NibRef>; 2],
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
    pub(crate) tree: &'a XmlTree,
    pub(crate) nib: NibBuilder,
    views: Vec<LaunchView>,
    items: BTreeMap<&'a str, LayoutItem>,
    /// Equal colours and fonts are one object.
    pub(crate) shared: BTreeMap<String, NibRef>,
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
            let stack = self.tree.name(element) == "stackView";
            let subviews = self.tree.child(element, "subviews");
            let found: Vec<usize> =
                subviews.map_or_else(Vec::new, |list| self.tree.children(list).collect());
            for child in found {
                let Some(object) = self.add_view(child) else {
                    continue;
                };
                if let Some(added) = self.views.last_mut() {
                    added.placed |= stack;
                }
                if let Some(view) = self.views.get_mut(next) {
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
            placed: name == "stackView",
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
            for view in &mut self.views {
                view.placed |= constraint.items.contains(&Some(view.object));
            }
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
        let second = match tree.attr(element, "secondItem") {
            Some(item) => Some(self.side(element, item, "secondAttribute")?),
            None => None,
        };
        let relation = match tree.attr(element, "relation") {
            Some("lessThanOrEqual") => Some(-1),
            Some("greaterThanOrEqual") => Some(1),
            _ => None,
        };
        let mut props = vec![("NSFirstItem", NibValue::Object(first))];
        props.extend(attribute_props(FIRST_KEYS, first_attribute));
        props.extend(relation.map(|relation| ("NSRelation", NibValue::Int(relation))));
        if let Some(multiplier) = tree.attr(element, "multiplier").and_then(parse_ratio) {
            let multiplier = f64::from(to_f32(multiplier));
            props.push(("NSMultiplier", NibValue::Double(multiplier)));
        }
        if let Some((second, attribute)) = second {
            props.push(("NSSecondItem", NibValue::Object(second)));
            props.extend(attribute_props(SECOND_KEYS, attribute));
        }
        let second_attribute = second.map(|(_, attribute)| attribute);
        props.extend(self.amounts(element, first_attribute, second_attribute));
        let item = self.item_order(first);
        let second = second.map(|(item, _)| item);
        // A fixed size or shape belongs to the view itself, wherever the document has it.
        let alone = item.0 && relation.is_none() && second.is_none_or(|second| second == first);
        let in_guide = second.is_some_and(|second| !self.item_order(second).0);
        let rank = ATTRIBUTE_ORDER.iter().position(|a| *a == first_attribute);
        Some(Constraint {
            view: if alone { item.1 } else { view },
            order: (item, in_guide, rank),
            items: [Some(first), second],
            object: self.nib.object("NSLayoutConstraint", props),
        })
    }

    /// The numbers of a constraint. Readers from before iOS 8 know no margins: for them, a margin
    /// is an edge at a distance.
    fn amounts(&mut self, element: usize, first: i64, second: Option<i64>) -> NibProps {
        let tree = self.tree;
        let constant = tree.number(element, "constant").unwrap_or(0.0);
        let old = constant + second.map_or(0.0, margin_inset) - margin_inset(first);
        let mut props = Vec::new();
        if constant != 0.0 {
            props.push(("NSConstantV2", NibValue::Double(constant)));
        }
        if tree.flag(element, "symbolic") == Some(true) {
            let space = self.nib.string("NSSpace");
            props.push(("NSSymbolicConstant", NibValue::Object(space)));
        }
        props.push(("NSShouldBeArchived", NibValue::Bool(true)));
        if let Some(priority) = tree.number(element, "priority").and_then(whole) {
            props.push(("NSPriority", NibValue::Int(priority)));
        }
        if old != 0.0 {
            props.push(("NSConstant", NibValue::Double(old)));
        }
        props
    }
}

/// The two keys of an attribute: the present one, and the one that knows no margins.
type AttributeKeys = [&'static str; 2];
const FIRST_KEYS: AttributeKeys = ["NSFirstAttributeV2", "NSFirstAttribute"];
const SECOND_KEYS: AttributeKeys = ["NSSecondAttributeV2", "NSSecondAttribute"];

fn attribute_props([key, old_key]: AttributeKeys, attribute: i64) -> NibProps {
    let edge = MARGINS.iter().find(|(margin, ..)| *margin == attribute);
    let edge = edge.map_or(attribute, |(_, edge, _)| *edge);
    vec![
        (key, NibValue::Int(attribute)),
        (old_key, NibValue::Int(edge)),
    ]
}

fn margin_inset(attribute: i64) -> f64 {
    let margin = MARGINS.iter().find(|(margin, ..)| *margin == attribute);
    margin.map_or(0.0, |(_, _, inset)| *inset)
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
        let (guide, placed) = (view.guide, view.placed);
        let name = self.tree.name(element);

        let mut props = self.frame(element, size);
        if !subviews.is_empty() {
            let list = self.nib.collection("NSMutableArray", &subviews);
            props.push(("UISubviews", NibValue::Object(list)));
        }
        if let Some(color) = self.color_of(element, "backgroundColor") {
            props.push(("UIBackgroundColor", NibValue::Object(color)));
        }
        props.extend(self.behaviour(element, placed));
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
        if name == "stackView" {
            let margins = NibValue::doubles(&[0.0; 4]);
            props.push(("UIViewLayoutMargins", margins));
        }
        props.push(("UIViewSemanticContentAttribute", NibValue::Int(0)));
        props.push(("UIViewLargeContentStoredProperties", NibValue::Nil));
        match name {
            "imageView" => props.extend(self.image(element)),
            "label" => props.extend(self.label(element)),
            "stackView" => props.extend(self.stack(element, &subviews)),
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

    fn behaviour(&mut self, element: usize, placed: bool) -> NibProps {
        let tree = self.tree;
        let flag = |name| tree.flag(element, name);
        let mut props = vec![("UIDeepDrawRect", NibValue::Bool(true))];
        if flag("opaque") != Some(false) {
            props.push(("UIOpaque", NibValue::Bool(true)));
        }
        if flag("userInteractionEnabled") == Some(false) {
            props.push(("UIUserInteractionDisabled", NibValue::Bool(true)));
        }
        if flag("hidden") == Some(true) {
            props.push(("UIHidden", NibValue::Bool(true)));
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
        if let Some(alpha) = tree.number(element, "alpha") {
            props.push(("UIAlpha", NibValue::Float(to_f32(alpha))));
        }
        if flag("clipsSubviews") == Some(true) {
            props.push(("UIClipsToBounds", NibValue::Bool(true)));
        }
        if let Some(color) = self.color_of(element, "tintColor") {
            props.push(("UITintColor", NibValue::Object(color)));
        }
        // Without this, iOS places the view by its frame, which is all it has otherwise.
        if placed && flag("translatesAutoresizingMaskIntoConstraints") == Some(false) {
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

    /// The image is found by its name when the view is read, a symbol of iOS among those of iOS.
    fn image(&mut self, element: usize) -> NibProps {
        let Some(name) = self.tree.attr(element, "image") else {
            return Vec::new();
        };
        let name = NibValue::Object(self.nib.string(name));
        let system = self.tree.attr(element, "catalog") == Some("system");
        let (size, symbol) = if system {
            (0.0, name.clone())
        } else {
            (1.0, NibValue::Nil)
        };
        let props = vec![
            ("UIImageWidth", NibValue::Float(size)),
            ("UIImageHeight", NibValue::Float(size)),
            ("UIResourceName", name),
            ("UISystemSymbolResourceName", symbol),
            ("UISymbolImageConfiguration", NibValue::Nil),
            ("UIResourceCatalogName", NibValue::Nil),
        ];
        let image = self.nib.object("UIImageNibPlaceholder", props);
        vec![("UIImage", NibValue::Object(image))]
    }

    fn stack(&mut self, element: usize, arranged: &[NibRef]) -> NibProps {
        let tree = self.tree;
        let read = |name| tree.attr(element, name);
        let vertical = read("axis") == Some("vertical");
        let distribution = read("distribution").and_then(|name| position(&DISTRIBUTIONS, name));
        let alignment = read("alignment")
            .and_then(|name| STACK_ALIGNMENTS.iter().find(|(known, _)| *known == name))
            .map_or(0, |(_, number)| *number);
        let arranged = self.nib.collection("NSArray", arranged);
        let spacing = tree.number(element, "spacing").unwrap_or(0.0);
        let by_baseline = tree.flag(element, "baselineRelativeArrangement") == Some(true);
        vec![
            ("UIStackViewArrangedSubviews", NibValue::Object(arranged)),
            ("UIStackViewAxis", NibValue::Int(i64::from(vertical))),
            (
                "UIStackViewDistribution",
                NibValue::Int(distribution.unwrap_or(0)),
            ),
            ("UIStackViewAlignment", NibValue::Int(alignment)),
            ("UIStackViewSpacing", NibValue::Double(spacing)),
            ("UIStackViewBaselineRelative", NibValue::Bool(by_baseline)),
            ("UIStackViewLayoutMarginsRelative", NibValue::Bool(false)),
        ]
    }

    /// The object with these properties. Equal colours and fonts are one object.
    pub(crate) fn share(&mut self, class: &'static str, props: NibProps) -> NibRef {
        let key = format!("{class} {props:?}");
        if let Some(&known) = self.shared.get(&key) {
            return known;
        }
        let object = self.nib.object(class, props);
        self.shared.insert(key, object);
        object
    }

    /// Everything that `UINib` expects around the views.
    fn finish(&mut self, archive: NibRef) {
        let Some(root) = self.views.first() else {
            return;
        };
        let root = root.object;
        let plain = self
            .views
            .iter()
            .all(|view| self.tree.name(view.element) == "view");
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
        let props = archive_props([top, objects, connections, empty], plain);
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
pub(crate) fn archive_props(lists: [NibRef; 4], plain: bool) -> NibProps {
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
    if plain {
        props.push(("IBUINibLNEVersionKey", NibValue::Int(1)));
    }
    props
}

pub(crate) fn whole(number: f64) -> Option<i64> {
    format!("{number:.0}").parse().ok()
}
