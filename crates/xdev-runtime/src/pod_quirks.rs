//! Minimal built-in SwiftPM quirk descriptors for upstream pods that ship no `spm.config.json`
//! and need non-standard compiler flags, assembly splits, or remote SwiftPM packages (ADR-002).
//!
//! All other CocoaPods-only packages fall through automatically to the embedded Ruby `Pod::Spec`
//! evaluator (`xdev_core::podspec`).

use std::collections::BTreeSet;
use std::path::Path;

use semver::Version;
use xdev_core::spm_config::{
    AutolinkWhen, SpmCompilerFlags, SpmFileMapping, SpmManifestPatch, SpmPackageDep,
    SpmPackageVariant, SpmPackageVersion, SpmProduct, SpmSwiftHeader, SpmTarget,
};

/// Remote SwiftPM package declaration + `.product(...)` dependency reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteSpmProduct {
    /// `.package(url: ..., from: ...)` clause for root `Package.swift`.
    pub package_clause: &'static str,
    /// `.product(name: ..., package: ...)` clause for target `dependencies:`.
    pub product_clause: &'static str,
    /// Earliest upstream release tag that ships a `Package.swift`, if older CocoaPods tags lack one.
    pub min_spm_version: Option<&'static str>,
    /// Optional `(relative_path, content)` header shim written under a `-iquote` compat directory
    /// when CocoaPods consumers use quoted imports that differ from SwiftPM's public header layout.
    pub quoted_header_shim: Option<(&'static str, &'static str)>,
    /// Forward a namespaced CocoaPods import to a flat SwiftPM public header.
    pub namespaced_header_shim: Option<(&'static str, &'static str)>,
    /// Optional `(relative_path, content)` prefix header written under `Headers/QuotedCompat` and
    /// passed via `-include` when a CocoaPods subspec exposes symbols that SwiftPM places in an
    /// explicit submodule (such as `Sentry/HybridSDK` -> `Sentry._Hybrid`).
    pub prefix_header_shim: Option<(&'static str, &'static str)>,
}

impl RemoteSpmProduct {
    /// Resolves the root `Package.swift` `.package(...)` clause for CocoaPods dependency
    /// constraints while respecting [`Self::min_spm_version`].
    #[must_use]
    pub fn resolve_package_clause(&self, requirements: &[String]) -> String {
        apply_cocoapods_version_requirement_with_floor(
            self.package_clause,
            requirements,
            self.min_spm_version,
        )
    }

    /// Extracts the SwiftPM product name from [`Self::product_clause`] (e.g. `"OpenSSL"`).
    #[must_use]
    pub fn product_name(&self) -> Option<&str> {
        extract_spm_product_name(self.product_clause)
    }
}

/// Extracts the quoted `name:` argument from a SwiftPM `.product(name: "...", ...)` clause.
#[must_use]
pub fn extract_spm_product_name(product_clause: &str) -> Option<&str> {
    let (_, after_name) = product_clause.split_once("name:")?;
    let quoted = after_name.trim_start().strip_prefix('"')?;
    let (name, _) = quoted.split_once('"')?;
    (!name.is_empty()).then_some(name)
}

const fn remote_spm(
    package_clause: &'static str,
    product_clause: &'static str,
) -> RemoteSpmProduct {
    RemoteSpmProduct {
        package_clause,
        product_clause,
        min_spm_version: None,
        quoted_header_shim: None,
        namespaced_header_shim: None,
        prefix_header_shim: None,
    }
}

/// Only select a prebuilt archive for a requirement it satisfies. Other versions
/// fall through to the package mapping or the unresolved dependency diagnostic.
pub(crate) struct BinaryPod {
    pod: &'static str,
    requirements: &'static [&'static str],
    pub product: &'static str,
    pub url: &'static str,
    pub checksum: &'static str,
}

const BINARY_PODS: &[BinaryPod] = &[
    BinaryPod {
        // This release's Package.swift points at the archive in the full WebRTC mirror.
        pod: "JitsiWebRTC",
        requirements: &["155.0.1", "~>155.0.0"],
        product: "WebRTC",
        url: "https://github.com/jitsi/webrtc/releases/download/v155.0.1/WebRTC.xcframework.zip",
        checksum: "5189cc5864d917400174f5bcee3a62f27c55524a28bccec783575d5efbda2ae5",
    },
    BinaryPod {
        pod: "RTKWebRTC",
        requirements: &["137.7151.10.2"],
        product: "RTKWebRTC",
        url: "https://sdk-assets.realtime.cloudflare.com/RTKWebRTC-137.7151.10.2.zip",
        checksum: "2a56715d11dc3cbb722b43fc712fec68d9838b68b7297076e7ac3d0f8e9b6ccb",
    },
];

pub(crate) fn binary_pod(name: &str, requirements: &[String]) -> Option<&'static BinaryPod> {
    let [req] = requirements else {
        return None;
    };
    let req = req.trim();
    BINARY_PODS.iter().find(|entry| {
        entry.pod == name
            && entry.requirements.iter().any(|version| {
                req == *version
                    || req
                        .strip_prefix("~>")
                        .is_some_and(|v| Some(v.trim()) == version.strip_prefix("~>"))
            })
    })
}

/// Resolves a well-known remote SwiftPM product name used by pod dependencies.
#[must_use]
pub fn lookup_remote_spm_product(product_name: &str) -> Option<RemoteSpmProduct> {
    match product_name {
        "SwiftUIIntrospect" => Some(remote_spm(
            ".package(url: \"https://github.com/siteline/swiftui-introspect\", from: \"1.3.0\")",
            ".product(name: \"SwiftUIIntrospect\", package: \"swiftui-introspect\")",
        )),
        "Reachability" => Some(remote_spm(
            ".package(url: \"https://github.com/ashleymills/Reachability.swift\", from: \"5.2.4\")",
            ".product(name: \"Reachability\", package: \"Reachability.swift\")",
        )),
        "MMKVCore" => Some(RemoteSpmProduct {
            min_spm_version: Some("2.4.0"),
            ..remote_spm(
                ".package(url: \"https://github.com/Tencent/MMKV.git\", from: \"2.4.0\")",
                ".product(name: \"MMKVCore\", package: \"MMKV\")",
            )
        }),
        "openiap" => Some(remote_spm(
            r#".package(url: "https://github.com/hyodotdev/openiap.git", exact: "3.6.0")"#,
            r#".product(name: "OpenIAP", package: "openiap")"#,
        )),
        "SuperwallKit" => Some(remote_spm(
            r#".package(url: "https://github.com/superwall/Superwall-iOS.git", exact: "4.17.0")"#,
            r#".product(name: "SuperwallKit", package: "Superwall-iOS")"#,
        )),
        "JitsiWebRTC" => Some(remote_spm(
            ".package(url: \"https://github.com/jitsi/webrtc.git\", .upToNextMinor(from: \"155.0.0\"))",
            ".product(name: \"WebRTC\", package: \"webrtc\")",
        )),
        "lottie-ios" => Some(remote_spm(
            ".package(url: \"https://github.com/airbnb/lottie-spm.git\", from: \"4.5.0\")",
            ".product(name: \"Lottie\", package: \"lottie-spm\")",
        )),
        "Mantis" => Some(remote_spm(
            ".package(url: \"https://github.com/guoyingtao/Mantis.git\", from: \"2.20.0\")",
            ".product(name: \"Mantis\", package: \"Mantis\")",
        )),
        "MCEmojiPicker" => Some(remote_spm(
            ".package(url: \"https://github.com/bluesky-social/MCEmojiPicker.git\", branch: \"main\")",
            ".product(name: \"MCEmojiPicker\", package: \"MCEmojiPicker\")",
        )),
        "SSZipArchive" => Some(RemoteSpmProduct {
            quoted_header_shim: Some(("SSZipArchive/SSZipArchive.h", "#import <ZipArchive.h>\n")),
            ..remote_spm(
                ".package(url: \"https://github.com/ZipArchive/ZipArchive.git\", from: \"2.5.5\")",
                ".product(name: \"ZipArchive\", package: \"ZipArchive\")",
            )
        }),
        "SwiftDraw" => Some(remote_spm(
            ".package(url: \"https://github.com/swhitty/SwiftDraw.git\", from: \"0.27.0\")",
            ".product(name: \"SwiftDraw\", package: \"SwiftDraw\")",
        )),
        other => lookup_google_spm_product(other),
    }
}

