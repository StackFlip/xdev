//! Normalized CocoaPods `.podspec` schema, declarative parser, lockfile cache, and Ruby fallback.
//!
//! Per ADR-002, `.podspec.json`, `.xdev/podspecs.lock.json`, and declarative pure-Rust parsing are
//! attempted before falling back to an explicit Ruby `Pod::Spec` stub.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserializer;
use sha2::{Digest, Sha256};

use crate::error::{ErrorCode, XdevError};
use crate::glob::matches_glob;

/// Maximum JSON byte output accepted from evaluating a single `.podspec` (2 MiB).
pub const PODSPEC_JSON_BYTES_MAX: usize = 2 * 1024 * 1024;
/// Maximum lockfile cache size read from `.xdev/podspecs.lock.json` (16 MiB).
const PODSPEC_CACHE_BYTES_MAX: u64 = 16 * 1024 * 1024;
/// Maximum byte output captured from Ruby stderr on failure (64 KiB).
const PODSPEC_STDERR_BYTES_MAX: usize = 64 * 1024;
/// Wall-clock deadline for Ruby `.podspec` evaluation (allows binary xcframework downloads).
const RUBY_EVAL_TIMEOUT: Duration = Duration::from_secs(600);
/// Schema version mixed into `.xdev/podspecs.lock.json` companion hashes.
const PODSPEC_LOCK_SCHEMA: u32 = 5;

/// Minimal Ruby `Pod::Spec` DSL stub that evaluates a `.podspec` and emits normalized JSON.
pub const RUBY_PODSPEC_STUB: &str = r"
require 'json'
require 'pathname'

ENV['RCT_NEW_ARCH_ENABLED'] ||= '1'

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
def add_dependency(spec, dep_name, *args); spec.dependency(dep_name, *args); end
def install_modules_dependencies(spec, *_args, **_kwargs)
  spec.dependency 'React-Core'
end
def use_native_modules!(*_args); end
def use_frameworks!(*_args); end

class SPMManager
  def dependency(spec, url:, requirement: nil, products: [])
    return unless spec.respond_to?(:_add_spm_dependency)
    spec._add_spm_dependency(url, requirement, products)
  end
end
SPM = SPMManager.new unless defined?(SPM)
def spm_dependency(spec, url:, requirement: nil, products: [])
  SPM.dependency(spec, url: url, requirement: requirement, products: products)
end

module Pod
  VERSION = '1.16.2'
  module UI
    def self.puts(*); end
    def self.warn(*); end
    def self.message(*); end
    def self.titled_section(*); yield if block_given?; end
  end
  class Config
    def self.instance; @i ||= new; end
    def installation_root; Pathname.new(ENV['XDEV_POD_ROOT'] || Dir.pwd); end
    def project_root; installation_root; end
    def project_pods_root; installation_root.join('Pods'); end
    def sandbox_root; project_pods_root; end
  end
  class PlatformProxy
    def initialize(spec, additive: false)
      @s = spec
      @additive = additive
    end
    def method_missing(m, *args, &blk)
      ms = m.to_s
      if @additive && ms.end_with?('=')
        add_m = '_add_' + ms.delete_suffix('=')
        return @s.send(add_m, *args) if @s.respond_to?(add_m)
      end
      @s.send(m, *args, &blk) if @s.respond_to?(m)
    end
  end
  class Spec
    attr_accessor :name, :version, :swift_version, :header_dir, :header_mappings_dir, :requires_arc, :module_name
    attr_reader :attributes_hash
    def initialize(name = nil)
      @name = name
      @source_files = []
      @exclude_files = []
      @public_header_files = []
      @private_header_files = []
      @project_header_files = []
      @frameworks = []
      @libraries = []
      @compiler_flags = []
      @vendored_frameworks = []
      @vendored_libraries = []
      @resources = []
      @default_subspecs = []
      @pod_target_xcconfig = {}
      @xcconfig = {}
      @user_target_xcconfig = {}
      @dependencies = []
      @dependency_requirements = {}
      @spm_dependencies = []
      @resource_bundles = {}
      @subspecs = []
      @requires_arc = true
      @attributes_hash = {}
    end
    def self.new(name = nil)
      s = super(name)
      yield s if block_given?
      $xdev_last_spec = s
      s
    end
    def _arr(v); Array(v).flatten.compact.map(&:to_s); end
    def _set_list(ivar, key, v)
      arr = _arr(v)
      instance_variable_set(ivar, arr)
      @attributes_hash[key] = arr.dup
    end
    def _add_list(ivar, key, v)
      cur = instance_variable_get(ivar)
      cur.concat(_arr(v))
      @attributes_hash[key] = cur.dup
    end
    def source_files=(v); _set_list(:@source_files, 'source_files', v); end
    def _add_source_files(v); _add_list(:@source_files, 'source_files', v); end
    def exclude_files=(v); _set_list(:@exclude_files, 'exclude_files', v); end
    def _add_exclude_files(v); _add_list(:@exclude_files, 'exclude_files', v); end
    def public_header_files=(v); _set_list(:@public_header_files, 'public_header_files', v); end
    def _add_public_header_files(v); _add_list(:@public_header_files, 'public_header_files', v); end
    def private_header_files=(v); _set_list(:@private_header_files, 'private_header_files', v); end
    def _add_private_header_files(v); _add_list(:@private_header_files, 'private_header_files', v); end
    def project_header_files=(v); _set_list(:@project_header_files, 'project_header_files', v); end
    def _add_project_header_files(v); _add_list(:@project_header_files, 'project_header_files', v); end
    def frameworks=(v); _set_list(:@frameworks, 'frameworks', v); end
    def _add_frameworks(v); _add_list(:@frameworks, 'frameworks', v); end
    def framework=(v); _add_list(:@frameworks, 'frameworks', v); end
    def weak_frameworks=(v); _add_list(:@frameworks, 'frameworks', v); end
    def weak_framework=(v); _add_list(:@frameworks, 'frameworks', v); end
    def libraries=(v); _set_list(:@libraries, 'libraries', v); end
    def _add_libraries(v); _add_list(:@libraries, 'libraries', v); end
    def library=(v); _add_list(:@libraries, 'libraries', v); end
    def compiler_flags=(v); _set_list(:@compiler_flags, 'compiler_flags', v); end
    def _add_compiler_flags(v); _add_list(:@compiler_flags, 'compiler_flags', v); end
    def vendored_frameworks=(v); _set_list(:@vendored_frameworks, 'vendored_frameworks', v); end
    def _add_vendored_frameworks(v); _add_list(:@vendored_frameworks, 'vendored_frameworks', v); end
    def vendored_framework=(v); _add_list(:@vendored_frameworks, 'vendored_frameworks', v); end
    def vendored_libraries=(v); _set_list(:@vendored_libraries, 'vendored_libraries', v); end
    def _add_vendored_libraries(v); _add_list(:@vendored_libraries, 'vendored_libraries', v); end
    def vendored_library=(v); _add_list(:@vendored_libraries, 'vendored_libraries', v); end
    def resources=(v); _set_list(:@resources, 'resources', v); end
    def _add_resources(v); _add_list(:@resources, 'resources', v); end
    def resource=(v); _add_list(:@resources, 'resources', v); end
    def default_subspecs=(v); _set_list(:@default_subspecs, 'default_subspecs', v); end
    def default_subspec=(v); _add_list(:@default_subspecs, 'default_subspecs', v); end
    def _norm_xcconfig(v)
      return {} unless v.is_a?(Hash)
      v.each_with_object({}) do |(k, val), acc|
        acc[k.to_s] = val.is_a?(Array) ? val.flatten.compact.map(&:to_s).join(' ') : val.to_s
      end
    end
    def pod_target_xcconfig=(v)
      return unless v.is_a?(Hash)
      @pod_target_xcconfig = _norm_xcconfig(v)
      @attributes_hash['pod_target_xcconfig'] = @pod_target_xcconfig.dup
    end
    def _add_pod_target_xcconfig(v)
      return unless v.is_a?(Hash)
      @pod_target_xcconfig.merge!(_norm_xcconfig(v))
      @attributes_hash['pod_target_xcconfig'] = @pod_target_xcconfig.dup
    end
    def xcconfig=(v)
      return unless v.is_a?(Hash)
      @xcconfig = _norm_xcconfig(v)
      @attributes_hash['xcconfig'] = @xcconfig.dup
    end
    def _add_xcconfig(v)
      return unless v.is_a?(Hash)
      @xcconfig.merge!(_norm_xcconfig(v))
      @attributes_hash['xcconfig'] = @xcconfig.dup
    end
    def user_target_xcconfig=(v)
      return unless v.is_a?(Hash)
      @user_target_xcconfig = _norm_xcconfig(v)
      @attributes_hash['user_target_xcconfig'] = @user_target_xcconfig.dup
    end
    def _add_user_target_xcconfig(v)
      return unless v.is_a?(Hash)
      @user_target_xcconfig.merge!(_norm_xcconfig(v))
      @attributes_hash['user_target_xcconfig'] = @user_target_xcconfig.dup
    end
    def resource_bundles=(v)
      return unless v.is_a?(Hash)
      @resource_bundles.merge!(v.transform_keys(&:to_s).transform_values { |a| _arr(a) })
      @attributes_hash['resource_bundles'] = @resource_bundles.dup
    end
    def dependency(dep_name, *reqs)
      name = dep_name.to_s
      @dependencies << name unless @dependencies.include?(name)
      cleaned = _arr(reqs).map(&:strip).reject(&:empty?)
      unless cleaned.empty?
        bucket = (@dependency_requirements[name] ||= [])
        cleaned.each { |r| bucket << r unless bucket.include?(r) }
      end
    end
    def _norm_spm_requirement(req)
      return nil unless req.is_a?(Hash)
      req.each_with_object({}) do |(k, v), acc|
        acc[k.to_s] = v.to_s unless v.nil?
      end
    end
    def _add_spm_dependency(url, requirement, products)
      entry = {
        url: url.to_s,
        requirement: _norm_spm_requirement(requirement),
        products: _arr(products).uniq
      }
      @spm_dependencies << entry unless @spm_dependencies.include?(entry)
    end
    def swift_versions=(v); @swift_version = _arr(v).last; end
    def _discard_proxy
      dummy = Spec.allocate
      dummy.send(:initialize)
      PlatformProxy.new(dummy, additive: false)
    end
    def ios; PlatformProxy.new(self, additive: true); end
    def osx; _discard_proxy; end
    def tvos; _discard_proxy; end
    def visionos; _discard_proxy; end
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
        header_mappings_dir: @header_mappings_dir&.to_s,
        source_files: @source_files.uniq,
        exclude_files: @exclude_files.uniq,
        public_header_files: @public_header_files.uniq,
        private_header_files: @private_header_files.uniq,
        project_header_files: @project_header_files.uniq,
        frameworks: @frameworks.uniq,
        libraries: @libraries.uniq,
        compiler_flags: @compiler_flags.uniq,
        vendored_frameworks: @vendored_frameworks.uniq,
        vendored_libraries: @vendored_libraries.uniq,
        resources: @resources.uniq,
        default_subspecs: @default_subspecs.uniq,
        pod_target_xcconfig: @pod_target_xcconfig,
        xcconfig: @xcconfig,
        user_target_xcconfig: @user_target_xcconfig,
        dependencies: @dependencies.uniq,
        dependency_requirements: @dependency_requirements,
        spm_dependencies: @spm_dependencies,
        resource_bundles: @resource_bundles,
        subspecs: @subspecs.map(&:to_h)
      }
    end
  end
end

spec_path = File.expand_path(ARGV[0])
xdev_orig_stdout = STDOUT.dup
STDOUT.reopen(STDERR)
$stdout = STDERR
begin
  Dir.chdir(File.dirname(spec_path)) do
    eval(File.read(spec_path), binding, spec_path)
  end
