//! Minimal pure-Rust launch/splash `.storyboard` to `.storyboardc` `NIBArchive` compiler.
//!
//! Produces `Info.plist`, `UIViewController-<id>.nib`, and `<vc>-view-<view>.nib` matching
//! `UIStoryboard` runtime expectations on iOS/iPadOS without requiring macOS `ibtool`.
//! Format reference: public `NIBArchive` binary layout (MIT-licensed `joshuaswarren/omarchy-apple-dev`
//! reference format corpus).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use plist::{Dictionary, Value};

use crate::error::{ErrorCode, XdevError};
use crate::overlay::SafeOutputRoot;

const DEFAULT_VC_ID: &str = "splash-controller";
const DEFAULT_VIEW_ID: &str = "splash-view";
const DEFAULT_WIDTH: f64 = 393.0;
const DEFAULT_HEIGHT: f64 = 852.0;

const NIB_MAGIC: &[u8; 10] = b"NIBArchive";
const NIB_TRAILER: &[u8; 4] = b"LNE\x00";
const NIB_HEADER_LEN: usize = 50;

const VTYPE_INT8: u8 = 0;
const VTYPE_TRUE: u8 = 4;
const VTYPE_FALSE: u8 = 5;
const VTYPE_FLOAT: u8 = 6;
const VTYPE_DATA: u8 = 8;
const VTYPE_NIL: u8 = 9;
const VTYPE_OBJREF: u8 = 10;

/// Extracted launch storyboard identifiers and initial canvas dimensions.
#[derive(Debug, Clone, PartialEq)]
pub struct StoryboardMetadata {
    /// Entry-point view controller identifier (`initialViewController` or first `<viewController>`).
    pub initial_vc_id: String,
    /// Root view identifier on the entry-point controller (`<view key="view" id="...">`).
    pub root_view_id: String,
    /// Design frame width in points (`393.0` default).
    pub width: f64,
    /// Design frame height in points (`852.0` default).
    pub height: f64,
}

/// Parses launch storyboard XML metadata with path-safe fallback identifiers.
#[must_use]
pub fn parse_launch_storyboard_metadata(xml: &str) -> StoryboardMetadata {
    let raw_vc = find_xml_tags(xml, "document")
        .into_iter()
        .find_map(|tag| xml_attr(tag, "initialViewController"))
        .or_else(|| {
            find_xml_tags(xml, "viewController")
                .into_iter()
                .find_map(|tag| xml_attr(tag, "id"))
        })
        .unwrap_or(DEFAULT_VC_ID);
    let view_tags = find_xml_tags(xml, "view");
    let raw_view = view_tags
        .iter()
        .find(|tag| xml_attr(tag, "key") == Some("view"))
        .and_then(|tag| xml_attr(tag, "id"))
        .or_else(|| view_tags.iter().find_map(|tag| xml_attr(tag, "id")))
        .unwrap_or(DEFAULT_VIEW_ID);

    let frame_rect = find_xml_tags(xml, "rect")
        .into_iter()
        .find(|tag| xml_attr(tag, "key") == Some("frame"));
    let width = frame_rect
        .and_then(|tag| parse_positive_dim(xml_attr(tag, "width")))
        .unwrap_or(DEFAULT_WIDTH);
    let height = frame_rect
        .and_then(|tag| parse_positive_dim(xml_attr(tag, "height")))
        .unwrap_or(DEFAULT_HEIGHT);

    StoryboardMetadata {
        initial_vc_id: sanitize_storyboard_id(raw_vc, DEFAULT_VC_ID),
        root_view_id: sanitize_storyboard_id(raw_view, DEFAULT_VIEW_ID),
        width,
        height,
    }
}

fn sanitize_storyboard_id(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return fallback.to_owned();
    }
    let filtered: String = trimmed
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .collect();
    if filtered.is_empty() || filtered.starts_with('.') || filtered.contains("..") {
        fallback.to_owned()
    } else {
        filtered
    }
}

