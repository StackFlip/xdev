//! Stage 3 bare React Native and `react-native-nitro-modules` (`nitrogen`) SwiftPM target helpers.
//!
//! Encapsulates the Swift 6.4 Nitro/MMKV v4 interop pattern proven on `music-app`:
//! splitting `<Module>_Cxx` -> `<Module>` (Swift with `-cxx-interoperability-mode=default`) ->
//! `<Module>Registration` (C++/ObjC++ reading `SwiftInterop/<Module>-Swift.h` with `__OBJC__`
//! hidden so Clang does not hit Swift 6.4's recursive `Optional` template crash).

use std::path::Path;

use xdev_core::error::XdevError;
use xdev_core::overlay::{SafeOutputRoot, write_swift_interop_headers};

/// Planned three-stage SwiftPM target triple for a Nitrogen-backed React Native module.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NitroModuleTargetPlan {
    /// Logical module name (for example `NitroMmkv`).
    pub module_name: String,
    /// C++ core target name (`<Module>_Cxx`).
    pub cxx_target: String,
    /// Swift target name (`<Module>`).
    pub swift_target: String,
    /// Post-Swift registration target name (`<Module>Registration`).
    pub registration_target: String,
    /// Path to generated Swift 6.4 `__OBJC__`-guarded interop header.
    pub interop_header_alias: String,
}

/// Plans and writes the Swift 6.4 `__OBJC__`-guarded interop bridge for a Nitrogen React Native
/// module strictly inside `app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] if writing the interop header inside `app_root` fails.
pub fn prepare_nitro_module_interop(
    app_root: &SafeOutputRoot,
    module_name: &str,
) -> Result<NitroModuleTargetPlan, XdevError> {
    let derived_header = app_root
        .path()
        .join(".build/out/Intermediates.noindex/GeneratedModuleMaps-iphoneos")
        .join(format!("{module_name}-Swift.h"));
    let swift_interop_dir = app_root.path().join("Headers/SwiftInterop");
    let alias = format!("{module_name}-Swift.h");

    write_swift_interop_headers(
        app_root,
        &swift_interop_dir,
        &derived_header,
        std::slice::from_ref(&alias),
        true,
    )?;

    Ok(NitroModuleTargetPlan {
        module_name: module_name.to_owned(),
        cxx_target: format!("{module_name}_Cxx"),
        swift_target: module_name.to_owned(),
        registration_target: format!("{module_name}Registration"),
        interop_header_alias: alias,
    })
}

/// Returns `true` when `pkg_root` contains generated Nitrogen iOS/shared C++ bridge files.
#[must_use]
pub fn has_nitrogen_generated_ios(pkg_root: &Path) -> bool {
    pkg_root.join("nitrogen/generated/ios").is_dir()
        || pkg_root.join("nitrogen/generated/apple").is_dir()
}

/// Returns `true` when `rel_path` belongs to the post-Swift Nitrogen registration phase
/// (which imports `<Module>-Swift.h` and must compile in `<Module>Registration`).
#[must_use]
pub fn is_nitrogen_registration_source(rel_path: &str) -> bool {
    rel_path.ends_with("-Swift-Cxx-Bridge.cpp")
        || rel_path.contains("SpecSwift.cpp")
        || rel_path.ends_with("Autolinking.mm")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn generates_objc_guarded_nitro_swift_interop_header_and_classifies_registration_files() {
        let dir = TempDir::new().unwrap();
        let root = SafeOutputRoot::open_or_create(dir.path()).unwrap();
        let plan = prepare_nitro_module_interop(&root, "NitroMmkv").unwrap();
        assert_eq!(plan.cxx_target, "NitroMmkv_Cxx");
        assert_eq!(plan.swift_target, "NitroMmkv");
        assert_eq!(plan.registration_target, "NitroMmkvRegistration");

        let header =
            fs::read_to_string(dir.path().join("Headers/SwiftInterop/NitroMmkv-Swift.h")).unwrap();
        assert!(header.contains("#pragma push_macro(\"__OBJC__\")"));
        assert!(header.contains("#undef __OBJC__"));
        assert!(header.contains("#pragma pop_macro(\"__OBJC__\")"));

        assert!(is_nitrogen_registration_source(
            "nitrogen/generated/ios/NitroMmkv-Swift-Cxx-Bridge.cpp"
        ));
        assert!(is_nitrogen_registration_source(
            "nitrogen/generated/ios/c++/HybridMMKVSpecSwift.cpp"
        ));
        assert!(is_nitrogen_registration_source(
            "ios/NitroMmkvAutolinking.mm"
        ));
        assert!(!is_nitrogen_registration_source("cpp/HybridMMKV.cpp"));
    }
}