ensure
  STDERR.flush
  STDOUT.reopen(xdev_orig_stdout)
  $stdout = STDOUT
  xdev_orig_stdout.close
end
raise 'No Pod::Spec defined' unless $xdev_last_spec
STDOUT.write(JSON.generate($xdev_last_spec.to_h))
STDOUT.flush
";

fn de_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
        Null,
    }
    Ok(
        match <OneOrMany as serde::Deserialize>::deserialize(deserializer)? {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
            OneOrMany::Null => Vec::new(),
        },
    )
}

fn de_dependencies<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum DepFormat {
        List(Vec<String>),
        Map(BTreeMap<String, serde_json::Value>),
        Null,
    }
    Ok(
        match <DepFormat as serde::Deserialize>::deserialize(deserializer)? {
            DepFormat::List(v) => v,
            DepFormat::Map(m) => m.into_keys().collect(),
            DepFormat::Null => Vec::new(),
        },
    )
}

fn de_resource_bundles<'de, D>(deserializer: D) -> Result<BTreeMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    let raw =
        <Option<BTreeMap<String, OneOrMany>> as serde::Deserialize>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(map) = raw {
        for (k, v) in map {
            let list = match v {
                OneOrMany::One(s) => vec![s],
                OneOrMany::Many(arr) => arr,
            };
            out.insert(k, list);
        }
    }
    Ok(out)
}

fn de_xcconfig<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    fn stringify_val(val: &serde_json::Value) -> String {
        match val {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(arr) => {
                arr.iter().map(stringify_val).collect::<Vec<_>>().join(" ")
            }
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Null => String::new(),
            serde_json::Value::Object(_) => val.to_string(),
        }
    }
    let raw = <Option<BTreeMap<String, serde_json::Value>> as serde::Deserialize>::deserialize(
        deserializer,
    )?;
    let mut out = BTreeMap::new();
    if let Some(map) = raw {
        for (k, v) in map {
            out.insert(k, stringify_val(&v));
        }
    }
    Ok(out)
}

/// Version or ref constraint passed to React Native's `spm_dependency`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PodspecSpmRequirement {
    /// Constraint kind (`exactVersion`, `upToNextMajorVersion`, `upToNextMinorVersion`, `versionRange`, `branch`, `revision`).
    #[serde(default)]
    pub kind: String,
    /// Exact version string (`kind == "exactVersion"`).
    #[serde(default)]
    pub version: Option<String>,
    /// Minimum version constraint (`upToNextMajorVersion`, `upToNextMinorVersion`, `versionRange`).
    #[serde(default, rename = "minimumVersion", alias = "minimum_version")]
    pub minimum_version: Option<String>,
    /// Maximum version constraint (`kind == "versionRange"`).
    #[serde(default, rename = "maximumVersion", alias = "maximum_version")]
    pub maximum_version: Option<String>,
    /// Git branch name (`kind == "branch"`).
    #[serde(default)]
    pub branch: Option<String>,
    /// Git commit revision (`kind == "revision"`).
    #[serde(default)]
    pub revision: Option<String>,
}

/// Swift package dependency declared inside a `.podspec` via `spm_dependency`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PodspecSpmDependency {
    /// Repository URL or local SwiftPM package path.
    pub url: String,
    /// Optional version, branch, or revision requirement hash.
    #[serde(default)]
    pub requirement: Option<PodspecSpmRequirement>,
    /// SwiftPM product names required from the package.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub products: Vec<String>,
}

/// Normalized CocoaPods `.podspec` metadata returned by [`RUBY_PODSPEC_STUB`] or JSON/declarative parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PodSpec {
    /// Pod name (`s.name`).
    #[serde(default)]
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
    /// Optional CocoaPods header directory root to preserve (`s.header_mappings_dir`).
    #[serde(default)]
    pub header_mappings_dir: Option<String>,
    /// Source file globs (`s.source_files`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub source_files: Vec<String>,
    /// Excluded file globs (`s.exclude_files`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub exclude_files: Vec<String>,
    /// Public header globs (`s.public_header_files`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub public_header_files: Vec<String>,
    /// Private header globs (`s.private_header_files`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub private_header_files: Vec<String>,
    /// Project-internal header globs (`s.project_header_files`), excluded from public module headers.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub project_header_files: Vec<String>,
    /// Linked Apple frameworks (`s.frameworks`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub frameworks: Vec<String>,
    /// Linked system libraries (`s.libraries`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub libraries: Vec<String>,
    /// Compiler flags (`s.compiler_flags`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub compiler_flags: Vec<String>,
    /// Vendored `.xcframework` / `.framework` paths (`s.vendored_frameworks`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub vendored_frameworks: Vec<String>,
    /// Vendored static libraries (`s.vendored_libraries`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub vendored_libraries: Vec<String>,
    /// Loose resources (`s.resources`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub resources: Vec<String>,
    /// Default subspec filter (`s.default_subspecs`).
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub default_subspecs: Vec<String>,
    /// Key-value `pod_target_xcconfig` entries.
    #[serde(default, deserialize_with = "de_xcconfig")]
    pub pod_target_xcconfig: BTreeMap<String, String>,
    /// Pod dependency names (`s.dependency`).
    #[serde(default, deserialize_with = "de_dependencies")]
    pub dependencies: Vec<String>,
    /// Optional CocoaPods version requirement strings keyed by pod dependency name (`s.dependency`).
    #[serde(default, deserialize_with = "de_resource_bundles")]
    pub dependency_requirements: BTreeMap<String, Vec<String>>,
    /// Swift package dependencies (`spm_dependency`).
    #[serde(default)]
    pub spm_dependencies: Vec<PodspecSpmDependency>,
    /// Resource bundle globs (`s.resource_bundles`).
    #[serde(default, deserialize_with = "de_resource_bundles")]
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
    /// Per-subspec compiler flags when isolated from the parent pod (for example `-fno-objc-arc`
    /// or `-x objective-c++` subspecs such as `expo-dev-launcher/Unsafe`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isolated_compiler_flags: Vec<String>,
}

fn de_dep_map_requirements<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
        Null,
    }
    let mut out = BTreeMap::new();
    let raw = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    if let serde_json::Value::Object(map) = raw {
        for (k, v) in map {
            let parsed: OneOrMany = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
            let list = match parsed {
                OneOrMany::One(s) => vec![s],
                OneOrMany::Many(arr) => arr,
                OneOrMany::Null => Vec::new(),
            };
            let reqs: Vec<String> = list
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            if !reqs.is_empty() {
                out.insert(k, reqs);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct LegacyXcconfigFields {
    #[serde(default, deserialize_with = "de_xcconfig")]
    xcconfig: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "de_xcconfig")]
    user_target_xcconfig: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "de_dep_map_requirements")]
    dependencies: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    subspecs: Vec<LegacyXcconfigFields>,
}

fn merge_legacy_xcconfig(spec: &mut PodSpec, legacy: &LegacyXcconfigFields) {
    for (k, v) in &legacy.xcconfig {
        spec.pod_target_xcconfig
            .entry(k.clone())
            .or_insert_with(|| v.clone());
    }
    for (k, v) in &legacy.user_target_xcconfig {
        spec.pod_target_xcconfig
            .entry(k.clone())
            .or_insert_with(|| v.clone());
    }
    for (dep, reqs) in &legacy.dependencies {
        if !reqs.is_empty() {
            spec.dependency_requirements
                .entry(dep.clone())
                .or_insert_with(|| reqs.clone());
        }
    }
    for (sub_spec, sub_legacy) in spec.subspecs.iter_mut().zip(&legacy.subspecs) {
        merge_legacy_xcconfig(sub_spec, sub_legacy);
    }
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
    let mut spec: PodSpec = serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid podspec JSON: {err}"),
        )
    })?;
    if let Ok(legacy) = serde_json::from_slice::<LegacyXcconfigFields>(bytes) {
        merge_legacy_xcconfig(&mut spec, &legacy);
    }
    if spec.name.is_empty() {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "podspec did not define a non-empty `s.name`",
        ));
    }
    Ok(spec)
}

/// Explicit inputs for 4-tier podspec evaluation and lockfile caching.
#[derive(Debug, Clone, Copy, Default)]
pub struct PodspecResolveContext<'a> {
    /// Optional writable cache directory storing `podspecs.lock.json` (`build_root` when set).
    pub cache_dir: Option<&'a Path>,
    /// Optional app project root containing `.xdev/podspecs.lock.json`.
    pub project_dir: Option<&'a Path>,
    /// Optional `ios/` directory containing `Podfile`.
    pub ios_dir: Option<&'a Path>,
    /// Explicit path to system `ruby` used only as Tier-4 fallback.
    pub ruby_bin: Option<&'a Path>,
    /// Optional sorted/serialized environment variables affecting podspec evaluation
    /// (`RCT_NEW_ARCH_ENABLED`, `USE_FRAMEWORKS`, React Native version).
    pub env_fingerprint: Option<&'a str>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
struct PodspecLockFile {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, PodspecLockEntry>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
struct PodspecLockEntry {
    input_sha256: String,
    companion_sha256: String,
    spec: PodSpec,
}

/// Resolves a `.podspec` (or `.podspec.json`) through four offline-first tiers:
/// 1. Sibling `.podspec.json`
/// 2. `.xdev/podspecs.lock.json` validated by podspec + companion SHA-256
/// 3. Strict fail-closed pure-Rust declarative podspec parser
/// 4. Explicit `ruby` fallback executing [`RUBY_PODSPEC_STUB`] (and updating the lock cache)
///
/// # Errors
///
/// Returns [`XdevError`] when the podspec file is missing, non-declarative without Ruby, or
/// evaluation produces invalid metadata.
pub fn resolve_podspec(
    podspec_path: &Path,
    ctx: &PodspecResolveContext<'_>,
) -> Result<PodSpec, XdevError> {
    ctx.with_resolver(|resolver| resolver.resolve(podspec_path))
}

/// Lock snapshots and pending updates for one resolution pass.
#[derive(Debug)]
pub struct PodspecResolver<'a> {
    ctx: PodspecResolveContext<'a>,
    cache: Option<PodspecLockFile>,
    project: Option<PodspecLockFile>,
    pending: BTreeMap<String, PodspecLockEntry>,
    pending_bytes: u64,
}

impl<'a> PodspecResolveContext<'a> {
    /// Share lock snapshots across a pass and publish completed evaluations even on error.
    ///
    /// # Errors
    ///
    /// Returns the pass error, or the write error if the pass succeeded.
    pub fn with_resolver<T>(
        self,
        run: impl FnOnce(&mut PodspecResolver<'a>) -> Result<T, XdevError>,
    ) -> Result<T, XdevError> {
        let mut resolver = PodspecResolver {
            ctx: self,
            cache: None,
            project: None,
            pending: BTreeMap::new(),
            pending_bytes: 0,
        };
        let result = run(&mut resolver);
        let flush = resolver.flush();
        let value = result?;
        flush?;
        Ok(value)
    }
}

impl PodspecResolver<'_> {
    /// Resolve one podspec, rechecking its input and companion hashes on every lookup.
    ///
    /// # Errors
    ///
    /// Returns the same evaluation errors as [`resolve_podspec`].
    pub fn resolve(&mut self, podspec_path: &Path) -> Result<PodSpec, XdevError> {
        let ctx = self.ctx;
        if !podspec_path.is_file() {
            return Err(XdevError::new(
                ErrorCode::ProjectNotFound,
                format!("podspec not found: {}", podspec_path.display()),
            ));
        }
        if let Some(json_path) = find_podspec_json_tier(podspec_path) {
            let bytes = read_bounded_bytes(&json_path, PODSPEC_JSON_BYTES_MAX as u64)?;
            return parse_podspec_json(&bytes);
        }

        let key = cache_key_for_podspec(podspec_path, ctx.project_dir);
        let (spec_hash, comp_hash) =
            hash_podspec_and_companions(podspec_path, ctx.ios_dir, ctx.env_fingerprint)?;
        if let Some(cached) = self.lookup(&key, &spec_hash, &comp_hash)? {
            return Ok(cached);
        }

        let source =
            fs::read_to_string(podspec_path).map_err(|err| XdevError::io(podspec_path, &err))?;
        let pkg_ver = read_sibling_package_version(podspec_path);
        if let Some(parsed) = try_parse_declarative_podspec(&source, pkg_ver.as_deref()) {
            self.store(key, spec_hash, comp_hash, &parsed)?;
            return Ok(parsed);
        }

        let Some(ruby_bin) = ctx.ruby_bin else {
            return Err(XdevError::new(
                ErrorCode::IoError,
                format!(
                    "dynamic podspec requires ruby (no .podspec.json or lock entry): {}",
                    podspec_path.display()
                ),
            )
            .with_hint(
                "install system ruby, commit .xdev/podspecs.lock.json, or add a .podspec.json",
            ));
        };
        let evaluated = evaluate_podspec_with_ruby_with_cache(
            ruby_bin,
            podspec_path,
            ctx.ios_dir,
            ctx.cache_dir,
        )?;
        self.store(key, spec_hash, comp_hash, &evaluated)?;
        Ok(evaluated)
    }