fn parse_positive_dim(raw: Option<&str>) -> Option<f64> {
    let value = raw?.trim().parse::<f64>().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn find_xml_tags<'a>(xml: &'a str, tag_name: &str) -> Vec<&'a str> {
    let mut tags = Vec::new();
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let Some(after_lt) = rest.get(lt.saturating_add(1)..) else {
            break;
        };
        let Some(gt) = find_tag_end(after_lt) else {
            break;
        };
        if let Some(tag_inner) = after_lt.get(..gt)
            && let Some(after_name) = tag_inner.strip_prefix(tag_name)
            && after_name
                .bytes()
                .next()
                .is_none_or(|b| b.is_ascii_whitespace() || b == b'/')
        {
            tags.push(tag_inner);
        }
        rest = after_lt.get(gt.saturating_add(1)..).unwrap_or("");
    }
    tags
}

fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (idx, ch) in text.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '>' => return Some(idx),
            Some(_) | None => {}
        }
    }
    None
}

fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let ws = tag.find(char::is_whitespace)?;
    let mut cur = tag.get(ws..)?.trim_start();
    while !cur.is_empty() && !cur.starts_with('/') {
        let (raw_key, after_eq) = cur.split_once('=')?;
        let after_eq = after_eq.trim_start();
        let quote = after_eq.chars().next().filter(|&c| c == '"' || c == '\'')?;
        let after_open = after_eq.get(quote.len_utf8()..)?;
        let (val, tail) = after_open.split_once(quote)?;
        if raw_key.trim() == name {
            return Some(val);
        }
        cur = tail.trim_start();
    }
    None
}

#[derive(Debug, Clone)]
enum NibValue {
    Int8(i8),
    Bool(bool),
    Float(f32),
    Data(Vec<u8>),
    Nil,
    ObjRef(u32),
}

struct NibObject {
    class_idx: usize,
    props: Vec<(&'static str, NibValue)>,
}

struct NibBuilder {
    keys: Vec<&'static str>,
    key_map: BTreeMap<&'static str, usize>,
    classes: Vec<(&'static str, Vec<u32>)>,
    objects: Vec<NibObject>,
}

impl NibBuilder {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            key_map: BTreeMap::new(),
            classes: Vec::new(),
            objects: Vec::new(),
        }
    }

    fn intern_key(&mut self, key: &'static str) -> usize {
        if let Some(&idx) = self.key_map.get(key) {
            return idx;
        }
        let idx = self.keys.len();
        self.keys.push(key);
        self.key_map.insert(key, idx);
        idx
    }

    fn add_class(&mut self, name: &'static str, extras: Vec<u32>) -> usize {
        let idx = self.classes.len();
        self.classes.push((name, extras));
        idx
    }

