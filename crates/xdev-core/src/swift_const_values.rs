//! Reads the constant values the Swift compiler extracts for types with well-known conformances.
//!
//! Swift Build passes `-emit-const-values` for every Swift target and names the output
//! `<source>.swiftconstvalues`. Each file is a JSON array of types with their mangled names,
//! conformances, and property initializers, so nothing here parses Swift source.

use serde::Deserialize;
use serde_json::Value;

use crate::error::{ErrorCode, XdevError};

/// Largest number of types read from one `.swiftconstvalues` file.
pub const CONST_TYPES_MAX: usize = 100_000;

/// One Swift type and the compile-time facts the compiler recorded about it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwiftConstType {
    /// Fully qualified name, such as `Module.Outer.Nested`.
    pub type_name: String,
    /// Mangled name without the `$s` prefix, such as `6Module5OuterV6NestedV`.
    pub mangled_type_name: String,
    /// Fully qualified protocols, including inherited ones.
    #[serde(default)]
    conformances: Vec<String>,
    #[serde(default)]
    associated_type_aliases: Vec<AssociatedType>,
    /// Stored and computed properties in declaration order.
    #[serde(default)]
    pub properties: Vec<ConstProperty>,
    /// Enum cases in declaration order; empty for other kinds of type.
    #[serde(default)]
    pub cases: Vec<ConstEnumCase>,
    /// `@available` attributes on the type itself.
    #[serde(default)]
    pub availability_attributes: Vec<ConstAvailability>,
}

/// The type bound to one associated type of a conformance.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssociatedType {
    type_alias_name: String,
    #[serde(default)]
    substituted_type_name: String,
    #[serde(default)]
    opaque_type_protocol_requirements: Vec<String>,
    #[serde(default)]
    opaque_type_same_type_requirements: Vec<SameTypeRequirement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SameTypeRequirement {
    type_alias_name: String,
    #[serde(default)]
    substituted_type_name: String,
}

/// One property with its initializer, when the compiler could evaluate it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstProperty {
    pub label: String,
    /// Fully qualified Swift type; the wrapped value's type for a property with a wrapper.
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(default, deserialize_with = "flag")]
    pub is_static: bool,
    #[serde(flatten)]
    pub value: ConstValue,
    /// Property wrappers with only the arguments the source spells out.
    #[serde(default)]
    pub property_wrappers: Vec<ConstCall>,
}

/// One enum case with its raw value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstEnumCase {
    pub name: String,
    #[serde(default)]
    pub raw_value: Option<String>,
}

/// One `@available` attribute.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstAvailability {
    pub platform: String,
    #[serde(default)]
    pub introduced_version: Option<String>,
    #[serde(default)]
    pub deprecated_version: Option<String>,
    #[serde(default)]
    pub obsoleted_version: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    pub is_unavailable: bool,
}

/// An initializer, static function, or property wrapper call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ConstCall {
    #[serde(rename = "type", default)]
    pub type_name: String,
    #[serde(default)]
    pub arguments: Vec<ConstArgument>,
}

/// One labeled call argument.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ConstArgument {
    #[serde(default)]
    pub label: String,
    #[serde(rename = "type", default)]
    pub type_name: String,
    #[serde(flatten)]
    pub value: ConstValue,
}

