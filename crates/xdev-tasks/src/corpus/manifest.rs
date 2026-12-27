//! Gate 0 validates the full inventory. Gate 1 also accepts partial inventories.
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use super::{Gate, quoted};
use crate::{Result, TaskError};

const MANIFEST_BYTES_MAX: u64 = 4 * 1024 * 1024;
pub(super) const TIERS: [(i64, usize); 3] = [(1, 12), (2, 36), (3, 24)];

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    Pass,
    NoXcodeDirect,
    ExpectedRefusal,
    PreGenerateNotFound,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Expo,
    BareReactNative,
    NitroUi,
    XcodeProject,
    SwiftPackage,
    Flutter,
    KotlinMultiplatform,
    RustIos,
    DotnetIos,
    BazelRefusal,
    CapacitorBoundary,
    GodotBoundary,
    NoXcodeStub,
}

impl Kind {
    pub(super) fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub(super) struct App {
    pub id: String,
    pub name: String,
    pub repository: String,
    pub subdir: String,
    pub commit: String,
    pub kind: Kind,
    pub mode: Mode,
    pub tier: i64,
    pub aux_tools: Vec<String>,
}

impl App {
    pub(super) fn bucket(&self) -> &'static str {
        match self
            .id
            .get(1..)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or_default()
        {
            1..=14 => "A",
            15..=23 => "B",
            24..=25 => "C",
            26..=45 => "D",
            46..=53 => "E",
            54..=61 => "F",
            62..=66 => "G",
            67..=69 => "H",
            70..=72 => "I",
            _ => "?",
        }
    }
}

pub(super) fn valid_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn read(path: &Path) -> Result<String> {
    if !path.is_file() {
        return Err(TaskError::new(format!(
            "manifest not found: {}",
            path.display()
        )));
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MANIFEST_BYTES_MAX + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MANIFEST_BYTES_MAX {
        return Err(TaskError::new("manifest too large"));
    }
    Ok(text)
}

fn repr(value: Option<&Value>) -> String {
    value.map_or_else(
        || "None".into(),
        |v| super::repr(&serde_json::to_value(v).unwrap_or_default()),
    )
}

fn strings(app: &Table, key: &str) -> Option<Vec<String>> {
    app.get(key)?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(String::from))
        .collect()
}

#[derive(Default)]
struct Inventory<'a> {
    ids: BTreeSet<&'a str>,
    targets: BTreeSet<(&'a str, &'a str)>,
    tiers: Vec<(i64, usize)>,
}

impl<'a> Inventory<'a> {
    fn validate_target(&mut self, id: &'a str, app: &'a Table) -> Result<()> {
        if !self.ids.insert(id) {
            return Err(TaskError::new(format!("duplicate app id: {id}")));
        }
        for field in ["name", "repository", "license"] {
            if app
                .get(field)
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(TaskError::new(format!("{id}: missing non-empty '{field}'")));
            }
        }
        let string = |key: &str| app.get(key).map_or(Some(""), Value::as_str);
        let subdir = string("subdir")
            .ok_or_else(|| TaskError::new(format!("{id}: 'subdir' must be a string")))?;
        if string("commit").is_none_or(|s| !s.is_empty() && !valid_sha(s)) {
            return Err(TaskError::new(format!(
                "{id}: 'commit' must be empty or 40 lowercase hex chars, got {}",
                repr(app.get("commit"))
            )));
        }
        let repo = string("repository").unwrap_or_default();
        if !self.targets.insert((repo, subdir)) {
            return Err(TaskError::new(format!(
                "{id}: duplicate (repository, subdir) pair ({}, {})",
                quoted(repo),
                quoted(subdir)
            )));
        }
        Ok(())
    }

    fn validate_metadata(&mut self, app: &Table, entry: &App) -> Result<()> {
        let id = &entry.id;
        let invalid =
            |key: &str| TaskError::new(format!("{id}: invalid {key} {}", repr(app.get(key))));
        if !matches!(
            app.get("expected_gate").and_then(Value::as_str),
            Some("gate_0" | "gate_1" | "gate_2" | "gate_3")
        ) {
            return Err(invalid("expected_gate"));
        }
        if !(1..=3).contains(&entry.tier) {
            return Err(invalid("tier"));
        }
        if let Some((_, count)) = self.tiers.iter_mut().find(|(t, _)| *t == entry.tier) {
            *count += 1;
        } else {
            self.tiers.push((entry.tier, 1));
        }
        if strings(app, "aux_tools").is_none() {
            return Err(TaskError::new(format!(
                "{id}: aux_tools must be a list of strings"
            )));
        }
        if strings(app, "os_targets").is_none_or(|v| v.is_empty()) {
            return Err(TaskError::new(format!(
                "{id}: os_targets must be a non-empty list of strings"
            )));
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        let expected: Vec<_> = (1..=72).map(|i| format!("C{i:02}")).collect();
        let ids: BTreeSet<_> = expected.iter().map(String::as_str).collect();
        if ids != self.ids {
            let difference = |a: &BTreeSet<&str>, b: &BTreeSet<&str>| {
                a.difference(b)
                    .map(|s| quoted(s))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(TaskError::new(format!(
                "ID mismatch (missing=[{}], extra=[{}])",
                difference(&ids, &self.ids),
                difference(&self.ids, &ids)
            )));
        }
        if !TIERS.iter().all(|t| self.tiers.contains(t)) {
            let got = self
                .tiers
                .iter()
                .map(|(t, n)| format!("{t}: {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(TaskError::new(format!(
                "expected tier counts {{1: 12, 2: 36, 3: 24}}, got {{{got}}}"
            )));
        }
        Ok(())
    }
}