    fn push_object(
        &mut self,
        class_idx: usize,
        props: Vec<(&'static str, NibValue)>,
    ) -> Result<u32, XdevError> {
        for (key, _) in &props {
            self.intern_key(key);
        }
        let idx = to_u32(self.objects.len())?;
        self.objects.push(NibObject { class_idx, props });
        Ok(idx)
    }

    fn set_props(
        &mut self,
        idx: u32,
        props: Vec<(&'static str, NibValue)>,
    ) -> Result<(), XdevError> {
        for (key, _) in &props {
            self.intern_key(key);
        }
        let slot_idx = usize::try_from(idx).map_err(|_| nib_limit_error("object index"))?;
        let slot = self
            .objects
            .get_mut(slot_idx)
            .ok_or_else(|| nib_limit_error("object slot"))?;
        slot.props = props;
        Ok(())
    }

    fn push_string(&mut self, str_cls: usize, text: &[u8]) -> Result<u32, XdevError> {
        self.push_object(str_cls, vec![("NS.bytes", NibValue::Data(text.to_vec()))])
    }

    fn push_proxy(
        &mut self,
        proxy_cls: usize,
        str_cls: usize,
        ident: &[u8],
    ) -> Result<u32, XdevError> {
        let p = self.push_object(proxy_cls, Vec::new())?;
        let s = self.push_string(str_cls, ident)?;
        self.set_props(p, vec![("UIProxiedObjectIdentifier", NibValue::ObjRef(s))])?;
        Ok(p)
    }

    fn push_array(&mut self, array_cls: usize, refs: &[u32]) -> Result<u32, XdevError> {
        let mut props = Vec::with_capacity(refs.len().saturating_add(1));
        props.push(("NSInlinedValue", NibValue::Bool(false)));
        for &target in refs {
            props.push(("UINibEncoderEmptyKey", NibValue::ObjRef(target)));
        }
        self.push_object(array_cls, props)
    }

    fn push_outlet(
        &mut self,
        conn_cls: usize,
        str_cls: usize,
        label: &[u8],
        source: u32,
        dest: u32,
    ) -> Result<u32, XdevError> {
        let conn = self.push_object(conn_cls, Vec::new())?;
        let lbl = self.push_string(str_cls, label)?;
        self.set_props(
            conn,
            vec![
                ("UILabel", NibValue::ObjRef(lbl)),
                ("UISource", NibValue::ObjRef(source)),
                ("UIDestination", NibValue::ObjRef(dest)),
            ],
        )?;
        Ok(conn)
    }

    fn encode(&self) -> Result<Vec<u8>, XdevError> {
        let (objs, vals, val_count) = self.encode_objects_and_values()?;
        let keys = encode_keys(&self.keys);
        let clss = encode_classes(&self.classes);

        let obj_off = NIB_HEADER_LEN;
        let key_off = obj_off.saturating_add(objs.len());
        let val_off = key_off.saturating_add(keys.len());
        let cls_off = val_off.saturating_add(vals.len());
        let total_len = cls_off
            .saturating_add(clss.len())
            .saturating_add(NIB_TRAILER.len());

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(NIB_MAGIC);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&10u32.to_le_bytes());
        for num in [
            self.objects.len(),
            obj_off,
            self.keys.len(),
            key_off,
            val_count,
            val_off,
            self.classes.len(),
            cls_off,
        ] {
            out.extend_from_slice(&to_u32(num)?.to_le_bytes());
        }
        out.extend_from_slice(&objs);
        out.extend_from_slice(&keys);
        out.extend_from_slice(&vals);
        out.extend_from_slice(&clss);
        out.extend_from_slice(NIB_TRAILER);
        Ok(out)
    }

    fn encode_objects_and_values(&self) -> Result<(Vec<u8>, Vec<u8>, usize), XdevError> {
        let mut objs = Vec::new();
        let mut vals = Vec::new();
        let mut val_count = 0usize;
        for obj in &self.objects {
            encode_vint(obj.class_idx, &mut objs);
            encode_vint(val_count, &mut objs);
            encode_vint(obj.props.len(), &mut objs);
            for (key, value) in &obj.props {
                let &key_idx = self
                    .key_map
                    .get(key)
                    .ok_or_else(|| nib_limit_error("missing interned key"))?;
                encode_vint(key_idx, &mut vals);
                encode_nib_value(value, &mut vals);
                val_count = val_count.saturating_add(1);
            }
        }
        Ok((objs, vals, val_count))
    }
}

fn to_u32(value: usize) -> Result<u32, XdevError> {
    u32::try_from(value).map_err(|_| nib_limit_error("u32 overflow"))
}

fn nib_limit_error(detail: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("storyboard NIBArchive encoding error: {detail}"),
    )
}

fn encode_vint(mut val: usize, out: &mut Vec<u8>) {
    loop {
        let chunk = u8::try_from(val & 0x7F).unwrap_or(0);
        val >>= 7;
        if val == 0 {
            out.push(chunk | 0x80);
            break;
        }
        out.push(chunk);
    }
}

fn encode_nib_value(value: &NibValue, out: &mut Vec<u8>) {
    match value {
        NibValue::Int8(v) => {
            out.push(VTYPE_INT8);
            out.extend_from_slice(&v.to_le_bytes());
        }
        NibValue::Bool(true) => out.push(VTYPE_TRUE),
        NibValue::Bool(false) => out.push(VTYPE_FALSE),
        NibValue::Float(v) => {
            out.push(VTYPE_FLOAT);
            out.extend_from_slice(&v.to_le_bytes());
        }
        NibValue::Data(bytes) => {
            out.push(VTYPE_DATA);
            encode_vint(bytes.len(), out);
            out.extend_from_slice(bytes);
        }
        NibValue::Nil => out.push(VTYPE_NIL),
        NibValue::ObjRef(idx) => {
            out.push(VTYPE_OBJREF);
            out.extend_from_slice(&idx.to_le_bytes());
        }
    }
}

