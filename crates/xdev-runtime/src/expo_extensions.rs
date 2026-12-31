//! iOS App Extensions (widgets, share and notification extensions) of an Expo project.
//!
//! Every app-extension target of `ios/*.xcodeproj` becomes a SwiftPM library target next to the
//! app's, plus an `extensions:` entry in `xtool.yml`. Sources are copied into the app package; the
//! project's `ios/` directory and `node_modules/` are only read (ADR-002).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use xdev_core::app_extension::app_extension_bundles;
use xdev_core::codesign::{
    embed_entitlements, has_entitlements_section, parse_app_group_entitlements_xml,
};
use xdev_core::ecosystem::{
    ECOSYSTEM_MANIFEST_BYTES_MAX, PodfilePodDep, parse_podfile_target_pods,
};
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::BuildConfiguration;
use xdev_core::overlay::{SafeOutputRoot, XtoolExtensionManifest, format_swiftpm_dependency_list};
use xdev_core::pbxproj::{PbxAppTarget, PbxProjectMetadata};
use xdev_core::plist_util::INFO_PLIST_BYTES_MAX;

use crate::build_common::{
    LinuxBuildTarget, find_ios_pbxproj, read_bounded_bytes, reset_generated,
    simulator_app_linker_flags, simulator_linker_flags,
};
use crate::expo_extension_plist::{
    BuildSettings, ExtensionIdentity, c99_identifier, device_families, render_entitlements,
    render_extension_info_plist,
};
use crate::expo_resources::{stage_asset_catalogs, stage_one_pbxproj_resource};
use crate::expo_targets::{
    PodRemotes, PodRequirement, PodSource, check_missing_pods, react_native_supplies_pod,
    read_extra_pod_remotes,
};
use crate::expo_widgets_bundle::{
    EXPO_WIDGETS_BUNDLE, EXPO_WIDGETS_MODULE, ExpoWidgetsRequest, LAYOUT_CONFIG_FILE,
    stage_expo_widgets_bundle,
};
use crate::pod_quirks::{extract_spm_product_name, lookup_remote_spm_product};
use crate::swift_scan::SourceFacts;
use crate::toolchain::EnvSnapshot;

const EXTENSIONS_DIR: &str = "Extensions";
const APP_ENTITLEMENTS: &str = "App.entitlements";
const EXTENSION_ENTITLEMENTS: &str = "Entitlements.plist";
const SOURCE_BYTES_MAX: u64 = 16 * 1024 * 1024;
const SOURCE_ENTRIES_MAX: usize = 16_384;
const SOURCE_DEPTH_MAX: usize = 32;

/// The app that the extensions are embedded in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExtensionContext<'a> {
    pub project_dir: &'a Path,
    pub app_name: &'a str,
    pub app_bundle_id: &'a str,
    pub app_deployment_target: &'a str,
    pub configuration: BuildConfiguration,
    pub target: LinuxBuildTarget,
    pub sdk_version: &'a str,
    pub node_bin: &'a Path,
    pub env: &'a EnvSnapshot,
}

/// What the generated app package already contains.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PackageModules<'a> {
    /// `.target(...)` snippets.
    pub targets: &'a [String],
    /// Names and paths of the `.binaryTarget(...)`s.
    pub binaries: &'a BTreeMap<String, String>,
    /// Swift flags that make the generated modules importable.
    pub swift_flags: &'a [String],
}

/// Additions to the app package for its extensions and entitlements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StagedExtensions {
    /// `.target(...)` snippets, one per extension.
    pub targets: Vec<String>,
    /// `extensions:` entries for `xtool.yml`.
    pub manifests: Vec<XtoolExtensionManifest>,
    /// Resources the app needs in addition to its own.
    pub app_resources: Vec<String>,
    /// Linker flags for the app's signature and entitlements, for a simulator only.
    pub app_linker_flags: Vec<String>,
    /// Remote SwiftPM `.package(...)` clauses required by extension `Podfile` dependencies.
    pub remote_packages: BTreeSet<String>,
}

/// Resolved remote SwiftPM dependency for a `Podfile` entry.
pub(crate) struct ResolvedPodfilePod {
    pub source: PodSource,
    pub product_clause: String,
    pub quoted_header_shim: Option<(&'static str, &'static str)>,
}

/// Target-scoped `Podfile` pods paired with `apple.extraPods` remote overrides.
pub(crate) struct PodfileRemoteDeps {
    targets: BTreeMap<String, Vec<PodfilePodDep>>,
    extra_pods: PodRemotes,
}

impl PodfileRemoteDeps {
    pub(crate) fn load(ios_dir: &Path) -> Result<Self, XdevError> {
        let targets = load_podfile_target_pods(ios_dir)?;
        let extra_pods = read_extra_pod_remotes(Some(ios_dir));
        Ok(Self {
            targets,
            extra_pods,
        })
    }

    pub(crate) fn pods_for(&self, primary: &str, fallback: &str) -> &[PodfilePodDep] {
        if let Some(pods) = self.targets.get(primary) {
            return pods;
        }
        if fallback != primary
            && let Some(pods) = self.targets.get(fallback)
        {
            return pods;
        }
        &[]
    }

    pub(crate) fn resolve_pod(
        &self,
        owner: &str,
        dep: &PodfilePodDep,
    ) -> Result<Option<ResolvedPodfilePod>, XdevError> {
        let pod_base = dep.name.split('/').next().unwrap_or(&dep.name).trim();
        if let Some((pkg_clause, prod_clause)) = self
            .extra_pods
            .get(pod_base)
            .cloned()
            .or_else(|| crate::expo_targets::mapped_binary(&dep.name, &dep.requirements))
        {
            return Ok(Some(ResolvedPodfilePod {
                source: pkg_clause,
                product_clause: prod_clause,
                quoted_header_shim: None,
            }));
        }
        let Some(remote) =
            lookup_remote_spm_product(&dep.name).or_else(|| lookup_remote_spm_product(pod_base))
        else {
            if !dep.conditional && !react_native_supplies_pod(pod_base) {
                let missing = PodRequirement::new(owner, &dep.name, &dep.requirements);
                check_missing_pods(std::iter::once(&missing))?;
            }
            return Ok(None);
        };
        Ok(Some(ResolvedPodfilePod {
            source: PodSource::Package(remote.resolve_package_clause(&dep.requirements)),
            product_clause: remote.product_clause.to_owned(),
            quoted_header_shim: remote.quoted_header_shim,
        }))
    }
}

/// Reads and parses `<ios_dir>/Podfile` target-scoped pod declarations, or returns an empty map.
pub(crate) fn load_podfile_target_pods(
    ios_dir: &Path,
) -> Result<BTreeMap<String, Vec<PodfilePodDep>>, XdevError> {
    let podfile = ios_dir.join("Podfile");
    if !podfile.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = read_bounded_bytes(&podfile, ECOSYSTEM_MANIFEST_BYTES_MAX)
        .map_err(|err| XdevError::io(&podfile, &err))?;
    let text = String::from_utf8(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("{} is not valid UTF-8: {err}", podfile.display()),
        )
    })?;
    parse_podfile_target_pods(&text)
}

/// Stages the app's entitlements and every iOS App Extension of the project into `app_root`.
///
/// # Errors
///
/// Returns [`XdevError`] when the Xcode project cannot be read, an extension is incomplete or mixes
/// Swift with Objective-C, or a generated file cannot be written.
pub(crate) fn stage_app_extensions(
    app_root: &SafeOutputRoot,
    context: &ExtensionContext<'_>,
    modules: PackageModules<'_>,
) -> Result<StagedExtensions, XdevError> {
    reset_generated(app_root, EXTENSIONS_DIR)?;
    reset_generated(app_root, APP_ENTITLEMENTS)?;
    let mut staged = StagedExtensions::default();
    let Some(project) = XcodeProject::find(context.project_dir, context.app_name)? else {
        if context.target.is_simulator() {
            staged.app_linker_flags =
                simulator_app_linker_flags(app_root, context.app_name, context.app_bundle_id)?;
        }
        return Ok(staged);
    };
    let podfile = PodfileRemoteDeps::load(&project.srcroot)?;
    staged.app_linker_flags = stage_app_entitlements(app_root, &project, context)?;
    let known = known_modules(modules);
    let mut layout_configs = Vec::new();
    for (product, target) in project.extension_products()? {
        if product == c99_identifier(context.app_name) || known.contains_key(&product) {
            return Err(XdevError::new(
                ErrorCode::InvalidManifest,
                format!(
                    "the App Extension target `{}` has the same name as another module of the app",
                    target.name
                ),
            )
            .with_hint("rename the extension target in the Xcode project or its config plugin"));
        }
        let extension = Extension::resolve(&project, target, product, context);
        let imports = extension.stage(
            app_root,
            context,
            &known,
            &podfile,
            modules.swift_flags,
            &mut staged,
        )?;
        if imports.contains(EXPO_WIDGETS_MODULE) {
            layout_configs.extend(extension.layout_config());
        }
    }
    if !staged.manifests.is_empty() && known.contains_key(EXPO_WIDGETS_MODULE) {
        stage_expo_widgets_bundle(
            app_root,
            ExpoWidgetsRequest {
                node_bin: context.node_bin,
                project_dir: context.project_dir,
                layout_configs: &layout_configs,
                deployment_target: context.app_deployment_target,
            },
        )?;
        staged.app_resources.push(EXPO_WIDGETS_BUNDLE.to_owned());
    }
    Ok(staged)
}