fn entry<'a>(
    value: &'a Value,
    index: usize,
    gate: Gate,
    inventory: &mut Inventory<'a>,
) -> Result<App> {
    let app = value
        .as_table()
        .ok_or_else(|| TaskError::new(format!("app entry #{index} is not a table")))?;
    let field = |key: &str| app.get(key).and_then(Value::as_str).unwrap_or_default();
    let id = field("id");
    if id.is_empty() {
        return Err(TaskError::new(match gate {
            Gate::Zero => format!("app entry #{index} missing string 'id'"),
            Gate::One => "manifest entry missing 'id'".into(),
        }));
    }
    if gate == Gate::Zero {
        inventory.validate_target(id, app)?;
    }
    let invalid = |key: &str| TaskError::new(format!("{id}: invalid {key} {}", repr(app.get(key))));
    let kind = app
        .get("project_kind")
        .filter(|v| v.is_str())
        .and_then(|v| v.clone().try_into().ok())
        .ok_or_else(|| invalid("project_kind"))?;
    let mode = if gate == Gate::Zero {
        app.get("expected_gate0")
            .filter(|v| v.is_str())
            .and_then(|v| v.clone().try_into().ok())
            .ok_or_else(|| invalid("expected_gate0"))?
    } else {
        Mode::Pass
    };
    let entry = App {
        id: id.into(),
        name: field("name").into(),
        repository: field("repository").into(),
        subdir: field("subdir").into(),
        commit: app.get("commit").map_or_else(String::new, |v| {
            v.as_str().map_or_else(|| repr(Some(v)), String::from)
        }),
        kind,
        mode,
        tier: app
            .get("tier")
            .and_then(Value::as_integer)
            .unwrap_or_default(),
        aux_tools: strings(app, "aux_tools").unwrap_or_default(),
    };
    if gate == Gate::Zero {
        inventory.validate_metadata(app, &entry)?;
    }
    Ok(entry)
}

