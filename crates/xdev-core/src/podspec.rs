//! Normalized CocoaPods `.podspec` schema, embedded Ruby `Pod::Spec` JSON stub, and target planner.
//!
//! Per ADR-002, pods without an upstream `spm.config.json` are evaluated on Linux using a tiny
//! embedded Ruby `Pod::Spec` stub emitting JSON rather than installing CocoaPods.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::{ErrorCode, XdevError};
use crate::glob::matches_glob;

/// Maximum JSON byte output accepted from evaluating a single `.podspec` (2 MiB).
pub const PODSPEC_JSON_BYTES_MAX: usize = 2 * 1024 * 1024;

/// Minimal Ruby `Pod::Spec` DSL stub that evaluates a `.podspec` and emits normalized JSON.
pub const RUBY_PODSPEC_STUB: &str = r"
require 'json'
require 'pathname'

module Kernel
  alias_method :xdev_orig_require, :require
  def require(name)
    return false if %w[colored2 cocoapods cocoapods-core xcodeproj].include?(name.to_s)
    xdev_orig_require(name)
  end
end

class String
  %i[red green yellow blue magenta cyan bold underline].each do |m|
    define_method(m) { self } unless method_defined?(m)
  end
end

def min_ios_version_supported; '16.0'; end
def get_folly_config
  { compiler_flags: '-DFOLLY_NO_CONFIG -DFOLLY_MOBILE=1 -DFOLLY_USE_LIBCPP=1 -DFOLLY_CFG_NO_COROUTINES=1' }
end
def add_dependency(spec, dep_name, *_args); spec.dependency(dep_name); end
def install_modules_dependencies(spec, new_arch_enabled: true)
  spec.dependency 'React-Core'
end
def use_native_modules!(*args); end
def use_frameworks!(*args); end

module Pod
  VERSION = '1.16.2'
  module UI
    def self.puts(*); end
    def self.warn(*); end
    def self.message(*); end
  end
  class Config
    def self.instance; @i ||= new; end
    def installation_root; Pathname.new(ENV['XDEV_POD_ROOT'] || Dir.pwd); end
    def project_pods_root; installation_root.join('Pods'); end
    def sandbox_root; project_pods_root; end
  end
  class PlatformProxy
    def initialize(spec); @s = spec; end
    def method_missing(m, *args, &blk)
      if m.to_s.end_with?('=')
        @s.send(m, *args) if @s.respond_to?(m)
      else
        @s.send(m, *args, &blk) if @s.respond_to?(m)
      end
    end
  end
  class Spec
    attr_accessor :name, :version, :swift_version, :header_dir, :requires_arc, :module_name
    def initialize(name = nil)
      @name = name
      @source_files = []
      @exclude_files = []
      @public_header_files = []
      @private_header_files = []
      @frameworks = []
      @libraries = []
      @compiler_flags = []
      @pod_target_xcconfig = {}
      @dependencies = []
      @resource_bundles = {}
      @subspecs = []
      @requires_arc = true
    end
    def self.new(name = nil)
      s = super(name)
      yield s if block_given?
      $xdev_last_spec = s
      s
    end
    def _arr(v); Array(v).flatten.compact.map(&:to_s); end
    def source_files=(v); @source_files.concat(_arr(v)); end
    def exclude_files=(v); @exclude_files.concat(_arr(v)); end
    def public_header_files=(v); @public_header_files.concat(_arr(v)); end
    def private_header_files=(v); @private_header_files.concat(_arr(v)); end
    def frameworks=(v); @frameworks.concat(_arr(v)); end
    def framework=(v); @frameworks.concat(_arr(v)); end
    def weak_frameworks=(v); @frameworks.concat(_arr(v)); end
    def libraries=(v); @libraries.concat(_arr(v)); end
    def library=(v); @libraries.concat(_arr(v)); end
    def compiler_flags=(v); @compiler_flags.concat(_arr(v)); end
    def pod_target_xcconfig=(v); @pod_target_xcconfig.merge!(v.transform_keys(&:to_s).transform_values(&:to_s)) if v.is_a?(Hash); end
    def resource_bundles=(v); @resource_bundles.merge!(v.transform_keys(&:to_s).transform_values { |a| _arr(a) }) if v.is_a?(Hash); end
    def dependency(dep_name, *_reqs); @dependencies << dep_name.to_s unless @dependencies.include?(dep_name.to_s); end
    def swift_versions=(v); @swift_version = _arr(v).last; end
    def ios; PlatformProxy.new(self); end
    def osx; PlatformProxy.new(Spec.new); end
    def tvos; PlatformProxy.new(Spec.new); end
    def visionos; PlatformProxy.new(Spec.new); end
    def test_spec(*); end
    def app_spec(*); end
    def subspec(sub_name)
      sub = Spec.allocate
      sub.send(:initialize, sub_name.to_s)
      yield sub if block_given?
      @subspecs << sub
    end
    def method_missing(*); nil; end
    def to_h
      {
        name: @name.to_s,
        version: @version&.to_s,
        module_name: @module_name&.to_s,
        swift_version: @swift_version&.to_s,
        header_dir: @header_dir&.to_s,
        source_files: @source_files.uniq,
        exclude_files: @exclude_files.uniq,
        public_header_files: @public_header_files.uniq,
        private_header_files: @private_header_files.uniq,
        frameworks: @frameworks.uniq,
        libraries: @libraries.uniq,
        compiler_flags: @compiler_flags.uniq,
        pod_target_xcconfig: @pod_target_xcconfig,
        dependencies: @dependencies.uniq,
        resource_bundles: @resource_bundles,
        subspecs: @subspecs.map(&:to_h)
      }
    end
  end