/// Returns the App Groups that the app's entitlements name, for Expo's generated Swift code.
///
/// # Errors
///
/// Returns [`XdevError`] when the Xcode project or the entitlements cannot be read.
pub(crate) fn app_groups(
    project_dir: &Path,
    app_name: &str,
    app_bundle_id: &str,
    configuration: BuildConfiguration,
    target: LinuxBuildTarget,
) -> Result<Vec<String>, XdevError> {
    let Some(project) = XcodeProject::find(project_dir, app_name)? else {
        return Ok(Vec::new());
    };
    let settings = project.app_settings(configuration, app_bundle_id);
    let entitlements = project.entitlements(&settings, app_bundle_id, target)?;
    Ok(entitlements.map_or_default(|xml| parse_app_group_entitlements_xml(&xml)))
}

/// Reports whether a cached app holds exactly the extensions that the project declares.
pub(crate) fn cache_matches_extensions(project_dir: &Path, cached_app_path: &Path) -> bool {
    let app_name = cached_app_path
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let expected = XcodeProject::find(project_dir, &app_name).and_then(|project| {
        project.map_or_else(
            || Ok(BTreeSet::new()),
            |project| Ok(project.extension_products()?.into_keys().collect()),
        )
    });
    let actual = app_extension_bundles(cached_app_path).map(|bundles| {
        bundles
            .into_iter()
            .map(|bundle| bundle.name)
            .collect::<BTreeSet<_>>()
    });
    matches!((expected, actual), (Ok(expected), Ok(actual)) if expected == actual)
}

/// Removes frameworks and dylibs from `PlugIns/*.appex/Frameworks/` that the app embeds as well.
///
/// `xtool` copies every dynamic dependency into each bundle. An extension also searches the app's
/// `Frameworks/`, so its own copies only add size. Returns the number of copies removed.
///
/// # Errors
///
/// Returns [`XdevError`] when the bundle has unsafe paths or a copy cannot be removed.
pub fn deduplicate_extension_frameworks(app_bundle_path: &Path) -> Result<usize, XdevError> {
    let extensions = app_extension_bundles(app_bundle_path)?;
    if extensions.is_empty() {
        return Ok(0);
    }
    let root = SafeOutputRoot::open_or_create(app_bundle_path)?;
    let shared = root.path().join("Frameworks");
    let mut removed = 0;
    for extension in extensions {
        let relative = format!("{}/Frameworks", extension.label());
        let frameworks = root.assert_contained(Path::new(&relative))?;
        if !frameworks.is_dir() {
            continue;
        }
        let mut kept = 0;
        for entry in fs::read_dir(&frameworks).map_err(|err| XdevError::io(&frameworks, &err))? {
            let entry = entry.map_err(|err| XdevError::io(&frameworks, &err))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let extension = Path::new(&name).extension().and_then(|ext| ext.to_str());
            let is_library = matches!(extension, Some("framework" | "dylib"));
            if is_library && shared.join(&name).exists() {
                reset_generated(&root, &format!("{relative}/{name}"))?;
                removed += 1;
            } else {
                kept += 1;
            }
        }
        if kept == 0 {
            fs::remove_dir(&frameworks).map_err(|err| XdevError::io(&frameworks, &err))?;
        }
    }
    Ok(removed)
}

/// Signs the built app and its extensions ad hoc with the entitlements staged for them, except
/// programs that were linked with theirs.
///
/// `xtool dev build` can do this for an `entitlementsPath`, but it then signs every embedded
/// framework too and crashes on universal static ones, such as Sentry's, which it embeds by
/// mistake and which xdev only removes afterwards.
///
/// # Errors
///
/// Returns [`XdevError`] when an executable or its entitlements cannot be read, or signing fails.
pub(crate) fn embed_staged_entitlements(
    app_root: &SafeOutputRoot,
    app_bundle_path: &Path,
    app_name: &str,
    app_bundle_id: &str,
) -> Result<(), XdevError> {
    let bundle = SafeOutputRoot::open_or_create(app_bundle_path)?;
    let embed = |staged: &str, executable: &Path, bundle_id: &str| {
        let entitlements = app_root.path().join(staged);
        if !entitlements.is_file() {
            return Ok(());
        }
        let executable = bundle.assert_contained(executable)?;
        if has_entitlements_section(&executable, None)? {
            return Ok(());
        }
        embed_entitlements(&executable, bundle_id, &read_plist_file(&entitlements)?)
    };
    embed(APP_ENTITLEMENTS, Path::new(app_name), app_bundle_id)?;
    for extension in app_extension_bundles(bundle.path())? {
        embed(
            &format!(
                "{EXTENSIONS_DIR}/{}/{EXTENSION_ENTITLEMENTS}",
                extension.name
            ),
            &extension.executable_path(),
            extension.bundle_id.as_deref().unwrap_or(&extension.name),
        )?;
    }
    Ok(())
}

/// The Xcode project of the app, with paths relative to its `SRCROOT`.
struct XcodeProject {
    srcroot: PathBuf,
    metadata: PbxProjectMetadata,
    app_name: String,
}

impl XcodeProject {
    fn find(project_dir: &Path, app_name: &str) -> Result<Option<Self>, XdevError> {
        let found = find_ios_pbxproj(&project_dir.join("ios"), Some(app_name))?;
        Ok(found.and_then(|(path, metadata)| {
            let srcroot = path.parent()?.parent()?.to_path_buf();
            Some(Self {
                srcroot,
                metadata,
                app_name: app_name.to_owned(),
            })
        }))
    }

    fn app_target(&self) -> Option<&PbxAppTarget> {
        self.metadata
            .primary_ios_app_target(Some(&self.app_name))
            .or_else(|| self.metadata.primary_ios_app_target(None))
    }

    /// Maps the SwiftPM product name of every iOS extension to its target.
    fn extension_products(&self) -> Result<BTreeMap<String, &PbxAppTarget>, XdevError> {
        let mut products = BTreeMap::new();
        for target in self.metadata.ios_extension_targets() {
            let name = target
                .product_name
                .as_deref()
                .filter(|name| !name.is_empty() && !name.contains('$'))
                .unwrap_or(&target.name);
            if let Some(other) = products.insert(c99_identifier(name), target) {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!(
                        "the App Extension targets `{}` and `{}` have the same module name",
                        other.name, target.name
                    ),
                ));
            }
        }
        Ok(products)
    }

    fn settings(&self, target: &PbxAppTarget, configuration: BuildConfiguration) -> BuildSettings {
        let mut settings =
            BuildSettings::new(self.metadata.merged_build_settings(target, configuration));
        let srcroot = self.srcroot.to_string_lossy();
        settings.set("SRCROOT", &srcroot);
        settings.set("PROJECT_DIR", &srcroot);
        settings.set("TARGET_NAME", &target.name);
        settings.set(
            "CONFIGURATION",
            match configuration {
                BuildConfiguration::Debug => "Debug",
                BuildConfiguration::Release => "Release",
            },
        );
        settings.set_default("PRODUCT_NAME", &target.name);
        settings.set_default("DEVELOPMENT_LANGUAGE", "en");
        settings.set_default("MARKETING_VERSION", "1.0");
        settings.set_default("CURRENT_PROJECT_VERSION", "1");
        settings
    }

    /// Build settings of the app, or only its bundle identifier when the project has no app target.
    fn app_settings(&self, configuration: BuildConfiguration, bundle_id: &str) -> BuildSettings {
        let mut settings = self
            .app_target()
            .map_or_default(|target| self.settings(target, configuration));
        settings.set("PRODUCT_BUNDLE_IDENTIFIER", bundle_id);
        settings
    }

    /// Expands the entitlements named by `CODE_SIGN_ENTITLEMENTS`, if they grant anything.
    fn entitlements(
        &self,
        settings: &BuildSettings,
        bundle_id: &str,
        target: LinuxBuildTarget,
    ) -> Result<Option<Vec<u8>>, XdevError> {
        let source = self
            .setting_path(settings, "CODE_SIGN_ENTITLEMENTS")
            .filter(|path| path.is_file());
        let Some(source) = source else {
            return Ok(None);
        };
        let raw = read_plist_file(&source)?;
        render_entitlements(&raw, &source, settings, bundle_id, target)
    }

    /// Resolves a path-valued build setting against `SRCROOT`.
    fn setting_path(&self, settings: &BuildSettings, name: &str) -> Option<PathBuf> {
        settings.get(name).map(|path| self.srcroot.join(path))
    }
}