fn lookup_google_spm_product(product_name: &str) -> Option<RemoteSpmProduct> {
    match product_name {
        "GoogleSignIn" => Some(remote_spm(
            r#".package(url: "https://github.com/google/GoogleSignIn-iOS.git", exact: "9.2.0")"#,
            r#".product(name: "GoogleSignIn", package: "GoogleSignIn-iOS")"#,
        )),
        "GoogleUtilities/Environment" => Some(remote_spm(
            r#".package(url: "https://github.com/google/GoogleUtilities.git", from: "8.0.0")"#,
            r#".product(name: "GULEnvironment", package: "GoogleUtilities")"#,
        )),
        "GoogleUtilities/UserDefaults" => Some(remote_spm(
            r#".package(url: "https://github.com/google/GoogleUtilities.git", from: "8.0.0")"#,
            r#".product(name: "GULUserDefaults", package: "GoogleUtilities")"#,
        )),
        "RecaptchaInterop" => Some(remote_spm(
            r#".package(url: "https://github.com/google/interop-ios-for-google-sdks.git", from: "101.0.0")"#,
            r#".product(name: "RecaptchaInterop", package: "interop-ios-for-google-sdks")"#,
        )),
        other => lookup_image_spm_product(other),
    }
}

fn lookup_image_spm_product(product_name: &str) -> Option<RemoteSpmProduct> {
    match product_name {
        "TOCropViewController" => Some(RemoteSpmProduct {
            namespaced_header_shim: Some((
                "TOCropViewController/TOCropViewController.h",
                "#import <TOCropViewController.h>\n",
            )),
            ..remote_spm(
                ".package(url: \"https://github.com/TimOliver/TOCropViewController.git\", .upToNextMinor(from: \"2.8.0\"))",
                ".product(name: \"TOCropViewController\", package: \"TOCropViewController\")",
            )
        }),
        "SDWebImage" => Some(remote_spm(
            ".package(url: \"https://github.com/SDWebImage/SDWebImage.git\", from: \"5.21.0\")",
            ".product(name: \"SDWebImage\", package: \"SDWebImage\")",
        )),
        "SDWebImageAVIFCoder" => Some(remote_spm(
            ".package(url: \"https://github.com/SDWebImage/SDWebImageAVIFCoder.git\", from: \"0.11.0\")",
            ".product(name: \"SDWebImageAVIFCoder\", package: \"SDWebImageAVIFCoder\")",
        )),
        "SDWebImageSVGCoder" => Some(remote_spm(
            ".package(url: \"https://github.com/SDWebImage/SDWebImageSVGCoder.git\", from: \"1.7.0\")",
            ".product(name: \"SDWebImageSVGCoder\", package: \"SDWebImageSVGCoder\")",
        )),
        "SDWebImageWebPCoder" => Some(remote_spm(
            ".package(url: \"https://github.com/SDWebImage/SDWebImageWebPCoder.git\", from: \"0.14.6\")",
            ".product(name: \"SDWebImageWebPCoder\", package: \"SDWebImageWebPCoder\")",
        )),
        other => lookup_service_spm_product(other),
    }
}

fn lookup_service_spm_product(product_name: &str) -> Option<RemoteSpmProduct> {
    match product_name {
        "BitdriftCapture" => Some(remote_spm(
            ".package(url: \"https://github.com/bitdriftlabs/capture-ios.git\", exact: \"0.17.26\")",
            ".product(name: \"Capture\", package: \"capture-ios\")",
        )),
        "JOSESwift" => Some(remote_spm(
            ".package(url: \"https://github.com/airsidemobile/JOSESwift.git\", from: \"2.3.0\")",
            ".product(name: \"JOSESwift\", package: \"JOSESwift\")",
        )),
        "PurchasesHybridCommon" => Some(remote_spm(
            ".package(url: \"https://github.com/RevenueCat/purchases-hybrid-common.git\", exact: \"19.17.0\")",
            ".product(name: \"PurchasesHybridCommon\", package: \"purchases-hybrid-common\")",
        )),
        "OpenSSL-Universal" | "OpenSSL-Universal/Framework" => Some(remote_spm(
            ".package(url: \"https://github.com/krzyzanowskim/OpenSSL-Package.git\", from: \"3.6.5000\")",
            ".product(name: \"OpenSSL\", package: \"OpenSSL-Package\")",
        )),
        "Sentry" => Some(remote_spm(
            ".package(url: \"https://github.com/getsentry/sentry-cocoa.git\", from: \"8.0.0\")",
            ".product(name: \"Sentry\", package: \"sentry-cocoa\")",
        )),
        "Sentry/HybridSDK" => Some(RemoteSpmProduct {
            prefix_header_shim: Some((
                "SentryHybridPrefix.h",
                "#if defined(__OBJC__) && __has_feature(modules)\n@import Sentry._Hybrid;\n#endif\n",
            )),
            ..remote_spm(
                ".package(url: \"https://github.com/getsentry/sentry-cocoa.git\", from: \"8.0.0\")",
                ".product(name: \"Sentry\", package: \"sentry-cocoa\")",
            )
        }),
        _ => None,
    }
}

fn parse_semver_version(raw: &str) -> Option<(String, usize)> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(|c| !c.is_ascii_digit() && c != '.') {
        return None;
    }
    let parts: Vec<&str> = t.split('.').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let normalized = match parts.as_slice() {
        [major] => format!("{major}.0.0"),
        [major, minor] => format!("{major}.{minor}.0"),
        [major, minor, patch] => format!("{major}.{minor}.{patch}"),
        _ => return None,
    };
    Some((normalized, parts.len()))
}