/// A Swift expression the compiler evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "RawValue")]
pub enum ConstValue {
    /// A string, number, or Boolean literal, spelled as text.
    Literal(String),
    Nil,
    Call(ConstCall),
    /// An enum case or static member, by name.
    Member(String),
    /// A static function call, such as `.foreground(.deferred)`.
    MemberCall(String, Vec<ConstArgument>),
    Array(Vec<Self>),
    Dictionary(Vec<(Self, Self)>),
    /// Literal text and interpolated key paths.
    Interpolated(Vec<Self>),
    /// A key path, such as `$slot`.
    KeyPath(String),
    /// Expressions in a result builder.
    Builder(Vec<Self>),
    /// Anything only known at run time, or not modeled here.
    Runtime,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawValue {
    #[serde(default)]
    value_kind: String,
    #[serde(default)]
    value: Value,
}

impl From<RawValue> for ConstValue {
    fn from(raw: RawValue) -> Self {
        Self::from_kind(&raw.value_kind, raw.value).unwrap_or(Self::Runtime)
    }
}

impl ConstValue {
    fn from_kind(kind: &str, value: Value) -> Option<Self> {
        #[derive(Deserialize)]
        struct Entry {
            key: ConstValue,
            value: ConstValue,
        }
        #[derive(Deserialize)]
        struct Element {
            element: ConstValue,
        }
        let text = |field: &str| value.get(field)?.as_str().map(str::to_owned);
        Some(match kind {
            "RawLiteral" => Self::Literal(value.as_str()?.to_owned()),
            "NilLiteral" => Self::Nil,
            "InitCall" => Self::Call(serde_json::from_value(value).ok()?),
            "Enum" => Self::Member(text("name")?),
            "MemberReference" => Self::Member(text("memberLabel")?),
            "StaticFunctionCall" => {
                let label = text("memberLabel")?;
                let call: ConstCall = serde_json::from_value(value).ok()?;
                Self::MemberCall(label, call.arguments)
            }
            "Array" | "Tuple" => Self::Array(serde_json::from_value(value).ok()?),
            "Dictionary" => {
                let entries: Vec<Entry> = serde_json::from_value(value).ok()?;
                Self::Dictionary(entries.into_iter().map(|e| (e.key, e.value)).collect())
            }
            "InterpolatedStringLiteral" => {
                Self::Interpolated(serde_json::from_value(value.get("segments")?.clone()).ok()?)
            }
            "KeyPath" => Self::KeyPath(text("path")?),
            "Builder" => {
                let members: Vec<Element> =
                    serde_json::from_value(value.get("members")?.clone()).ok()?;
                Self::Builder(members.into_iter().map(|m| m.element).collect())
            }
            _ => return None,
        })
    }

    /// Returns the text of a literal.
    #[must_use]
    pub const fn literal(&self) -> Option<&str> {
        match self {
            Self::Literal(text) => Some(text.as_str()),
            _ => None,
        }
    }

    /// Returns the name of an enum case or static member.
    #[must_use]
    pub const fn member(&self) -> Option<&str> {
        match self {
            Self::Member(name) => Some(name.as_str()),
            _ => None,
        }
    }

    /// Returns the items of an array or tuple.
    #[must_use]
    pub const fn items(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Returns the call behind an initializer expression.
    #[must_use]
    pub const fn call(&self) -> Option<&ConstCall> {
        match self {
            Self::Call(call) => Some(call),
            _ => None,
        }
    }
}

impl ConstCall {
    /// Returns the value of the argument with `label`.
    #[must_use]
    pub fn argument(&self, label: &str) -> Option<&ConstValue> {
        let found = self.arguments.iter().find(|arg| arg.label == label)?;
        Some(&found.value)
    }
}

impl SwiftConstType {
    /// Returns the module the type is declared in.
    #[must_use]
    pub fn module(&self) -> &str {
        self.type_name.split('.').next().unwrap_or_default()
    }

    /// Returns the last component of the type's name.
    #[must_use]
    pub fn simple_name(&self) -> &str {
        self.type_name.rsplit('.').next().unwrap_or_default()
    }

    /// Returns whether the type conforms to `protocol` from the `AppIntents` framework.
    #[must_use]
    pub fn conforms_to(&self, protocol: &str) -> bool {
        self.app_intents_protocols().any(|name| name == protocol)
    }

    /// Lists the `AppIntents` protocols the type conforms to, without the module name.
    pub fn app_intents_protocols(&self) -> impl Iterator<Item = &str> {
        self.conformances
            .iter()
            .filter_map(|name| name.strip_prefix("AppIntents."))
    }