    fn lookup(
        &mut self,
        key: &str,
        spec: &str,
        companion: &str,
    ) -> Result<Option<PodSpec>, XdevError> {
        if let Some(entry) = self.pending.get(key) {
            if let Some(hit) = entry.validated(spec, companion) {
                return Ok(Some(hit));
            }
            if self.ctx.cache_dir.is_none() {
                return Ok(None);
            }
        } else if let Some(dir) = self.ctx.cache_dir
            && let Some(hit) = lookup_snapshot(
                &mut self.cache,
                &dir.join("podspecs.lock.json"),
                key,
                spec,
                companion,
            )?
        {
            return Ok(Some(hit));
        }
        if let Some(dir) = self.ctx.project_dir {
            return lookup_snapshot(
                &mut self.project,
                &dir.join(".xdev/podspecs.lock.json"),
                key,
                spec,
                companion,
            );
        }
        Ok(None)
    }

    fn store(
        &mut self,
        key: String,
        input_sha256: String,
        companion_sha256: String,
        spec: &PodSpec,
    ) -> Result<(), XdevError> {
        if self.ctx.cache_dir.is_none() && self.ctx.project_dir.is_none() {
            return Ok(());
        }
        let entry = PodspecLockEntry {
            input_sha256,
            companion_sha256,
            spec: spec.clone(),
        };
        // Bound pending data before the final merge, including repeated changes to one key.
        let old = self
            .pending
            .get(&key)
            .map(|old| encoded_size(&key, old))
            .transpose()?
            .unwrap_or(0);
        let size = self
            .pending_bytes
            .saturating_sub(old)
            .saturating_add(encoded_size(&key, &entry)?);
        if size > PODSPEC_CACHE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!("podspec lock exceeds {PODSPEC_CACHE_BYTES_MAX} byte limit"),
            ));
        }
        self.pending_bytes = size;
        self.pending.insert(key, entry);
        Ok(())
    }

    fn flush(self) -> Result<(), XdevError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let dir = match (self.ctx.cache_dir, self.ctx.project_dir) {
            (Some(dir), _) => dir.to_owned(),
            (None, Some(dir)) => dir.join(".xdev"),
            (None, None) => return Ok(()),
        };
        fs::create_dir_all(&dir).map_err(|err| XdevError::io(&dir, &err))?;
        // Atomic replacement changes the file inode. Lock the stable parent during
        // the merge only, never while executing a podspec.
        // Some filesystems cannot lock directories. Still publish atomically there.
        let _guard = lock_podspec_directory(&dir, File::lock);
        let path = dir.join("podspecs.lock.json");
        let mut lock = read_podspec_lock(&path)?;
        lock.entries.extend(self.pending);
        lock.schema_version = PODSPEC_LOCK_SCHEMA;
        let json = serde_json::to_vec_pretty(&lock).map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed encoding podspec lockfile: {err}"),
            )
        })?;
        if json.len() as u64 > PODSPEC_CACHE_BYTES_MAX {
            return Err(XdevError::new(
                ErrorCode::ManifestTooLarge,
                format!(
                    "file exceeds {PODSPEC_CACHE_BYTES_MAX} byte limit: {}",
                    path.display()
                ),
            ));
        }
        crate::overlay::StagedFile::write(&path, &json)
    }
}

/// Returns `true` when `podspec_path` cannot be resolved purely via `.podspec.json`,
/// `.xdev/podspecs.lock.json`, or the strict declarative Rust parser.
#[must_use]
pub fn podspec_needs_ruby(
    podspec_path: &Path,
    project_dir: Option<&Path>,
    ios_dir: Option<&Path>,
) -> bool {
    if !podspec_path.is_file() || find_podspec_json_tier(podspec_path).is_some() {
        return false;
    }
    if let Some(proj) = project_dir
        && let Ok((spec_hash, comp_hash)) = hash_podspec_and_companions(podspec_path, ios_dir, None)
    {
        let key = cache_key_for_podspec(podspec_path, Some(proj));
        if matches!(
            lookup_snapshot(
                &mut None,
                &proj.join(".xdev/podspecs.lock.json"),
                &key,
                &spec_hash,
                &comp_hash
            ),
            Ok(Some(_))
        ) {
            return false;
        }
    }
    let Ok(source) = fs::read_to_string(podspec_path) else {
        return true;
    };
    let pkg_ver = read_sibling_package_version(podspec_path);
    try_parse_declarative_podspec(&source, pkg_ver.as_deref()).is_none()
}

fn find_podspec_json_tier(podspec_path: &Path) -> Option<PathBuf> {
    if podspec_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".podspec.json"))
    {
        return Some(podspec_path.to_path_buf());
    }
    let json_candidate = podspec_path.with_extension("podspec.json");
    json_candidate.is_file().then_some(json_candidate)
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>, XdevError> {
    let file = File::open(path).map_err(|err| XdevError::io(path, &err))?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| XdevError::io(path, &err))?;
    if buf.len() as u64 > max_bytes {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("file exceeds {max_bytes} byte limit: {}", path.display()),
        ));
    }
    Ok(buf)
}

fn cache_key_for_podspec(podspec_path: &Path, project_dir: Option<&Path>) -> String {
    if let Some(root) = project_dir
        && let Ok(rel) = podspec_path.strip_prefix(root)
    {
        return rel.to_string_lossy().replace('\\', "/");
    }
    podspec_path.to_string_lossy().replace('\\', "/")
}

fn hash_podspec_and_companions(
    podspec_path: &Path,
    ios_dir: Option<&Path>,
    env_fingerprint: Option<&str>,
) -> Result<(String, String), XdevError> {
    let spec_bytes = read_bounded_bytes(podspec_path, PODSPEC_JSON_BYTES_MAX as u64)?;
    let spec_sha = sha256_hex(&spec_bytes);

    let mut hasher = Sha256::new();
    hasher.update(PODSPEC_LOCK_SCHEMA.to_le_bytes());
    let parent = podspec_path.parent().unwrap_or_else(|| Path::new("."));
    hash_optional_file(&mut hasher, "package.json", &parent.join("package.json"));
    if let Some(grandparent) = parent.parent() {
        hash_optional_file(
            &mut hasher,
            "../package.json",
            &grandparent.join("package.json"),
        );
    }
    if let Some(ios) = ios_dir {
        hasher.update(b"ios_dir\0");
        hasher.update(ios.to_string_lossy().as_bytes());
        hash_optional_file(
            &mut hasher,
            "Podfile.properties.json",
            &ios.join("Podfile.properties.json"),
        );
    }
    if let Some(env_fp) = env_fingerprint {
        hasher.update(b"env_fp\0");
        hasher.update(env_fp.as_bytes());
    }
    hash_rb_dir(&mut hasher, "root", parent);
    let nitrogen_ios = parent.join("nitrogen/generated/ios");
    hash_rb_dir(&mut hasher, "nitrogen", &nitrogen_ios);
    Ok((spec_sha, hex_lower(&hasher.finalize())))
}

fn hash_rb_dir(hasher: &mut Sha256, scope: &str, dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rb"))
        .collect();
    names.sort();
    for rb in names {
        if let Some(name) = rb.file_name().and_then(|n| n.to_str()) {
            hash_optional_file(hasher, &format!("{scope}/{name}"), &rb);
        }
    }
}

fn hash_optional_file(hasher: &mut Sha256, tag: &str, path: &Path) {
    if let Ok(bytes) = read_bounded_bytes(path, PODSPEC_JSON_BYTES_MAX as u64) {
        hasher.update(tag.as_bytes());
        hasher.update([0]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        let hi = usize::from(byte >> 4);
        let lo = usize::from(byte & 0x0f);
        if let (Some(&c1), Some(&c2)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(c1));
            out.push(char::from(c2));
        }
    }
    out
}

fn lock_podspec_directory(
    dir: &Path,
    lock: impl FnOnce(&File) -> std::io::Result<()>,
) -> Option<File> {
    let file = File::open(dir).ok()?;
    lock(&file).ok()?;
    Some(file)
}

fn encoded_size(key: &str, entry: &PodspecLockEntry) -> Result<u64, XdevError> {
    serde_json::to_vec(&(key, entry))
        .map(|bytes| bytes.len() as u64)
        .map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("failed encoding podspec lock entry: {err}"),
            )
        })
}

fn read_podspec_lock(path: &Path) -> Result<PodspecLockFile, XdevError> {
    if !path.is_file() {
        return Ok(PodspecLockFile::default());
    }
    let bytes = read_bounded_bytes(path, PODSPEC_CACHE_BYTES_MAX)?;
    let lock = serde_json::from_slice::<PodspecLockFile>(&bytes).unwrap_or_default();
    if lock.schema_version != PODSPEC_LOCK_SCHEMA {
        return Ok(PodspecLockFile::default());
    }
    Ok(lock)
}

fn lookup_snapshot(
    snapshot: &mut Option<PodspecLockFile>,
    path: &Path,
    key: &str,
    spec: &str,
    companion: &str,
) -> Result<Option<PodSpec>, XdevError> {
    if snapshot.is_none() {
        *snapshot = Some(read_podspec_lock(path)?);
    }
    Ok(snapshot
        .as_ref()
        .and_then(|lock| lock.entries.get(key))
        .and_then(|entry| entry.validated(spec, companion)))
}

impl PodspecLockEntry {
    fn validated(&self, spec: &str, companion: &str) -> Option<PodSpec> {
        (self.input_sha256 == spec && self.companion_sha256 == companion).then(|| self.spec.clone())
    }
}

fn read_sibling_package_version(podspec_path: &Path) -> Option<String> {
    let parent = podspec_path.parent()?;
    for dir in [Some(parent), parent.parent()] {
        let Some(base) = dir else { continue };
        let pkg_path = base.join("package.json");
        if let Ok(bytes) = read_bounded_bytes(&pkg_path, PODSPEC_JSON_BYTES_MAX as u64)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(ver) = val.get("version").and_then(|v| v.as_str())
        {
            return Some(ver.to_owned());
        }
    }
    None
}