fn parse_floor_version(raw: Option<&str>) -> Option<Version> {
    let (normalized, _) = parse_semver_version(raw?)?;
    Version::parse(&normalized).ok()
}

fn translate_pessimistic_req(url: &str, rest: &str, floor: Option<&Version>) -> Option<String> {
    let (ver_str, count) = parse_semver_version(rest)?;
    let ver = Version::parse(&ver_str).ok()?;
    let upper = if count >= 3 {
        Version::new(ver.major, ver.minor.saturating_add(1), 0)
    } else {
        Version::new(ver.major.saturating_add(1), 0, 0)
    };
    let effective = match floor {
        Some(min_ver) if upper <= *min_ver => return None,
        Some(min_ver) if ver < *min_ver => min_ver,
        _ => &ver,
    };
    Some(if count >= 3 {
        format!(".package(url: {url:?}, .upToNextMinor(from: \"{effective}\"))")
    } else {
        format!(".package(url: {url:?}, from: \"{effective}\")")
    })
}

fn translate_single_cocoapods_req(url: &str, req: &str, floor: Option<&Version>) -> Option<String> {
    let t = req.trim();
    if let Some(rest) = t.strip_prefix("~>") {
        return translate_pessimistic_req(url, rest, floor);
    }
    if let Some(rest) = t.strip_prefix(">=") {
        let (ver_str, _) = parse_semver_version(rest)?;
        let ver = Version::parse(&ver_str).ok()?;
        let effective = match floor {
            Some(min_ver) if ver < *min_ver => min_ver,
            _ => &ver,
        };
        return Some(format!(".package(url: {url:?}, from: \"{effective}\")"));
    }
    let exact_raw = if let Some(rest) = t.strip_prefix('=') {
        rest.trim()
    } else if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        t
    } else {
        return None;
    };
    let (ver_str, _) = parse_semver_version(exact_raw)?;
    let ver = Version::parse(&ver_str).ok()?;
    if floor.is_some_and(|min_ver| ver < *min_ver) {
        return None;
    }
    Some(format!(".package(url: {url:?}, exact: {ver_str:?})"))
}

fn translate_pair_cocoapods_reqs(
    url: &str,
    a: &str,
    b: &str,
    floor: Option<&Version>,
) -> Option<String> {
    let parse_pair = |ge_raw: &str, lt_raw: &str| -> Option<String> {
        let lo_str = ge_raw.trim().strip_prefix(">=")?;
        let hi_trimmed = lt_raw.trim();
        if hi_trimmed.starts_with("<=") {
            return None;
        }
        let hi_str = hi_trimmed.strip_prefix('<')?;
        let (lo_norm, _) = parse_semver_version(lo_str)?;
        let (hi_norm, _) = parse_semver_version(hi_str)?;
        let lo = Version::parse(&lo_norm).ok()?;
        let hi = Version::parse(&hi_norm).ok()?;
        let effective_lo = match floor {
            Some(min_ver) if hi <= *min_ver => return None,
            Some(min_ver) if lo < *min_ver => min_ver,
            _ => &lo,
        };
        Some(format!(
            ".package(url: {url:?}, \"{effective_lo}\"..<\"{hi}\")"
        ))
    };
    parse_pair(a, b).or_else(|| parse_pair(b, a))
}

/// Translates CocoaPods dependency version constraints onto a remote `SwiftPM` `.package(...)`
/// clause when the default clause is version-based (`from:`, `exact:`, etc.), falling back to
/// `default_package_clause` for branch/revision clauses or unrecognized constraints.
#[must_use]
pub fn apply_cocoapods_version_requirement(
    default_package_clause: &str,
    requirements: &[String],
) -> String {
    apply_cocoapods_version_requirement_with_floor(default_package_clause, requirements, None)
}

fn apply_cocoapods_version_requirement_with_floor(
    default_package_clause: &str,
    requirements: &[String],
    min_spm_version: Option<&str>,
) -> String {
    let is_versioned = default_package_clause.contains(", from:")
        || default_package_clause.contains(", exact:")
        || default_package_clause.contains(", .upToNextMinor(")
        || default_package_clause.contains(", .upToNextMajor(");
    if requirements.is_empty() || !is_versioned {
        return default_package_clause.to_owned();
    }
    let Some(after_prefix) = default_package_clause.strip_prefix(".package(url: \"") else {
        return default_package_clause.to_owned();
    };
    let Some((url, _)) = after_prefix.split_once('"') else {
        return default_package_clause.to_owned();
    };
    let floor = parse_floor_version(min_spm_version);
    match requirements {
        [single] => translate_single_cocoapods_req(url, single, floor.as_ref()),
        [first, second] => translate_pair_cocoapods_reqs(url, first, second, floor.as_ref()),
        _ => None,
    }
    .unwrap_or_else(|| default_package_clause.to_owned())
}

/// Returns a quirk [`SpmProduct`] for Expo modules whose `.podspec` uses non-standard layouts.
///
/// Only activates when the installed package layout matches the expected quirk (for example
/// `expo-constants` SDK 58 `ios/EXConstantsObjC` split); otherwise returns `None` so Ruby
/// `Pod::Spec` evaluation handles older/newer layouts generically.
#[must_use]
pub fn lookup_expo_quirk(pkg_name: &str, pod_name: &str, pkg_root: &Path) -> Option<SpmProduct> {
    match pkg_name {
        "expo-constants" if pkg_root.join("ios/EXConstantsObjC").is_dir() => Some(SpmProduct {
            name: pod_name.to_owned(),
            codegen_name: None,
            autolink_when: None,
            source_only: false,
            swift_language_versions: Vec::new(),
            exclude_from_umbrella: Vec::new(),
            spm_packages: Vec::new(),
            targets: vec![
                target_objc("EXConstants_ObjC", "ios/EXConstantsObjC", Some("**/*.m")),
                SpmTarget {
                    dependencies: vec!["EXConstants_ObjC".to_owned()],
                    ..target_swift(pod_name, "ios/EXConstants", Some("**/*.swift"))
                },
            ],
        }),
        "expo-constants" if pkg_root.join("ios").is_dir() => Some(SpmProduct {
            name: pod_name.to_owned(),
            codegen_name: None,
            autolink_when: None,
            source_only: false,
            swift_language_versions: Vec::new(),
            exclude_from_umbrella: Vec::new(),
            spm_packages: Vec::new(),
            targets: vec![
                target_objc("EXConstants_ObjC", "ios", Some("**/*.m")),
                SpmTarget {
                    dependencies: vec!["EXConstants_ObjC".to_owned()],
                    ..target_swift(pod_name, "ios", Some("**/*.swift"))
                },
            ],
        }),
        "@expo/dom-webview" | "@expo/log-box" => Some(SpmProduct {
            name: pod_name.to_owned(),
            codegen_name: None,
            autolink_when: None,
            source_only: false,
            swift_language_versions: Vec::new(),
            exclude_from_umbrella: Vec::new(),
            spm_packages: Vec::new(),
            targets: vec![target_swift(pod_name, "ios", Some("**/*.swift"))],
        }),
        "expo-image" if pkg_root.join("ios").is_dir() => Some(expo_image_quirk(pod_name)),
        "expo-router" => Some(expo_router_quirk(pod_name, pkg_root)),
        "expo-updates" if pkg_root.join("vendor/bspatch/bspatch.c").is_file() => {
            Some(expo_updates_quirk(pod_name, pkg_root))
        }
        _ => None,
    }
}

