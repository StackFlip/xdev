//! Maps Swift types and compile-time constants to the value descriptions App Intents metadata uses.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::swift_const_values::{ConstValue, SwiftConstType};

const STRING: u8 = 0;
const BOOL: u8 = 1;
const INT: u8 = 2;
const DOUBLE: u8 = 7;
const DATE: u8 = 8;
const DATE_COMPONENTS: u8 = 9;
const PLACEMARK: u8 = 10;
const URL: u8 = 11;
const ATTRIBUTED_STRING: u8 = 12;
const INTENT_FILE: u8 = 12;

/// The App Intents types one bundle links, by fully qualified Swift name.
pub(crate) struct TypeCatalog<'a>(BTreeMap<&'a str, &'a SwiftConstType>);

/// What a parameter, property, or result holds.
pub(crate) enum ValueType<'a> {
    Primitive(u8),
    /// A value type the App Intents framework declares, such as `IntentFile`.
    Framework(u8),
    Enumeration(&'a SwiftConstType),
    Entity(&'a SwiftConstType),
    Array(Box<Self>),
}

impl<'a> TypeCatalog<'a> {
    pub(crate) fn new(types: impl Iterator<Item = &'a SwiftConstType>) -> Self {
        Self(types.map(|ty| (ty.type_name.as_str(), ty)).collect())
    }

    pub(crate) fn get(&self, type_name: &str) -> Option<&'a SwiftConstType> {
        self.0.get(type_name).copied()
    }

    /// Lists the types sorted by name.
    pub(crate) fn types(&self) -> impl Iterator<Item = &'a SwiftConstType> {
        self.0.values().copied()
    }

    /// Resolves a fully qualified Swift type and whether it is optional. Returns `None` for a type
    /// the metadata cannot describe, including one this bundle does not link.
    pub(crate) fn resolve(&self, swift_type: &str) -> Option<(ValueType<'a>, bool)> {
        generic_argument(swift_type, "Swift.Optional").map_or_else(
            || Some((self.resolve_required(swift_type)?, false)),
            |wrapped| Some((self.resolve_required(wrapped)?, true)),
        )
    }

    fn resolve_required(&self, swift_type: &str) -> Option<ValueType<'a>> {
        if let Some(element) = generic_argument(swift_type, "Swift.Array") {
            let member = self.resolve_scalar(element)?;
            return Some(ValueType::Array(Box::new(member)));
        }
        self.resolve_scalar(swift_type)
    }

    fn resolve_scalar(&self, swift_type: &str) -> Option<ValueType<'a>> {
        Some(match swift_type {
            "Swift.String" => ValueType::Primitive(STRING),
            "Swift.Bool" => ValueType::Primitive(BOOL),
            "Swift.Int" => ValueType::Primitive(INT),
            "Swift.Double" => ValueType::Primitive(DOUBLE),
            "Foundation.Date" => ValueType::Primitive(DATE),
            "Foundation.DateComponents" => ValueType::Primitive(DATE_COMPONENTS),
            "CoreLocation.CLPlacemark" => ValueType::Primitive(PLACEMARK),
            "Foundation.URL" => ValueType::Primitive(URL),
            "Foundation.AttributedString" => ValueType::Primitive(ATTRIBUTED_STRING),
            "AppIntents.IntentPerson" => ValueType::Framework(3),
            "AppIntents.IntentFile" => ValueType::Framework(INTENT_FILE),
            "AppIntents.IntentPaymentMethod" => ValueType::Framework(13),
            "AppIntents.IntentCurrencyAmount" => ValueType::Framework(14),
            name => {
                let ty = *self.0.get(name)?;
                if is_describable_enum(ty) {
                    ValueType::Enumeration(ty)
                } else if ty.conforms_to("AppEntity") {
                    ValueType::Entity(ty)
                } else {
                    return None;
                }
            }
        })
    }
}

/// Returns whether `ty` is an `AppEnum` whose cases all have a raw value to identify them by. The
/// enums that `@UnionValue` generates do not count, since union values are not supported.
pub(crate) fn is_describable_enum(ty: &SwiftConstType) -> bool {
    ty.conforms_to("AppEnum")
        && !ty.conforms_to("AppUnionValueCasesProviding")
        && !ty.cases.is_empty()
        && ty.cases.iter().all(|case| case.raw_value.is_some())
}