end

spec_path = File.expand_path(ARGV[0])
Dir.chdir(File.dirname(spec_path)) do
  eval(File.read(spec_path), binding, spec_path)
end
raise 'No Pod::Spec defined' unless $xdev_last_spec
STDOUT.write(JSON.generate($xdev_last_spec.to_h))
";

/// Normalized CocoaPods `.podspec` metadata returned by [`RUBY_PODSPEC_STUB`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PodSpec {
    /// Pod name (`s.name`).
    pub name: String,
    /// Optional pod version string (`s.version`).
    #[serde(default)]
    pub version: Option<String>,
    /// Optional explicit Clang/Swift module name (`s.module_name`).
    #[serde(default)]
    pub module_name: Option<String>,
    /// Swift language version (`s.swift_version` / `s.swift_versions`).
    #[serde(default)]
    pub swift_version: Option<String>,
    /// Optional CocoaPods header directory override (`s.header_dir`).
    #[serde(default)]
    pub header_dir: Option<String>,
    /// Source file globs (`s.source_files`).
    #[serde(default)]
    pub source_files: Vec<String>,
    /// Excluded file globs (`s.exclude_files`).
    #[serde(default)]
    pub exclude_files: Vec<String>,
    /// Public header globs (`s.public_header_files`).
    #[serde(default)]
    pub public_header_files: Vec<String>,
    /// Private header globs (`s.private_header_files`).
    #[serde(default)]
    pub private_header_files: Vec<String>,
    /// Linked Apple frameworks (`s.frameworks`).
    #[serde(default)]
    pub frameworks: Vec<String>,
    /// Linked system libraries (`s.libraries`).
    #[serde(default)]
    pub libraries: Vec<String>,
    /// Compiler flags (`s.compiler_flags`).
    #[serde(default)]
    pub compiler_flags: Vec<String>,
    /// Key-value `pod_target_xcconfig` entries.
    #[serde(default)]
    pub pod_target_xcconfig: BTreeMap<String, String>,
    /// Pod dependency names (`s.dependency`).
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Resource bundle globs (`s.resource_bundles`).
    #[serde(default)]
    pub resource_bundles: BTreeMap<String, Vec<String>>,
    /// Nested subspecs (`s.subspec`).
    #[serde(default)]
    pub subspecs: Vec<PodSpec>,
}

/// Kind of SwiftPM target derived automatically from a [`PodSpec`] and its matched files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivedTargetKind {
    /// Pure Swift target (may read a bridging modulemap over non-C++ ObjC headers).
    Swift,
    /// Objective-C / Objective-C++ / C / C++ target.
    ObjcCxx,
    /// Assembly target (`*.S`).
    Assembly,
}

