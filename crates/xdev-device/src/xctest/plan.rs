//! Resolve a single installed test target from either xctestrun format.
use super::dtx::{field, invalid};
use crate::debugger::App;
use crate::error::{DeviceError, Result};
use idevice::dvt::xctest::TestConfig;
use plist::{Dictionary, Value};
use std::io::Read as _;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Ui,
    Hosted,
    Logic,
}

#[derive(Default, Clone)]
pub struct Plan {
    pub runner: String,
    pub target: Option<String>,
    pub module: Option<String>,
    pub kind: Kind,
    pub only: Vec<String>,
    pub skip: Vec<String>,
    pub env: Dictionary,
    pub args: Vec<String>,
    pub target_env: Dictionary,
    pub target_args: Vec<String>,
    pub time_limit: Option<u64>,
    pub attempts: Option<u32>,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn bad() -> DeviceError {
    DeviceError::invalid(
        "use a valid format 1 or 2 .xctestrun file with one enabled matching target",
    )
}
fn string(v: &Value, k: &str) -> Option<String> {
    field(v, k)?.as_string().map(str::to_owned)
}
fn strings(v: &Value, k: &str) -> Result<Vec<String>> {
    let Some(list) = field(v, k) else {
        return Ok(vec![]);
    };
    list.as_array()
        .filter(|a| a.len() <= 4096)
        .ok_or_else(bad)?
        .iter()
        .map(|v| v.as_string().map(str::to_owned).ok_or_else(bad))
        .collect()
}
fn environment(v: &Value, k: &str) -> Result<Dictionary> {
    let Some(env) = field(v, k) else {
        return Ok(Dictionary::new());
    };
    env.as_dictionary()
        .filter(|d| d.len() <= 4096 && d.values().all(|v| v.as_string().is_some()))
        .cloned()
        .ok_or_else(bad)
}

fn enabled(v: &Value) -> bool {
    field(v, "IsEnabled").and_then(Value::as_boolean) != Some(false)
}

fn select<'a>(
    root: &'a Value,
    runner: &str,
    configuration: Option<&str>,
    module: Option<&str>,
) -> Result<&'a Value> {
    let mut entries = Vec::new();
    if let Some(configs) = field(root, "TestConfigurations") {
        for config in configs.as_array().ok_or_else(bad)? {
            if !enabled(config)
                || configuration.is_some_and(|n| string(config, "Name").as_deref() != Some(n))
            {
                continue;
            }
            entries.extend(
                field(config, "TestTargets")
                    .and_then(Value::as_array)
                    .ok_or_else(bad)?,
            );
        }
    } else {
        if configuration.is_some() {
            return Err(bad());
        }
        entries.extend(
            root.as_dictionary()
                .ok_or_else(bad)?
                .iter()
                .filter(|(k, _)| !k.starts_with("__"))
                .map(|(_, v)| v),
        );
    }
    let mut matches = entries.into_iter().filter(|v| {
        enabled(v)
            && string(v, "TestHostBundleIdentifier").is_none_or(|s| s == runner)
            && module.is_none_or(|m| module_name(v).as_deref() == Some(m))
    });
    let first = matches.next().ok_or_else(bad)?;
    if matches.next().is_some() {
        return Err(bad());
    }
    Ok(first)
}
fn module_name(v: &Value) -> Option<String> {
    string(v, "TestBundlePath")
        .and_then(|path| {
            path.rsplit('/')
                .next()?
                .strip_suffix(".xctest")
                .map(str::to_owned)
        })
        .or_else(|| string(v, "BlueprintName"))
}
impl Plan {
    /// Reads an installed target's arguments, filters and launch settings.
    ///
    /// # Errors
    /// Rejects oversized files and ambiguous or malformed targets.
    pub fn read(
        path: &Path,
        runner: &str,
        configuration: Option<&str>,
        module: Option<&str>,
    ) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(4_194_305).read_to_end(&mut bytes))
            .map_err(|e| DeviceError::local_io(path, &e))?;
        if bytes.len() > 4_194_304 {
            return Err(bad());
        }
        let root = Value::from_reader(std::io::Cursor::new(bytes)).map_err(|_| bad())?;
        if field(&root, "__xctestrun_metadata__")
            .and_then(|m| field(m, "FormatVersion"))
            .is_some_and(|n| !matches!(n.as_unsigned_integer(), Some(1 | 2)))
        {
            return Err(bad());
        }
        let v = select(&root, runner, configuration, module)?;
        let target = string(v, "UITargetAppBundleIdentifier");
        let kind = if target.is_some()
            || field(v, "IsUITestBundle").and_then(Value::as_boolean) == Some(true)
        {
            Kind::Ui
        } else if field(v, "IsAppHostedTestBundle").and_then(Value::as_boolean) == Some(true) {
            Kind::Hosted
        } else {
            Kind::Logic
        };
        Ok(Self {
            runner: runner.into(),
            target,
            module: module_name(v),
            kind,
            only: strings(v, "OnlyTestIdentifiers")?,
            skip: strings(v, "SkipTestIdentifiers")?,
            env: environment(v, "EnvironmentVariables")?,
            args: strings(v, "CommandLineArguments")?,
            target_env: environment(v, "UITargetAppEnvironmentVariables")?,
            target_args: strings(v, "UITargetAppCommandLineArguments")?,
            time_limit: field(v, "MaximumTestExecutionTimeAllowance")
                .and_then(Value::as_unsigned_integer),
            attempts: field(v, "TestIterations")
                .and_then(Value::as_unsigned_integer)
                .map(u32::try_from)
                .transpose()
                .map_err(|_| bad())?,
        })
    }
}