impl ValueType<'_> {
    pub(crate) fn describe(&self) -> Value {
        match self {
            Self::Primitive(id) => json!({"primitive": {"wrapper": {"typeIdentifier": id}}}),
            Self::Framework(id) => json!({"intents": {"wrapper": {"typeIdentifier": id}}}),
            Self::Enumeration(ty) => {
                json!({"linkEnumeration": {"wrapper": {"identifier": ty.simple_name()}}})
            }
            Self::Entity(ty) => json!({"entity": {"wrapper": {"typeName": ty.simple_name()}}}),
            Self::Array(member) => json!({
                "array": {"wrapper": {"capabilities": 3, "memberValueType": member.describe()}}
            }),
        }
    }

    /// Lists the types the system may convert into this one before it runs an intent.
    pub(crate) fn resolvable_inputs(&self) -> Vec<Value> {
        let accepted = match self {
            Self::Primitive(STRING) => vec![
                Self::Primitive(STRING),
                Self::Primitive(INT),
                Self::Array(Box::new(Self::Primitive(INT))),
            ],
            Self::Primitive(INT | DOUBLE) => vec![
                Self::Primitive(STRING),
                Self::Primitive(INT),
                Self::Primitive(DOUBLE),
            ],
            Self::Primitive(id @ (URL | ATTRIBUTED_STRING)) => {
                vec![Self::Primitive(STRING), Self::Primitive(*id)]
            }
            Self::Primitive(id) => vec![Self::Primitive(*id)],
            Self::Framework(INTENT_FILE) => vec![Self::Framework(INTENT_FILE)],
            Self::Framework(_) | Self::Enumeration(_) | Self::Entity(_) | Self::Array(_) => vec![],
        };
        accepted
            .iter()
            .map(|input| json!({"kindValue": 0, "valueType": input.describe()}))
            .collect()
    }

    /// Returns the entity this value, or each of its elements, is.
    pub(crate) fn entity(&self) -> Option<&SwiftConstType> {
        match self {
            Self::Entity(ty) => Some(ty),
            Self::Array(member) => member.entity(),
            Self::Primitive(_) | Self::Framework(_) | Self::Enumeration(_) => None,
        }
    }

    /// Returns whether this is a URL or a list of them. iOS builds their defaults at run time.
    pub(crate) fn is_url(&self) -> bool {
        match self {
            Self::Primitive(id) => *id == URL,
            Self::Array(member) => member.is_url(),
            Self::Framework(_) | Self::Enumeration(_) | Self::Entity(_) => false,
        }
    }

    pub(crate) const fn is_number(&self) -> bool {
        matches!(self, Self::Primitive(INT | DOUBLE))
    }

    /// Encodes a default value, or returns `None` when it is only known at run time.
    pub(crate) fn encode(&self, value: &ConstValue) -> Option<Value> {
        Some(match self {
            Self::Primitive(STRING) => json!({"string": {"wrapper": value.literal()?}}),
            Self::Primitive(BOOL) => {
                let flag = value.literal()?.parse::<bool>().ok()?;
                json!({"int": {"wrapper": u8::from(flag)}})
            }
            Self::Primitive(INT) => json!({"int": {"wrapper": integer(value.literal()?)?}}),
            Self::Primitive(DOUBLE) => json!({"double": {"wrapper": number(value)?}}),
            Self::Primitive(URL) => {
                let text = value.call()?.argument("string")?.literal()?;
                json!({"url": {"wrapper": text}})
            }
            Self::Enumeration(ty) => {
                let name = value.member()?;
                let case = ty.cases.iter().find(|case| case.name == name)?;
                json!({"string": {"wrapper": case.raw_value.as_deref()?}})
            }
            Self::Array(member) => {
                let elements: Option<Vec<Value>> = value
                    .items()?
                    .iter()
                    .map(|item| member.encode(item))
                    .collect();
                json!({"array": {"elements": elements?}})
            }
            Self::Primitive(_) | Self::Framework(_) | Self::Entity(_) => return None,
        })
    }
}

/// Parses a Swift floating-point or integer literal.
pub(crate) fn number(value: &ConstValue) -> Option<f64> {
    let digits = value.literal()?.replace('_', "");
    digits
        .parse::<f64>()
        .ok()
        .filter(|parsed| parsed.is_finite())
}

/// Parses a Swift integer literal, which may have a radix prefix and `_` separators.
pub(crate) fn integer(text: &str) -> Option<i64> {
    let digits = text.replace('_', "");
    let (sign, magnitude) = digits
        .strip_prefix('-')
        .map_or(("", digits.as_str()), |rest| ("-", rest));
    let (radix, body) = [("0x", 16), ("0o", 8), ("0b", 2)]
        .into_iter()
        .find_map(|(prefix, radix)| Some((radix, magnitude.strip_prefix(prefix)?)))
        .unwrap_or((10, magnitude));
    i64::from_str_radix(&format!("{sign}{body}"), radix).ok()
}

/// Returns `T` for a `swift_type` spelled `<generic><T>`.
pub(crate) fn generic_argument<'t>(swift_type: &'t str, generic: &str) -> Option<&'t str> {
    swift_type
        .strip_prefix(generic)?
        .strip_prefix('<')?
        .strip_suffix('>')
}

/// Returns the localization key of a string the source spells as a literal, either directly or as
/// the first argument of an initializer such as `LocalizedStringResource("key", table: "Table")`.
pub(crate) fn text_key(value: &ConstValue) -> Option<&str> {
    match value {
        ConstValue::Literal(text) => Some(text),
        ConstValue::Call(call) if call.type_name == "Foundation.LocalizedStringResource" => {
            call.arguments.first()?.value.literal()
        }
        _ => None,
    }
}

pub(crate) fn localized(key: &str) -> Value {
    json!({"alternatives": [], "key": key})
}