pub(super) fn parse(text: &str, gate: Gate) -> Result<Vec<App>> {
    let data: Table = toml::from_str(text).map_err(|e| TaskError::new(e.to_string()))?;
    if data.get("schema_version").and_then(Value::as_integer) != Some(1) {
        return Err(TaskError::new(format!(
            "expected schema_version = 1, got {}",
            repr(data.get("schema_version"))
        )));
    }
    let apps = data.get("app").and_then(Value::as_array);
    let apps = match gate {
        Gate::Zero => {
            apps.ok_or_else(|| TaskError::new("manifest must define [[app]] array of tables"))?
        }
        Gate::One => apps
            .filter(|v| !v.is_empty())
            .ok_or_else(|| TaskError::new("manifest must define non-empty [[app]] table list"))?,
    };
    if gate == Gate::Zero && apps.len() != 72 {
        return Err(TaskError::new(format!(
            "expected exactly 72 corpus apps, found {}",
            apps.len()
        )));
    }
    let mut inventory = Inventory::default();
    let entries = apps
        .iter()
        .enumerate()
        .map(|(i, v)| entry(v, i + 1, gate, &mut inventory))
        .collect::<Result<_>>()?;
    if gate == Gate::Zero {
        inventory.finish()?;
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = include_str!("../../../../corpus/corpus.toml");

    fn refuses(from: &str, to: &str, error: &str) {
        let changed = TEXT.replacen(from, to, 1);
        assert_ne!(TEXT, changed);
        assert_eq!(parse(&changed, Gate::Zero).unwrap_err().to_string(), error);
    }

    #[test]
    fn real_inventory_and_bucket_boundaries() {
        let apps = parse(TEXT, Gate::Zero).unwrap();
        assert_eq!(apps.len(), 72);
        for (bucket, size) in [
            ("A", 14),
            ("B", 9),
            ("C", 2),
            ("D", 20),
            ("E", 8),
            ("F", 8),
            ("G", 5),
            ("H", 3),
            ("I", 3),
        ] {
            assert_eq!(apps.iter().filter(|a| a.bucket() == bucket).count(), size);
        }
    }

    #[test]
    fn structure() {
        refuses(
            "schema_version = 1",
            "schema_version = '1'",
            "expected schema_version = 1, got '1'",
        );
        refuses(
            "schema_version = 1",
            "",
            "expected schema_version = 1, got None",
        );
        let missing = TEXT.replace("[[app]]", "[[other]]");
        assert_eq!(
            parse(&missing, Gate::Zero).unwrap_err().to_string(),
            "manifest must define [[app]] array of tables"
        );
        refuses(
            "[[app]]",
            "[[other]]",
            "expected exactly 72 corpus apps, found 71",
        );
        let non_tables = format!("schema_version=1\napp=[{}]", "1,".repeat(72));
        assert_eq!(
            parse(&non_tables, Gate::Zero).unwrap_err().to_string(),
            "app entry #1 is not a table"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("missing");
        assert_eq!(
            read(&file).unwrap_err().to_string(),
            format!("manifest not found: {}", file.display())
        );
    }

    #[test]
    fn targets() {
        for bad in ["1", "''"] {
            refuses(
                "id = \"C01\"",
                &format!("id = {bad}"),
                "app entry #1 missing string 'id'",
            );
        }
        refuses("id = \"C02\"", "id = 'C01'", "duplicate app id: C01");
        for (key, old) in [
            ("name", "Bluesky"),
            ("repository", "https://github.com/bluesky-social/social-app"),
            ("license", "MIT"),
        ] {
            for bad in ["' '", "false"] {
                refuses(
                    &format!("{key} = \"{old}\""),
                    &format!("{key} = {bad}"),
                    &format!("C01: missing non-empty '{key}'"),
                );
            }
        }
        refuses(
            "subdir = \"\"",
            "subdir = 1",
            "C01: 'subdir' must be a string",
        );
        for (bad, shown) in [
            ("1", "1"),
            ("'abc'", "'abc'"),
            (
                "'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'",
                "'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'",
            ),
        ] {
            refuses(
                "commit = \"9047df541387ca33f128be1a0fd110f36fb8acc1\"",
                &format!("commit = {bad}"),
                &format!("C01: 'commit' must be empty or 40 lowercase hex chars, got {shown}"),
            );
        }
        refuses(
            "https://github.com/pingdotgg/t3code\"\nsubdir = \"apps/mobile",
            "https://github.com/bluesky-social/social-app\"\nsubdir = \"",
            "C02: duplicate (repository, subdir) pair ('https://github.com/bluesky-social/social-app', '')",
        );
    }

    #[test]
    fn metadata_and_counts() {
        for (key, old) in [
            ("project_kind", "expo"),
            ("expected_gate0", "pass"),
            ("expected_gate", "gate_3"),
        ] {
            for bad in ["'unknown'", "7"] {
                refuses(
                    &format!("{key} = \"{old}\""),
                    &format!("{key} = {bad}"),
                    &format!("C01: invalid {key} {bad}"),
                );
            }
        }
        for bad in ["4", "'1'"] {
            refuses(
                "tier = 1",
                &format!("tier = {bad}"),
                &format!("C01: invalid tier {bad}"),
            );
        }
        for bad in ["1", "[1]"] {
            refuses(
                "aux_tools = []",
                &format!("aux_tools = {bad}"),
                "C01: aux_tools must be a list of strings",
            );
            refuses(
                "os_targets = [\"ios\"]",
                &format!("os_targets = {bad}"),
                "C01: os_targets must be a non-empty list of strings",
            );
        }
        refuses(
            "os_targets = [\"ios\"]",
            "os_targets = []",
            "C01: os_targets must be a non-empty list of strings",
        );
        refuses(
            "id = \"C01\"",
            "id = 'C73'",
            "ID mismatch (missing=['C01'], extra=['C73'])",
        );
        refuses(
            "tier = 1",
            "tier = 2",
            "expected tier counts {1: 12, 2: 36, 3: 24}, got {2: 37, 1: 11, 3: 24}",
        );
    }

    #[test]
    fn gate_one_allows_partial_inventories() {
        let one = "schema_version=1\n[[app]]\nid='C01'\nproject_kind='expo'";
        assert_eq!(parse(one, Gate::One).unwrap().len(), 1);
        for (input, error) in [
            (
                "schema_version=1\napp=[]",
                "manifest must define non-empty [[app]] table list",
            ),
            ("schema_version=1\n[[app]]", "manifest entry missing 'id'"),
            (
                "schema_version=1\n[[app]]\nid='C01'",
                "C01: invalid project_kind None",
            ),
        ] {
            assert_eq!(parse(input, Gate::One).unwrap_err().to_string(), error);
        }
    }
}