pub(super) struct Config {
    pub id: String,
    pub path: String,
    pub bytes: Vec<u8>,
    pub uuid: Vec<u8>,
    pub caps: Vec<u8>,
    pub control: Vec<u8>,
    pub launch: Vec<Value>,
}

fn binary(v: &Value) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    v.to_writer_binary(&mut bytes).map_err(|_| invalid())?;
    Ok(bytes)
}
fn root(v: &Value) -> Result<usize> {
    field(v, "$top")
        .and_then(|t| field(t, "root"))
        .and_then(Value::as_uid)
        .and_then(|u| usize::try_from(u.get()).ok())
        .ok_or_else(invalid)
}
fn objects(v: &mut Value) -> Result<&mut Vec<Value>> {
    v.as_dictionary_mut()
        .and_then(|d| d.get_mut("$objects"))
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid)
}
// Handshake arguments must contain only their own object graph. In particular
// the daemon does not need the target environment when it receives the UUID.
fn copy_refs(value: &mut Value, src: &[Value], dest: &mut Vec<Value>, depth: u8) -> Result<()> {
    let next = depth.checked_sub(1).ok_or_else(invalid)?;
    match value {
        Value::Uid(uid) if uid.get() != 0 => {
            let index = usize::try_from(uid.get()).map_err(|_| invalid())?;
            let mut obj = src.get(index).ok_or_else(invalid)?.clone();
            copy_refs(&mut obj, src, dest, next)?;
            *value = push(dest, obj);
        }
        Value::Array(items) => {
            for item in items {
                copy_refs(item, src, dest, next)?;
            }
        }
        Value::Dictionary(dict) => {
            for item in dict.values_mut() {
                copy_refs(item, src, dest, next)?;
            }
        }
        _ => (),
    }
    Ok(())
}
fn subarchive(v: &Value, key: &str) -> Result<Vec<u8>> {
    let obj = field(v, "$objects")
        .and_then(Value::as_array)
        .and_then(|a| a.get(root(v).ok()?))
        .ok_or_else(invalid)?;
    let mut reference = field(obj, key).ok_or_else(invalid)?.clone();
    let mut dest = vec!["$null".into()];
    let src = field(v, "$objects")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    copy_refs(&mut reference, src, &mut dest, 16)?;
    binary(&crate::debugger::dict([
        ("$version", 100_000_u32.into()),
        ("$archiver", "NSKeyedArchiver".into()),
        ("$objects", Value::Array(dest)),
        ("$top", crate::debugger::dict([("root", reference)])),
    ]))
}

// Use NSSet for filters, even on versions where the runner accepts NSArray.
fn patch(v: &mut Value, ui: bool, target: bool) -> Result<()> {
    let index = root(v)?;
    let entries = objects(v)?;
    let class = Value::Uid(plist::Uid::new(entries.len() as u64));
    entries.push(crate::debugger::dict([
        ("$classname", "NSSet".into()),
        (
            "$classes",
            Value::Array(vec!["NSSet".into(), "NSObject".into()]),
        ),
    ]));
    let obj = entries
        .get_mut(index)
        .and_then(Value::as_dictionary_mut)
        .ok_or_else(invalid)?;
    obj.insert("initializeForUITesting".into(), ui.into());
    obj.insert("systemAttachmentLifetime".into(), 0i64.into());
    if !target {
        obj.insert(
            "targetApplicationPath".into(),
            Value::Uid(plist::Uid::new(0)),
        );
    }
    for key in ["testsToRun", "testsToSkip"] {
        let reference = entries
            .get(index)
            .and_then(|o| field(o, key))
            .and_then(Value::as_uid)
            .ok_or_else(invalid)?
            .get();
        if reference != 0 {
            let set = entries
                .get_mut(usize::try_from(reference).map_err(|_| invalid())?)
                .and_then(Value::as_dictionary_mut)
                .ok_or_else(invalid)?;
            set.insert("$class".into(), class.clone());
        }
    }
    Ok(())
}