fn stage_app_entitlements(
    app_root: &SafeOutputRoot,
    project: &XcodeProject,
    context: &ExtensionContext<'_>,
) -> Result<Vec<String>, XdevError> {
    let settings = project.app_settings(context.configuration, context.app_bundle_id);
    stage_entitlements(
        app_root,
        project,
        &settings,
        context.app_name,
        context.app_bundle_id,
        context.target,
        APP_ENTITLEMENTS,
    )
}

/// Writes the entitlements named by `CODE_SIGN_ENTITLEMENTS` to `dest`, if they grant anything.
///
/// Returns the linker flags that give a simulator program these entitlements, or those of every
/// simulator app. A device build gets them from its signature.
fn stage_entitlements(
    app_root: &SafeOutputRoot,
    project: &XcodeProject,
    settings: &BuildSettings,
    product: &str,
    bundle_id: &str,
    target: LinuxBuildTarget,
    dest: &str,
) -> Result<Vec<String>, XdevError> {
    let entitlements = project.entitlements(settings, bundle_id, target)?;
    if let Some(bytes) = &entitlements {
        app_root.write_if_changed(&app_root.path().join(dest), bytes)?;
    }
    if !target.is_simulator() {
        return Ok(Vec::new());
    }
    simulator_linker_flags(app_root, product, bundle_id, entitlements.as_deref())
}

fn read_plist_file(path: &Path) -> Result<Vec<u8>, XdevError> {
    let limit = u64::try_from(INFO_PLIST_BYTES_MAX).unwrap_or(u64::MAX);
    read_bounded_bytes(path, limit).map_err(|err| XdevError::io(path, &err))
}

/// Maps module names to the package targets that provide them.
fn known_modules(modules: PackageModules<'_>) -> BTreeMap<String, String> {
    let generated = modules.targets.iter().filter_map(|snippet| {
        let (_, rest) = snippet.split_once(".target(")?;
        let name = rest.trim_start().strip_prefix("name:")?;
        serde_json::Deserializer::from_str(name)
            .into_iter::<String>()
            .next()?
            .ok()
    });
    modules
        .binaries
        .keys()
        .cloned()
        .chain(generated)
        .map(|name| (c99_identifier(&name), name))
        .collect()
}

/// One extension target with its resolved identity.
struct Extension<'a> {
    project: &'a XcodeProject,
    target: &'a PbxAppTarget,
    settings: BuildSettings,
    product: String,
    bundle_id: String,
    deployment_target: String,
    /// Directory with the target's own files, when it has one.
    source_dir: Option<PathBuf>,
}

impl<'a> Extension<'a> {
    fn resolve(
        project: &'a XcodeProject,
        target: &'a PbxAppTarget,
        product: String,
        context: &ExtensionContext<'_>,
    ) -> Self {
        let mut settings = project.settings(target, context.configuration);
        settings.set("PRODUCT_MODULE_NAME", &product);
        settings.set("EXECUTABLE_NAME", &product);
        settings.set("PRODUCT_BUNDLE_PACKAGE_TYPE", "XPC!");
        let bundle_id = extension_bundle_id(project, &settings, &product, context);
        settings.set("PRODUCT_BUNDLE_IDENTIFIER", &bundle_id);
        let deployment_target = settings
            .get("IPHONEOS_DEPLOYMENT_TARGET")
            .unwrap_or_else(|| context.app_deployment_target.to_owned());
        let plist_dir = project
            .setting_path(&settings, "INFOPLIST_FILE")
            .and_then(|path| path.parent().map(Path::to_path_buf));
        let source_dir = [Some(&target.name), target.product_name.as_ref()]
            .into_iter()
            .flatten()
            .filter(|name| !name.is_empty())
            .map(|name| project.srcroot.join(name))
            .chain(plist_dir)
            .find(|dir| dir.is_dir() && *dir != project.srcroot);
        Self {
            project,
            target,
            settings,
            product,
            bundle_id,
            deployment_target,
            source_dir,
        }
    }

    fn layout_config(&self) -> Option<PathBuf> {
        let path = self.source_dir.as_ref()?.join(LAYOUT_CONFIG_FILE);
        path.is_file().then_some(path)
    }