    /// Returns the static property `label`.
    #[must_use]
    pub fn static_property(&self, label: &str) -> Option<&ConstProperty> {
        self.properties
            .iter()
            .find(|property| property.is_static && property.label == label)
    }

    /// Returns the type bound to the associated type `name`, such as `Swift.Never`.
    #[must_use]
    pub fn associated_type(&self, name: &str) -> Option<&str> {
        let found = self.associated(name)?;
        Some(found.substituted_type_name.as_str())
    }

    /// Lists the protocols an opaque associated type such as `some IntentResult` promises.
    #[must_use]
    pub fn opaque_requirements(&self, name: &str) -> &[String] {
        self.associated(name)
            .map_or(&[], |found| &found.opaque_type_protocol_requirements)
    }

    /// Returns the type an opaque associated type fixes for `requirement`.
    #[must_use]
    pub fn opaque_same_type(&self, name: &str, requirement: &str) -> Option<&str> {
        self.associated(name)?
            .opaque_type_same_type_requirements
            .iter()
            .find(|same| same.type_alias_name == requirement)
            .map(|same| same.substituted_type_name.as_str())
    }

    fn associated(&self, name: &str) -> Option<&AssociatedType> {
        self.associated_type_aliases
            .iter()
            .find(|alias| alias.type_alias_name == name)
    }
}

/// Parses one `.swiftconstvalues` file.
///
/// # Errors
///
/// Returns [`XdevError`] when `bytes` is not the JSON array the compiler writes, or lists more
/// than [`CONST_TYPES_MAX`] types.
pub fn parse_swift_const_values(bytes: &[u8]) -> Result<Vec<SwiftConstType>, XdevError> {
    let types: Vec<SwiftConstType> = serde_json::from_slice(bytes).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid Swift const values: {err}"),
        )
    })?;
    if types.len() > CONST_TYPES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("Swift const values list more than {CONST_TYPES_MAX} types"),
        ));
    }
    Ok(types)
}