/// Turns a Swift identifier such as `slotURLName` into the title `Slot URL Name`.
pub(crate) fn title_from_identifier(identifier: &str) -> String {
    let mut title = String::with_capacity(identifier.len());
    let mut letters = identifier.trim_start_matches('_').chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(letter) = letters.next() {
        let ends_acronym = letters.peek().is_some_and(|next| next.is_lowercase());
        let starts_word = previous.is_some_and(|previous| {
            previous.is_lowercase() || previous.is_uppercase() && ends_acronym
        });
        if previous.is_none() {
            title.extend(letter.to_uppercase());
        } else {
            if letter.is_uppercase() && starts_word {
                title.push(' ');
            }
            title.push(letter);
        }
        previous = Some(letter);
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swift_const_values::parse_swift_const_values;

    fn literal(text: &str) -> ConstValue {
        ConstValue::Literal(text.to_owned())
    }

    #[test]
    fn parses_swift_number_literals() {
        for (text, expected) in [
            ("0", Some(0)),
            ("-7", Some(-7)),
            ("1_000", Some(1000)),
            ("0xFF", Some(255)),
            ("-0b101", Some(-5)),
            ("0o17", Some(15)),
            ("9223372036854775808", None),
            ("1.5", None),
            ("", None),
        ] {
            assert_eq!(integer(text), expected, "{text}");
        }
        assert_eq!(number(&literal("1.5e3")), Some(1500.0));
        assert_eq!(number(&literal("-2")), Some(-2.0));
        assert_eq!(number(&literal("inf")), None);
        assert_eq!(number(&ConstValue::Runtime), None);
    }

    #[test]
    fn titles_follow_identifiers() {
        for (identifier, title) in [
            ("slot", "Slot"),
            ("slotName", "Slot Name"),
            ("_rawName", "Raw Name"),
            ("URLString", "URL String"),
            ("deepURL", "Deep URL"),
            ("caféBar", "Café Bar"),
            ("Size", "Size"),
            ("", ""),
        ] {
            assert_eq!(title_from_identifier(identifier), title);
        }
    }

    #[test]
    fn resolves_only_types_the_metadata_can_describe() {
        let types = parse_swift_const_values(
            br#"[
                {"typeName": "App.Tone", "mangledTypeName": "3App4ToneO",
                 "conformances": ["AppIntents.AppEnum"], "cases": [{"name": "a", "rawValue": "a"}]},
                {"typeName": "App.Opaque", "mangledTypeName": "3App6OpaqueO",
                 "conformances": ["AppIntents.AppEnum"], "cases": [{"name": "a"}]},
                {"typeName": "App.Plain", "mangledTypeName": "3App5PlainV"}
            ]"#,
        )
        .unwrap();
        let catalog = TypeCatalog::new(types.iter());
        let describe = |swift_type: &str| {
            let (value_type, optional) = catalog.resolve(swift_type)?;
            Some((value_type.describe(), optional))
        };
        let string = json!({"primitive": {"wrapper": {"typeIdentifier": 0}}});
        let tone = json!({"linkEnumeration": {"wrapper": {"identifier": "Tone"}}});

        assert_eq!(describe("Swift.String"), Some((string.clone(), false)));
        assert_eq!(
            describe("Swift.Optional<Swift.String>"),
            Some((string, true))
        );
        assert_eq!(
            describe("Swift.Optional<Swift.Array<App.Tone>>"),
            Some((
                json!({"array": {"wrapper": {"capabilities": 3, "memberValueType": tone}}}),
                true
            ))
        );
        for unsupported in [
            "App.Opaque",
            "App.Plain",
            "Other.Tone",
            "Swift.Duration",
            "Swift.Array<Swift.Array<Swift.Int>>",
            "Swift.Optional<",
        ] {
            assert_eq!(describe(unsupported), None, "{unsupported}");
        }
    }

    #[test]
    fn encodes_defaults_by_type() {
        let encode = |swift_type: &str, value: &ConstValue| {
            let catalog = TypeCatalog::new(std::iter::empty());
            let (value_type, _) = catalog.resolve(swift_type).unwrap();
            value_type.encode(value)
        };
        assert_eq!(
            encode("Swift.String", &literal("a \"q\"")),
            Some(json!({"string": {"wrapper": "a \"q\""}}))
        );
        assert_eq!(
            encode("Swift.Bool", &literal("true")),
            Some(json!({"int": {"wrapper": 1}}))
        );
        assert_eq!(
            encode("Swift.Double", &literal("-0.5")),
            Some(json!({"double": {"wrapper": -0.5}}))
        );
        assert_eq!(
            encode(
                "Swift.Array<Swift.Int>",
                &ConstValue::Array(vec![literal("1"), literal("0x2")])
            ),
            Some(
                json!({"array": {"elements": [{"int": {"wrapper": 1}}, {"int": {"wrapper": 2}}]}})
            )
        );
        assert_eq!(encode("Swift.Bool", &literal("yes")), None);
        assert_eq!(encode("Foundation.Date", &literal("2026")), None);
        assert_eq!(
            encode(
                "Swift.Array<Swift.Int>",
                &ConstValue::Array(vec![literal("1"), ConstValue::Runtime])
            ),
            None
        );
    }
}