    /// Stages the extension, appends it to `staged`, and returns the modules it imports.
    fn stage(
        &self,
        app_root: &SafeOutputRoot,
        context: &ExtensionContext<'_>,
        known: &BTreeMap<String, String>,
        podfile: &PodfileRemoteDeps,
        module_flags: &[String],
        staged: &mut StagedExtensions,
    ) -> Result<BTreeSet<String>, XdevError> {
        let sources = self.collect_sources()?;
        let facts = self.stage_sources(app_root, &sources)?;
        let widgets_import = facts.imports.contains(EXPO_WIDGETS_MODULE);
        if widgets_import && !known.contains_key(EXPO_WIDGETS_MODULE) {
            return Err(self
                .error("imports ExpoWidgets, but the app does not autolink expo-widgets")
                .with_hint("install it with `npx expo install expo-widgets`"));
        }

        let base = format!("{EXTENSIONS_DIR}/{}", self.product);
        let info_path = format!("{base}/Info.plist");
        let mut resources = self.stage_info_plist_and_resources(app_root, context, &base)?;
        if widgets_import {
            resources.push(EXPO_WIDGETS_BUNDLE.to_owned());
        }
        let link_flags = stage_entitlements(
            app_root,
            self.project,
            &self.settings,
            &self.product,
            &self.bundle_id,
            context.target,
            &format!("{base}/{EXTENSION_ENTITLEMENTS}"),
        )?;
        let mut dependencies: Vec<String> = facts
            .imports
            .iter()
            .filter(|module| **module != self.product)
            .filter_map(|module| known.get(module).cloned())
            .collect();
        let mut linked_modules: BTreeSet<String> = dependencies.iter().cloned().collect();
        let mut c_flags = self.resolve_extension_podfile_deps(
            app_root,
            &base,
            podfile,
            known,
            &mut dependencies,
            &mut linked_modules,
            staged,
        )?;
        if !sources.is_swift {
            c_flags.extend(stage_case_compat_headers(
                app_root,
                &base,
                &facts.header_includes,
                &linked_modules,
            )?);
        }
        staged.targets.push(if sources.is_swift {
            let mut flags = self.swift_flags(context);
            if !dependencies.is_empty() {
                flags.extend_from_slice(module_flags);
            }
            render_swift_target(
                &self.product,
                &dependencies,
                &flags,
                &link_flags,
                facts.has_main,
            )
        } else {
            render_objc_target(&self.product, &dependencies, &c_flags, &link_flags)
        });
        staged.manifests.push(XtoolExtensionManifest {
            product: self.product.clone(),
            bundle_id: Some(self.bundle_id.clone()),
            info_path,
            resources,
            // The linker or `embed_staged_entitlements` applies them instead.
            entitlements_path: None,
        });
        Ok(facts.imports)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "resolves one extension's Podfile pods into its manifest outputs"
    )]
    fn resolve_extension_podfile_deps(
        &self,
        app_root: &SafeOutputRoot,
        base: &str,
        podfile: &PodfileRemoteDeps,
        known: &BTreeMap<String, String>,
        dependencies: &mut Vec<String>,
        linked_modules: &mut BTreeSet<String>,
        staged: &mut StagedExtensions,
    ) -> Result<Vec<String>, XdevError> {
        let mut c_flags = Vec::new();
        let mut wrote_quoted_shim = false;
        let quoted_rel = format!("{base}/Headers/QuotedCompat");
        for dep in podfile.pods_for(&self.target.name, &self.product) {
            let pod_base = dep.name.split('/').next().unwrap_or(&dep.name).trim();
            if known.contains_key(&c99_identifier(pod_base)) {
                continue;
            }
            let Some(resolved) = podfile.resolve_pod(&self.target.name, dep)? else {
                continue;
            };
            resolved
                .source
                .register(&mut staged.remote_packages, &mut staged.targets);
            if !dependencies.contains(&resolved.product_clause) {
                dependencies.push(resolved.product_clause.clone());
            }
            if let Some(product_name) = extract_spm_product_name(&resolved.product_clause) {
                linked_modules.insert(product_name.to_owned());
            }
            if let Some((rel, content)) = resolved.quoted_header_shim {
                let shim_rel = Path::new(&quoted_rel).join(rel);
                if let Some(parent) = shim_rel.parent() {
                    app_root.open_subdir(parent)?;
                }
                app_root.write_regenerable_if_changed(
                    &app_root.path().join(shim_rel),
                    content.as_bytes(),
                )?;
                wrote_quoted_shim = true;
            }
        }
        if wrote_quoted_shim {
            let dir = app_root.path().join(quoted_rel);
            c_flags.push("-iquote".to_owned());
            c_flags.push(dir.display().to_string());
        }
        Ok(c_flags)
    }

    fn error(&self, problem: &str) -> XdevError {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("the App Extension target `{}` {problem}", self.target.name),
        )
    }

    fn swift_flags(&self, context: &ExtensionContext<'_>) -> Vec<String> {
        let mut flags = vec![
            "-Xfrontend".to_owned(),
            "-enable-cross-import-overlays".to_owned(),
        ];
        // The package has one deployment target, the app's. SwiftPM appends it after any plain
        // `-target`, so only the frontend can be told that this extension needs a newer iOS.
        if version_key(&self.deployment_target) > version_key(context.app_deployment_target) {
            let suffix = if context.target.is_simulator() {
                "-simulator"
            } else {
                ""
            };
            let triple = format!(
                "{}-apple-ios{}{suffix}",
                context.target.arch(),
                self.deployment_target
            );
            flags.extend(["-Xfrontend", "-target", "-Xfrontend", &triple].map(str::to_owned));
        }
        flags
    }

    fn stage_info_plist_and_resources(
        &self,
        app_root: &SafeOutputRoot,
        context: &ExtensionContext<'_>,
        base: &str,
    ) -> Result<Vec<String>, XdevError> {
        let source = self.project.setting_path(&self.settings, "INFOPLIST_FILE");
        let raw = source.as_deref().map(read_plist_file).transpose()?;
        let mut plist = render_extension_info_plist(
            raw.as_deref(),
            &self.settings,
            ExtensionIdentity {
                target_name: &self.target.name,
                product: &self.product,
                bundle_id: &self.bundle_id,
                deployment_target: &self.deployment_target,
            },
            context.target,
            context.sdk_version,
        )?;
        if String::from_utf8_lossy(&plist).contains("<key>NSExtensionMainStoryboard</key>") {
            drop(writeln!(
                std::io::stderr(),
                "[xdev] warning: the App Extension `{}` loads its interface from a storyboard, which xdev does not compile; use NSExtensionPrincipalClass instead",
                self.target.name
            ));
        }
        let resources_rel = format!("{base}/Resources");
        let resources = app_root.open_subdir(Path::new(&resources_rel))?;
        if let Some(dir) = &self.source_dir {
            stage_asset_catalogs(
                app_root,
                resources.path(),
                dir,
                context.target.is_simulator(),
                &device_families(&self.settings),
                &mut plist,
                context.env,
            )?;
        }
        let project_root = fs::canonicalize(context.project_dir)
            .map_err(|err| XdevError::io(context.project_dir, &err))?;
        let fallback_dir = self.source_dir.as_deref().unwrap_or(&self.project.srcroot);
        for file in &self.target.resource_files {
            stage_one_pbxproj_resource(
                app_root,
                resources.path(),
                fallback_dir,
                &self.project.srcroot,
                &project_root,
                file,
            )?;
        }
        app_root.write_if_changed(&app_root.path().join(base).join("Info.plist"), &plist)?;
        let mut entries: Vec<String> = list_dir(resources.path())?
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| format!("{resources_rel}/{}", name.to_string_lossy()))
            .collect();
        entries.sort();
        Ok(entries)
    }

    /// Finds the files to compile: those of the target's Sources build phase, or everything in its
    /// directory when the phase lists none (as in Xcode 16 synchronized folders).
    fn collect_sources(&self) -> Result<ExtensionSources, XdevError> {
        let mut files = BTreeMap::new();
        let listed: Vec<&String> = self
            .target
            .source_files
            .iter()
            .filter(|path| SourceKind::of(Path::new(path)).is_compiled())
            .collect();
        for path in &listed {
            let source = self.find_listed_source(path).ok_or_else(|| {
                self.error(&format!(
                    "lists the source file {path}, which does not exist"
                ))
                .with_hint("run `npx expo prebuild --platform ios` to regenerate the project")
            })?;
            self.add_source(&mut files, &source)?;
        }
        let own_files = match &self.source_dir {
            Some(dir) => walk_source_dir(dir)?,
            None => Vec::new(),
        };
        if listed.is_empty() {
            for path in &own_files {
                if SourceKind::of(path).is_compiled() {
                    self.add_source(&mut files, path)?;
                }
            }
        }

        let has = |kind| files.values().any(|path| SourceKind::of(path) == kind);
        let (is_swift, is_c_family) = (has(SourceKind::Swift), has(SourceKind::CFamily));
        if is_swift && is_c_family {
            return Err(self
                .error("mixes Swift and Objective-C or C sources, which SwiftPM cannot compile")
                .with_hint("move the Objective-C code to an Expo module and import that"));
        }
        if !is_swift && !is_c_family {
            return Err(self.error("has no source files"));
        }
        if is_c_family {
            for path in &own_files {
                if SourceKind::of(path) == SourceKind::Header {
                    self.add_source(&mut files, path)?;
                }
            }
        }
        Ok(ExtensionSources { files, is_swift })
    }

    /// Resolves an entry of the Sources phase. Some config plugins repeat the group's directory in
    /// the file reference, so the file is also looked up by name in the target's own directory.
    fn find_listed_source(&self, listed: &str) -> Option<PathBuf> {
        let direct = self.project.srcroot.join(listed);
        if direct.is_file() {
            return Some(direct);
        }
        let name = Path::new(listed).file_name()?;
        let own = self.source_dir.as_ref()?.join(name);
        own.is_file().then_some(own)
    }

    fn add_source(
        &self,
        files: &mut BTreeMap<PathBuf, PathBuf>,
        source: &Path,
    ) -> Result<(), XdevError> {
        let real = fs::canonicalize(source).map_err(|err| XdevError::io(source, &err))?;
        let own_dir = self
            .source_dir
            .as_ref()
            .and_then(|dir| fs::canonicalize(dir).ok());
        let relative = own_dir
            .and_then(|dir| real.strip_prefix(dir).map(Path::to_path_buf).ok())
            .or_else(|| real.file_name().map(PathBuf::from))
            .filter(|path| path.components().all(|c| matches!(c, Component::Normal(_))))
            .ok_or_else(|| self.error(&format!("has an unusable source {}", source.display())))?;
        match files.insert(relative.clone(), real.clone()) {
            Some(other) if other != real => Err(self.error(&format!(
                "has two source files named {}",
                relative.display()
            ))),
            _ => Ok(()),
        }
    }

    /// Copies the sources, removes files of an earlier build, and scans what was copied.
    fn stage_sources(
        &self,
        app_root: &SafeOutputRoot,
        sources: &ExtensionSources,
    ) -> Result<SourceFacts, XdevError> {
        let dir = app_root.open_subdir(&Path::new("Sources").join(&self.product))?;
        let mut facts = SourceFacts::default();
        for (relative, source) in &sources.files {
            let bytes = read_bounded_bytes(source, SOURCE_BYTES_MAX)
                .map_err(|err| XdevError::io(source, &err))?;
            let text = String::from_utf8_lossy(&bytes);
            if sources.is_swift {
                facts.scan_swift(&text);
            } else {
                facts.scan_objc(&text);
            }
            dir.write_regenerable_if_changed(&dir.path().join(relative), &bytes)?;
        }
        for path in walk_source_dir(dir.path())? {
            let is_current = path
                .strip_prefix(dir.path())
                .is_ok_and(|relative| sources.files.contains_key(relative));
            if !is_current {
                fs::remove_file(&path).map_err(|err| XdevError::io(&path, &err))?;
            }
        }
        Ok(facts)
    }
}