/// Single planned SwiftPM target derived from a [`PodSpec`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DerivedPodTarget {
    /// Target name inside generated `Package.swift`.
    pub name: String,
    /// Target language kind.
    pub kind: DerivedTargetKind,
    /// Relative source files assigned to this target.
    pub sources: Vec<String>,
    /// Relative header files visible to this target.
    pub headers: Vec<String>,
    /// Sibling target dependencies inside the same pod (for example ObjC depending on Swift).
    pub internal_dependencies: Vec<String>,
}

/// Parses JSON emitted by [`RUBY_PODSPEC_STUB`] into a [`PodSpec`].
///
/// # Errors
///
/// Returns [`XdevError`] when the payload exceeds [`PODSPEC_JSON_BYTES_MAX`] or is invalid JSON.
pub fn parse_podspec_json(bytes: &[u8]) -> Result<PodSpec, XdevError> {
    if bytes.len() > PODSPEC_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("podspec JSON exceeds {PODSPEC_JSON_BYTES_MAX} bytes"),
        ));
    }
    let spec: PodSpec = serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid podspec JSON: {err}"),
        )
    })?;
    if spec.name.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "podspec did not define a non-empty `s.name`",
        ));
    }
    Ok(spec)
}

/// Evaluates a `.podspec` file on disk using system `ruby` and [`RUBY_PODSPEC_STUB`].
///
/// Pass `ios_dir` (the project's `ios/` directory containing `Podfile`) when available so
/// podspecs querying `Pod::Config.instance.installation_root` resolve paths accurately.
///
/// # Errors
///
/// Returns [`XdevError`] when `ruby` is unavailable, evaluation exits non-zero, or output is
/// oversized or malformed JSON.
pub fn evaluate_podspec_with_ruby(
    podspec_path: &Path,
    ios_dir: Option<&Path>,
) -> Result<PodSpec, XdevError> {
    if !podspec_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("podspec not found: {}", podspec_path.display()),
        ));
    }
    let mut cmd = Command::new("ruby");
    cmd.arg("-e")
        .arg(RUBY_PODSPEC_STUB)
        .arg("--")
        .arg(podspec_path)
        .stdin(Stdio::null());
    if let Some(root) = ios_dir {
        cmd.env("XDEV_POD_ROOT", root);
    }
    let output = cmd.output().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!(
                "failed running ruby to evaluate {}: {err}",
                podspec_path.display()
            ),
        )
        .with_hint("install system ruby (e.g. `sudo apt install ruby`) for legacy .podspec pods")
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "podspec evaluation failed for {}: {}",
                podspec_path.display(),
                stderr.trim()
            ),
        ));
    }
    parse_podspec_json(&output.stdout)
}

/// Filters relative package files against `source_files` and `exclude_files`, then splits mixed
/// Swift / Objective-C / Assembly pods into clean SwiftPM targets (ADR-002).
#[must_use]
pub fn plan_targets_from_podspec(
    spec: &PodSpec,
    relative_files: &[String],
) -> Vec<DerivedPodTarget> {
    let mut all_source_globs = spec.source_files.clone();
    let mut all_exclude_globs = spec.exclude_files.clone();
    for sub in &spec.subspecs {
        all_source_globs.extend(sub.source_files.iter().cloned());
        all_exclude_globs.extend(sub.exclude_files.iter().cloned());
    }

    let mut swift_sources = Vec::new();
    let mut objc_cxx_sources = Vec::new();
    let mut asm_sources = Vec::new();
    let mut headers = Vec::new();

    for rel in relative_files {
        let included = all_source_globs.iter().any(|g| matches_glob(rel, g));
        let excluded = all_exclude_globs.iter().any(|g| matches_glob(rel, g));
        if !included || excluded {
            continue;
        }
        classify_source_file(
            rel,
            &mut swift_sources,
            &mut objc_cxx_sources,
            &mut asm_sources,
            &mut headers,
        );
    }

    build_derived_targets(
        &spec.name,
        swift_sources,
        objc_cxx_sources,
        asm_sources,
        headers,
    )
}

fn classify_source_file(
    rel: &str,
    swift_sources: &mut Vec<String>,
    objc_cxx_sources: &mut Vec<String>,
    asm_sources: &mut Vec<String>,
    headers: &mut Vec<String>,
) {
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("swift") => swift_sources.push(rel.to_owned()),
        Some("h" | "hpp") => headers.push(rel.to_owned()),
        Some("s") => asm_sources.push(rel.to_owned()),
        Some("m" | "mm" | "c" | "cpp" | "cc") => objc_cxx_sources.push(rel.to_owned()),
        _ => {}
    }
}

