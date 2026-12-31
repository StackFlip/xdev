//! Compiler for launch screens: `.storyboard` to `.storyboardc` and `.xib` to `.nib`, without
//! `ibtool`.
//!
//! A `.storyboardc` holds an `Info.plist`, an archive for the view controller and one for its
//! view. `iOS` draws the launch screen from them, and `expo-splash-screen` shows the same view
//! until the app is ready.

use std::path::{Path, PathBuf};

use plist::{Dictionary, Value};

use crate::error::{ErrorCode, XdevError};
use crate::overlay::SafeOutputRoot;
use crate::storyboard_nib::{NibBuilder, NibValue};
use crate::storyboard_views::{archive_props, encode_view_nib};
use crate::storyboard_xml::XmlTree;

const DEFAULT_VC_ID: &str = "splash-controller";
const DEFAULT_VIEW_ID: &str = "splash-view";
/// The size of a view that names none, in points. `iOS` fits it to the screen.
const DEFAULT_SIZE: (f64, f64) = (393.0, 852.0);

/// The view controller that a storyboard starts with, and the names of its files.
#[derive(Debug, PartialEq, Eq)]
struct LaunchScene {
    /// Name of the archive of the view controller, without `.nib`.
    controller_nib: String,
    /// What the app calls the view controller, if it has a name.
    identifier: Option<String>,
    view_nib: String,
    view: usize,
}

fn launch_scene(tree: &mut XmlTree) -> LaunchScene {
    let initial = tree
        .all("document")
        .find_map(|document| tree.attr(document, "initialViewController"));
    let controller = tree
        .all("viewController")
        .find(|&c| initial.is_some() && tree.attr(c, "id") == initial)
        .or_else(|| tree.all("viewController").next());
    let id = controller
        .and_then(|controller| tree.attr(controller, "id"))
        .or(initial);
    let id = safe_name(id.unwrap_or_default()).unwrap_or_else(|| DEFAULT_VC_ID.to_owned());
    let identifier = controller
        .and_then(|controller| tree.attr(controller, "storyboardIdentifier"))
        .and_then(safe_name);
    let view = controller.and_then(|controller| tree.keyed(controller, "view", "view"));
    let view_id = view
        .and_then(|view| tree.attr(view, "id"))
        .and_then(safe_name)
        .unwrap_or_else(|| DEFAULT_VIEW_ID.to_owned());
    LaunchScene {
        controller_nib: identifier
            .clone()
            .unwrap_or_else(|| format!("UIViewController-{id}")),
        identifier,
        view_nib: format!("{id}-view-{view_id}"),
        view: view.unwrap_or_else(|| add_plain_view(tree)),
    }
}

/// An empty view in the background colour of `iOS`, for a document without a view.
fn add_plain_view(tree: &mut XmlTree) -> usize {
    let attr = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let view = tree.add("view", vec![attr("key", "view")], None);
    let color = vec![
        attr("key", "backgroundColor"),
        attr("systemColor", "systemBackgroundColor"),
    ];
    tree.add("color", color, Some(view));
    view
}

/// A name from the document, made safe for a file name.
fn safe_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.contains(['/', '\\']) || raw.contains("..") {
        return None;
    }
    let name: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .collect();
    let usable = !name.is_empty() && !name.starts_with('.') && !name.contains("..");
    usable.then_some(name)
}