fn session_id() -> Result<[u8; 16]> {
    let mut random = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|e| DeviceError::local_io(Path::new("/dev/urandom"), &e))?;
    let number = u128::from_be_bytes(random);
    let masked =
        (number & !(0xf000_u128 << 64) & !(3_u128 << 62)) | (4_u128 << 76) | (2_u128 << 62);
    Ok(masked.to_be_bytes())
}
fn settings(plan: &Plan, runner: &App, target: Option<&App>) -> TestConfig {
    TestConfig {
        runner_bundle_id: runner.bundle.clone(),
        runner_app_path: runner.path.clone(),
        runner_app_container: runner.container.clone(),
        runner_bundle_executable: runner.executable.clone(),
        target_bundle_id: plan.target.clone(),
        target_app_path: target.map(|a| a.path.clone()),
        target_app_env: Some(plan.target_env.clone()),
        target_app_args: Some(plan.target_args.clone()),
        tests_to_run: (!plan.only.is_empty()).then(|| plan.only.clone()),
        tests_to_skip: (!plan.skip.is_empty()).then(|| plan.skip.clone()),
        runner_env: None,
        runner_args: None,
    }
}
pub(super) fn build(plan: &Plan, apps: &[App], version: u32) -> Result<Config> {
    let find = |id: &str| {
        apps.iter()
            .find(|a| a.bundle == id)
            .ok_or_else(|| DeviceError::invalid("install the signed runner and target app first"))
    };
    let runner = find(&plan.runner)?;
    if plan
        .env
        .values()
        .chain(plan.target_env.values())
        .any(|v| v.as_string().is_none())
    {
        return Err(bad());
    }
    let target = plan.target.as_deref().map(find).transpose()?;
    let module = plan.module.as_deref().unwrap_or_else(|| {
        runner
            .executable
            .strip_suffix("-Runner")
            .unwrap_or(&runner.executable)
    });
    if module.is_empty() || module.contains('/') || module.chars().any(char::is_control) {
        return Err(bad());
    }
    if version < 14 && !runner.container.starts_with('/') {
        return Err(DeviceError::protocol("the runner has no data container"));
    }
    let random = session_id()?;
    let cfg = settings(plan, runner, target);
    let mut xc = cfg.build_xctest_configuration(
        format!("{:032x}", u128::from_be_bytes(random))
            .parse()
            .map_err(|_| invalid())?,
        u8::try_from(version).map_err(|_| invalid())?,
    )?;
    xc.ide_capabilities
        .capabilities
        .remove("delayed attachment transfer");
    xc.product_module_name = module.into();
    let plugin = format!("{}/PlugIns/{module}.xctest", runner.path);
    xc.test_bundle_url = format!(
        "file://{}",
        plugin
            .replace('%', "%25")
            .replace(' ', "%20")
            .replace('#', "%23")
            .replace('?', "%3F")
    );
    let id = xc.session_identifier.to_string().to_ascii_uppercase();
    let path = format!("/tmp/{id}.xctestconfiguration");
    let mut archive =
        Value::from_reader(std::io::Cursor::new(xc.to_archive_bytes()?)).map_err(|_| invalid())?;
    xc.ide_capabilities.capabilities.clear();
    let empty =
        Value::from_reader(std::io::Cursor::new(xc.to_archive_bytes()?)).map_err(|_| invalid())?;
    patch(&mut archive, plan.kind == Kind::Ui, target.is_some())?;
    if version >= 17 {
        filters(&mut archive, plan)?;
    }
    let launch = launch(plan, runner, version, &id, &path, &plugin);
    Ok(Config {
        id,
        path,
        bytes: binary(&archive)?,
        uuid: subarchive(&archive, "sessionIdentifier")?,
        caps: subarchive(&archive, "IDECapabilities")?,
        control: subarchive(&empty, "IDECapabilities")?,
        launch,
    })
}