/// The compiler writes property flags as the strings `"true"` and `"false"`.
fn flag<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(value == Value::Bool(true) || value == "true")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property(json: &str) -> ConstProperty {
        serde_json::from_str(json).unwrap()
    }

    fn literal(text: &str) -> ConstValue {
        ConstValue::Literal(text.to_owned())
    }

    #[test]
    fn reads_types_with_wrapped_parameters() {
        let types = parse_swift_const_values(
            br#"[{
                "typeName": "Widgets.Outer.Pick", "mangledTypeName": "7Widgets5OuterV4PickV",
                "kind": "struct", "file": "/src/Pick.swift", "line": 3,
                "conformances": ["AppIntents.AppIntent", "Swift.Sendable"],
                "associatedTypeAliases": [
                    {"typeAliasName": "PerformResult",
                     "substitutedTypeName": "some AppIntents.ReturnsValue<Swift.Int>",
                     "opaqueTypeProtocolRequirements": ["AppIntents.ReturnsValue"],
                     "opaqueTypeSameTypeRequirements": [
                        {"typeAliasName": "AppIntents.IntentResult.Value",
                         "substitutedTypeName": "Swift.Int"}]}],
                "availabilityAttributes": [
                    {"platform": "iOS", "introducedVersion": "18.0", "isUnavailable": false}],
                "properties": [{
                    "label": "slot", "type": "Swift.Optional<Swift.String>",
                    "isStatic": "false", "isComputed": "true", "valueKind": "Runtime",
                    "propertyWrappers": [{"type": "AppIntents.IntentParameter", "arguments": [
                        {"label": "title", "type": "Foundation.LocalizedStringResource",
                         "valueKind": "RawLiteral", "value": "Slot"}]}]}]
            }]"#,
        )
        .unwrap();

        let [ty] = types.as_slice() else {
            panic!("expected one type: {types:?}");
        };
        assert_eq!(ty.simple_name(), "Pick");
        assert!(ty.conforms_to("AppIntent"));
        assert!(!ty.conforms_to("Sendable"));
        assert_eq!(
            ty.opaque_requirements("PerformResult"),
            ["AppIntents.ReturnsValue"]
        );
        assert_eq!(
            ty.opaque_same_type("PerformResult", "AppIntents.IntentResult.Value"),
            Some("Swift.Int")
        );
        assert_eq!(ty.associated_type("Entity"), None);
        assert_eq!(
            ty.availability_attributes[0].introduced_version.as_deref(),
            Some("18.0")
        );
        let slot = &ty.properties[0];
        assert!(!slot.is_static);
        assert_eq!(slot.value, ConstValue::Runtime);
        assert_eq!(
            slot.property_wrappers[0].argument("title"),
            Some(&literal("Slot"))
        );
    }

    #[test]
    fn reads_every_modeled_expression() {
        let value = |kind: &str, value: &str| {
            property(&format!(
                r#"{{"label": "x", "type": "T", "isStatic": "true",
                     "valueKind": "{kind}", "value": {value}}}"#
            ))
            .value
        };
        let member = |name: &str| ConstValue::Member(name.to_owned());

        assert_eq!(value("RawLiteral", r#""-1""#), literal("-1"));
        assert_eq!(value("NilLiteral", "null"), ConstValue::Nil);
        assert_eq!(value("Enum", r#"{"name": "red"}"#), member("red"));
        assert_eq!(
            value(
                "MemberReference",
                r#"{"baseType": "T", "memberLabel": "background"}"#
            ),
            member("background")
        );
        assert_eq!(
            value(
                "StaticFunctionCall",
                r#"{"type": "T", "memberLabel": "foreground", "arguments": [
                    {"label": "", "type": "M", "valueKind": "Enum", "value": {"name": "deferred"}}]}"#
            ),
            ConstValue::MemberCall(
                "foreground".to_owned(),
                vec![ConstArgument {
                    label: String::new(),
                    type_name: "M".to_owned(),
                    value: member("deferred"),
                }]
            )
        );
        assert_eq!(
            value("Tuple", r#"[{"valueKind": "RawLiteral", "value": "1"}]"#),
            ConstValue::Array(vec![literal("1")])
        );
        assert_eq!(
            value(
                "Dictionary",
                r#"[{"key": {"valueKind": "Enum", "value": {"name": "red"}},
                     "value": {"valueKind": "RawLiteral", "value": "Red"}}]"#
            ),
            ConstValue::Dictionary(vec![(member("red"), literal("Red"))])
        );
        assert_eq!(
            value(
                "InterpolatedStringLiteral",
                r#"{"segments": [{"valueKind": "KeyPath", "value": {"path": "$slot"}}]}"#
            ),
            ConstValue::Interpolated(vec![ConstValue::KeyPath("$slot".to_owned())])
        );
        assert_eq!(
            value(
                "Builder",
                r#"{"type": "", "members": [{"kind": "buildExpression",
                    "element": {"valueKind": "RawLiteral", "value": "a"}}]}"#
            ),
            ConstValue::Builder(vec![literal("a")])
        );
    }

    #[test]
    fn treats_unknown_expressions_as_computed() {
        for value in [
            r#""valueKind": "Runtime""#,
            r#""valueKind": "SomethingNew", "value": {"a": 1}"#,
            r#""valueKind": "Enum", "value": 7"#,
            r#""valueKind": "InitCall", "value": {"arguments": "none"}"#,
            r#""valueKind": "RawLiteral""#,
        ] {
            let json = format!(r#"{{"label": "x", "type": "T", "isStatic": "false", {value}}}"#);
            assert_eq!(property(&json).value, ConstValue::Runtime, "{value}");
        }
    }

    #[test]
    fn rejects_malformed_files() {
        for bytes in [&b""[..], b"{}", b"[{}]", br#"[{"typeName": "A"}]"#, b"[1"] {
            let err = parse_swift_const_values(bytes).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidManifest);
        }
        assert_eq!(parse_swift_const_values(b"[]").unwrap(), Vec::new());
    }
}