fn build_derived_targets(
    pod_name: &str,
    swift_sources: Vec<String>,
    objc_cxx_sources: Vec<String>,
    asm_sources: Vec<String>,
    headers: Vec<String>,
) -> Vec<DerivedPodTarget> {
    let mut targets = Vec::new();
    let mut objc_deps = Vec::new();

    if !asm_sources.is_empty() {
        let asm_name = format!("{pod_name}_Assembly");
        objc_deps.push(asm_name.clone());
        targets.push(DerivedPodTarget {
            name: asm_name,
            kind: DerivedTargetKind::Assembly,
            sources: asm_sources,
            headers: Vec::new(),
            internal_dependencies: Vec::new(),
        });
    }

    let is_mixed = !swift_sources.is_empty() && !objc_cxx_sources.is_empty();
    if !swift_sources.is_empty() {
        let swift_name = if is_mixed {
            format!("{pod_name}Swift")
        } else {
            pod_name.to_owned()
        };
        if is_mixed {
            objc_deps.push(swift_name.clone());
        }
        targets.push(DerivedPodTarget {
            name: swift_name,
            kind: DerivedTargetKind::Swift,
            sources: swift_sources,
            headers: headers.clone(),
            internal_dependencies: Vec::new(),
        });
    }

    if !objc_cxx_sources.is_empty() {
        targets.push(DerivedPodTarget {
            name: pod_name.to_owned(),
            kind: DerivedTargetKind::ObjcCxx,
            sources: objc_cxx_sources,
            headers,
            internal_dependencies: objc_deps,
        });
    }

    targets
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn evaluates_realistic_mixed_podspec_with_ruby_stub() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name": "demo-pod", "version": "1.2.3"}"#,
        )
        .unwrap();
        let podspec = dir.path().join("DemoPod.podspec");
        fs::write(
            &podspec,
            r"
require 'json'
package = JSON.parse(File.read(File.join(__dir__, 'package.json')))
Pod::Spec.new do |s|
  s.name = 'DemoPod'
  s.version = package['version']
  s.swift_version = '5.9'
  s.source_files = 'ios/**/*.{h,m,mm,swift}'
  s.exclude_files = 'ios/Tests/**'
  s.frameworks = ['Foundation', 'UIKit', 'WebKit']
  s.libraries = 'z'
  s.compiler_flags = '-DFOO=1'
  s.pod_target_xcconfig = { 'DEFINES_MODULE' => 'YES' }
  install_modules_dependencies(s)
end
",
        )
        .unwrap();

        let parsed = evaluate_podspec_with_ruby(&podspec, Some(dir.path())).unwrap();
        assert_eq!(parsed.name, "DemoPod");
        assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
        assert_eq!(parsed.swift_version.as_deref(), Some("5.9"));
        assert_eq!(parsed.source_files, vec!["ios/**/*.{h,m,mm,swift}"]);
        assert_eq!(parsed.exclude_files, vec!["ios/Tests/**"]);
        assert_eq!(parsed.frameworks, vec!["Foundation", "UIKit", "WebKit"]);
        assert_eq!(parsed.libraries, vec!["z"]);
        assert!(parsed.dependencies.contains(&"React-Core".to_owned()));

        let files = vec![
            "ios/View.swift".to_owned(),
            "ios/Bridge.h".to_owned(),
            "ios/Bridge.mm".to_owned(),
            "ios/Tests/ViewTests.swift".to_owned(),
        ];
        let plan = plan_targets_from_podspec(&parsed, &files);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].name, "DemoPodSwift");
        assert_eq!(plan[0].kind, DerivedTargetKind::Swift);
        assert_eq!(plan[1].name, "DemoPod");
        assert_eq!(plan[1].kind, DerivedTargetKind::ObjcCxx);
        assert_eq!(plan[1].internal_dependencies, vec!["DemoPodSwift"]);
    }

    #[test]
    fn rejects_podspec_without_name_or_missing_file() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("Missing.podspec");
        assert_eq!(
            evaluate_podspec_with_ruby(&missing, None)
                .unwrap_err()
                .code(),
            ErrorCode::ProjectNotFound
        );
        assert_eq!(
            parse_podspec_json(br#"{"name": ""}"#).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }
}