/// Returns a quirk [`SpmProduct`] for React Native libraries that lack `spm.config.json`.
///
/// Notice `react-native-mmkv` only matches v3 (`MMKV/Core` assembly layout); v4 uses Nitro
/// Modules (`nitrogen/`) and intentionally falls through to the Nitro/podspec path.
#[must_use]
pub fn lookup_rn_quirk(pkg_name: &str, pkg_root: &Path) -> Option<SpmProduct> {
    lookup_rn_quirk_with_packages(pkg_name, pkg_root, &BTreeSet::new())
}

/// Package-set-aware variant of [`lookup_rn_quirk`] enabling optional cross-pod dependencies
/// such as `react-native-worklets` for `react-native-gesture-handler` only when installed.
#[must_use]
pub fn lookup_rn_quirk_with_packages(
    pkg_name: &str,
    pkg_root: &Path,
    installed_packages: &BTreeSet<String>,
) -> Option<SpmProduct> {
    match pkg_name {
        "react-native-mmkv" if pkg_root.join("MMKV/Core").is_dir() => Some(rn_mmkv_v3_quirk()),
        "@react-native-masked-view/masked-view" => {
            Some(simple_objc_product("RNCMaskedView", "ios"))
        }
        "react-native-date-picker" => Some(simple_objc_product("RNDatePicker", "ios")),
        "react-native-webview" => Some(SpmProduct {
            name: "RNCWebView".to_owned(),
            codegen_name: None,
            autolink_when: None,
            source_only: false,
            swift_language_versions: Vec::new(),
            exclude_from_umbrella: Vec::new(),
            spm_packages: Vec::new(),
            targets: vec![SpmTarget {
                linked_frameworks: vec![
                    "Foundation".to_owned(),
                    "UIKit".to_owned(),
                    "WebKit".to_owned(),
                ],
                ..target_objc("RNCWebView", "apple", None)
            }],
        }),
        "react-native-gesture-handler" => Some(rn_gesture_handler_quirk(
            installed_packages.contains("react-native-worklets"),
        )),
        // The Objective-C++ distribution has no Swift target. Its podspec also
        // lets the normal staging path discard the package's stale ReactCodegen.
        "react-native-uitextview"
            if pkg_root
                .join("ios/RNUITextView-Bridging-Header.h")
                .is_file() =>
        {
            Some(rn_uitextview_quirk())
        }
        "react-native-keyboard-controller" => Some(rn_keyboard_controller_quirk()),
        "react-native-pager-view" => Some(rn_pager_view_quirk()),
        _ => None,
    }
}

fn expo_updates_quirk(pod_name: &str, pkg_root: &Path) -> SpmProduct {
    let objc_path = if pkg_root.join("ios/EXUpdatesObjC").is_dir() {
        "ios/EXUpdatesObjC"
    } else {
        "ios/EXUpdates"
    };
    SpmProduct {
        name: pod_name.to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![
            SpmTarget {
                exclude: vec!["EXUpdates.h".to_owned()],
                extra_sources: vec!["vendor/bspatch/bspatch.c".to_owned()],
                linked_libraries: vec!["bz2".to_owned()],
                ..target_objc("EXUpdates_ObjC", objc_path, Some("**/*.m"))
            },
            SpmTarget {
                dependencies: vec![
                    "EXUpdates_ObjC".to_owned(),
                    "EXManifests".to_owned(),
                    "EXStructuredHeaders".to_owned(),
                    "EXUpdatesInterface".to_owned(),
                    "EASClient".to_owned(),
                ],
                products: vec!["Reachability".to_owned()],
                ..target_swift(pod_name, "ios/EXUpdates", Some("**/*.swift"))
            },
        ],
    }
}

fn rn_mmkv_v3_quirk() -> SpmProduct {
    SpmProduct {
        name: "RNMMKV".to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![
            SpmTarget {
                name: "RNMMKV_Assembly".to_owned(),
                kind: "asm".to_owned(),
                path: Some("MMKV/Core".to_owned()),
                pattern: Some("**/*.S".to_owned()),
                ..empty_target()
            },
            SpmTarget {
                name: "RNMMKV".to_owned(),
                kind: "objc".to_owned(),
                paths: Some(vec![
                    "ios".to_owned(),
                    "cpp".to_owned(),
                    "MMKV/Core".to_owned(),
                ]),
                dependencies: vec!["RNMMKV_Assembly".to_owned()],
                compiler_flags: Some(SpmCompilerFlags::List(vec![
                    "-x".to_owned(),
                    "objective-c++".to_owned(),
                    "-DFORCE_POSIX".to_owned(),
                    "-std=c++20".to_owned(),
                    "-fobjc-arc".to_owned(),
                ])),
                linked_libraries: vec!["z".to_owned()],
                ..empty_target()
            },
        ],
    }
}

fn rn_gesture_handler_quirk(has_worklets: bool) -> SpmProduct {
    let (dependencies, compiler_flags) = if has_worklets {
        (
            vec!["RNWorklets".to_owned()],
            Some(SpmCompilerFlags::List(vec![
                "-DRNGH_USE_WORKLETS=1".to_owned(),
            ])),
        )
    } else {
        (Vec::new(), None)
    };
    SpmProduct {
        name: "RNGestureHandler".to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![SpmTarget {
            name: "RNGestureHandler".to_owned(),
            kind: "objc".to_owned(),
            paths: Some(vec!["apple".to_owned(), "shared".to_owned()]),
            dependencies,
            compiler_flags,
            ..empty_target()
        }],
    }
}

fn rn_uitextview_quirk() -> SpmProduct {
    SpmProduct {
        name: "RNUITextView".to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![
            SpmTarget {
                bridging_header: Some("ios/RNUITextView-Bridging-Header.h".to_owned()),
                ..target_swift("RNUITextViewSwift", "ios", None)
            },
            SpmTarget {
                dependencies: vec!["RNUITextViewSwift".to_owned()],
                ..target_objc("RNUITextView", "ios", None)
            },
        ],
    }
}