fn encode_controller_nib(scene: &LaunchScene) -> Result<Vec<u8>, XdevError> {
    let mut nib = NibBuilder::default();
    let archive = nib.reserve("NSObject");
    let owner = nib.proxy("IBFilesOwner");
    let responder = nib.proxy("IBFirstResponder");
    let storyboard = nib.proxy("UIStoryboardPlaceholder");

    let external = nib.collection("NSDictionary", &[]);
    let view_nib = nib.string(&scene.view_nib);
    let mut props = vec![
        (
            "UIExternalObjectsTableForViewLoading",
            NibValue::Object(external),
        ),
        ("UINibName", NibValue::Object(view_nib)),
    ];
    if let Some(identifier) = &scene.identifier {
        let identifier = nib.string(identifier);
        props.push(("UIStoryboardIdentifier", NibValue::Object(identifier)));
    }
    let class = nib.string("UIViewController");
    props.push(("UIClassName", NibValue::Object(class)));
    props.push(("UIOriginalClassName", NibValue::Object(class)));
    let controller = nib.object("UIClassSwapper", props);

    let all = [owner, responder, storyboard, controller];
    let top = nib.collection("NSArray", &all);
    let objects = nib.collection("NSArray", &all);
    let outlets = [
        nib.outlet("storyboard", controller, storyboard),
        nib.outlet("sceneViewController", owner, controller),
    ];
    let connections = nib.collection("NSArray", &outlets);
    let empty = nib.collection("NSArray", &[]);
    nib.fill(
        archive,
        archive_props([top, objects, connections, empty], true),
    );
    nib.encode()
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

/// Compiles the launch storyboard `storyboard_xml` into the directory `bundle_rel_dir` inside
/// `out_root` (`Info.plist` and the archives of the view controller and its view).
///
/// # Errors
///
/// Returns [`XdevError`] if the document isn't well-formed XML or beyond the limits, if
/// `bundle_rel_dir` escapes `out_root`, or if writing fails.
pub fn compile_launch_storyboard_to_dir(
    storyboard_xml: &str,
    out_root: &SafeOutputRoot,
    bundle_rel_dir: &Path,
) -> Result<PathBuf, XdevError> {
    let mut tree = XmlTree::parse(storyboard_xml)?;
    let scene = launch_scene(&mut tree);
    let controller = &scene.controller_nib;

    let plist_bytes = encode_storyboard_info_plist(controller)?;
    let controller_bytes = encode_controller_nib(&scene)?;
    let view_bytes = encode_view_nib(&tree, scene.view, DEFAULT_SIZE)?;

    let dir = out_root.open_subdir(bundle_rel_dir)?;
    dir.write_if_changed(Path::new("Info.plist"), &plist_bytes)?;
    dir.write_if_changed(Path::new(&format!("{controller}.nib")), &controller_bytes)?;
    dir.write_if_changed(Path::new(&format!("{}.nib", scene.view_nib)), &view_bytes)?;
    Ok(dir.path().to_path_buf())
}

/// Compiles the launch screen of a `.xib` document into a `.nib` archive.
///
/// # Errors
///
/// Returns [`XdevError`] if the document isn't well-formed XML or is beyond the limits.
pub fn compile_launch_xib_to_bytes(xib_xml: &str) -> Result<Vec<u8>, XdevError> {
    let mut tree = XmlTree::parse(xib_xml)?;
    let view = tree
        .all("objects")
        .find_map(|objects| tree.child(objects, "view"));
    let view = view.unwrap_or_else(|| add_plain_view(&mut tree));
    encode_view_nib(&tree, view, DEFAULT_SIZE)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use tempfile::TempDir;

    use super::*;

    /// Reads an archive in the order of its bytes.
    struct NibReader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl NibReader<'_> {
        fn take<const N: usize>(&mut self) -> [u8; N] {
            let bytes = self.bytes[self.at..self.at + N].try_into().unwrap();
            self.at += N;
            bytes
        }

        fn number(&mut self) -> usize {
            let (mut number, mut shift) = (0, 0);
            loop {
                let [byte] = self.take();
                number |= usize::from(byte & 0x7F) << shift;
                shift += 7;
                if byte & 0x80 != 0 {
                    return number;
                }
            }
        }

        fn data(&mut self) -> &[u8] {
            let length = self.number();
            self.at += length;
            &self.bytes[self.at - length..self.at]
        }

        fn value(&mut self) -> String {
            let [kind] = self.take();
            match kind {
                0 => format!("int {}", i8::from_le_bytes(self.take())),
                1 => format!("int {}", i16::from_le_bytes(self.take())),
                3 => format!("int {}", i64::from_le_bytes(self.take())),
                4 => "no".to_owned(),
                5 => "yes".to_owned(),
                6 => format!("f32 {:?}", f64::from(f32::from_le_bytes(self.take()))),
                7 => format!("f64 {:?}", f64::from_le_bytes(self.take())),
                8 => {
                    let data = self.data();
                    if data.first() != Some(&7) {
                        let text = std::str::from_utf8(data).unwrap();
                        return format!("'{}'", text.replace('\n', "\\n"));
                    }
                    let (numbers, []) = data[1..].as_chunks::<8>() else {
                        panic!("half a number");
                    };
                    let numbers = numbers
                        .iter()
                        .map(|n| format!("{:?}", f64::from_le_bytes(*n)));
                    format!("({})", numbers.collect::<Vec<_>>().join(", "))
                }
                9 => "nil".to_owned(),
                10 => format!("@{}", u32::from_le_bytes(self.take())),
                other => panic!("value type {other}"),
            }
        }
    }

    /// The archive as text, one object per line, as in the fixtures.
    fn describe(bytes: &[u8]) -> String {
        assert_eq!(&bytes[..10], b"NIBArchive");
        assert_eq!(&bytes[bytes.len() - 4..], b"LNE\0");
        let mut reader = NibReader { bytes, at: 10 };
        let header: [usize; 10] =
            std::array::from_fn(|_| u32::from_le_bytes(reader.take()) as usize);
        assert_eq!(header[..2], [1, 10]);
        let part = |index: usize| (header[index], header[index + 1]);
        let mut read = |(count, at): (usize, usize), step: &mut dyn FnMut(&mut NibReader<'_>)| {
            assert_eq!(reader.at, at);
            for _ in 0..count {
                step(&mut reader);
            }
        };
        let (mut objects, mut keys) = (Vec::new(), Vec::new());
        let (mut values, mut classes) = (Vec::new(), Vec::new());
        read(part(2), &mut |r| {
            objects.push([r.number(), r.number(), r.number()]);
        });
        read(part(4), &mut |r| {
            keys.push(String::from_utf8(r.data().to_vec()).unwrap());
        });
        read(part(6), &mut |r| {
            let key = r.number();
            values.push(format!("{}={}", keys[key], r.value()));
        });
        read(part(8), &mut |r| {
            let (length, fallbacks) = (r.number(), r.number());
            let fallbacks: Vec<u32> = (0..fallbacks)
                .map(|_| u32::from_le_bytes(r.take()))
                .collect();
            r.at += length;
            let name = std::str::from_utf8(&bytes[r.at - length..r.at - 1]).unwrap();
            classes.push((name, fallbacks));
        });
        assert_eq!(reader.at, bytes.len() - 4);
        let names = classes.iter().map(|(name, fallbacks)| match fallbacks[..] {
            [] => (*name).to_owned(),
            _ => format!("{name}{fallbacks:?}"),
        });
        let mut text = format!("classes: {}\n", names.collect::<Vec<_>>().join(", "));
        for (number, [class, first, count]) in objects.into_iter().enumerate() {
            let props = values[first..first + count].join("; ");
            writeln!(text, "@{number} {}: {props}", classes[class].0).unwrap();
        }
        text
    }

    fn compile(xml: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let out = compile_launch_storyboard_to_dir(xml, &root, Path::new("Launch.storyboardc"));
        (dir, out.unwrap())
    }

    fn compile_view(xml: &str) -> String {
        let (_dir, out) = compile(xml);
        let mut files = std::fs::read_dir(out).unwrap().map(|e| e.unwrap().path());
        let view = files
            .find(|path| path.to_string_lossy().contains("-view-"))
            .unwrap();
        describe(&std::fs::read(view).unwrap())
    }

    /// A line whose list of all objects is sorted: its order has no meaning, and Xcode's follows no
    /// rule that we know.
    fn unordered(line: &str) -> String {
        let mut parts: Vec<&str> = line.split("; ").collect();
        if line.contains(" NSArray: ") && parts.len() > 4 {
            parts.sort_unstable();
        }
        parts.join("; ")
    }

    macro_rules! compare_with_xcode {
        ($($name:ident: $file:literal,)*) => {$(
            #[test]
            fn $name() {
                let path = concat!("../tests/fixtures/storyboards/", $file);
                let ours = compile_view(include_str!(concat!(
                    "../tests/fixtures/storyboards/", $file, ".storyboard"
                )));
                let xcodes = include_str!(concat!("../tests/fixtures/storyboards/", $file, ".txt"));
                for (ours, xcodes) in ours.lines().zip(xcodes.lines()) {
                    assert_eq!(unordered(ours), unordered(xcodes), "{path}");
                }
                assert_eq!(ours.lines().count(), xcodes.lines().count(), "{path}");
            }
        )*};
    }

    compare_with_xcode! {
        an_empty_view_is_like_xcodes: "plain",
        a_colour_is_like_xcodes: "rgb",
        a_gray_is_like_xcodes: "gray",
        a_colour_of_the_catalog_is_like_xcodes: "named",
        a_logo_in_the_centre_is_like_xcodes: "logo",
        an_image_that_fills_its_view_is_like_xcodes: "cover",
        an_image_at_all_edges_is_like_xcodes: "full",
        an_image_with_a_size_is_like_xcodes: "sized",
        labels_in_the_safe_area_are_like_xcodes: "labels",
        views_in_views_are_like_xcodes: "nested",
        views_that_keep_their_frame_are_like_xcodes: "springs",
        stacks_are_like_xcodes: "stack",
        images_of_ios_are_like_xcodes: "images",
        texts_are_like_xcodes: "texts",
        fonts_are_like_xcodes: "fonts",
    }

    /// The numbers of the text `name=f32 …` in a description.
    fn floats(line: &str) -> Vec<f64> {
        let parts = line.split("=f32 ").skip(1);
        parts
            .map(|part| part.split(';').next().unwrap().parse().unwrap())
            .collect()
    }

    /// Xcode converts wide colours with the rounded tables of a colour profile, so the last digits
    /// differ.
    #[test]
    fn the_looks_of_views_are_like_xcodes() {
        let ours = compile_view(include_str!(
            "../tests/fixtures/storyboards/looks.storyboard"
        ));
        let xcodes = include_str!("../tests/fixtures/storyboards/looks.txt");
        assert_eq!(ours.lines().count(), xcodes.lines().count());
        for (ours, xcodes) in ours.lines().zip(xcodes.lines()) {
            if !xcodes.contains("-0.0472") {
                assert_eq!(unordered(ours), unordered(xcodes));
                continue;
            }
            let (ours, xcodes) = (floats(ours), floats(xcodes));
            assert_eq!((ours.len(), xcodes.len()), (4, 4));
            for (ours, xcodes) in ours.iter().zip(xcodes) {
                assert!((ours - xcodes).abs() < 0.000_2, "{ours} {xcodes}");
            }
        }
    }

    /// Xcode's order of the constraints in a view follows no rule that we know, and has no meaning.
    #[test]
    fn constraints_with_a_relation_or_priority_are_like_xcodes() {
        let lines = |text: &str| {
            let (rules, others): (Vec<_>, Vec<_>) = text
                .lines()
                .map(unordered)
                .partition(|line| line.contains(" NSLayoutConstraint: "));
            let rules = rules.iter().map(|rule| rule.split_once(' ').unwrap().1);
            let mut rules: Vec<String> = rules.map(str::to_owned).collect();
            rules.sort();
            (rules, others)
        };
        let ours = compile_view(include_str!(
            "../tests/fixtures/storyboards/rules.storyboard"
        ));
        let xcodes = include_str!("../tests/fixtures/storyboards/rules.txt");
        assert_eq!(lines(&ours), lines(xcodes));
    }

    #[test]
    fn unknown_words_and_loose_views_do_no_harm() {
        let text = compile_view(
            "<document><viewController id='c'><view key='view' id='v'><subviews>
            <stackView id='s' axis='sideways' distribution='odd' alignment='odd'/>
            <view id='loose' translatesAutoresizingMaskIntoConstraints='NO'/>
            <label id='l' textAlignment='odd'><fontDescription key='fontDescription' type='odd'
            weight='odd' pointSize='-3'/></label></subviews></view></viewController></document>",
        );
        for part in ["Axis", "Distribution", "Alignment"] {
            assert!(text.contains(&format!("UIStackView{part}=int 0")), "{part}");
        }
        assert!(text.contains("UITextAlignment=int 0"));
        assert!(text.contains(".SFUI-Regular"));
        assert!(text.contains("UIFontPointSize=f64 17.0"));
        // Without constraints, this view has only its frame.
        assert!(!text.contains("UIViewDoesNotTranslateAutoresizingMaskIntoConstraints"));
    }

    #[test]
    fn a_margin_is_an_edge_at_a_distance_for_old_readers() {
        let text = compile_view(
            "<document><viewController id='c'><view key='view' id='v'><subviews><view id='a'/>
            </subviews><constraints><constraint firstItem='v' firstAttribute='bottomMargin'
            secondItem='a' secondAttribute='bottom' constant='3'/></constraints></view>
            </viewController></document>",
        );
        assert!(text.contains("NSFirstAttributeV2=int 16; NSFirstAttribute=int 4;"));
        assert!(text.contains("NSConstantV2=f64 3.0; NSShouldBeArchived=yes; NSConstant=f64 11.0"));
    }

    /// Xcode writes views of a private class for the old guides. We take the safe area, which has
    /// the same edges.
    #[test]
    fn old_guides_stand_for_the_safe_area() {
        let text = compile_view(include_str!(
            "../tests/fixtures/storyboards/guides.storyboard"
        ));
        assert!(!text.contains("_UILayoutGuide"));
        let guide = text.lines().find(|line| {
            line.contains(" UILayoutGuide: ") && line.contains("OwningViewIsLocked=yes")
        });
        let (guide, _) = guide.unwrap().split_once(' ').unwrap();
        let rules = text.lines().filter(|line| {
            line.contains("NSShouldBeArchived=yes") && line.contains(&format!("Item={guide};"))
        });
        assert_eq!(rules.count(), 2);
    }

    #[test]
    fn the_view_controller_is_like_xcodes() {
        let (_dir, out) = compile(include_str!(
            "../tests/fixtures/storyboards/plain.storyboard"
        ));
        let controller = std::fs::read(out.join("SplashScreenViewController.nib")).unwrap();
        let expected = include_str!("../tests/fixtures/storyboards/controller.txt");
        assert_eq!(describe(&controller), expected);
        let info = Value::from_file(out.join("Info.plist")).unwrap();
        let info = info.as_dictionary().unwrap();
        let name = "SplashScreenViewController";
        let start = info.get("UIStoryboardDesignatedEntryPointIdentifier");
        assert_eq!(start.unwrap().as_string(), Some(name));
        assert_eq!(
            info.get("UIStoryboardVersion").unwrap().as_signed_integer(),
            Some(1)
        );
        let nibs = info.get("UIViewControllerIdentifiersToNibNames").unwrap();
        let nib = nibs.as_dictionary().unwrap().get(name).unwrap();
        assert_eq!(nib.as_string(), Some(name));
    }

    fn scene(xml: &str) -> LaunchScene {
        launch_scene(&mut XmlTree::parse(xml).unwrap())
    }

    #[test]
    fn the_initial_view_controller_wins_over_the_first() {
        let xml = "<document initialViewController='two'><scenes><scene><objects>
            <viewController id='one'><view key='view' id='a'/></viewController></objects></scene>
            <scene><objects><viewController id='two'><view key='view' id='b'/></viewController>
            </objects></scene></scenes></document>";
        let found = scene(xml);
        assert_eq!(found.controller_nib, "UIViewController-two");
        assert_eq!(found.view_nib, "two-view-b");
        let first = scene(&xml.replace("initialViewController='two'", ""));
        assert_eq!(first.view_nib, "one-view-a");
    }

    #[test]
    fn names_from_the_document_never_leave_the_folder() {
        let hostile = scene(
            "<document initialViewController='../../evil'><viewController id='../../evil'
            storyboardIdentifier='a/b'><view id='..bad' key='view'/></viewController></document>",
        );
        assert_eq!(hostile.controller_nib, "UIViewController-splash-controller");
        assert_eq!(hostile.identifier, None);
        assert_eq!(hostile.view_nib, "splash-controller-view-splash-view");
    }

    #[test]
    fn a_document_without_a_view_gives_an_empty_one() {
        let text = compile_view("<document/>");
        assert!(text.contains("UIBounds=(0.0, 0.0, 393.0, 852.0)"));
        assert!(text.contains("NS.bytes='systemBackgroundColor'"));
        let xib = "<document><objects><view key='view' id='v'>
            <rect key='frame' width='430' height='932'/></view></objects></document>";
        let text = describe(&compile_launch_xib_to_bytes(xib).unwrap());
        assert!(text.contains("UIBounds=(0.0, 0.0, 430.0, 932.0)"));
        let empty = describe(&compile_launch_xib_to_bytes("<document/>").unwrap());
        assert!(empty.contains("NS.bytes='systemBackgroundColor'"));
    }

    #[test]
    fn a_broken_document_is_an_error() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let out = compile_launch_storyboard_to_dir("<document>", &root, Path::new("L.storyboardc"));
        assert_eq!(out.unwrap_err().code(), ErrorCode::InvalidManifest);
        assert!(!dir.path().join("L.storyboardc").exists());
        assert!(compile_launch_xib_to_bytes("<a></b>").is_err());
    }

    #[test]
    fn constraints_with_elements_that_are_not_compiled_are_left_out() {
        let text = compile_view(
            "<document><viewController id='c'><view key='view' id='v'><subviews>
            <button id='b'/><imageView id='i' image='Logo'/></subviews><constraints>
            <constraint firstItem='b' firstAttribute='top' secondItem='v' secondAttribute='top'/>
            <constraint firstItem='i' firstAttribute='top' secondItem='b' secondAttribute='top'/>
            <constraint firstItem='i' firstAttribute='somewhere' constant='1'/>
            <constraint firstItem='i' firstAttribute='width' constant='70'/>
            </constraints></view></viewController></document>",
        );
        assert_eq!(text.matches(" NSLayoutConstraint: ").count(), 1);
        assert!(text.contains("NSConstant=f64 70.0"));
        assert!(!text.contains("Button"));
    }
}