fn launch(plan: &Plan, app: &App, version: u32, id: &str, path: &str, plugin: &str) -> Vec<Value> {
    let mut env = plan.env.clone();
    let prefix = if version >= 17 {
        "/System/Developer"
    } else {
        "/Developer"
    };
    if version >= 17 {
        env.insert("XCTestManagerVariant".into(), "DDI".into());
    }
    let config = if version >= 14 {
        String::new()
    } else {
        format!("{}{path}", app.container)
    };
    for (k, v) in [
        ("XCTestConfigurationFilePath", config),
        ("XCTestBundlePath", plugin.into()),
        ("XCTestSessionIdentifier", id.into()),
        ("NSUnbufferedIO", "YES".into()),
        (
            "DYLD_FRAMEWORK_PATH",
            format!("{}/Frameworks:{prefix}/Library/Frameworks", app.path),
        ),
        (
            "DYLD_LIBRARY_PATH",
            format!("{}/Frameworks:{prefix}/usr/lib", app.path),
        ),
    ] {
        env.insert(k.into(), Value::String(v));
    }
    let mut libraries = "/Developer/usr/lib/libMainThreadChecker.dylib".to_owned();
    if plan.kind == Kind::Hosted {
        libraries.push(':');
        libraries.push_str(prefix);
        libraries.push_str("/usr/lib/libXCTestBundleInject.dylib");
        env.insert("XCInjectBundleInto".into(), app.binary().into());
    }
    env.insert("DYLD_INSERT_LIBRARIES".into(), libraries.into());
    let args = [
        "-NSTreatUnknownArgumentsAsOpen",
        "NO",
        "-ApplePersistenceIgnoreState",
        "YES",
    ]
    .into_iter()
    .chain(plan.args.iter().map(String::as_str))
    .map(Value::from)
    .collect();
    let mut opts = Dictionary::new();
    opts.insert("StartSuspendedKey".into(), false.into());
    if version >= 12 {
        opts.insert("ActivateSuspended".into(), true.into());
    }
    vec![
        "".into(),
        app.bundle.clone().into(),
        Value::Dictionary(env),
        Value::Array(args),
        Value::Dictionary(opts),
    ]
}

// go-ios nskeyedarchiver/objectivec_classes.go documents the private classes.
// Keep the string sets as well for runners built by older toolchains.
fn push(entries: &mut Vec<Value>, value: Value) -> Value {
    let uid = plist::Uid::new(entries.len() as u64);
    entries.push(value);
    Value::Uid(uid)
}
fn class(entries: &mut Vec<Value>, name: &str) -> Value {
    let mut hierarchy = vec![name.into()];
    if name == "NSMutableArray" {
        hierarchy.push("NSArray".into());
    }
    hierarchy.push("NSObject".into());
    push(
        entries,
        crate::debugger::dict([
            ("$classname", name.into()),
            ("$classes", Value::Array(hierarchy)),
        ]),
    )
}
fn identifiers(entries: &mut Vec<Value>, specs: &[String]) -> Result<Value> {
    use crate::debugger::dict;
    let leaf = class(entries, "XCTTestIdentifier");
    let array = class(entries, "NSArray");
    let mut ids = Vec::new();
    for spec in specs {
        if spec.len() > 4096 || spec.split('/').count() > 32 || spec.split('/').any(str::is_empty) {
            return Err(bad());
        }
        let parts: Vec<_> = spec
            .split('/')
            .map(|part| push(entries, part.into()))
            .collect();
        let option = if parts.len() == 1 { 3u32 } else { 2 };
        let components = push(
            entries,
            dict([
                ("$class", array.clone()),
                ("NS.objects", Value::Array(parts)),
            ]),
        );
        ids.push(push(
            entries,
            dict([
                ("$class", leaf.clone()),
                ("c", components),
                ("o", option.into()),
            ]),
        ));
    }
    let mutable = class(entries, "NSMutableArray");
    let list = push(
        entries,
        dict([("$class", mutable), ("NS.objects", Value::Array(ids))]),
    );
    let set = class(entries, "XCTTestIdentifierSet");
    Ok(push(
        entries,
        dict([("$class", set), ("identifiers", list)]),
    ))
}

fn filters(archive: &mut Value, plan: &Plan) -> Result<()> {
    let index = root(archive)?;
    let entries = objects(archive)?;
    for (key, specs) in [
        ("testIdentifiersToRun", &plan.only),
        ("testIdentifiersToSkip", &plan.skip),
    ] {
        if !specs.is_empty() {
            let set = identifiers(entries, specs)?;
            entries
                .get_mut(index)
                .and_then(Value::as_dictionary_mut)
                .ok_or_else(invalid)?
                .insert(key.into(), set);
        }
    }
    Ok(())
}