fn rn_keyboard_controller_quirk() -> SpmProduct {
    SpmProduct {
        name: "RNKeyboardController".to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![
            SpmTarget {
                name: "RNKeyboardController_common".to_owned(),
                kind: "cpp".to_owned(),
                path: Some("common/cpp".to_owned()),
                file_mapping: vec![SpmFileMapping {
                    kind: None,
                    from: "**/*.h".to_owned(),
                    to: "react/renderer/components/RNKC/{filename}".to_owned(),
                }],
                ..empty_target()
            },
            SpmTarget {
                exclude: vec![
                    "KeyboardControllerNative/**".to_owned(),
                    "KeyboardControllerSwift.h".to_owned(),
                    "KeyboardControllerSwiftInterop.h".to_owned(),
                ],
                bridging_header: Some("ios/KeyboardController-Bridging-Header.h".to_owned()),
                bridge_module_name: Some("KeyboardControllerObjC".to_owned()),
                swift_flags: vec!["-DKEYBOARD_CONTROLLER_NEW_ARCH_ENABLED".to_owned()],
                ..target_swift("react_native_keyboard_controller", "ios", None)
            },
            SpmTarget {
                exclude: vec!["KeyboardControllerNative/**".to_owned()],
                dependencies: vec![
                    "react_native_keyboard_controller".to_owned(),
                    "RNKeyboardController_common".to_owned(),
                ],
                swift_header: Some(SpmSwiftHeader {
                    target: "react_native_keyboard_controller".to_owned(),
                    names: vec![
                        "react_native_keyboard_controller-Swift.h".to_owned(),
                        "react_native_keyboard_controller/react_native_keyboard_controller-Swift.h"
                            .to_owned(),
                    ],
                }),
                ..target_objc("RNKeyboardController", "ios", None)
            },
        ],
    }
}

fn rn_pager_view_quirk() -> SpmProduct {
    SpmProduct {
        name: "RNCPagerView".to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![
            SpmTarget {
                products: vec!["SwiftUIIntrospect".to_owned()],
                bridge_module_name: Some("react_native_pager_view".to_owned()),
                ..target_swift("RNCPagerViewSwift", "ios", None)
            },
            SpmTarget {
                dependencies: vec!["RNCPagerViewSwift".to_owned()],
                swift_header: Some(SpmSwiftHeader {
                    target: "RNCPagerViewSwift".to_owned(),
                    names: vec![
                        "react_native_pager_view-Swift.h".to_owned(),
                        "react_native_pager_view/react_native_pager_view-Swift.h".to_owned(),
                    ],
                }),
                ..target_objc("RNCPagerView", "ios", None)
            },
        ],
    }
}

fn simple_objc_product(name: &str, path: &str) -> SpmProduct {
    SpmProduct {
        name: name.to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets: vec![target_objc(name, path, None)],
    }
}

fn dir_has_c_family_sources(dir: &Path) -> bool {
    const MAX_SCAN_DEPTH: usize = 8;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && depth < MAX_SCAN_DEPTH {
                stack.push((path, depth + 1));
            } else if path.is_file()
                && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e.to_ascii_lowercase().as_str(), "m" | "mm" | "c" | "cpp")
                })
            {
                return true;
            }
        }
    }
    false
}

fn spm_exact_pkg(url: &str, product_name: &str, exact: &str) -> SpmPackageDep {
    SpmPackageDep {
        url: url.to_owned(),
        product_name: product_name.to_owned(),
        package_name: None,
        version: Some(SpmPackageVersion {
            exact: Some(exact.to_owned()),
            from: None,
            branch: None,
            revision: None,
        }),
        exact: None,
        from: None,
        branch: None,
        revision: None,
        autolink_when: None,
        manifest_patches: Vec::new(),
        variants: Vec::new(),
    }
}

fn spm_patch(find: &str, replace: &str) -> SpmManifestPatch {
    SpmManifestPatch {
        find: find.to_owned(),
        replace: replace.to_owned(),
    }
}

fn expo_image_libavif_dep() -> SpmPackageDep {
    let mut dep = spm_exact_pkg(
        "https://github.com/SDWebImage/libavif-Xcode.git",
        "libavif",
        "1.0.0",
    );
    dep.manifest_patches = vec![
        spm_patch(
            ".package(url: \"https://github.com/SDWebImage/libaom-Xcode.git\", from: \"3.0.0\")",
            ".package(url: \"https://github.com/SDWebImage/libdav1d-Xcode.git\", from: \"1.2.0\")",
        ),
        spm_patch("dependencies: [\"libaom\"]", "dependencies: [\"libdav1d\"]"),
        spm_patch("\"src/codec_dav1d.c\"", "\"src/codec_aom.c\""),
        spm_patch(
            "cSettings: [.define(\"AVIF_CODEC_AOM\", to: \"1\"), .define(\"AVIF_CODEC_AOM_DECODE\", to: \"1\"), .define(\"AVIF_CODEC_AOM_ENCODE\", to: \"1\")]",
            "cSettings: [.define(\"AVIF_CODEC_DAV1D\", to: \"1\")]",
        ),
    ];
    dep.variants = vec![SpmPackageVariant {
        name: "core".to_owned(),
        when: AutolinkWhen {
            podfile_property: Some("expo-image.disable-libdav1d".to_owned()),
            disabled_value: None,
            equals: Some("true".to_owned()),
            pod_name: None,
            npm_package: None,
        },
        manifest_patches: vec![
            spm_patch(
                ".package(url: \"https://github.com/SDWebImage/libaom-Xcode.git\", from: \"3.0.0\")",
                "",
            ),
            spm_patch("dependencies: [\"libaom\"]", "dependencies: []"),
            spm_patch(
                "\"src/codec_dav1d.c\"",
                "\"src/codec_aom.c\", \"src/codec_dav1d.c\"",
            ),
            spm_patch(
                "cSettings: [.define(\"AVIF_CODEC_AOM\", to: \"1\"), .define(\"AVIF_CODEC_AOM_DECODE\", to: \"1\"), .define(\"AVIF_CODEC_AOM_ENCODE\", to: \"1\")]",
                "cSettings: []",
            ),
        ],
    }];
    dep
}

fn expo_image_libdav1d_dep() -> SpmPackageDep {
    let mut dep = spm_exact_pkg(
        "https://github.com/SDWebImage/libdav1d-Xcode.git",
        "libdav1d",
        "1.2.0",
    );
    dep.autolink_when = Some(AutolinkWhen {
        podfile_property: Some("expo-image.disable-libdav1d".to_owned()),
        disabled_value: Some("true".to_owned()),
        equals: None,
        pod_name: None,
        npm_package: None,
    });
    dep.manifest_patches = vec![spm_patch(
        "\"dav1d/src/arm\", ",
        "\"dav1d/src/arm/32\", \"dav1d/src/arm/64\", \"dav1d/src/arm/asm.S\", ",
    )];
    dep
}

fn expo_image_spm_packages() -> Vec<SpmPackageDep> {
    vec![
        spm_exact_pkg(
            "https://github.com/SDWebImage/SDWebImage.git",
            "SDWebImage",
            "5.21.6",
        ),
        spm_exact_pkg(
            "https://github.com/SDWebImage/SDWebImageAVIFCoder.git",
            "SDWebImageAVIFCoder",
            "0.12.0",
        ),
        spm_exact_pkg(
            "https://github.com/SDWebImage/SDWebImageSVGCoder.git",
            "SDWebImageSVGCoder",
            "1.8.0",
        ),
        spm_exact_pkg(
            "https://github.com/SDWebImage/SDWebImageWebPCoder.git",
            "SDWebImageWebPCoder",
            "0.15.0",
        ),
        expo_image_libavif_dep(),
        expo_image_libdav1d_dep(),
        spm_exact_pkg(
            "https://github.com/SDWebImage/libwebp-Xcode.git",
            "libwebp",
            "1.6.0",
        ),
    ]
}