/// Source files by their path inside the staged target.
struct ExtensionSources {
    files: BTreeMap<PathBuf, PathBuf>,
    is_swift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Swift,
    CFamily,
    Header,
    Other,
}

impl SourceKind {
    fn of(path: &Path) -> Self {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("swift") => Self::Swift,
            Some("m" | "mm" | "c" | "cc" | "cpp" | "cxx") => Self::CFamily,
            Some("h" | "hh" | "hpp") => Self::Header,
            _ => Self::Other,
        }
    }

    const fn is_compiled(self) -> bool {
        matches!(self, Self::Swift | Self::CFamily)
    }
}

/// Resolves the extension's bundle identifier. It must start with the app's, which `app.json` can
/// change after the Xcode project was generated.
fn extension_bundle_id(
    project: &XcodeProject,
    settings: &BuildSettings,
    product: &str,
    context: &ExtensionContext<'_>,
) -> String {
    let app_id = context.app_bundle_id;
    let Some(id) = settings
        .get("PRODUCT_BUNDLE_IDENTIFIER")
        .filter(|id| !id.contains('$'))
    else {
        return format!("{app_id}.{}", product.replace('_', "-"));
    };
    let project_app_id = project.app_target().and_then(|target| {
        project
            .settings(target, context.configuration)
            .get("PRODUCT_BUNDLE_IDENTIFIER")
    });
    project_app_id
        .and_then(|old| Some(format!("{app_id}{}", id.strip_prefix(&old)?)))
        .filter(|rebased| rebased.starts_with(&format!("{app_id}.")))
        .unwrap_or(id)
}

fn version_key(version: &str) -> Vec<u32> {
    let mut parts: Vec<u32> = version
        .split('.')
        .map(|part| part.trim().parse().unwrap_or(0))
        .collect();
    while parts.last() == Some(&0) {
        parts.pop();
    }
    parts
}

fn stage_case_compat_headers(
    app_root: &SafeOutputRoot,
    base: &str,
    header_includes: &BTreeSet<(String, String)>,
    linked_modules: &BTreeSet<String>,
) -> Result<Vec<String>, XdevError> {
    let compat_rel = format!("{base}/Headers/CaseCompat");
    let mut wrote_any = false;
    for (inc_module, inc_subpath) in header_includes {
        let Some(canonical) = linked_modules
            .iter()
            .find(|name| *name != inc_module && name.eq_ignore_ascii_case(inc_module))
        else {
            continue;
        };
        let rel = Path::new(&compat_rel).join(inc_module).join(inc_subpath);
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            continue;
        }
        if let Some(parent) = rel.parent() {
            app_root.open_subdir(parent)?;
        }
        let content = format!("#include <{canonical}/{inc_subpath}>\n");
        app_root.write_regenerable_if_changed(&app_root.path().join(rel), content.as_bytes())?;
        wrote_any = true;
    }
    if wrote_any {
        Ok(vec![format!(
            "-I{}",
            app_root.path().join(compat_rel).display()
        )])
    } else {
        Ok(Vec::new())
    }
}

fn render_swift_target(
    product: &str,
    dependencies: &[String],
    swift_flags: &[String],
    link_flags: &[String],
    has_main: bool,
) -> String {
    // xtool links extensions with `-e _NSExtensionMain` and `-dead_strip`. Nothing then refers to a
    // Swift `@main` type, and the linker would drop the whole extension.
    let mut linker_flags = if has_main {
        vec!["-Xlinker", "-u", "-Xlinker", "_main"]
    } else {
        vec!["-Xlinker", "-ObjC"]
    };
    linker_flags.extend(link_flags.iter().map(String::as_str));
    let deps_expr = format_swiftpm_dependency_list(dependencies);
    format!(
        ".target(name: {product:?}, dependencies: {deps_expr}, swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags({swift_flags:?})], linkerSettings: [.unsafeFlags({linker_flags:?})])"
    )
}

fn render_objc_target(
    product: &str,
    dependencies: &[String],
    c_flags: &[String],
    link_flags: &[String],
) -> String {
    let deps_expr = format_swiftpm_dependency_list(dependencies);
    let mut linker_flags = vec!["-Xlinker", "-ObjC"];
    linker_flags.extend(link_flags.iter().map(String::as_str));
    if c_flags.is_empty() {
        return format!(
            ".target(name: {product:?}, dependencies: {deps_expr}, publicHeadersPath: \".\", linkerSettings: [.unsafeFlags({linker_flags:?})])"
        );
    }
    let flags_json = serde_json::to_string(c_flags).unwrap_or_else(|_| "[]".to_owned());
    format!(
        ".target(name: {product:?}, dependencies: {deps_expr}, publicHeadersPath: \".\", cSettings: [.unsafeFlags({flags_json})], cxxSettings: [.unsafeFlags({flags_json})], linkerSettings: [.unsafeFlags({linker_flags:?})])"
    )
}

fn list_dir(dir: &Path) -> Result<Vec<PathBuf>, XdevError> {
    fs::read_dir(dir)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect()
        })
        .map_err(|err| XdevError::io(dir, &err))
}