/// Strictly parses simple declarative `.podspec` files without invoking Ruby.
///
/// Fails closed (`None`) whenever dynamic Ruby syntax (`if`, `unless`, `#{...}`,
/// `ENV`, `subspec`, `load`, helper calls, or unrecognized statements) is encountered.
#[must_use]
pub fn try_parse_declarative_podspec(
    source: &str,
    package_json_version: Option<&str>,
) -> Option<PodSpec> {
    let lines = join_declarative_statements(source)?;
    let (var, start_idx, end_idx) = locate_spec_block(&lines)?;
    let mut spec = PodSpec::default();
    let mut fallback_xcconfig = BTreeMap::new();
    for raw in lines.get(start_idx + 1..end_idx)? {
        if !apply_declarative_stmt(
            raw,
            &var,
            package_json_version,
            &mut spec,
            &mut fallback_xcconfig,
        ) {
            return None;
        }
    }
    for (k, v) in fallback_xcconfig {
        spec.pod_target_xcconfig.entry(k).or_insert(v);
    }
    (!spec.name.is_empty()).then_some(spec)
}

fn join_declarative_statements(source: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut depth: i32 = 0;
    for raw_line in source.lines() {
        let trimmed = strip_ruby_comment(raw_line).trim();
        if trimmed.is_empty() && depth == 0 {
            continue;
        }
        if contains_forbidden_ruby(trimmed) {
            return None;
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(trimmed);
        depth += bracket_delta(trimmed);
        if depth < 0 {
            return None;
        }
        if depth == 0 && !buf.is_empty() {
            out.push(std::mem::take(&mut buf));
        }
    }
    (depth == 0).then_some(out)
}

fn strip_ruby_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return line.get(..idx).unwrap_or(line),
            _ => {}
        }
    }
    line
}

fn contains_forbidden_ruby(line: &str) -> bool {
    let forbidden = [
        "#{",
        "ENV",
        "$",
        "load ",
        "load(",
        "eval",
        "system",
        "`",
        "%x",
        "if ",
        "unless ",
        "elsif",
        "case ",
        "while ",
        "until ",
        ".each",
        ".map",
        ".select",
        "def ",
        "subspec",
        "test_spec",
        "app_spec",
        "spm_dependency",
        "SPM.",
        "Dir.",
        "Pathname",
    ];
    forbidden.iter().any(|tok| line.contains(tok))
}

fn bracket_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '[' | '{' if !in_single && !in_double => delta += 1,
            ']' | '}' if !in_single && !in_double => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn locate_spec_block(lines: &[String]) -> Option<(String, usize, usize)> {
    let mut start = None;
    let mut var_name = String::new();
    for (idx, stmt) in lines.iter().enumerate() {
        if is_harmless_preamble(stmt) {
            continue;
        }
        if let Some(v) = parse_spec_new_header(stmt) {
            start = Some(idx);
            var_name = v;
            break;
        }
        return None;
    }
    let start_idx = start?;
    let end_idx = lines.len().checked_sub(1)?;
    (end_idx > start_idx && lines.get(end_idx).map(String::as_str) == Some("end"))
        .then_some((var_name, start_idx, end_idx))
}

fn is_harmless_preamble(stmt: &str) -> bool {
    matches!(
        stmt,
        "require 'json'"
            | "require \"json\""
            | "package = JSON.parse(File.read(File.join(__dir__, 'package.json')))"
            | "package = JSON.parse(File.read(File.join(__dir__, \"package.json\")))"
            | "package = JSON.parse(File.read(File.join(__dir__, '..', 'package.json')))"
            | "package = JSON.parse(File.read(File.join(__dir__, \"..\", \"package.json\")))"
    )
}

fn parse_spec_new_header(stmt: &str) -> Option<String> {
    let rest = stmt.strip_prefix("Pod::Spec.new do |")?;
    let var = rest.strip_suffix('|')?.trim();
    (!var.is_empty() && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| var.to_owned())
}

fn apply_declarative_stmt(
    stmt: &str,
    var: &str,
    pkg_version: Option<&str>,
    spec: &mut PodSpec,
    fallback_xcconfig: &mut BTreeMap<String, String>,
) -> bool {
    let Some(rest) = stmt.strip_prefix(var).and_then(|s| s.strip_prefix('.')) else {
        return false;
    };
    if let Some(other_plat) = ["osx.", "tvos.", "visionos.", "watchos."]
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
    {
        return other_plat
            .split_once('=')
            .is_some_and(|(_, rhs)| is_safe_ignored_rhs(rhs));
    }
    let (rest, additive) = match rest.strip_prefix("ios.") {
        Some(ios_rest) => (ios_rest, true),
        None => (rest, false),
    };
    if let Some((lhs, rhs)) = rest.split_once('=') {
        return apply_declarative_assignment(
            lhs.trim(),
            rhs.trim(),
            pkg_version,
            additive,
            spec,
            fallback_xcconfig,
        );
    }
    if let Some(arg) = rest.strip_prefix("dependency").map(str::trim) {
        if let Some(items) = parse_ruby_string_or_list(arg) {
            return record_declarative_dependency(spec, items);
        }
        return false;
    }
    false
}

fn record_declarative_dependency(spec: &mut PodSpec, items: Vec<String>) -> bool {
    let mut iter = items.into_iter();
    let Some(first) = iter.next() else {
        return false;
    };
    if !spec.dependencies.contains(&first) {
        spec.dependencies.push(first.clone());
    }
    let bucket = spec.dependency_requirements.entry(first).or_default();
    for req in iter {
        let trimmed = req.trim();
        if !trimmed.is_empty() && !bucket.iter().any(|existing| existing == trimmed) {
            bucket.push(trimmed.to_owned());
        }
    }
    true
}

fn set_or_extend(target: &mut Vec<String>, vals: Vec<String>, additive: bool) {
    if additive {
        target.extend(vals);
    } else {
        *target = vals;
    }
}

fn apply_declarative_assignment(
    field: &str,
    rhs: &str,
    pkg_version: Option<&str>,
    additive: bool,
    spec: &mut PodSpec,
    fallback_xcconfig: &mut BTreeMap<String, String>,
) -> bool {
    if field == "requires_arc" {
        return rhs.trim() == "true";
    }
    if matches!(
        field,
        "summary"
            | "description"
            | "homepage"
            | "license"
            | "author"
            | "authors"
            | "source"
            | "platform"
            | "platforms"
            | "deployment_target"
            | "static_framework"
            | "social_media_url"
            | "documentation_url"
    ) {
        return is_safe_ignored_rhs(rhs);
    }
    match field {
        "name" => return assign_opt_str(rhs, &mut spec.name),
        "version" => return assign_version(rhs, pkg_version, &mut spec.version),
        "module_name" => return assign_some_str(rhs, &mut spec.module_name),
        "swift_version" | "swift_versions" => return assign_last_str(rhs, &mut spec.swift_version),
        "header_dir" => return assign_some_str(rhs, &mut spec.header_dir),
        "header_mappings_dir" => return assign_some_str(rhs, &mut spec.header_mappings_dir),
        "pod_target_xcconfig" => {
            return parse_ruby_str_map(rhs, &mut spec.pod_target_xcconfig, additive);
        }
        "xcconfig" | "user_target_xcconfig" => {
            return parse_ruby_str_map(rhs, fallback_xcconfig, true);
        }
        "resource_bundles" => return parse_ruby_list_map(rhs, &mut spec.resource_bundles),
        _ => {}
    }
    let Some(vals) = parse_ruby_string_or_list(rhs) else {
        return false;
    };
    match field {
        "source_files" => set_or_extend(&mut spec.source_files, vals, additive),
        "exclude_files" => set_or_extend(&mut spec.exclude_files, vals, additive),
        "public_header_files" => set_or_extend(&mut spec.public_header_files, vals, additive),
        "private_header_files" => set_or_extend(&mut spec.private_header_files, vals, additive),
        "project_header_files" => set_or_extend(&mut spec.project_header_files, vals, additive),
        "frameworks" => set_or_extend(&mut spec.frameworks, vals, additive),
        "framework" | "weak_frameworks" | "weak_framework" => spec.frameworks.extend(vals),
        "libraries" => set_or_extend(&mut spec.libraries, vals, additive),
        "library" => spec.libraries.extend(vals),
        "compiler_flags" => set_or_extend(&mut spec.compiler_flags, vals, additive),
        "vendored_frameworks" => set_or_extend(&mut spec.vendored_frameworks, vals, additive),
        "vendored_framework" => spec.vendored_frameworks.extend(vals),
        "vendored_libraries" => set_or_extend(&mut spec.vendored_libraries, vals, additive),
        "vendored_library" => spec.vendored_libraries.extend(vals),
        "resources" => set_or_extend(&mut spec.resources, vals, additive),
        "resource" => spec.resources.extend(vals),
        "default_subspecs" => set_or_extend(&mut spec.default_subspecs, vals, additive),
        "default_subspec" => spec.default_subspecs.extend(vals),
        _ => return false,
    }
    true
}