fn expo_image_quirk(pod_name: &str) -> SpmProduct {
    SpmProduct {
        name: pod_name.to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: expo_image_spm_packages(),
        targets: vec![SpmTarget {
            exclude: vec!["Tests".to_owned()],
            dependencies: vec![
                "SDWebImage".to_owned(),
                "SDWebImageAVIFCoder".to_owned(),
                "SDWebImageSVGCoder".to_owned(),
                "SDWebImageWebPCoder".to_owned(),
                "libavif".to_owned(),
                "libwebp".to_owned(),
            ],
            linked_frameworks: vec!["Foundation".to_owned(), "UIKit".to_owned()],
            ..target_swift(pod_name, "ios", Some("**/*.swift"))
        }],
    }
}

fn expo_router_quirk(pod_name: &str, pkg_root: &Path) -> SpmProduct {
    let targets = if dir_has_c_family_sources(&pkg_root.join("ios")) {
        let objc_name = format!("{pod_name}_ObjC");
        vec![
            SpmTarget {
                dependencies: vec!["RNScreens".to_owned()],
                ..target_objc(&objc_name, "ios", Some("**/*.{m,mm,c,cpp}"))
            },
            SpmTarget {
                dependencies: vec![objc_name, "RNScreens".to_owned()],
                swift_flags: vec!["-DRCT_NEW_ARCH_ENABLED".to_owned()],
                ..target_swift(pod_name, "ios", Some("**/*.swift"))
            },
        ]
    } else {
        vec![SpmTarget {
            dependencies: vec!["RNScreens".to_owned()],
            swift_flags: vec!["-DRCT_NEW_ARCH_ENABLED".to_owned()],
            ..target_swift(pod_name, "ios", Some("**/*.swift"))
        }]
    };
    SpmProduct {
        name: pod_name.to_owned(),
        codegen_name: None,
        autolink_when: None,
        source_only: false,
        swift_language_versions: Vec::new(),
        exclude_from_umbrella: Vec::new(),
        spm_packages: Vec::new(),
        targets,
    }
}

fn target_objc(name: &str, path: &str, pattern: Option<&str>) -> SpmTarget {
    SpmTarget {
        name: name.to_owned(),
        kind: "objc".to_owned(),
        path: Some(path.to_owned()),
        pattern: pattern.map(str::to_owned),
        ..empty_target()
    }
}

fn target_swift(name: &str, path: &str, pattern: Option<&str>) -> SpmTarget {
    SpmTarget {
        name: name.to_owned(),
        kind: "swift".to_owned(),
        path: Some(path.to_owned()),
        pattern: pattern.map(str::to_owned),
        ..empty_target()
    }
}