/// Lists all files below `root` in a stable order, without following directory links.
fn walk_source_dir(root: &Path) -> Result<Vec<PathBuf>, XdevError> {
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    let mut files = Vec::new();
    let mut visited = 0usize;
    while let Some((dir, depth)) = pending.pop() {
        for path in list_dir(&dir)? {
            visited += 1;
            if visited > SOURCE_ENTRIES_MAX || depth > SOURCE_DEPTH_MAX {
                return Err(XdevError::new(
                    ErrorCode::InvalidManifest,
                    format!("too many files in {}", root.display()),
                ));
            }
            if !path.is_dir() {
                files.push(path);
            } else if !path.is_symlink() {
                pending.push((path, depth + 1));
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use tempfile::TempDir;

    use super::*;
    use crate::test_support::{make_executable, mock_rasterizer_env, write_vector_imageset};

    const WIDGET_SWIFT: &str = "import WidgetKit\nimport SwiftUI\ninternal import ExpoWidgets\n\n\
        @main\nstruct ExportWidgets0: WidgetBundle {}\n";
    const EXTENSION_PLIST: &str = "<key>NSExtension</key><dict>\
        <key>NSExtensionPointIdentifier</key><string>com.apple.widgetkit-extension</string></dict>";

    /// One native target of a generated `project.pbxproj`.
    struct Target<'a> {
        name: &'a str,
        kind: &'a str,
        /// Paths below `ios/`.
        sources: &'a [&'a str],
        settings: &'a str,
    }

    impl<'a> Target<'a> {
        const fn extension(name: &'a str, sources: &'a [&'a str], settings: &'a str) -> Self {
            Self {
                name,
                kind: "app-extension",
                sources,
                settings,
            }
        }
    }

    struct Fixture {
        dir: TempDir,
        app_root: SafeOutputRoot,
        node: PathBuf,
        env: EnvSnapshot,
    }

    impl Fixture {
        fn new(extensions: &[Target<'_>]) -> Self {
            let dir = TempDir::new().unwrap();
            let node = dir.path().join("node");
            fs::write(&node, "#!/bin/sh\nprintf js > \"$4\"\n").unwrap();
            make_executable(&node).unwrap();
            let app_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
            let fixture = Self {
                dir,
                app_root,
                node,
                env: EnvSnapshot::default(),
            };
            fixture.write("ios/Demo/AppDelegate.swift", "import Expo\n");
            fixture.write_project(extensions);
            fixture
        }

        fn project(&self) -> PathBuf {
            self.dir.path().join("project")
        }

        fn write(&self, relative: &str, content: &str) {
            let path = self.project().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn write_plist(&self, relative: &str, body: &str) {
            self.write(
                relative,
                &format!("<plist version=\"1.0\"><dict>{body}</dict></plist>"),
            );
        }

        fn write_project(&self, extensions: &[Target<'_>]) {
            let app = Target {
                name: "Demo",
                kind: "application",
                sources: &["Demo/AppDelegate.swift"],
                settings: "PRODUCT_BUNDLE_IDENTIFIER = dev.demo.app; \
                           CODE_SIGN_ENTITLEMENTS = Demo/Demo.entitlements;",
            };
            let mut objects = String::new();
            for (index, target) in std::iter::once(&app).chain(extensions).enumerate() {
                let mut files = String::new();
                for (file, path) in target.sources.iter().enumerate() {
                    let id = format!("{index}_{file}");
                    write!(files, "BF{id}, ").unwrap();
                    writeln!(
                        objects,
                        "BF{id} = {{ isa = PBXBuildFile; fileRef = REF{id}; }};\n\
                         REF{id} = {{ isa = PBXFileReference; path = \"{path}\"; sourceTree = \"<group>\"; }};"
                    )
                    .unwrap();
                }
                writeln!(
                    objects,
                    "SRC{index} = {{ isa = PBXSourcesBuildPhase; files = ({files}); }};\n\
                     T{index} = {{ isa = PBXNativeTarget; buildConfigurationList = L{index}; \
                     buildPhases = (SRC{index}); name = \"{}\"; productName = \"{}\"; \
                     productType = \"com.apple.product-type.{}\"; }};\n\
                     L{index} = {{ isa = XCConfigurationList; buildConfigurations = (C{index}); }};\n\
                     C{index} = {{ isa = XCBuildConfiguration; name = Debug; \
                     buildSettings = {{ PRODUCT_NAME = \"$(TARGET_NAME)\"; {} }}; }};",
                    target.name, target.name, target.kind, target.settings
                )
                .unwrap();
            }
            self.write(
                "ios/Demo.xcodeproj/project.pbxproj",
                &format!("{{ objects = {{\n{objects}}}; }}"),
            );
        }

        fn stage_for(
            &self,
            target: LinuxBuildTarget,
            targets: &[&str],
        ) -> Result<StagedExtensions, XdevError> {
            let targets: Vec<String> = targets
                .iter()
                .map(|name| format!(".target(name: {name:?}, dependencies: [])"))
                .collect();
            let binaries = BTreeMap::from([("React".to_owned(), "f/React.xcframework".to_owned())]);
            stage_app_extensions(
                &self.app_root,
                &ExtensionContext {
                    project_dir: &self.project(),
                    app_name: "Demo",
                    app_bundle_id: "dev.demo.app",
                    app_deployment_target: "16.4",
                    configuration: BuildConfiguration::Debug,
                    target,
                    sdk_version: "26.0",
                    node_bin: &self.node,
                    env: &self.env,
                },
                PackageModules {
                    targets: &targets,
                    binaries: &binaries,
                    swift_flags: &["-Xcc".to_owned(), "-Ishared".to_owned()],
                },
            )
        }

        fn stage(&self, targets: &[&str]) -> Result<StagedExtensions, XdevError> {
            self.stage_for(LinuxBuildTarget::DeviceArm64, targets)
        }

        fn staged(&self, relative: &str) -> String {
            fs::read_to_string(self.app_root.path().join(relative)).unwrap()
        }
    }

    /// The target that the `expo-widgets` config plugin generates.
    fn widgets_fixture() -> Fixture {
        let fixture = Fixture::new(&[Target::extension(
            "ExpoWidgetsTarget",
            &["ExpoWidgetsTarget/index.swift"],
            "PRODUCT_BUNDLE_IDENTIFIER = \"dev.demo.app.$(PRODUCT_NAME)\"; \
             INFOPLIST_FILE = ExpoWidgetsTarget/Info.plist; GENERATE_INFOPLIST_FILE = YES; \
             INFOPLIST_KEY_CFBundleDisplayName = \"Demo Widgets\"; MARKETING_VERSION = 3.1; \
             CODE_SIGN_ENTITLEMENTS = \"ExpoWidgetsTarget/ExpoWidgetsTarget.entitlements\"; \
             IPHONEOS_DEPLOYMENT_TARGET = 17.0;",
        )]);
        fixture.write("ios/ExpoWidgetsTarget/index.swift", WIDGET_SWIFT);
        fixture.write(
            "ios/ExpoWidgetsTarget/ExpoWidgetsLayoutRegistry.config.json",
            "{\"widgets\": []}",
        );
        fixture.write_plist("ios/ExpoWidgetsTarget/Info.plist", EXTENSION_PLIST);
        fixture.write_plist(
            "ios/ExpoWidgetsTarget/ExpoWidgetsTarget.entitlements",
            "<key>com.apple.security.application-groups</key><array>\
             <string>group.dev.demo.app</string></array>",
        );
        fixture.write("node_modules/expo-widgets/package.json", "{}");
        fixture.write(
            "node_modules/expo-widgets/scripts/build-bundle.mjs",
            "bundleOutput ?? defaultBundleOutput",
        );
        fixture
    }

    /// All files below `dir` with their content.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        walk_source_dir(dir)
            .unwrap()
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    }

    #[test]
    fn stages_an_expo_widgets_target_without_touching_the_project() {
        let fixture = widgets_fixture();
        let before = snapshot(&fixture.project());
        let staged = fixture.stage(&["ExpoModulesCore", "ExpoWidgets"]).unwrap();

        assert_eq!(
            staged.targets,
            [
                ".target(name: \"ExpoWidgetsTarget\", dependencies: [\"ExpoWidgets\"], \
              swiftSettings: [.swiftLanguageMode(.v5), .unsafeFlags([\"-Xfrontend\", \
              \"-enable-cross-import-overlays\", \"-Xfrontend\", \"-target\", \"-Xfrontend\", \
              \"arm64-apple-ios17.0\", \"-Xcc\", \"-Ishared\"])], linkerSettings: \
              [.unsafeFlags([\"-Xlinker\", \"-u\", \"-Xlinker\", \"_main\"])])"
            ]
        );
        assert_eq!(
            staged.manifests,
            [XtoolExtensionManifest {
                product: "ExpoWidgetsTarget".to_owned(),
                bundle_id: Some("dev.demo.app.ExpoWidgetsTarget".to_owned()),
                info_path: "Extensions/ExpoWidgetsTarget/Info.plist".to_owned(),
                resources: vec!["Resources/ExpoWidgets.bundle".to_owned()],
                entitlements_path: None,
            }]
        );
        assert_eq!(staged.app_resources, ["Resources/ExpoWidgets.bundle"]);
        assert!(!fixture.app_root.path().join("App.entitlements").exists());

        assert_eq!(
            fixture.staged("Sources/ExpoWidgetsTarget/index.swift"),
            WIDGET_SWIFT
        );
        assert_eq!(
            fixture.staged("Resources/ExpoWidgets.bundle/ExpoWidgetsLayoutRegistry.json"),
            "{\"widgets\":{}}\n"
        );
        let info = fixture.staged("Extensions/ExpoWidgetsTarget/Info.plist");
        for expected in ["Demo Widgets", "3.1", "XPC!", "17.0", "widgetkit-extension"] {
            assert!(info.contains(expected), "{expected}");
        }
        let entitlements = fixture.staged("Extensions/ExpoWidgetsTarget/Entitlements.plist");
        assert!(entitlements.contains("group.dev.demo.app"));
        assert_eq!(snapshot(&fixture.project()), before);
    }

    #[test]
    fn compiles_svg_images_into_the_extension_assets_car() {
        let mut fixture = widgets_fixture();
        fixture.env = mock_rasterizer_env(fixture.dir.path(), &["rsvg-convert"]).unwrap();
        let catalog = fixture
            .project()
            .join("ios/ExpoWidgetsTarget/Assets.xcassets");
        write_vector_imageset(&catalog, "WidgetIcon", "svg").unwrap();
        let staged = fixture.stage(&["ExpoModulesCore", "ExpoWidgets"]).unwrap();

        let car_path = "Extensions/ExpoWidgetsTarget/Resources/Assets.car";
        assert!(staged.manifests[0].resources.contains(&car_path.to_owned()));
        let car = fs::read(fixture.app_root.path().join(car_path)).unwrap();
        let summary = xdev_core::car::validate_car_bytes(&car).unwrap();
        assert_eq!((summary.facets, summary.renditions), (1, 3));
    }

    #[test]
    fn stages_principal_class_extensions_as_config_plugins_write_them() {
        let fixture = Fixture::new(&[
            Target::extension(
                "Share-with-Demo",
                &[
                    "Share-with-Demo/Share-with-Demo/ShareViewController.swift",
                    "Share-with-Demo/tone.aiff",
                    "../node_modules/expo-sharing/ios/Shared.swift",
                ],
                "PRODUCT_BUNDLE_IDENTIFIER = \"dev.demo.app.Share-with-Demo\"; \
                 INFOPLIST_FILE = \"$(SRCROOT)/Share-with-Demo/Info.plist\";",
            ),
            Target {
                name: "Clip",
                kind: "application.on-demand-install-capable",
                sources: &[],
                settings: "",
            },
        ]);
        fixture.write(
            "ios/Share-with-Demo/ShareViewController.swift",
            "import UIKit\nimport React\nclass ShareViewController: UIViewController {}\n",
        );
        fixture.write(
            "node_modules/expo-sharing/ios/Shared.swift",
            "import Foundation\n",
        );
        fixture.write_plist(
            "ios/Share-with-Demo/Info.plist",
            "<key>NSExtension</key><dict><key>NSExtensionPrincipalClass</key>\
             <string>$(PRODUCT_MODULE_NAME).ShareViewController</string></dict>",
        );
        // Left over from an earlier build of the same target.
        let stale = fixture
            .app_root
            .path()
            .join("Sources/Share_with_Demo/Old.swift");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "").unwrap();

        let staged = fixture.stage(&["ExpoWidgetsUnused"]).unwrap();
        assert_eq!(staged.targets.len(), 1);
        assert!(staged.targets[0].contains("dependencies: [\"React\"]"));
        assert!(
            staged.targets[0]
                .ends_with("linkerSettings: [.unsafeFlags([\"-Xlinker\", \"-ObjC\"])])")
        );
        assert!(!staged.targets[0].contains("-target"));
        assert_eq!(staged.manifests[0].product, "Share_with_Demo");
        assert_eq!(
            staged.manifests[0].bundle_id.as_deref(),
            Some("dev.demo.app.Share-with-Demo")
        );
        assert!(
            !fixture
                .app_root
                .path()
                .join("Extensions/Share_with_Demo/Entitlements.plist")
                .exists()
        );
        assert_eq!(staged.app_resources, Vec::<String>::new());
        let sources = list_dir(stale.parent().unwrap()).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(!stale.exists());
        assert!(
            fixture
                .staged("Extensions/Share_with_Demo/Info.plist")
                .contains("Share_with_Demo.ShareViewController")
        );
    }

    #[test]
    fn finds_the_app_groups_of_the_app() {
        let fixture = Fixture::new(&[]);
        let groups = |target| {
            let project = fixture.project();
            app_groups(
                &project,
                "Demo",
                "dev.renamed",
                BuildConfiguration::Debug,
                target,
            )
            .unwrap()
        };
        assert_eq!(groups(LinuxBuildTarget::DeviceArm64), Vec::<String>::new());

        fixture.write_plist(
            "ios/Demo/Demo.entitlements",
            "<key>com.apple.security.application-groups</key><array>\
             <string>group.$(PRODUCT_BUNDLE_IDENTIFIER)</string><string>group.b</string></array>",
        );
        for target in [
            LinuxBuildTarget::DeviceArm64,
            LinuxBuildTarget::SimulatorArm64,
        ] {
            assert_eq!(groups(target), ["group.dev.renamed", "group.b"]);
        }
    }

    #[test]
    fn device_programs_are_linked_without_entitlements() {
        let fixture = Fixture::new(&[]);
        let staged = fixture.stage(&[]).unwrap();
        assert_eq!(staged.app_linker_flags, Vec::<String>::new());

        let staged = fixture
            .stage_for(LinuxBuildTarget::SimulatorArm64, &[])
            .unwrap();
        let default = linked_entitlements(&staged.app_linker_flags);
        assert!(default.contains("<string>0000000000.dev.demo.app</string>"));
        assert!(!fixture.app_root.path().join("App.entitlements").exists());
    }

    /// One Objective-C extension with the entitlements of every simulator app, not those of its app.
    fn assert_objc_service_target(targets: &[String]) {
        let [service] = targets else {
            panic!("one extension");
        };
        let (target, flags) = service
            .split_once("linkerSettings: [.unsafeFlags(")
            .unwrap();
        assert_eq!(
            target,
            ".target(name: \"Service\", dependencies: [\"React\"], publicHeadersPath: \".\", "
        );
        let flags: Vec<String> = serde_json::from_str(flags.strip_suffix(")])").unwrap()).unwrap();
        assert_eq!(flags[..2], ["-Xlinker", "-ObjC"]);
        let service = linked_entitlements(&flags);
        assert!(service.contains("<string>0000000000.dev.demo.app.service</string>"));
        assert!(!service.contains("aps-environment"));
    }

    /// Reads the file that `flags` place in the `__TEXT,__entitlements` section.
    fn linked_entitlements(flags: &[String]) -> String {
        let start = flags.iter().position(|flag| flag == "-sectcreate").unwrap();
        let arguments: Vec<&str> = flags[start..]
            .iter()
            .map(String::as_str)
            .filter(|flag| *flag != "-Xlinker")
            .collect();
        assert_eq!(arguments[1..3], ["__TEXT", "__entitlements"]);
        fs::read_to_string(arguments[3]).unwrap()
    }

    #[test]
    fn stages_app_entitlements_and_rebases_identifiers() {
        let fixture = Fixture::new(&[Target::extension(
            "Service",
            &[],
            "PRODUCT_BUNDLE_IDENTIFIER = dev.demo.app.service; INFOPLIST_FILE = Service/Info.plist;",
        )]);
        fixture.write(
            "ios/Service/Nested/Service.m",
            "#import <React/RCTBridge.h>\n",
        );
        fixture.write("ios/Service/Service.h", "\n");
        fixture.write_plist("ios/Service/Info.plist", EXTENSION_PLIST);
        fixture.write_plist(
            "ios/Demo/Demo.entitlements",
            "<key>aps-environment</key><string>development</string>",
        );
        let project = XcodeProject::find(&fixture.project(), "Demo")
            .unwrap()
            .unwrap();
        let settings = project.settings(
            project.metadata.ios_extension_targets()[0],
            BuildConfiguration::Debug,
        );
        let mut context = ExtensionContext {
            project_dir: &fixture.project(),
            app_name: "Demo",
            app_bundle_id: "dev.renamed",
            app_deployment_target: "16.4",
            configuration: BuildConfiguration::Debug,
            target: LinuxBuildTarget::DeviceArm64,
            sdk_version: "",
            node_bin: &fixture.node,
            env: &fixture.env,
        };
        assert_eq!(
            extension_bundle_id(&project, &settings, "Service", &context),
            "dev.renamed.service"
        );
        context.app_bundle_id = "dev.demo.app";
        assert_eq!(
            extension_bundle_id(&project, &BuildSettings::default(), "My_Ext", &context),
            "dev.demo.app.My-Ext"
        );

        let target = LinuxBuildTarget::SimulatorX86_64;
        let staged = fixture.stage_for(target, &[]).unwrap();
        let entitlements = fixture.staged("App.entitlements");
        assert!(entitlements.contains("aps-environment"));
        assert!(entitlements.contains("0000000000.dev.demo.app"));
        assert_eq!(
            linked_entitlements(&staged.app_linker_flags),
            entitlements,
            "the program holds what the project asks for"
        );
        assert_objc_service_target(&staged.targets);
        assert!(
            fixture
                .app_root
                .path()
                .join("Sources/Service/Nested/Service.m")
                .is_file()
        );
        assert!(
            fixture
                .app_root
                .path()
                .join("Sources/Service/Service.h")
                .is_file()
        );
    }

    #[test]
    fn a_project_without_extensions_stays_as_it_was() {
        let fixture = Fixture::new(&[]);
        assert_eq!(
            fixture.stage(&["ExpoWidgets"]).unwrap(),
            StagedExtensions::default()
        );
        fs::remove_dir_all(fixture.project().join("ios")).unwrap();
        assert_eq!(fixture.stage(&[]).unwrap(), StagedExtensions::default());
    }

    #[test]
    fn incomplete_extensions_fail_with_the_target_name() {
        let settings = "INFOPLIST_FILE = Broken/Info.plist;";
        let error = |sources: &[&str], files: &[(&str, &str)], modules: &[&str]| {
            let fixture = Fixture::new(&[Target::extension("Broken", sources, settings)]);
            fixture.write_plist("ios/Broken/Info.plist", EXTENSION_PLIST);
            for (path, content) in files {
                fixture.write(path, content);
            }
            let err = fixture.stage(modules).unwrap_err();
            assert!(err.message().contains("`Broken`"), "{err}");
            err.message().to_owned()
        };
        assert!(error(&[], &[], &[]).contains("no source files"));
        assert!(error(&["Broken/Gone.swift"], &[], &[]).contains("Broken/Gone.swift"));
        let mixed = [("ios/Broken/a.swift", ""), ("ios/Broken/b.m", "")];
        assert!(error(&[], &mixed, &[]).contains("mixes Swift"));
        let widget = [("ios/Broken/a.swift", WIDGET_SWIFT)];
        assert!(error(&[], &widget, &[]).contains("imports ExpoWidgets"));
        assert!(error(&[], &widget, &["Broken"]).contains("same name"));
        let twice = [("ios/Broken/a.swift", ""), ("other/a.swift", "")];
        assert!(
            error(&["Broken/a.swift", "../other/a.swift"], &twice, &[])
                .contains("two source files")
        );
    }

    #[test]
    fn shared_frameworks_are_removed_from_extensions() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("Demo.app");
        let touch = |relative: &str| {
            let path = app.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        };
        assert_eq!(deduplicate_extension_frameworks(&app).unwrap(), 0);
        touch("Frameworks/React.framework/React");
        touch("Frameworks/libShared.dylib");
        touch("PlugIns/Share.appex/Share");
        touch("PlugIns/Share.appex/Frameworks/React.framework/React");
        touch("PlugIns/Share.appex/Frameworks/libShared.dylib");
        touch("PlugIns/Widgets.appex/Frameworks/React.framework/React");
        touch("PlugIns/Widgets.appex/Frameworks/Own.framework/Own");

        assert_eq!(deduplicate_extension_frameworks(&app).unwrap(), 3);
        assert!(!app.join("PlugIns/Share.appex/Frameworks").exists());
        assert!(app.join("PlugIns/Share.appex/Share").is_file());
        let widgets = app.join("PlugIns/Widgets.appex/Frameworks");
        assert_eq!(list_dir(&widgets).unwrap(), [widgets.join("Own.framework")]);
        assert!(app.join("Frameworks/React.framework/React").is_file());
        assert_eq!(deduplicate_extension_frameworks(&app).unwrap(), 0);
    }

    #[test]
    fn cached_apps_must_hold_exactly_the_declared_extensions() {
        let fixture = Fixture::new(&[
            Target::extension("Share-with-Demo", &[], ""),
            Target::extension("Watch", &[], "SDKROOT = watchos;"),
        ]);
        let cached = fixture.dir.path().join("cache/Demo.app");
        fs::create_dir_all(&cached).unwrap();
        let matches = || cache_matches_extensions(&fixture.project(), &cached);
        assert!(!matches());
        fs::create_dir_all(cached.join("PlugIns/Share_with_Demo.appex")).unwrap();
        assert!(matches());
        fs::create_dir_all(cached.join("PlugIns/Removed.appex")).unwrap();
        assert!(!matches());

        fs::remove_dir_all(cached.join("PlugIns")).unwrap();
        fixture.write_project(&[]);
        assert!(matches());
        fixture.write("ios/Demo.xcodeproj/project.pbxproj", "not a project");
        assert!(!matches());
    }

    #[test]
    fn compares_versions_and_reads_every_target_snippet() {
        assert!(version_key("17.0") > version_key("16.4"));
        assert!(version_key("9.3") < version_key("16"));
        assert_eq!(version_key("16"), version_key("16.0.0"));

        let snippets = [
            ".target(name: \"No-Deps\", sources: [\"native\"])".to_owned(),
            ".target(\n    name: \"Multi\",\n    dependencies: [])".to_owned(),
            "// comment".to_owned(),
        ];
        let known = known_modules(PackageModules {
            targets: &snippets,
            binaries: &BTreeMap::new(),
            swift_flags: &[],
        });
        assert_eq!(
            known,
            BTreeMap::from([
                ("Multi".to_owned(), "Multi".to_owned()),
                ("No_Deps".to_owned(), "No-Deps".to_owned()),
            ])
        );
    }

    #[test]
    fn embeds_staged_entitlements_in_the_app_and_its_extensions() {
        use crate::debug_symbols::tests::signable_macho;

        let dir = TempDir::new().unwrap();
        let app_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let app = app_root.path().join("xtool/Demo.app");
        let unsigned = signable_macho();
        for name in ["Widgets", "Share"] {
            let appex = app.join(format!("PlugIns/{name}.appex"));
            fs::create_dir_all(&appex).unwrap();
            fs::write(appex.join(name), &unsigned).unwrap();
            fs::write(
                appex.join("Info.plist"),
                format!(
                    "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key>\
                     <string>dev.demo.app.{name}</string></dict></plist>"
                ),
            )
            .unwrap();
        }
        fs::write(app.join("Demo"), &unsigned).unwrap();
        for (staged, group) in [
            ("App.entitlements", "group.of.app"),
            ("Extensions/Widgets/Entitlements.plist", "group.of.widgets"),
        ] {
            let plist = format!(
                "<plist version=\"1.0\"><dict><key>com.apple.security.application-groups</key>\
                 <array><string>{group}</string></array></dict></plist>"
            );
            app_root
                .write_if_changed(&app_root.path().join(staged), plist.as_bytes())
                .unwrap();
        }

        embed_staged_entitlements(&app_root, &app, "Demo", "dev.demo.app").unwrap();
        let signed = |path: &str| fs::read(app.join(path)).unwrap();
        let holds = |bytes: &[u8], text: &str| {
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        };
        let main = signed("Demo");
        assert!(holds(&main, "group.of.app") && holds(&main, "dev.demo.app\0"));
        let widgets = signed("PlugIns/Widgets.appex/Widgets");
        assert!(holds(&widgets, "group.of.widgets") && holds(&widgets, "dev.demo.app.Widgets\0"));
        assert_eq!(signed("PlugIns/Share.appex/Share"), unsigned);
    }

    #[test]
    fn resolves_extension_podfile_deps_and_case_compat_headers() {
        let fixture = Fixture::new(&[Target::extension(
            "NotificationServiceExtension",
            &["NotificationServiceExtension/NotificationService.m"],
            "PRODUCT_BUNDLE_IDENTIFIER = \"dev.demo.app.NotificationServiceExtension\"; \
             INFOPLIST_FILE = NotificationServiceExtension/Info.plist;",
        )]);
        fixture.write(
            "ios/NotificationServiceExtension/NotificationService.m",
            "#import <openssl/evp.h>\n#import <openssl/hmac.h>\n",
        );
        fixture.write_plist(
            "ios/NotificationServiceExtension/Info.plist",
            "<key>NSExtension</key><dict>\
             <key>NSExtensionPointIdentifier</key>\
             <string>com.apple.usernotifications.service</string></dict>",
        );
        fixture.write(
            "ios/Podfile",
            "target 'NotificationServiceExtension' do\n  pod 'OpenSSL-Universal'\nend\n",
        );

        let staged = fixture.stage(&[]).unwrap();
        assert!(
            staged
                .remote_packages
                .iter()
                .any(|pkg| pkg.contains("krzyzanowskim/OpenSSL-Package.git"))
        );
        let target = &staged.targets[0];
        assert!(
            target.contains(
                "dependencies: [.product(name: \"OpenSSL\", package: \"OpenSSL-Package\")]"
            ),
            "{target}"
        );
        assert!(target.contains("Headers/CaseCompat"), "{target}");
        assert_eq!(
            fixture
                .staged("Extensions/NotificationServiceExtension/Headers/CaseCompat/openssl/evp.h"),
            "#include <OpenSSL/evp.h>\n"
        );
        assert_eq!(
            fixture.staged(
                "Extensions/NotificationServiceExtension/Headers/CaseCompat/openssl/hmac.h"
            ),
            "#include <OpenSSL/hmac.h>\n"
        );
        fixture.write(
            "ios/Podfile",
            "target 'NotificationServiceExtension' do
              if ENV['DEBUG']
                pod 'DebugTools'
                pod 'MissingSDK'
              end
              pod 'OptionalSDK' unless ENV['CI']
              pod 'MissingSDK', '~> 1.2'
            end\n",
        );
        let err = fixture.stage(&[]).err().unwrap();
        assert_eq!(err.code(), ErrorCode::UnresolvedNativeDependency);
        assert!(
            err.message()
                .contains("NotificationServiceExtension requires MissingSDK (~> 1.2)")
        );
    }
}