fn is_safe_ignored_rhs(rhs: &str) -> bool {
    let t = rhs.trim();
    if t.is_empty() {
        return false;
    }
    if matches!(
        t,
        "true"
            | "false"
            | "package['version']"
            | "package[\"version\"]"
            | "package['homepage']"
            | "package[\"homepage\"]"
            | "package['license']"
            | "package[\"license\"]"
            | "package['description']"
            | "package[\"description\"]"
    ) {
        return true;
    }
    if parse_ruby_string(t).is_some()
        || t.strip_prefix(':').is_some_and(|sym| {
            !sym.is_empty() && sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    {
        return true;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in t.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' | ')' | '+' | '`' if !in_single && !in_double => return false,
            _ => {}
        }
    }
    split_top_level_commas(t).is_some()
        && !t.contains("File.")
        && !t.contains("IO.")
        && !t.contains("Kernel")
        && !t.contains("require")
}

fn assign_opt_str(rhs: &str, target: &mut String) -> bool {
    let Some(s) = parse_ruby_string(rhs) else {
        return false;
    };
    *target = s;
    true
}

fn assign_some_str(rhs: &str, target: &mut Option<String>) -> bool {
    let Some(s) = parse_ruby_string(rhs) else {
        return false;
    };
    *target = Some(s);
    true
}

fn assign_last_str(rhs: &str, target: &mut Option<String>) -> bool {
    let Some(vals) = parse_ruby_string_or_list(rhs) else {
        return false;
    };
    *target = vals.into_iter().last();
    true
}

fn assign_version(rhs: &str, pkg_ver: Option<&str>, target: &mut Option<String>) -> bool {
    if matches!(rhs, "package['version']" | "package[\"version\"]") {
        if let Some(v) = pkg_ver {
            *target = Some(v.to_owned());
            return true;
        }
        return false;
    }
    assign_some_str(rhs, target)
}

fn parse_ruby_string(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.len() >= 2 {
        let quote = if t.starts_with('\'') && t.ends_with('\'') {
            Some('\'')
        } else if t.starts_with('"') && t.ends_with('"') {
            Some('"')
        } else {
            None
        };
        if let Some(q) = quote {
            let inner = t.get(1..t.len().saturating_sub(1))?;
            if !inner.contains('\\') && !inner.contains(q) {
                return Some(inner.to_owned());
            }
        }
    }
    None
}

fn parse_ruby_string_or_list(raw: &str) -> Option<Vec<String>> {
    let t = raw.trim();
    if let Some(single) = parse_ruby_string(t) {
        return Some(vec![single]);
    }
    let inner = t
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(t);
    let mut out = Vec::new();
    for part in split_top_level_commas(inner)? {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        out.push(parse_ruby_string(p)?);
    }
    (!out.is_empty()).then_some(out)
}

fn parse_ruby_str_map(raw: &str, out: &mut BTreeMap<String, String>, additive: bool) -> bool {
    let Some(inner) = raw
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    else {
        return false;
    };
    let Some(parts) = split_top_level_commas(inner) else {
        return false;
    };
    let mut parsed = if additive {
        out.clone()
    } else {
        BTreeMap::new()
    };
    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let Some((k, v)) = p.split_once("=>") else {
            return false;
        };
        let (Some(ks), Some(vs)) = (parse_ruby_string(k.trim()), parse_ruby_string(v.trim()))
        else {
            return false;
        };
        parsed.insert(ks, vs);
    }
    *out = parsed;
    true
}

fn parse_ruby_list_map(raw: &str, out: &mut BTreeMap<String, Vec<String>>) -> bool {
    let Some(inner) = raw
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    else {
        return false;
    };
    let Some(parts) = split_top_level_commas(inner) else {
        return false;
    };
    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let Some((k, v)) = p.split_once("=>") else {
            return false;
        };
        let (Some(ks), Some(vs)) = (
            parse_ruby_string(k.trim()),
            parse_ruby_string_or_list(v.trim()),
        ) else {
            return false;
        };
        out.insert(ks, vs);
    }
    true
}

fn split_top_level_commas(raw: &str) -> Option<Vec<&str>> {
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            escaped = true;
            continue;
        }
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '[' | '{' if !in_single && !in_double => depth += 1,
            ']' | '}' if !in_single && !in_double => depth -= 1,
            ',' if !in_single && !in_double && depth == 0 => {
                items.push(raw.get(start..idx)?);
                start = idx + 1;
            }
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    if in_single || in_double || depth != 0 {
        return None;
    }
    items.push(raw.get(start..)?);
    Some(items)
}

/// Evaluates a `.podspec` file on disk using an explicit `ruby_bin` and [`RUBY_PODSPEC_STUB`],
/// enforcing bounded stdout/stderr reads and a 15-second wall-clock deadline.
///
/// Pass `ios_dir` (the project's `ios/` directory containing `Podfile`) when available so
/// podspecs querying `Pod::Config.instance.installation_root` resolve paths accurately.
///
/// # Errors
///
/// Returns [`XdevError`] when `ruby_bin` cannot run, times out, exits non-zero, or output is
/// oversized or malformed JSON.
pub fn evaluate_podspec_with_ruby(
    ruby_bin: &Path,
    podspec_path: &Path,
    ios_dir: Option<&Path>,
) -> Result<PodSpec, XdevError> {
    evaluate_podspec_with_ruby_with_cache(ruby_bin, podspec_path, ios_dir, None)
}

struct ScopedTempDir(PathBuf);

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn create_ruby_temp_dir(cache: &Path) -> Option<ScopedTempDir> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = cache.join(format!(
        ".ruby-tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).ok()?;
    Some(ScopedTempDir(dir))
}

fn evaluate_podspec_with_ruby_with_cache(
    ruby_bin: &Path,
    podspec_path: &Path,
    ios_dir: Option<&Path>,
    cache_dir: Option<&Path>,
) -> Result<PodSpec, XdevError> {
    if !podspec_path.is_file() {
        return Err(XdevError::new(
            ErrorCode::ProjectNotFound,
            format!("podspec not found: {}", podspec_path.display()),
        ));
    }
    let mut cmd = Command::new(ruby_bin);
    cmd.env_remove("XDEV_REMOTE_CACHE_TOKEN")
        .arg("-e")
        .arg(RUBY_PODSPEC_STUB)
        .arg("--")
        .arg(podspec_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = ios_dir {
        cmd.env("XDEV_POD_ROOT", root);
    }
    if let Some(cache) = cache_dir {
        cmd.env(
            "SENTRY_XCFRAMEWORK_CACHE_DIR",
            cache.join("sentry-xcframeworks"),
        );
    }
    let ruby_tmp = cache_dir.and_then(create_ruby_temp_dir);
    if let Some(ref tmp) = ruby_tmp {
        cmd.env("TMPDIR", &tmp.0);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!(
                "failed running {} to evaluate {}: {err}",
                ruby_bin.display(),
                podspec_path.display()
            ),
        )
        .with_hint("install system ruby or provide .podspec.json / .xdev/podspecs.lock.json")
    })?;

    let (status, stdout, stderr) = wait_with_timeout(&mut child, podspec_path, RUBY_EVAL_TIMEOUT)?;
    if !status.success() {
        let stderr_text = crate::debug::redact_sensitive_text(&String::from_utf8_lossy(&stderr));
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!(
                "podspec evaluation failed for {}: {}",
                podspec_path.display(),
                stderr_text.trim()
            ),
        ));
    }
    parse_podspec_json(&stdout)
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    podspec_path: &Path,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), XdevError> {
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = mpsc::sync_channel(1);
    let (err_tx, err_rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        drop(out_tx.send(read_pipe_bounded(stdout_pipe, PODSPEC_JSON_BYTES_MAX)));
    });
    std::thread::spawn(move || {
        drop(err_tx.send(read_pipe_bounded(stderr_pipe, PODSPEC_STDERR_BYTES_MAX)));
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                let _ = (child.kill().ok(), child.wait().ok());
                return Err(XdevError::new(
                    ErrorCode::IoError,
                    format!(
                        "ruby podspec evaluation timed out after {}s: {}",
                        timeout.as_secs(),
                        podspec_path.display()
                    ),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(err) => return Err(XdevError::io(podspec_path, &err)),
        }
    };

    let grace = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(1));
    let stdout = out_rx.recv_timeout(grace).unwrap_or_default();
    let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
    if stdout.len() > PODSPEC_JSON_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("podspec JSON exceeds {PODSPEC_JSON_BYTES_MAX} bytes"),
        ));
    }
    Ok((status, stdout, stderr))
}

fn read_pipe_bounded<R: Read>(pipe: Option<R>, max_bytes: usize) -> Vec<u8> {
    let Some(reader) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    if reader.take(limit).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    buf
}

const MAX_SUBSPEC_DEPTH: usize = 16;
const MAX_ACTIVE_SUBSPECS: usize = 256;

/// Returns active subspecs recursively, honoring `default_subspecs` filters (including nested paths)
/// and intra-pod subspec dependencies (`Pod/Subspec`).
#[must_use]
pub fn active_subspecs(spec: &PodSpec) -> Vec<&PodSpec> {
    let mut seen_paths = BTreeSet::new();
    let mut out = Vec::new();
    collect_active_subspecs(spec, "", None, 0, &mut seen_paths, &mut out);
    let spec_prefix = format!("{}/", spec.name);
    let mut idx = 0;
    while idx < out.len() && out.len() < MAX_ACTIVE_SUBSPECS {
        let Some(&current) = out.get(idx) else {
            break;
        };
        idx = idx.saturating_add(1);
        for dep in &current.dependencies {
            if out.len() >= MAX_ACTIVE_SUBSPECS {
                break;
            }
            let Some(rel_path) = dep.strip_prefix(&spec_prefix) else {
                continue;
            };
            let Some((target, canon_path)) = resolve_subspec_by_path(spec, rel_path) else {
                continue;
            };
            if seen_paths.insert(canon_path.clone()) {
                out.push(target);
                collect_active_subspecs(target, &canon_path, None, 0, &mut seen_paths, &mut out);
            }
        }
    }
    out
}

fn resolve_subspec_by_path<'a>(spec: &'a PodSpec, rel_path: &str) -> Option<(&'a PodSpec, String)> {
    let mut current = spec;
    let mut canon = String::new();
    let mut depth = 0usize;
    for seg in rel_path.split('/').map(str::trim).filter(|s| !s.is_empty()) {
        if depth >= MAX_SUBSPEC_DEPTH {
            return None;
        }
        let next = current.subspecs.iter().find(|s| s.name == seg)?;
        if !canon.is_empty() {
            canon.push('/');
        }
        canon.push_str(&next.name);
        current = next;
        depth = depth.saturating_add(1);
    }
    (!canon.is_empty()).then_some((current, canon))
}

fn collect_active_subspecs<'a>(
    spec: &'a PodSpec,
    parent_path: &str,
    filter_override: Option<&[String]>,
    depth: usize,
    seen_paths: &mut BTreeSet<String>,
    out: &mut Vec<&'a PodSpec>,
) {
    if depth >= MAX_SUBSPEC_DEPTH || out.len() >= MAX_ACTIVE_SUBSPECS {
        return;
    }
    let filters = filter_override.unwrap_or(spec.default_subspecs.as_slice());
    let spec_prefix = format!("{}/", spec.name);
    for sub in &spec.subspecs {
        if out.len() >= MAX_ACTIVE_SUBSPECS {
            break;
        }
        let child_path = if parent_path.is_empty() {
            sub.name.clone()
        } else {
            format!("{parent_path}/{}", sub.name)
        };
        if filters.is_empty() {
            if seen_paths.insert(child_path.clone()) {
                out.push(sub);
            }
            collect_active_subspecs(sub, &child_path, None, depth + 1, seen_paths, out);
            continue;
        }
        let sub_prefix = format!("{}/", sub.name);
        let sub_suffix = format!("/{}", sub.name);
        let mut direct_match = false;
        let mut nested_filters = Vec::new();
        for entry in filters {
            let norm = entry.strip_prefix(&spec_prefix).unwrap_or(entry);
            if norm == sub.name || entry.ends_with(&sub_suffix) {
                direct_match = true;
            } else if let Some(rest) = norm.strip_prefix(&sub_prefix)
                && !rest.is_empty()
            {
                nested_filters.push(rest.to_owned());
            }
        }
        if direct_match {
            if seen_paths.insert(child_path.clone()) {
                out.push(sub);
            }
            collect_active_subspecs(sub, &child_path, None, depth + 1, seen_paths, out);
        } else if !nested_filters.is_empty() {
            if seen_paths.insert(child_path.clone()) {
                out.push(sub);
            }
            collect_active_subspecs(
                sub,
                &child_path,
                Some(&nested_filters),
                depth + 1,
                seen_paths,
                out,
            );
        }
    }
}

fn compiler_flag_tokens(raw_flags: &[String]) -> Vec<&str> {
    raw_flags
        .iter()
        .flat_map(|entry| entry.split_whitespace())
        .collect()
}

fn has_language_override_pair(tokens: &[&str], lang: &str) -> bool {
    tokens.windows(2).any(|pair| {
        matches!(pair.first(), Some(&"-x"))
            && pair.get(1).is_some_and(|v| v.eq_ignore_ascii_case(lang))
    })
}

/// Returns `true` when `sub` introduces ARC or language compiler flags incompatible with `parent`
/// (for example `-fno-objc-arc`, `-fobjc-arc`, or `-x objective-c++`).
#[must_use]
pub fn is_isolated_objc_subspec(parent: &PodSpec, sub: &PodSpec) -> bool {
    let parent_tokens = compiler_flag_tokens(&parent.compiler_flags);
    let sub_tokens = compiler_flag_tokens(&sub.compiler_flags);
    for arc_flag in ["-fno-objc-arc", "-fobjc-arc"] {
        if sub_tokens.contains(&arc_flag) && !parent_tokens.contains(&arc_flag) {
            return true;
        }
    }
    sub_tokens.windows(2).any(|pair| {
        if let (Some(&"-x"), Some(&lang)) = (pair.first(), pair.get(1)) {
            !has_language_override_pair(&parent_tokens, lang)
        } else {
            false
        }
    })
}

fn spec_matches_rel(spec: &PodSpec, rel: &str) -> bool {
    spec.source_files.iter().any(|g| matches_glob(rel, g))
        && !spec
            .exclude_files
            .iter()
            .any(|g| matches_podspec_exclude(rel, g))
}

fn sanitize_subspec_name(name: &str) -> String {
    let out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "Subspec".to_owned()
    } else {
        out
    }
}

/// Filters relative package files against `source_files` and `exclude_files`, then splits mixed
/// Swift / Objective-C / Assembly pods into clean SwiftPM targets (ADR-002).
#[must_use]
pub fn plan_targets_from_podspec(
    spec: &PodSpec,
    relative_files: &[String],
) -> Vec<DerivedPodTarget> {
    let mut normal_specs = vec![spec];
    let mut isolated_subspecs: Vec<&PodSpec> = Vec::new();
    for sub in active_subspecs(spec) {
        if is_isolated_objc_subspec(spec, sub) {
            isolated_subspecs.push(sub);
        } else {
            normal_specs.push(sub);
        }
    }

    let mut swift_sources = Vec::new();
    let mut objc_cxx_sources = Vec::new();
    let mut asm_sources = Vec::new();
    let mut headers = Vec::new();
    let mut isolated_buckets: Vec<(&PodSpec, Vec<String>)> = isolated_subspecs
        .into_iter()
        .map(|sub| (sub, Vec::new()))
        .collect();

    for rel in relative_files {
        let normal_match = normal_specs.iter().any(|s| spec_matches_rel(s, rel));
        let isolated_idx = isolated_buckets
            .iter()
            .position(|(sub, _)| spec_matches_rel(sub, rel));
        if !normal_match && isolated_idx.is_none() {
            continue;
        }
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("h" | "hpp") => headers.push(rel.to_owned()),
            Some("swift") => swift_sources.push(rel.to_owned()),
            Some("s") => asm_sources.push(rel.to_owned()),
            Some("m" | "mm" | "c" | "cpp" | "cc") => {
                if normal_match {
                    objc_cxx_sources.push(rel.to_owned());
                } else if let Some(idx) = isolated_idx
                    && let Some((_, bucket)) = isolated_buckets.get_mut(idx)
                {
                    bucket.push(rel.to_owned());
                }
            }
            _ => {}
        }
    }

    build_derived_targets(
        &spec.name,
        swift_sources,
        objc_cxx_sources,
        asm_sources,
        headers,
        isolated_buckets,
    )
}

/// Returns `true` when `rel` matches a CocoaPods `exclude_files` glob or bare directory path.
#[must_use]
pub fn matches_podspec_exclude(rel: &str, pattern: &str) -> bool {
    let rel_norm = rel.trim_start_matches("./");
    let pat_owned = pattern.trim().replace('\\', "/");
    let norm = pat_owned.trim_start_matches("./").trim_end_matches('/');
    if norm.is_empty() {
        return false;
    }
    matches_glob(rel_norm, norm) || matches_glob(rel_norm, &format!("{norm}/**"))
}

fn build_derived_targets(
    pod_name: &str,
    swift_sources: Vec<String>,
    objc_cxx_sources: Vec<String>,
    asm_sources: Vec<String>,
    headers: Vec<String>,
    isolated_buckets: Vec<(&PodSpec, Vec<String>)>,
) -> Vec<DerivedPodTarget> {
    let mut targets = Vec::new();
    let mut objc_deps = Vec::new();
    let mut isolated_deps = Vec::new();

    if !asm_sources.is_empty() {
        let asm_name = format!("{pod_name}_Assembly");
        objc_deps.push(asm_name.clone());
        targets.push(DerivedPodTarget {
            name: asm_name,
            kind: DerivedTargetKind::Assembly,
            sources: asm_sources,
            headers: Vec::new(),
            internal_dependencies: Vec::new(),
            isolated_compiler_flags: Vec::new(),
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
        isolated_deps.push(swift_name.clone());
        targets.push(DerivedPodTarget {
            name: swift_name,
            kind: DerivedTargetKind::Swift,
            sources: swift_sources,
            headers: headers.clone(),
            internal_dependencies: Vec::new(),
            isolated_compiler_flags: Vec::new(),
        });
    }

    if !objc_cxx_sources.is_empty() {
        isolated_deps.push(pod_name.to_owned());
        targets.push(DerivedPodTarget {
            name: pod_name.to_owned(),
            kind: DerivedTargetKind::ObjcCxx,
            sources: objc_cxx_sources,
            headers,
            internal_dependencies: objc_deps,
            isolated_compiler_flags: Vec::new(),
        });
    }

    for (sub, sources) in isolated_buckets {
        if sources.is_empty() {
            continue;
        }
        targets.push(DerivedPodTarget {
            name: format!("{pod_name}_{}", sanitize_subspec_name(&sub.name)),
            kind: DerivedTargetKind::ObjcCxx,
            sources,
            headers: Vec::new(),
            internal_dependencies: isolated_deps.clone(),
            isolated_compiler_flags: sub.compiler_flags.clone(),
        });
    }

    targets
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// Ruby wrapper that keeps `RubyGems` out of the developer's home directory.
    const ISOLATED_RUBY: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/isolated-ruby");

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

        let parsed =
            evaluate_podspec_with_ruby(Path::new(ISOLATED_RUBY), &podspec, Some(dir.path()))
                .unwrap();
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
    fn parses_declarative_podspec_and_rejects_dynamic() {
        let decl = r"
require 'json'
package = JSON.parse(File.read(File.join(__dir__, 'package.json')))
Pod::Spec.new do |s|
  s.name = 'DeclPod'
  s.version = package['version']
  s.platforms = { :ios => '15.1' }
  s.requires_arc = true
  s.source_files = 'ios/**/*.h', 'ios/**/*.m'
  s.ios.source_files = 'ios/Extra.swift'
  s.vendored_frameworks = 'ios/Vendor.xcframework'
  s.xcconfig = { 'CLANG_CXX_LANGUAGE_STANDARD' => 'c++20', 'DEFINES_MODULE' => 'NO' }
  s.pod_target_xcconfig = { 'DEFINES_MODULE' => 'YES' }
  s.frameworks = ['UIKit']
  s.dependency 'React-Core', '~> 0.74'
end
";
        let parsed = try_parse_declarative_podspec(decl, Some("2.0.1")).unwrap();
        assert_eq!(parsed.name, "DeclPod");
        assert_eq!(parsed.version.as_deref(), Some("2.0.1"));
        assert_eq!(
            parsed.source_files,
            vec!["ios/**/*.h", "ios/**/*.m", "ios/Extra.swift"]
        );
        assert_eq!(parsed.dependencies, vec!["React-Core"]);
        assert_eq!(
            parsed
                .pod_target_xcconfig
                .get("DEFINES_MODULE")
                .map(String::as_str),
            Some("YES")
        );
        assert_eq!(
            parsed
                .pod_target_xcconfig
                .get("CLANG_CXX_LANGUAGE_STANDARD")
                .map(String::as_str),
            Some("c++20")
        );

        for dyn_spec in [
            "Pod::Spec.new do |s|\n  s.name = 'Dyn'\n  if ENV['FOO']\n  end\nend\n",
            "Pod::Spec.new do |s|\n  s.name = 'Cat'\n  s.source_files = 'ios/' + 'Source.swift'\nend\n",
            "Pod::Spec.new do |s|\n  s.name = 'Arc'\n  s.requires_arc = false\nend\n",
            "Pod::Spec.new do |s|\n  s.name = 'Sum'\n  s.summary = 'a' + 'b'\nend\n",
        ] {
            assert!(try_parse_declarative_podspec(dyn_spec, None).is_none());
        }
    }

    #[test]
    fn timeout_returns_promptly_when_grandchild_holds_pipe_open() {
        let dir = TempDir::new().unwrap();
        let podspec = dir.path().join("Wait.podspec");
        fs::write(&podspec, "Pod::Spec.new do |s| s.name = 'Wait' end").unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("(sleep 5) & sleep 5")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let err = wait_with_timeout(&mut child, &podspec, Duration::from_millis(150)).unwrap_err();
        assert_eq!(err.code(), ErrorCode::IoError);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn directory_lock_is_optional_when_open_or_lock_fails() {
        let dir = TempDir::new().unwrap();
        assert!(lock_podspec_directory(&dir.path().join("missing"), File::lock).is_none());
        let guard =
            lock_podspec_directory(dir.path(), |_| Err(std::io::ErrorKind::Unsupported.into()));
        assert!(guard.is_none());
    }

    #[test]
    fn batch_defers_writes_merges_other_runs_and_flushes_on_error() {
        let dir = TempDir::new().unwrap();
        let ctx = PodspecResolveContext {
            cache_dir: Some(dir.path()),
            ..Default::default()
        };
        let lock = dir.path().join("podspecs.lock.json");
        let a = dir.path().join("A.podspec");
        let b = dir.path().join("B.podspec");
        let c = dir.path().join("C.podspec");
        for path in [&a, &b, &c] {
            fs::write(path, "Pod::Spec.new do |s|\n s.name = 'Demo'\nend\n").unwrap();
        }
        let error = ctx
            .with_resolver(|resolver| {
                resolver.resolve(&a)?;
                resolver.resolve(&b)?;
                assert!(!lock.exists());
                resolve_podspec(&c, &ctx)?;
                assert_eq!(read_podspec_lock(&lock)?.entries.len(), 1);
                fs::write(&a, "Pod::Spec.new do |s|\n s.name = 'Changed'\nend\n").unwrap();
                assert_eq!(resolver.resolve(&a)?.name, "Changed");
                resolver.resolve(&dir.path().join("missing.podspec"))
            })
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::ProjectNotFound);
        let merged = read_podspec_lock(&lock).unwrap();
        assert_eq!(merged.entries.len(), 3);
        assert_eq!(
            merged.entries[&cache_key_for_podspec(&a, None)].spec.name,
            "Changed"
        );
    }

    #[test]
    fn batch_reuses_validated_snapshot_without_rewriting_hits() {
        let dir = TempDir::new().unwrap();
        let ctx = PodspecResolveContext {
            cache_dir: Some(dir.path()),
            ..Default::default()
        };
        let path = dir.path().join("Demo.podspec");
        let lock = dir.path().join("podspecs.lock.json");
        fs::write(&path, "Pod::Spec.new do |s|\n s.name = 'Demo'\nend\n").unwrap();
        fs::write(&lock, b"invalid").unwrap();
        resolve_podspec(&path, &ctx).unwrap();
        ctx.with_resolver(|resolver| {
            resolver.resolve(&path)?;
            File::create(&lock)
                .unwrap()
                .set_len(PODSPEC_CACHE_BYTES_MAX + 1)
                .unwrap();
            assert_eq!(resolver.resolve(&path)?.name, "Demo");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            resolve_podspec(&path, &ctx).unwrap_err().code(),
            ErrorCode::ManifestTooLarge
        );
    }

    #[test]
    fn caches_podspec_lock_and_handles_nitro_attributes_hash() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let pod_dir = proj.join("node_modules/nitro-demo");
        fs::create_dir_all(&pod_dir).unwrap();
        fs::write(pod_dir.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        fs::write(
            pod_dir.join("helper.rb"),
            "def add_helper(spec)\n  Pod::UI.puts 'hi'\n  STDOUT.puts 'noise-before-reopen'\n  cur = Array(spec.attributes_hash['source_files'])\n  spec.source_files = cur + ['gen/**/*.swift']\n  xc = spec.attributes_hash['pod_target_xcconfig'] || {}\n  spec.pod_target_xcconfig = xc.merge({ 'DEFINES_MODULE' => 'YES' })\nend\n",
        )
        .unwrap();
        let podspec = pod_dir.join("NitroDemo.podspec");
        fs::write(
            &podspec,
            "Pod::Spec.new do |s|\n  s.name = 'NitroDemo'\n  s.source_files = 'ios/**/*.swift'\n  s.osx.frameworks = 'AppKit'\n  s.user_target_xcconfig = { 'OTHER_LDFLAGS' => '-ObjC' }\n  s.pod_target_xcconfig = { 'HEADER_SEARCH_PATHS' => ['$(PODS_ROOT)/Folly'] }\n  load 'helper.rb'\n  add_helper(s)\nend\n",
        )
        .unwrap();

        let ctx = PodspecResolveContext {
            cache_dir: None,
            project_dir: Some(&proj),
            ios_dir: None,
            ruby_bin: Some(Path::new(ISOLATED_RUBY)),
            env_fingerprint: None,
        };
        let evaled = resolve_podspec(&podspec, &ctx).unwrap();
        assert_eq!(evaled.name, "NitroDemo");
        assert_eq!(
            evaled.source_files,
            vec!["ios/**/*.swift", "gen/**/*.swift"]
        );
        assert_eq!(evaled.frameworks, Vec::<String>::new());
        let xc = &evaled.pod_target_xcconfig;
        assert_eq!(
            xc.get("HEADER_SEARCH_PATHS").map(String::as_str),
            Some("$(PODS_ROOT)/Folly")
        );
        assert_eq!(xc.get("OTHER_LDFLAGS").map(String::as_str), Some("-ObjC"));
        assert_eq!(xc.get("DEFINES_MODULE").map(String::as_str), Some("YES"));

        let no_ruby = PodspecResolveContext {
            project_dir: Some(&proj),
            env_fingerprint: Some("RCT_NEW_ARCH_ENABLED=1"),
            ..Default::default()
        };
        assert_eq!(
            resolve_podspec(
                &podspec,
                &PodspecResolveContext {
                    project_dir: Some(&proj),
                    ..Default::default()
                }
            )
            .unwrap(),
            evaled
        );
        assert_eq!(
            resolve_podspec(&podspec, &no_ruby).unwrap_err().code(),
            ErrorCode::IoError
        );
    }

    #[test]
    fn parent_package_json_invalidates_ios_subdir_lock() {
        let dir = TempDir::new().unwrap();
        let pod_dir = dir.path().join("node_modules/nitro-demo");
        let ios_sub = pod_dir.join("ios");
        fs::create_dir_all(&ios_sub).unwrap();
        fs::write(pod_dir.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        let sub_spec = ios_sub.join("SubDemo.podspec");
        fs::write(
            &sub_spec,
            "Pod::Spec.new do |s| s.name = 'Sub'; s.dependency 'X'; end",
        )
        .unwrap();
        let (_, comp_before) = hash_podspec_and_companions(&sub_spec, None, None).unwrap();
        fs::write(pod_dir.join("package.json"), r#"{"version":"2.0.0"}"#).unwrap();
        let (_, comp_after) = hash_podspec_and_companions(&sub_spec, None, None).unwrap();
        assert_ne!(comp_before, comp_after);
        assert_eq!(
            read_sibling_package_version(&sub_spec).as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn rejects_podspec_without_name_or_missing_file() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("Missing.podspec");
        assert_eq!(
            evaluate_podspec_with_ruby(Path::new(ISOLATED_RUBY), &missing, None)
                .unwrap_err()
                .code(),
            ErrorCode::ProjectNotFound
        );
        assert_eq!(
            parse_podspec_json(br#"{"name": ""}"#).unwrap_err().code(),
            ErrorCode::InvalidManifest
        );
    }

    #[test]
    fn cache_dir_prevents_writing_lockfile_inside_project_dir() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        let cache = dir.path().join("build_cache");
        let pod_dir = proj.join("node_modules/demo");
        fs::create_dir_all(&pod_dir).unwrap();
        let spec_path = pod_dir.join("Demo.podspec");
        fs::write(&spec_path, "Pod::Spec.new do |s|\n  s.name = 'Demo'\nend\n").unwrap();

        let resolved = resolve_podspec(
            &spec_path,
            &PodspecResolveContext {
                cache_dir: Some(&cache),
                project_dir: Some(&proj),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(resolved.name, "Demo");
        assert!(cache.join("podspecs.lock.json").is_file());
        assert!(!proj.join(".xdev").exists());
    }

    #[test]
    fn parses_declarative_podspec_with_parent_package_json_and_platform_deployment_targets() {
        let src = r#"
require 'json'
package = JSON.parse(File.read(File.join(__dir__, '..', 'package.json')))
Pod::Spec.new do |s|
  s.name = "NitroModules"
  s.version = package["version"]
  s.ios.deployment_target = "16.0"
  s.osx.deployment_target = "13.0"
  s.tvos.deployment_target = "16.0"
  s.visionos.deployment_target = "1.0"
  s.source_files = "**/*.swift"
end
"#;
        let parsed = try_parse_declarative_podspec(src, Some("1.0.0-alpha.0")).unwrap();
        assert_eq!(parsed.name, "NitroModules");
        assert_eq!(parsed.version.as_deref(), Some("1.0.0-alpha.0"));
        assert_eq!(parsed.source_files, vec!["**/*.swift"]);
    }

    #[test]
    fn evaluates_spm_dependency_podspec_and_round_trips_lockfile() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("app");
        let pod_dir = proj.join("node_modules/clerk-expo/ios");
        fs::create_dir_all(&pod_dir).unwrap();
        let podspec = pod_dir.join("ClerkExpo.podspec");
        let src = r"
Pod::Spec.new do |s|
  s.name = 'ClerkExpo'
  s.version = '1.0.0'
  s.swift_version = '5.10'
  s.source_files = '*.swift'
  s.dependency 'ExpoModulesCore'
  if defined?(spm_dependency)
    spm_dependency(
      s,
      url: 'https://github.com/clerk/clerk-ios.git',
      requirement: { :kind => 'exactVersion', :version => '1.8.0' },
      products: ['ClerkKit', 'ClerkKitUI']
    )
  else
    raise 'ClerkExpo requires spm_dependency'
  end
  s.subspec 'Extra' do |sub|
    sub.source_files = 'Extra/*.swift'
    SPM.dependency(
      sub,
      url: 'https://github.com/example/helper.git',
      requirement: { kind: 'upToNextMajorVersion', minimumVersion: '2.1.0' },
      products: 'HelperKit'
    )
  end
end
";
        fs::write(&podspec, src).unwrap();

        assert!(try_parse_declarative_podspec(src, None).is_none());
        assert!(try_parse_declarative_podspec(
            "Pod::Spec.new do |s|\n  s.name = 'Simple'\n  spm_dependency(s, url: 'https://example.com/a.git', requirement: { :kind => 'branch', :branch => 'main' }, products: ['A'])\nend\n",
            None,
        ).is_none());

        let ctx = PodspecResolveContext {
            cache_dir: None,
            project_dir: Some(&proj),
            ios_dir: None,
            ruby_bin: Some(Path::new(ISOLATED_RUBY)),
            env_fingerprint: None,
        };
        let evaled = resolve_podspec(&podspec, &ctx).unwrap();
        assert_eq!(evaled.name, "ClerkExpo");
        assert_eq!(evaled.spm_dependencies.len(), 1);
        assert_eq!(
            evaled.spm_dependencies[0].url,
            "https://github.com/clerk/clerk-ios.git"
        );
        assert_eq!(
            evaled.spm_dependencies[0].products,
            vec!["ClerkKit", "ClerkKitUI"]
        );
        let req = evaled.spm_dependencies[0].requirement.as_ref().unwrap();
        assert_eq!(req.kind, "exactVersion");
        assert_eq!(req.version.as_deref(), Some("1.8.0"));

        assert_eq!(evaled.subspecs.len(), 1);
        assert_eq!(evaled.subspecs[0].spm_dependencies.len(), 1);
        assert_eq!(
            evaled.subspecs[0].spm_dependencies[0].products,
            vec!["HelperKit"]
        );
        let sub_req = evaled.subspecs[0].spm_dependencies[0]
            .requirement
            .as_ref()
            .unwrap();
        assert_eq!(sub_req.kind, "upToNextMajorVersion");
        assert_eq!(sub_req.minimum_version.as_deref(), Some("2.1.0"));

        let cached = resolve_podspec(
            &podspec,
            &PodspecResolveContext {
                project_dir: Some(&proj),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cached, evaled);
    }

    #[test]
    fn plan_targets_excludes_bare_and_trailing_slash_directories() {
        let spec = PodSpec {
            name: "ExpoSQLite".to_owned(),
            source_files: vec!["**/*.{c,h,m,swift}".to_owned()],
            exclude_files: vec![
                "ExpoSQLiteTests".to_owned(),
                "ExpoSQLiteBenchmarks/".to_owned(),
                "ExpoSQLiteC".to_owned(),
                "Sub/Nested".to_owned(),
            ],
            ..Default::default()
        };

        let files = vec![
            "ExpoSQLite/SQLiteModule.swift".to_owned(),
            "ExpoSQLite/TestSupport.swift".to_owned(),
            "ExpoSQLiteTests/UnitTests.swift".to_owned(),
            "ExpoSQLiteBenchmarks/Benchmarks.swift".to_owned(),
            "ExpoSQLiteC/ExpoSQLiteC.c".to_owned(),
            "ExpoSQLiteC/include/ExpoSQLiteC.h".to_owned(),
            "Sub/Nested/Skip.swift".to_owned(),
            "sqlite3.c".to_owned(),
            "sqlite3.h".to_owned(),
        ];

        let targets = plan_targets_from_podspec(&spec, &files);
        let swift = targets
            .iter()
            .find(|t| t.kind == DerivedTargetKind::Swift)
            .unwrap();
        assert_eq!(
            swift.sources,
            vec![
                "ExpoSQLite/SQLiteModule.swift",
                "ExpoSQLite/TestSupport.swift"
            ]
        );
        let objc = targets
            .iter()
            .find(|t| t.kind == DerivedTargetKind::ObjcCxx)
            .unwrap();
        assert_eq!(objc.sources, vec!["sqlite3.c"]);
        assert_eq!(objc.headers, vec!["sqlite3.h"]);
    }

    #[test]
    fn ruby_podspec_eval_isolates_sentry_xcframework_cache_under_cache_dir() {
        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        let cache = dir.path().join("build_cache");
        let pod_dir = proj.join("node_modules/@sentry/react-native");
        fs::create_dir_all(&pod_dir).unwrap();
        let podspec = pod_dir.join("RNSentry.podspec");
        fs::write(
            &podspec,
            r"Pod::Spec.new do |s|
  s.name = 'RNSentry'
  s.version = '1.0.0'
  cache_dir = ENV['SENTRY_XCFRAMEWORK_CACHE_DIR'] || ''
  tmpdir = ENV['TMPDIR'] || ''
  s.pod_target_xcconfig = {
    'FRAMEWORK_SEARCH_PATHS[sdk=iphoneos*]' => cache_dir,
    'XDEV_TEST_TMPDIR' => tmpdir
  }
end
",
        )
        .unwrap();

        let evaled = resolve_podspec(
            &podspec,
            &PodspecResolveContext {
                cache_dir: Some(&cache),
                project_dir: Some(&proj),
                ios_dir: None,
                ruby_bin: Some(Path::new(ISOLATED_RUBY)),
                env_fingerprint: None,
            },
        )
        .unwrap();
        assert_eq!(
            evaled
                .pod_target_xcconfig
                .get("FRAMEWORK_SEARCH_PATHS[sdk=iphoneos*]")
                .map(String::as_str),
            Some(cache.join("sentry-xcframeworks").to_string_lossy().as_ref())
        );
        let tmp_prefix = cache.join(".ruby-tmp-").to_string_lossy().into_owned();
        assert!(
            evaled
                .pod_target_xcconfig
                .get("XDEV_TEST_TMPDIR")
                .is_some_and(|v| v.starts_with(&tmp_prefix))
        );
        let leftover = fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with(".ruby-tmp-"));
        assert!(!leftover, "scoped Ruby TMPDIR must be cleaned up");
    }

    #[test]
    fn preserves_dependency_requirements_across_json_declarative_and_ruby() {
        let json = br#"{
          "name": "BdReactNative",
          "dependencies": {
            "BitdriftCapture": ["0.17.26"],
            "React-Core": []
          }
        }"#;
        let from_json = parse_podspec_json(json).unwrap();
        assert_eq!(
            from_json.dependency_requirements.get("BitdriftCapture"),
            Some(&vec!["0.17.26".to_owned()])
        );
        assert!(!from_json.dependency_requirements.contains_key("React-Core"));

        let decl = r"
Pod::Spec.new do |s|
  s.name = 'DeclDeps'
  s.dependency 'BitdriftCapture', '0.17.26'
  s.dependency 'Mantis', '~> 2.20'
end
";
        let from_decl = try_parse_declarative_podspec(decl, Some("1.0.0")).unwrap();
        assert_eq!(
            from_decl.dependency_requirements.get("BitdriftCapture"),
            Some(&vec!["0.17.26".to_owned()])
        );
        assert_eq!(
            from_decl.dependency_requirements.get("Mantis"),
            Some(&vec!["~> 2.20".to_owned()])
        );

        let dir = TempDir::new().unwrap();
        let proj = dir.path().join("proj");
        let pod_dir = proj.join("node_modules/bd");
        fs::create_dir_all(&pod_dir).unwrap();
        let podspec = pod_dir.join("BdReactNative.podspec");
        fs::write(
            &podspec,
            r"capture_version = '0.17.26'
Pod::Spec.new do |s|
  s.name = 'BdReactNative'
  s.version = '1.0.0'
  s.dependency 'BitdriftCapture', capture_version
  add_dependency(s, 'Mantis', '>= 2.20.0', '< 3.0.0')
end
",
        )
        .unwrap();
        let from_ruby = resolve_podspec(
            &podspec,
            &PodspecResolveContext {
                cache_dir: None,
                project_dir: Some(&proj),
                ios_dir: None,
                ruby_bin: Some(Path::new(ISOLATED_RUBY)),
                env_fingerprint: None,
            },
        )
        .unwrap();
        assert_eq!(
            from_ruby.dependency_requirements.get("BitdriftCapture"),
            Some(&vec!["0.17.26".to_owned()])
        );
        assert_eq!(
            from_ruby.dependency_requirements.get("Mantis"),
            Some(&vec![">= 2.20.0".to_owned(), "< 3.0.0".to_owned()])
        );
    }

    #[test]
    fn evaluates_nested_subspecs_and_header_mappings_dir_with_ruby_stub() {
        let dir = TempDir::new().unwrap();
        let podspec = dir.path().join("RNWorklets.podspec");
        fs::write(
            &podspec,
            r"
Pod::Spec.new do |s|
  s.name = 'RNWorklets'
  s.version = '0.5.1'
  s.subspec 'worklets' do |ss|
    ss.source_files = 'Common/cpp/worklets/**/*.{cpp,h}'
    ss.header_dir = 'worklets'
    ss.header_mappings_dir = 'Common/cpp/worklets'
    ss.subspec 'apple' do |sss|
      sss.source_files = 'apple/worklets/**/*.{mm,h,m}'
      sss.header_dir = 'worklets'
      sss.header_mappings_dir = 'apple/worklets'
    end
  end
end
",
        )
        .unwrap();

        let parsed =
            evaluate_podspec_with_ruby(Path::new(ISOLATED_RUBY), &podspec, Some(dir.path()))
                .unwrap();
        assert_eq!(parsed.subspecs.len(), 1);
        assert_eq!(
            parsed.subspecs[0].header_mappings_dir.as_deref(),
            Some("Common/cpp/worklets")
        );
        assert_eq!(parsed.subspecs[0].subspecs.len(), 1);
        assert_eq!(
            parsed.subspecs[0].subspecs[0]
                .header_mappings_dir
                .as_deref(),
            Some("apple/worklets")
        );

        let files = vec![
            "Common/cpp/worklets/Registries/WorkletRuntimeRegistry.h".to_owned(),
            "Common/cpp/worklets/Registries/WorkletRuntimeRegistry.cpp".to_owned(),
            "apple/worklets/apple/WorkletsModule.h".to_owned(),
            "apple/worklets/apple/WorkletsModule.mm".to_owned(),
        ];
        let plan = plan_targets_from_podspec(&parsed, &files);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].kind, DerivedTargetKind::ObjcCxx);
        assert_eq!(
            plan[0].sources,
            vec![
                "Common/cpp/worklets/Registries/WorkletRuntimeRegistry.cpp",
                "apple/worklets/apple/WorkletsModule.mm",
            ]
        );
        assert_eq!(
            plan[0].headers,
            vec![
                "Common/cpp/worklets/Registries/WorkletRuntimeRegistry.h",
                "apple/worklets/apple/WorkletsModule.h",
            ]
        );
    }

    #[test]
    fn active_subspecs_respects_default_subspecs_and_nested_paths() {
        fn names(spec: &PodSpec) -> Vec<&str> {
            active_subspecs(spec)
                .into_iter()
                .map(|s| s.name.as_str())
                .collect()
        }
        let make_tree = |defaults: Vec<&str>| PodSpec {
            name: "Demo".to_owned(),
            default_subspecs: defaults.into_iter().map(str::to_owned).collect(),
            subspecs: vec![
                PodSpec {
                    name: "worklets".to_owned(),
                    subspecs: vec![
                        PodSpec {
                            name: "apple".to_owned(),
                            ..Default::default()
                        },
                        PodSpec {
                            name: "android".to_owned(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                PodSpec {
                    name: "extra".to_owned(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            names(&make_tree(vec![])),
            vec!["worklets", "apple", "android", "extra"]
        );
        assert_eq!(names(&make_tree(vec!["extra"])), vec!["extra"]);
        assert_eq!(
            names(&make_tree(vec!["worklets/apple"])),
            vec!["worklets", "apple"]
        );
        assert_eq!(
            names(&make_tree(vec!["Demo/worklets/android"])),
            vec!["worklets", "android"]
        );
    }

    #[test]
    fn preserves_project_header_files_across_declarative_and_ruby() {
        let decl = r"
Pod::Spec.new do |s|
  s.name = 'DeclProjHeaders'
  s.source_files = 'ios/**/*.{h,m}'
  s.project_header_files = 'ios/Internal.h'
end
";
        let from_decl = try_parse_declarative_podspec(decl, Some("1.0.0")).unwrap();
        assert_eq!(from_decl.project_header_files, vec!["ios/Internal.h"]);

        let dir = TempDir::new().unwrap();
        let podspec = dir.path().join("RNScreens.podspec");
        fs::write(
            &podspec,
            r"
Pod::Spec.new do |s|
  s.name = 'RNScreens'
  s.version = '4.16.0'
  s.source_files = 'ios/**/*.{h,mm}'
  s.project_header_files = 'ios/bridging/Swift-Bridging.h'
  s.subspec 'common' do |ss|
    ss.source_files = ['common/cpp/**/*.{cpp,h}', 'cpp/**/*.{cpp,h}']
    ss.project_header_files = ['common/cpp/**/*.h', 'cpp/**/*.h']
    ss.header_dir = 'rnscreens'
  end
end
",
        )
        .unwrap();
        let from_ruby =
            evaluate_podspec_with_ruby(Path::new(ISOLATED_RUBY), &podspec, Some(dir.path()))
                .unwrap();
        assert_eq!(
            from_ruby.project_header_files,
            vec!["ios/bridging/Swift-Bridging.h"]
        );
        assert_eq!(
            from_ruby.subspecs[0].project_header_files,
            vec!["common/cpp/**/*.h", "cpp/**/*.h"]
        );
    }

    #[test]
    fn plan_targets_scopes_exclude_files_per_subspec() {
        let files = vec![
            "ios/RNCSafeAreaView.m".to_owned(),
            "ios/Fabric/RNCSafeAreaProviderComponentView.mm".to_owned(),
            "ios/Fabric/RNCSafeAreaViewComponentView.mm".to_owned(),
        ];
        let with_fabric = PodSpec {
            name: "react-native-safe-area-context".to_owned(),
            source_files: vec!["ios/**/*.{h,m,mm}".to_owned()],
            exclude_files: vec!["ios/Fabric".to_owned()],
            subspecs: vec![PodSpec {
                name: "fabric".to_owned(),
                source_files: vec!["ios/Fabric/**/*.{h,m,mm}".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let planned = plan_targets_from_podspec(&with_fabric, &files);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].sources, files);

        let without_fabric = PodSpec {
            subspecs: Vec::new(),
            ..with_fabric
        };
        let paper_planned = plan_targets_from_podspec(&without_fabric, &files);
        assert_eq!(paper_planned.len(), 1);
        assert_eq!(paper_planned[0].sources, vec!["ios/RNCSafeAreaView.m"]);
    }

    #[test]
    fn active_subspecs_follows_intra_pod_dependencies_without_cycles() {
        let spec = PodSpec {
            name: "expo-dev-launcher".to_owned(),
            default_subspecs: vec!["Main".to_owned()],
            subspecs: vec![
                PodSpec {
                    name: "Main".to_owned(),
                    dependencies: vec!["expo-dev-launcher/Unsafe".to_owned()],
                    ..Default::default()
                },
                PodSpec {
                    name: "Unsafe".to_owned(),
                    dependencies: vec!["expo-dev-launcher/Main".to_owned()],
                    ..Default::default()
                },
                PodSpec {
                    name: "Unused".to_owned(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let names: Vec<&str> = active_subspecs(&spec)
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, vec!["Main", "Unsafe"]);
    }

    #[test]
    fn plan_targets_isolates_unsafe_subspec_flags_and_shares_headers() {
        let spec = PodSpec {
            name: "expo-dev-launcher".to_owned(),
            header_dir: Some("EXDevLauncher".to_owned()),
            source_files: vec!["ios/**/*.{h,m,mm,swift}".to_owned()],
            exclude_files: vec!["ios/Unsafe/**/*.{h,m,mm,swift}".to_owned()],
            default_subspecs: vec!["Main".to_owned()],
            subspecs: vec![
                PodSpec {
                    name: "Main".to_owned(),
                    dependencies: vec!["expo-dev-launcher/Unsafe".to_owned()],
                    ..Default::default()
                },
                PodSpec {
                    name: "Unsafe".to_owned(),
                    source_files: vec!["ios/Unsafe/**/*.{h,m,mm,swift}".to_owned()],
                    compiler_flags: vec!["-x objective-c++ -std=c++20 -fno-objc-arc".to_owned()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let files = vec![
            "ios/AppDelegate.swift".to_owned(),
            "ios/EXDevLauncherController.h".to_owned(),
            "ios/EXDevLauncherController.m".to_owned(),
            "ios/Unsafe/Interceptor.h".to_owned(),
            "ios/Unsafe/Interceptor.m".to_owned(),
        ];
        let planned = plan_targets_from_podspec(&spec, &files);
        assert_eq!(planned.len(), 3);
        let swift = planned
            .iter()
            .find(|t| t.name == "expo-dev-launcherSwift")
            .unwrap();
        let objc = planned
            .iter()
            .find(|t| t.name == "expo-dev-launcher")
            .unwrap();
        let unsafe_t = planned
            .iter()
            .find(|t| t.name == "expo-dev-launcher_Unsafe")
            .unwrap();
        assert!(
            swift
                .headers
                .contains(&"ios/Unsafe/Interceptor.h".to_owned())
        );
        assert!(
            objc.headers
                .contains(&"ios/Unsafe/Interceptor.h".to_owned())
        );
        assert_eq!(objc.sources, vec!["ios/EXDevLauncherController.m"]);
        assert_eq!(objc.isolated_compiler_flags, [] as [String; 0]);
        assert_eq!(unsafe_t.sources, vec!["ios/Unsafe/Interceptor.m"]);
        assert_eq!(unsafe_t.headers, [] as [String; 0]);
        assert_eq!(
            unsafe_t.internal_dependencies,
            vec!["expo-dev-launcherSwift", "expo-dev-launcher"]
        );
        assert_eq!(
            unsafe_t.isolated_compiler_flags,
            vec!["-x objective-c++ -std=c++20 -fno-objc-arc"]
        );
    }
}