fn empty_target() -> SpmTarget {
    SpmTarget {
        name: String::new(),
        kind: String::new(),
        package: None,
        path: None,
        paths: None,
        pattern: None,
        exclude: Vec::new(),
        dependencies: Vec::new(),
        file_mapping: Vec::new(),
        include_directories: Vec::new(),
        compiler_flags: None,
        swift_flags: Vec::new(),
        linked_frameworks: Vec::new(),
        linked_libraries: Vec::new(),
        bridging_header: None,
        bridge_module_name: None,
        swift_header: None,
        products: Vec::new(),
        extra_sources: Vec::new(),
        resources: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn resolves_crop_oauth_and_purchase_products_with_podspec_versions() {
        for (name, requirement, expected) in [
            (
                "TOCropViewController",
                "~> 2.8.1",
                ".upToNextMinor(from: \"2.8.1\")",
            ),
            ("JOSESwift", "~> 2.4", "from: \"2.4.0\""),
            ("PurchasesHybridCommon", "19.16.0", "exact: \"19.16.0\""),
        ] {
            let remote = lookup_remote_spm_product(name).unwrap();
            assert_eq!(remote.product_name(), Some(name));
            assert!(
                remote
                    .resolve_package_clause(&[requirement.to_owned()])
                    .contains(expected)
            );
        }
    }

    #[test]
    fn uitextview_uses_podspec_unless_the_swift_bridge_exists() {
        let root = TempDir::new().unwrap();
        let ios = root.path().join("ios");
        std::fs::create_dir(&ios).unwrap();
        std::fs::write(ios.join("RNUITextView.mm"), "").unwrap();
        let lookup = || lookup_rn_quirk("react-native-uitextview", root.path());
        assert!(lookup().is_none());
        std::fs::write(ios.join("RNUITextView-Bridging-Header.h"), "").unwrap();
        std::fs::write(ios.join("Text.swift"), "").unwrap();
        let product = lookup().unwrap();
        assert_eq!(product.targets[0].name, "RNUITextViewSwift");
        assert_eq!(product.targets[1].dependencies, ["RNUITextViewSwift"]);
    }

    #[test]
    fn matches_mmkv_v3_only_when_core_asm_exists_and_resolves_remote_products() {
        let dir = TempDir::new().unwrap();
        assert!(lookup_rn_quirk("react-native-mmkv", dir.path()).is_none());

        std::fs::create_dir_all(dir.path().join("MMKV/Core")).unwrap();
        let mmkv = lookup_rn_quirk("react-native-mmkv", dir.path()).unwrap();
        assert_eq!(mmkv.targets.len(), 2);
        assert_eq!(mmkv.targets.first().map(|t| t.kind.as_str()), Some("asm"));

        let introspect = lookup_remote_spm_product("SwiftUIIntrospect").unwrap();
        assert!(introspect.package_clause.contains("swiftui-introspect"));
        let reach = lookup_remote_spm_product("Reachability").unwrap();
        assert!(reach.product_clause.contains("Reachability.swift"));
        let lottie = lookup_remote_spm_product("lottie-ios").unwrap();
        assert!(lottie.package_clause.contains("airbnb/lottie-spm.git"));
        assert!(
            lottie
                .product_clause
                .contains("\"Lottie\", package: \"lottie-spm\"")
        );
        let mantis = lookup_remote_spm_product("Mantis").unwrap();
        assert!(mantis.package_clause.contains("guoyingtao/Mantis.git"));
        assert!(
            mantis
                .product_clause
                .contains("\"Mantis\", package: \"Mantis\"")
        );
        let bitdrift = lookup_remote_spm_product("BitdriftCapture").unwrap();
        assert!(
            bitdrift
                .package_clause
                .contains("bitdriftlabs/capture-ios.git")
        );
        assert!(bitdrift.package_clause.contains("exact: \"0.17.26\""));
        assert!(
            bitdrift
                .product_clause
                .contains("\"Capture\", package: \"capture-ios\"")
        );
        let emoji = lookup_remote_spm_product("MCEmojiPicker").unwrap();
        assert!(
            emoji
                .package_clause
                .contains("bluesky-social/MCEmojiPicker.git")
        );
        assert!(
            emoji
                .product_clause
                .contains("\"MCEmojiPicker\", package: \"MCEmojiPicker\"")
        );
        assert!(lookup_remote_spm_product("Unknown").is_none());

        let rngh_no_wl = lookup_rn_quirk("react-native-gesture-handler", dir.path()).unwrap();
        assert_eq!(rngh_no_wl.targets[0].dependencies, Vec::<String>::new());
        assert!(rngh_no_wl.targets[0].compiler_flags.is_none());

        let with_wl = BTreeSet::from(["react-native-worklets".to_owned()]);
        let rngh_wl =
            lookup_rn_quirk_with_packages("react-native-gesture-handler", dir.path(), &with_wl)
                .unwrap();
        assert_eq!(rngh_wl.targets[0].dependencies, vec!["RNWorklets"]);
        assert!(rngh_wl.targets[0].compiler_flags.is_some());
    }

    #[test]
    fn rn_keyboard_controller_and_pager_view_quirks_bridge_modules() {
        let dir = TempDir::new().unwrap();
        let rnk = lookup_rn_quirk("react-native-keyboard-controller", dir.path()).unwrap();
        assert_eq!(rnk.targets[1].name, "react_native_keyboard_controller");
        assert_eq!(
            rnk.targets[1].bridge_module_name.as_deref(),
            Some("KeyboardControllerObjC")
        );
        assert!(
            rnk.targets[2]
                .dependencies
                .contains(&"react_native_keyboard_controller".to_owned())
        );

        let rnp = lookup_rn_quirk("react-native-pager-view", dir.path()).unwrap();
        assert_eq!(
            rnp.targets[0].bridge_module_name.as_deref(),
            Some("react_native_pager_view")
        );
    }

    #[test]
    fn matches_expo_constants_v57_and_v58_layouts() {
        let dir = TempDir::new().unwrap();
        assert!(lookup_expo_quirk("expo-constants", "EXConstants", dir.path()).is_none());

        std::fs::create_dir_all(dir.path().join("ios")).unwrap();
        let v57 = lookup_expo_quirk("expo-constants", "EXConstants", dir.path()).unwrap();
        assert_eq!(v57.targets[0].path.as_deref(), Some("ios"));
        assert_eq!(v57.targets[1].path.as_deref(), Some("ios"));

        std::fs::create_dir_all(dir.path().join("ios/EXConstantsObjC")).unwrap();
        let v58 = lookup_expo_quirk("expo-constants", "EXConstants", dir.path()).unwrap();
        assert_eq!(v58.targets[0].path.as_deref(), Some("ios/EXConstantsObjC"));
        assert_eq!(v58.targets[1].path.as_deref(), Some("ios/EXConstants"));
    }

    #[test]
    fn matches_expo_updates_legacy_and_split_objc_layouts() {
        let dir = TempDir::new().unwrap();
        assert!(lookup_expo_quirk("expo-updates", "EXUpdates", dir.path()).is_none());

        std::fs::create_dir_all(dir.path().join("vendor/bspatch")).unwrap();
        std::fs::write(
            dir.path().join("vendor/bspatch/bspatch.c"),
            b"int bspatch_main(void) { return 0; }\n",
        )
        .unwrap();
        let legacy = lookup_expo_quirk("expo-updates", "EXUpdates", dir.path()).unwrap();
        assert_eq!(legacy.targets[0].name, "EXUpdates_ObjC");
        assert_eq!(legacy.targets[0].path.as_deref(), Some("ios/EXUpdates"));
        assert_eq!(
            legacy.targets[0].extra_sources,
            vec!["vendor/bspatch/bspatch.c"]
        );
        assert_eq!(legacy.targets[1].path.as_deref(), Some("ios/EXUpdates"));

        std::fs::create_dir_all(dir.path().join("ios/EXUpdatesObjC")).unwrap();
        let split = lookup_expo_quirk("expo-updates", "EXUpdates", dir.path()).unwrap();
        assert_eq!(split.targets[0].name, "EXUpdates_ObjC");
        assert_eq!(split.targets[0].path.as_deref(), Some("ios/EXUpdatesObjC"));
        assert_eq!(
            split.targets[0].extra_sources,
            vec!["vendor/bspatch/bspatch.c"]
        );
        assert_eq!(split.targets[1].path.as_deref(), Some("ios/EXUpdates"));
    }

    #[test]
    fn applies_cocoapods_version_requirements_to_remote_spm_clauses() {
        let base =
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", exact: "0.17.26")"#;
        assert_eq!(
            apply_cocoapods_version_requirement(base, &["0.17.26".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", exact: "0.17.26")"#
        );
        assert_eq!(
            apply_cocoapods_version_requirement(base, &["= 0.53.0".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", exact: "0.53.0")"#
        );
        assert_eq!(
            apply_cocoapods_version_requirement(base, &["~> 1.2.3".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", .upToNextMinor(from: "1.2.3"))"#
        );
        assert_eq!(
            apply_cocoapods_version_requirement(base, &["~> 2.20".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", from: "2.20.0")"#
        );
        assert_eq!(
            apply_cocoapods_version_requirement(base, &[">= 1.4.0".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", from: "1.4.0")"#
        );
        assert_eq!(
            apply_cocoapods_version_requirement(base, &[">= 1.2".to_owned(), "< 2.0".to_owned()]),
            r#".package(url: "https://github.com/bitdriftlabs/capture-ios.git", "1.2.0"..<"2.0.0")"#
        );
        let branch_clause = r#".package(url: "https://github.com/bluesky-social/MCEmojiPicker.git", branch: "main")"#;
        assert_eq!(
            apply_cocoapods_version_requirement(branch_clause, &["1.0.0".to_owned()]),
            branch_clause
        );
        assert_eq!(apply_cocoapods_version_requirement(base, &[]), base);
        assert_eq!(
            apply_cocoapods_version_requirement(base, &["<= 2.0.0".to_owned()]),
            base
        );
    }

    #[test]
    fn clamps_cocoapods_requirements_to_min_spm_version_floor() {
        let mmkv = lookup_remote_spm_product("MMKVCore").unwrap();
        assert_eq!(mmkv.min_spm_version, Some("2.4.0"));
        let default = r#".package(url: "https://github.com/Tencent/MMKV.git", from: "2.4.0")"#;
        for (reqs, expected) in [
            (vec!["2.2.4"], default.to_owned()),
            (vec!["= 2.2.4"], default.to_owned()),
            (
                vec!["2.4.2"],
                r#".package(url: "https://github.com/Tencent/MMKV.git", exact: "2.4.2")"#
                    .to_owned(),
            ),
            (vec!["~> 2.2.4"], default.to_owned()),
            (vec!["~> 2.2"], default.to_owned()),
            (vec![">= 2.2.0"], default.to_owned()),
            (vec![">= 2.0.0", "< 2.4.0"], default.to_owned()),
            (
                vec![">= 2.2.0", "< 3.0.0"],
                r#".package(url: "https://github.com/Tencent/MMKV.git", "2.4.0"..<"3.0.0")"#
                    .to_owned(),
            ),
            (
                vec![">= 2.4.1", "< 3.0.0"],
                r#".package(url: "https://github.com/Tencent/MMKV.git", "2.4.1"..<"3.0.0")"#
                    .to_owned(),
            ),
        ] {
            let owned: Vec<String> = reqs.into_iter().map(str::to_owned).collect();
            assert_eq!(mmkv.resolve_package_clause(&owned), expected, "{owned:?}");
        }
    }

    #[test]
    fn expo_router_quirk_splits_objc_helper_when_native_sources_present() {
        let dir = TempDir::new().unwrap();
        let ios_dir = dir.path().join("ios");
        std::fs::create_dir_all(&ios_dir).unwrap();
        std::fs::write(ios_dir.join("ExpoHeadModule.swift"), "import Foundation\n").unwrap();

        let pure = lookup_expo_quirk("expo-router", "ExpoHead", dir.path()).unwrap();
        assert_eq!(pure.targets.len(), 1);
        assert_eq!(pure.targets[0].name, "ExpoHead");
        assert_eq!(pure.targets[0].dependencies, vec!["RNScreens"]);

        let preview = ios_dir.join("LinkPreview");
        std::fs::create_dir_all(&preview).unwrap();
        std::fs::write(
            preview.join("LinkPreviewNativeNavigation.h"),
            "#pragma once\n",
        )
        .unwrap();
        std::fs::write(
            preview.join("LinkPreviewNativeNavigation.mm"),
            "int ok = 1;\n",
        )
        .unwrap();

        let mixed = lookup_expo_quirk("expo-router", "ExpoHead", dir.path()).unwrap();
        assert_eq!(mixed.targets.len(), 2);
        assert_eq!(mixed.targets[0].name, "ExpoHead_ObjC");
        assert_eq!(
            mixed.targets[0].pattern.as_deref(),
            Some("**/*.{m,mm,c,cpp}")
        );
        assert_eq!(mixed.targets[0].dependencies, vec!["RNScreens"]);
        assert_eq!(mixed.targets[1].name, "ExpoHead");
        assert_eq!(
            mixed.targets[1].dependencies,
            vec!["ExpoHead_ObjC", "RNScreens"]
        );
    }

    #[test]
    fn expo_image_quirk_declares_sdwebimage_and_patched_codec_packages() {
        let dir = TempDir::new().unwrap();
        assert!(lookup_expo_quirk("expo-image", "ExpoImage", dir.path()).is_none());
        std::fs::create_dir_all(dir.path().join("ios")).unwrap();

        let prod = lookup_expo_quirk("expo-image", "ExpoImage", dir.path()).unwrap();
        assert_eq!(prod.name, "ExpoImage");
        assert_eq!(prod.spm_packages.len(), 7);
        let libavif = prod
            .spm_packages
            .iter()
            .find(|p| p.product_name == "libavif")
            .unwrap();
        assert_eq!(libavif.manifest_patches.len(), 4);
        assert_eq!(libavif.variants.len(), 1);
        assert_eq!(libavif.variants[0].name, "core");
        let libdav1d = prod
            .spm_packages
            .iter()
            .find(|p| p.product_name == "libdav1d")
            .unwrap();
        assert!(libdav1d.autolink_when.is_some());
        assert_eq!(libdav1d.manifest_patches.len(), 1);
        assert_eq!(prod.targets[0].exclude, vec!["Tests"]);
        assert_eq!(
            prod.targets[0].dependencies,
            vec![
                "SDWebImage",
                "SDWebImageAVIFCoder",
                "SDWebImageSVGCoder",
                "SDWebImageWebPCoder",
                "libavif",
                "libwebp",
            ]
        );
        for name in [
            "SDWebImage",
            "SDWebImageAVIFCoder",
            "SDWebImageSVGCoder",
            "SDWebImageWebPCoder",
        ] {
            let remote = lookup_remote_spm_product(name).unwrap();
            assert!(remote.product_clause.contains(name), "{name}");
            assert!(remote.min_spm_version.is_none(), "{name}");
        }
    }

    #[test]
    fn maps_ssziparchive_with_quoted_shim_and_swiftdraw() {
        let zip = lookup_remote_spm_product("SSZipArchive").unwrap();
        assert_eq!(
            zip.product_clause,
            ".product(name: \"ZipArchive\", package: \"ZipArchive\")"
        );
        assert_eq!(
            zip.quoted_header_shim,
            Some(("SSZipArchive/SSZipArchive.h", "#import <ZipArchive.h>\n"))
        );
        assert_eq!(
            zip.resolve_package_clause(&["~>2.5.5".to_owned()]),
            ".package(url: \"https://github.com/ZipArchive/ZipArchive.git\", .upToNextMinor(from: \"2.5.5\"))"
        );

        let draw = lookup_remote_spm_product("SwiftDraw").unwrap();
        assert_eq!(
            draw.product_clause,
            ".product(name: \"SwiftDraw\", package: \"SwiftDraw\")"
        );
        assert_eq!(draw.quoted_header_shim, None);
        assert_eq!(
            draw.resolve_package_clause(&["~> 0.27".to_owned()]),
            ".package(url: \"https://github.com/swhitty/SwiftDraw.git\", from: \"0.27.0\")"
        );
    }

    #[test]
    fn maps_openssl_universal_and_sentry_hybridsdk() {
        for name in ["OpenSSL-Universal", "OpenSSL-Universal/Framework"] {
            let openssl = lookup_remote_spm_product(name).unwrap();
            assert_eq!(
                openssl.package_clause,
                ".package(url: \"https://github.com/krzyzanowskim/OpenSSL-Package.git\", from: \"3.6.5000\")"
            );
            assert_eq!(
                openssl.product_clause,
                ".product(name: \"OpenSSL\", package: \"OpenSSL-Package\")"
            );
            assert_eq!(openssl.product_name(), Some("OpenSSL"));
        }

        let sentry = lookup_remote_spm_product("Sentry").unwrap();
        assert_eq!(sentry.product_name(), Some("Sentry"));
        assert_eq!(sentry.prefix_header_shim, None);
        assert_eq!(
            sentry.product_clause,
            ".product(name: \"Sentry\", package: \"sentry-cocoa\")"
        );
        assert_eq!(
            sentry.resolve_package_clause(&["8.58.0".to_owned()]),
            ".package(url: \"https://github.com/getsentry/sentry-cocoa.git\", exact: \"8.58.0\")"
        );

        let hybrid = lookup_remote_spm_product("Sentry/HybridSDK").unwrap();
        assert_eq!(hybrid.product_name(), Some("Sentry"));
        assert_eq!(
            hybrid.prefix_header_shim,
            Some((
                "SentryHybridPrefix.h",
                "#if defined(__OBJC__) && __has_feature(modules)\n@import Sentry._Hybrid;\n#endif\n",
            ))
        );
        assert_eq!(
            hybrid.resolve_package_clause(&["8.58.0".to_owned()]),
            ".package(url: \"https://github.com/getsentry/sentry-cocoa.git\", exact: \"8.58.0\")"
        );
    }
}