fn encode_keys(keys: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for key in keys {
        encode_vint(key.len(), &mut out);
        out.extend_from_slice(key.as_bytes());
    }
    out
}

fn encode_classes(classes: &[(&str, Vec<u32>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, extras) in classes {
        let name_len = name.len().saturating_add(1);
        encode_vint(name_len, &mut out);
        encode_vint(extras.len(), &mut out);
        for extra in extras {
            out.extend_from_slice(&extra.to_le_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    out
}

fn root_props(top: u32, objs: u32, conns: u32, empty: u32) -> Vec<(&'static str, NibValue)> {
    vec![
        ("UINibTopLevelObjectsKey", NibValue::ObjRef(top)),
        ("UINibObjectsKey", NibValue::ObjRef(objs)),
        ("UINibConnectionsKey", NibValue::ObjRef(conns)),
        ("UINibVisibleWindowsKey", NibValue::ObjRef(empty)),
        (
            "UINibAccessibilityConfigurationsKey",
            NibValue::ObjRef(empty),
        ),
        ("UINibTraitStorageListsKey", NibValue::ObjRef(empty)),
        ("UINibKeyValuePairsKey", NibValue::ObjRef(empty)),
        ("IBUINibLNEVersionKey", NibValue::Int8(1)),
    ]
}

fn encode_f64_rect_data(width: f64, height: f64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(33);
    buf.push(0x07);
    for num in [0.0_f64, 0.0_f64, width, height] {
        buf.extend_from_slice(&num.to_le_bytes());
    }
    buf
}

fn encode_f64_point_data(x: f64, y: f64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(17);
    buf.push(0x07);
    for num in [x, y] {
        buf.extend_from_slice(&num.to_le_bytes());
    }
    buf
}

fn encode_scene_vc_nib(view_nib_name: &str) -> Result<Vec<u8>, XdevError> {
    let mut b = NibBuilder::new();
    let cls_obj = b.add_class("NSObject", Vec::new());
    let cls_arr = b.add_class("NSArray", Vec::new());
    let cls_proxy = b.add_class("UIProxyObject", Vec::new());
    let cls_str = b.add_class("NSString", Vec::new());
    let cls_swap = b.add_class("UIClassSwapper", Vec::new());
    let cls_dict = b.add_class("NSDictionary", Vec::new());
    let cls_conn = b.add_class("UIRuntimeOutletConnection", Vec::new());

    let root = b.push_object(cls_obj, Vec::new())?;
    let top = b.push_object(cls_arr, Vec::new())?;
    let fo = b.push_proxy(cls_proxy, cls_str, b"IBFilesOwner")?;
    let fr = b.push_proxy(cls_proxy, cls_str, b"IBFirstResponder")?;
    let sbph = b.push_proxy(cls_proxy, cls_str, b"UIStoryboardPlaceholder")?;

    let swap = b.push_object(cls_swap, Vec::new())?;
    let ext = b.push_object(cls_dict, vec![("NSInlinedValue", NibValue::Bool(false))])?;
    let nib_s = b.push_string(cls_str, view_nib_name.as_bytes())?;
    let vc_s = b.push_string(cls_str, b"UIViewController")?;
    b.set_props(
        swap,
        vec![
            (
                "UIExternalObjectsTableForViewLoading",
                NibValue::ObjRef(ext),
            ),
            ("UINibName", NibValue::ObjRef(nib_s)),
            ("UIClassName", NibValue::ObjRef(vc_s)),
            ("UIOriginalClassName", NibValue::ObjRef(vc_s)),
        ],
    )?;

    let decode_refs = [fo, fr, sbph, swap];
    let top_props: Vec<(&'static str, NibValue)> =
        std::iter::once(("NSInlinedValue", NibValue::Bool(false)))
            .chain(
                decode_refs
                    .iter()
                    .map(|&r| ("UINibEncoderEmptyKey", NibValue::ObjRef(r))),
            )
            .collect();
    b.set_props(top, top_props)?;
    let objs = b.push_array(cls_arr, &decode_refs)?;

    let conns = b.push_object(cls_arr, Vec::new())?;
    let c1 = b.push_outlet(cls_conn, cls_str, b"storyboard", swap, sbph)?;
    let c2 = b.push_outlet(cls_conn, cls_str, b"sceneViewController", fo, swap)?;
    b.set_props(
        conns,
        vec![
            ("NSInlinedValue", NibValue::Bool(false)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(c1)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(c2)),
        ],
    )?;

    let empty = b.push_array(cls_arr, &[])?;
    b.set_props(root, root_props(top, objs, conns, empty))?;
    b.encode()
}

fn push_launch_view_and_bg(
    b: &mut NibBuilder,
    cls_view: usize,
    cls_color: usize,
    cls_str: usize,
    width: f64,
    height: f64,
) -> Result<u32, XdevError> {
    let view = b.push_object(cls_view, Vec::new())?;
    let bg = b.push_object(cls_color, Vec::new())?;
    let bg_name = b.push_string(cls_str, b"systemBackgroundColor")?;
    b.set_props(
        bg,
        vec![
            ("UISystemColorName", NibValue::ObjRef(bg_name)),
            ("UIColorComponentCount", NibValue::Int8(2)),
            ("UIWhite", NibValue::Float(1.0)),
            ("UIAlpha", NibValue::Float(1.0)),
            ("NSWhite", NibValue::Data(b"1".to_vec())),
            ("NSColorSpace", NibValue::Int8(4)),
        ],
    )?;
    b.set_props(
        view,
        vec![
            (
                "UIBounds",
                NibValue::Data(encode_f64_rect_data(width, height)),
            ),
            (
                "UICenter",
                NibValue::Data(encode_f64_point_data(width * 0.5, height * 0.5)),
            ),
            ("UIBackgroundColor", NibValue::ObjRef(bg)),
            ("UIDeepDrawRect", NibValue::Bool(false)),
            ("UIOpaque", NibValue::Bool(false)),
            ("UIAutoresizeSubviews", NibValue::Bool(false)),
            ("UIAutoresizingMask", NibValue::Int8(18)),
            ("UIViewSemanticContentAttribute", NibValue::Int8(0)),
            ("UIViewLargeContentStoredProperties", NibValue::Nil),
        ],
    )?;
    Ok(view)
}

fn push_launch_guide(
    b: &mut NibBuilder,
    cls_guide: usize,
    cls_str: usize,
) -> Result<u32, XdevError> {
    let guide = b.push_object(cls_guide, Vec::new())?;
    let empty_str = b.push_string(cls_str, b"")?;
    b.set_props(
        guide,
        vec![
            ("UILayoutGuideOwningView", NibValue::Nil),
            ("UILayoutGuideIdentifier", NibValue::ObjRef(empty_str)),
            ("UILayoutGuideOwningViewIsLocked", NibValue::Bool(true)),
            ("UILayoutGuideShouldBeArchived", NibValue::Bool(true)),
            (
                "UILayoutGuideAllowsNegativeDimensions",
                NibValue::Bool(true),
            ),
        ],
    )?;
    Ok(guide)
}

fn encode_scene_view_nib(width: f64, height: f64) -> Result<Vec<u8>, XdevError> {
    let mut b = NibBuilder::new();
    let cls_obj = b.add_class("NSObject", Vec::new());
    let cls_arr = b.add_class("NSArray", Vec::new());
    let cls_proxy = b.add_class("UIProxyObject", Vec::new());
    let cls_str = b.add_class("NSString", Vec::new());
    let cls_view = b.add_class("UIView", Vec::new());
    let cls_color = b.add_class("UIColor", vec![8]);
    let cls_guide = b.add_class("UILayoutGuide", Vec::new());
    let cls_conn = b.add_class("UIRuntimeOutletConnection", Vec::new());
    let _cls_nscolor = b.add_class("NSColor", Vec::new());

    let root = b.push_object(cls_obj, Vec::new())?;
    let top = b.push_object(cls_arr, Vec::new())?;
    let fo = b.push_proxy(cls_proxy, cls_str, b"IBFilesOwner")?;
    let fr = b.push_proxy(cls_proxy, cls_str, b"IBFirstResponder")?;
    let view = push_launch_view_and_bg(&mut b, cls_view, cls_color, cls_str, width, height)?;

    b.set_props(
        top,
        vec![
            ("NSInlinedValue", NibValue::Bool(false)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(fo)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(fr)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(view)),
        ],
    )?;

    let objs = b.push_object(cls_arr, Vec::new())?;
    let guide = push_launch_guide(&mut b, cls_guide, cls_str)?;
    b.set_props(
        objs,
        vec![
            ("NSInlinedValue", NibValue::Bool(false)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(fo)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(fr)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(view)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(guide)),
        ],
    )?;

    let conns = b.push_object(cls_arr, Vec::new())?;
    let outlet = b.push_outlet(cls_conn, cls_str, b"view", fo, view)?;
    b.set_props(
        conns,
        vec![
            ("NSInlinedValue", NibValue::Bool(false)),
            ("UINibEncoderEmptyKey", NibValue::ObjRef(outlet)),
        ],
    )?;

    let empty = b.push_array(cls_arr, &[])?;
    b.set_props(root, root_props(top, objs, conns, empty))?;
    b.encode()
}

fn encode_storyboard_info_plist(vc_nib_name: &str) -> Result<Vec<u8>, XdevError> {
    let mut map = Dictionary::new();
    map.insert(
        vc_nib_name.to_owned(),
        Value::String(vc_nib_name.to_owned()),
    );
    let mut dict = Dictionary::new();
    dict.insert(
        "UIStoryboardDesignatedEntryPointIdentifier".to_owned(),
        Value::String(vc_nib_name.to_owned()),
    );
    dict.insert(
        "UIStoryboardVersion".to_owned(),
        Value::Integer(1u64.into()),
    );
    dict.insert(
        "UIViewControllerIdentifiersToNibNames".to_owned(),
        Value::Dictionary(map),
    );
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(dict)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("failed encoding storyboard Info.plist: {err}"),
        )
    })?;
    Ok(buf)
}

/// Compiles a launch/splash `.storyboard` XML document into a `.storyboardc` directory inside
/// `out_root` (`Info.plist` plus controller and view `NIBArchive` `.nib` binaries).
///
/// # Errors
///
/// Returns [`XdevError`] if `bundle_rel_dir` escapes `out_root`, binary plist/NIBArchive encoding
/// fails, or writing output files fails.
pub fn compile_launch_storyboard_to_dir(
    storyboard_xml: &str,
    out_root: &SafeOutputRoot,
    bundle_rel_dir: &Path,
) -> Result<PathBuf, XdevError> {
    let meta = parse_launch_storyboard_metadata(storyboard_xml);
    let vc_nib = format!("UIViewController-{}", meta.initial_vc_id);
    let view_nib = format!("{}-view-{}", meta.initial_vc_id, meta.root_view_id);

    let plist_bytes = encode_storyboard_info_plist(&vc_nib)?;
    let vc_bytes = encode_scene_vc_nib(&view_nib)?;
    let view_bytes = encode_scene_view_nib(meta.width, meta.height)?;

    let dir = out_root.open_subdir(bundle_rel_dir)?;
    dir.write_if_changed(Path::new("Info.plist"), &plist_bytes)?;
    dir.write_if_changed(Path::new(&format!("{vc_nib}.nib")), &vc_bytes)?;
    dir.write_if_changed(Path::new(&format!("{view_nib}.nib")), &view_bytes)?;
    Ok(dir.path().to_path_buf())
}

/// Compiles a standalone `.xib` document into a `NIBArchive` `.nib` binary using its canvas
/// frame dimensions (`393x852` fallback).
///
/// # Errors
///
/// Returns [`XdevError`] if `NIBArchive` encoding fails.
pub fn compile_launch_xib_to_bytes(xib_xml: &str) -> Result<Vec<u8>, XdevError> {
    let meta = parse_launch_storyboard_metadata(xib_xml);
    encode_scene_view_nib(meta.width, meta.height)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    fn read_vint(buf: &[u8], pos: &mut usize) -> usize {
        let mut out = 0usize;
        let mut shift = 0usize;
        loop {
            let b = buf[*pos];
            *pos += 1;
            out |= usize::from(b & 0x7F) << shift;
            if b & 0x80 != 0 {
                return out;
            }
            shift += 7;
        }
    }

    fn assert_nib_values_and_classes(
        buf: &[u8],
        pos: &mut usize,
        obj_count: usize,
        key_count: usize,
        val_count: usize,
        cls_count: usize,
        cls_off: usize,
    ) {
        for _ in 0..val_count {
            let kidx = read_vint(buf, pos);
            assert!(kidx < key_count);
            let vt = buf[*pos];
            *pos += 1;
            match vt {
                0 => *pos += 1,
                4 | 5 | 9 => {}
                6 => *pos += 4,
                8 => {
                    let dlen = read_vint(buf, pos);
                    *pos += dlen;
                }
                10 => {
                    let oref = read_u32(buf, *pos) as usize;
                    *pos += 4;
                    assert!(oref < obj_count);
                }
                other => panic!("unexpected value type {other}"),
            }
        }
        assert_eq!(*pos, cls_off);

        let mut cls_names = Vec::new();
        let mut cls_extras = Vec::new();
        for _ in 0..cls_count {
            let nlen = read_vint(buf, pos);
            let ecnt = read_vint(buf, pos);
            let mut extras = Vec::new();
            for _ in 0..ecnt {
                let extra = read_u32(buf, *pos) as usize;
                *pos += 4;
                assert!(extra < cls_count);
                extras.push(extra);
            }
            assert_eq!(buf[*pos + nlen - 1], 0);
            cls_names.push(String::from_utf8_lossy(&buf[*pos..*pos + nlen - 1]).into_owned());
            cls_extras.push(extras);
            *pos += nlen;
        }
        assert_eq!(*pos, buf.len() - 4);
        if let Some(uicolor_idx) = cls_names.iter().position(|n| n == "UIColor") {
            let nscolor_idx = cls_names.iter().position(|n| n == "NSColor").unwrap();
            assert_eq!(cls_extras[uicolor_idx], vec![nscolor_idx]);
        }
    }

    fn assert_valid_nibarchive(buf: &[u8], expected_objs: usize, expected_clss: usize) {
        assert!(buf.len() >= 54);
        assert_eq!(&buf[0..10], b"NIBArchive");
        assert_eq!(read_u32(buf, 10), 1);
        assert_eq!(read_u32(buf, 14), 10);
        assert_eq!(&buf[buf.len() - 4..], b"LNE\x00");

        let obj_count = read_u32(buf, 18) as usize;
        let obj_off = read_u32(buf, 22) as usize;
        let key_count = read_u32(buf, 26) as usize;
        let key_off = read_u32(buf, 30) as usize;
        let val_count = read_u32(buf, 34) as usize;
        let val_off = read_u32(buf, 38) as usize;
        let cls_count = read_u32(buf, 42) as usize;
        let cls_off = read_u32(buf, 46) as usize;

        assert_eq!(obj_count, expected_objs);
        assert_eq!(cls_count, expected_clss);
        assert_eq!(obj_off, 50);

        let mut pos = obj_off;
        for idx in 0..obj_count {
            let cidx = read_vint(buf, &mut pos);
            let vstart = read_vint(buf, &mut pos);
            let vcnt = read_vint(buf, &mut pos);
            assert!(cidx < cls_count);
            assert!(vstart + vcnt <= val_count);
            if idx == 0 {
                assert_eq!(cidx, 0);
            }
        }
        assert_eq!(pos, key_off);

        for _ in 0..key_count {
            let klen = read_vint(buf, &mut pos);
            assert!(!buf[pos..pos + klen].contains(&0));
            pos += klen;
        }
        assert_eq!(pos, val_off);

        assert_nib_values_and_classes(
            buf, &mut pos, obj_count, key_count, val_count, cls_count, cls_off,
        );
    }

    #[test]
    fn parses_launch_storyboard_metadata_and_sanitizes_hostile_ids() {
        let c25_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" initialViewController="splash-controller">
  <scenes><scene><objects>
    <viewController id="splash-controller" sceneMemberID="viewController">
      <view key="view" contentMode="scaleToFill" id="splash-view">
        <rect key="frame" x="0.0" y="0.0" width="393" height="852"/>
      </view>
    </viewController>
  </objects></scene></scenes>
</document>"#;
        let meta = parse_launch_storyboard_metadata(c25_xml);
        assert_eq!(meta.initial_vc_id, "splash-controller");
        assert_eq!(meta.root_view_id, "splash-view");
        assert!((meta.width - 393.0).abs() < f64::EPSILON);
        assert!((meta.height - 852.0).abs() < f64::EPSILON);

        let fallback = parse_launch_storyboard_metadata("<document/>");
        assert_eq!(fallback.initial_vc_id, "splash-controller");
        assert_eq!(fallback.root_view_id, "splash-view");

        let hostile = r#"<document initialViewController="../../evil"><scenes><scene><objects>
<viewController id="../../evil"><view id="..bad" key="view"><rect width="-5" key="frame" height="nan"/></view></viewController>
</objects></scene></scenes></document>"#;
        let sanitized = parse_launch_storyboard_metadata(hostile);
        assert_eq!(sanitized.initial_vc_id, "splash-controller");
        assert_eq!(sanitized.root_view_id, "splash-view");
        assert!((sanitized.width - 393.0).abs() < f64::EPSILON);
        assert!((sanitized.height - 852.0).abs() < f64::EPSILON);
    }

    #[test]
    fn compiles_launch_storyboardc_with_valid_plist_and_nibs() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let xml = r#"<document initialViewController="splash-controller">
  <scenes><scene><objects>
    <viewController id="splash-controller">
      <view key="view" id="splash-view">
        <rect key="frame" x="0.0" y="0.0" width="393" height="852"/>
      </view>
    </viewController>
  </objects></scene></scenes>
</document>"#;

        let out_dir =
            compile_launch_storyboard_to_dir(xml, &root, Path::new("launch_screen.storyboardc"))
                .unwrap();

        let plist_doc = Value::from_file(out_dir.join("Info.plist")).unwrap();
        let dict = plist_doc.as_dictionary().unwrap();
        assert_eq!(
            dict.get("UIStoryboardVersion")
                .and_then(Value::as_signed_integer),
            Some(1)
        );
        assert_eq!(
            dict.get("UIStoryboardDesignatedEntryPointIdentifier")
                .and_then(Value::as_string),
            Some("UIViewController-splash-controller")
        );
        let id_map = dict
            .get("UIViewControllerIdentifiersToNibNames")
            .and_then(Value::as_dictionary)
            .unwrap();
        assert_eq!(
            id_map
                .get("UIViewController-splash-controller")
                .and_then(Value::as_string),
            Some("UIViewController-splash-controller")
        );

        let vc_nib = std::fs::read(out_dir.join("UIViewController-splash-controller.nib")).unwrap();
        let view_nib =
            std::fs::read(out_dir.join("splash-controller-view-splash-view.nib")).unwrap();
        assert_valid_nibarchive(&vc_nib, 19, 7);
        assert_valid_nibarchive(&view_nib, 16, 9);
    }

    #[test]
    fn compiles_standalone_launch_xib_to_valid_nibarchive() {
        let xib = r#"<document><objects>
  <view key="view" id="root-view"><rect key="frame" x="0.0" y="0.0" width="430" height="932"/></view>
</objects></document>"#;
        let bytes = compile_launch_xib_to_bytes(xib).unwrap();
        assert_valid_nibarchive(&bytes, 16, 9);
    }
}
