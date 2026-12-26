//! Renders `Metadata.appintents`, the record iOS reads to learn which App Intents a bundle offers.
//!
//! Without it, `WidgetKit` cannot resolve a configurable widget's parameters, and Shortcuts lists no
//! actions. The input is what the Swift compiler itself recorded about each type (see
//! [`crate::swift_const_values`]), limited to the types whose descriptors the linker kept in the
//! bundle's executable, so every mangled name written here exists in the binary iOS loads.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::app_intent_values::{
    TypeCatalog, ValueType, generic_argument, integer, is_describable_enum, localized, number,
    text_key, title_from_identifier,
};
use crate::swift_const_values::{ConstCall, ConstProperty, ConstValue, SwiftConstType};

/// Directory inside an app or App Extension bundle that holds the metadata.
pub const METADATA_DIRECTORY: &str = "Metadata.appintents";
/// File inside [`METADATA_DIRECTORY`] that describes intents, enums, entities, and queries.
pub const ACTIONS_DATA_FILE: &str = "extract.actionsdata";
/// File inside [`METADATA_DIRECTORY`] that names the format version.
pub const VERSION_FILE: &str = "version.json";

/// The metadata format written here is the one Xcode 26.5 (build `17F113`) writes.
const FORMAT_VERSION: &str = "3.0";
const FORMAT_TOOLS_VERSION: &str = "17F113";

const OUTPUT_OPENS_INTENT: u8 = 1;
const OUTPUT_SHOWS_SNIPPET_VIEW: u8 = 2;
const OUTPUT_PROVIDES_DIALOG: u8 = 4;
const OUTPUT_NEVER_PERFORMS: u8 = 8;
const OUTPUT_SHOWS_SNIPPET_INTENT: u8 = 32;

const MODE_BACKGROUND: u8 = 1;
const MODE_FOREGROUND: u8 = 2;
const MODE_DEFERRED: u8 = 4;
const MODE_DYNAMIC: u8 = 8;

const TAKES_PREVIOUS_RESULT: u8 = 2;

const DEFAULT_IS_CONSTANT: u8 = 1;
const DEFAULT_IS_COMPUTED: u8 = 2;
const HAS_QUERY: u8 = 4;
const HAS_OPTIONS_PROVIDER: u8 = 8;

/// Refinements of `AppIntent` the system treats specially, with the name iOS knows each one by.
const SYSTEM_PROTOCOLS: &[(&str, &str)] = &[
    ("AudioPlaybackIntent", "AudioStarting"),
    ("AudioRecordingIntent", "AudioRecording"),
    ("AudioStartingIntent", "AudioStarting"),
    ("CameraCaptureIntent", "CameraCapture"),
    ("CancellableIntent", "Cancellable"),
    ("ControlConfigurationIntent", "ControlConfiguration"),
    ("DeleteIntent", "DeleteEntity"),
    ("ForegroundContinuableIntent", "ForegroundContinuable"),
    ("LiveActivityIntent", "SessionStarting"),
    ("LiveActivityStartingIntent", "SessionStarting"),
    ("LongRunningIntent", "LongRunning"),
    ("LongRunningIntent", "ProgressReporting"),
    ("OpenIntent", "OpenEntity"),
    ("PauseWorkoutIntent", "PauseWorkout"),
    ("ProgressReportingIntent", "ProgressReporting"),
    ("PushToTalkTransmissionIntent", "PushToTalkTransmission"),
    ("ResumeWorkoutIntent", "ResumeWorkout"),
    ("SetFocusFilterIntent", "FocusConfiguration"),
    ("SetValueIntent", "SetValue"),
    ("SnippetIntent", "Snippet"),
    ("StartWorkoutIntent", "StartWorkout"),
    ("URLRepresentableIntent", "URLRepresentable"),
    ("UndoableIntent", "Undoable"),
    ("WidgetConfigurationIntent", "WidgetConfiguration"),
];

/// Refinements of `AppIntent` that need more metadata than this module writes.
const UNSUPPORTED_PROTOCOLS: &[&str] = &["PlayVideoIntent", "ShowInAppSearchResultsIntent"];

/// Refinements of `AppIntent` that open the app unless the intent says otherwise.
const FOREGROUND_PROTOCOLS: &[&str] = &["CameraCaptureIntent", "OpenIntent", "StartWorkoutIntent"];

/// Refinements of `AppEntity` the system treats specially, as in [`SYSTEM_PROTOCOLS`].
const ENTITY_PROTOCOLS: &[(&str, &str)] = &[
    ("FileEntity", "PersistentFileIdentifiable"),
    ("IndexedEntity", "Indexed"),
    ("OwnershipProvidingEntity", "OwnershipProviding"),
    ("SyncableEntity", "Syncable"),
    ("URLRepresentableEntity", "URLRepresentable"),
    ("UniqueAppEntity", "SingleEntity"),
];

/// Arguments of `@Parameter` that are described, or that iOS asks the running intent about.
const DESCRIBED_OPTIONS: &[&str] = &[
    "controlStyle",
    "default",
    "description",
    "displayName",
    "inclusiveRange",
    "inputConnectionBehavior",
    "kind",
    "optionsProvider",
    "query",
    "requestDisambiguationDialog",
    "requestValueDialog",
    "resolvers",
    "size",
    "supportedValues",
    "title",
];

/// The metadata files of one bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppIntentsMetadata {
    /// File names and contents for [`METADATA_DIRECTORY`]; empty when the bundle has no App
    /// Intents types, in which case the directory must not exist.
    pub files: Vec<(&'static str, Vec<u8>)>,
    /// What was left out because it cannot be described, one sentence each.
    pub notes: Vec<String>,
}

/// Renders the metadata for a bundle whose executable defines the Swift types named in `linked`
/// (mangled names without the `$s` prefix).
///
/// The output only depends on the arguments, not on the order of `types`.
#[must_use]
pub fn render_app_intents_metadata(
    types: &[SwiftConstType],
    linked: &BTreeSet<String>,
) -> AppIntentsMetadata {
    let catalog = TypeCatalog::new(
        types
            .iter()
            .filter(|ty| linked.contains(&ty.mangled_type_name)),
    );
    let mut renderer = Renderer {
        catalog: &catalog,
        notes: Vec::new(),
    };
    let actions = renderer.actions();
    let entities = renderer.entities();
    let enums = renderer.enums();
    let queries = renderer.queries();
    let is_empty =
        actions.is_empty() && entities.is_empty() && enums.is_empty() && queries.is_empty();
    let files = if is_empty {
        Vec::new()
    } else {
        let actions_data = json!({
            "actions": actions,
            "assistantEntities": [],
            "assistantIntentNegativePhrases": [],
            "assistantIntents": [],
            "autoShortcuts": [],
            "entities": entities,
            "enums": enums,
            "generator": {"name": "xcode-tools", "version": FORMAT_TOOLS_VERSION},
            "negativePhrases": [],
            "queries": queries,
            "shortcutTileColor": 14,
            "version": 1,
        });
        let version = json!({"toolsVersion": FORMAT_TOOLS_VERSION, "version": FORMAT_VERSION});
        vec![
            (ACTIONS_DATA_FILE, actions_data.to_string().into_bytes()),
            (VERSION_FILE, version.to_string().into_bytes()),
        ]
    };
    AppIntentsMetadata {
        files,
        notes: renderer.notes,
    }
}

struct Renderer<'c, 'a> {
    catalog: &'c TypeCatalog<'a>,
    notes: Vec<String>,
}

impl<'a> Renderer<'_, 'a> {
    fn actions(&mut self) -> Map<String, Value> {
        let mut actions = Map::new();
        for ty in self.catalog.types() {
            if ty.conforms_to("AppShortcutsProvider") {
                self.notes.push(format!(
                    "The App Shortcuts phrases of `{}` were left out; its intents stay available in Shortcuts",
                    ty.type_name
                ));
            }
            if !ty.conforms_to("AppIntent") {
                continue;
            }
            match self.action(ty) {
                Ok(action) => self.insert(&mut actions, action_identifier(ty), ty, action),
                Err(reason) => self.notes.push(format!(
                    "App Intent `{}` was left out: {reason}",
                    ty.type_name
                )),
            }
        }
        actions
    }

    fn entities(&mut self) -> Map<String, Value> {
        let mut entities = Map::new();
        for ty in self.catalog.types() {
            if ty.conforms_to("AppEntity") {
                let entity = self.entity(ty);
                self.insert(&mut entities, ty.simple_name(), ty, entity);
            }
        }
        entities
    }

    fn enums(&mut self) -> Vec<Value> {
        let mut enums = Map::new();
        for ty in self.catalog.types() {
            if is_describable_enum(ty) {
                let entry = self.enumeration(ty);
                self.insert(&mut enums, ty.simple_name(), ty, entry);
            }
        }
        enums.into_iter().map(|(_, entry)| entry).collect()
    }

    fn queries(&mut self) -> Map<String, Value> {
        let mut queries = Map::new();
        for ty in self.catalog.types() {
            if !ty.conforms_to("EntityQuery") {
                continue;
            }
            if ty.conforms_to("EntityPropertyQuery") {
                self.notes.push(format!(
                    "The filters of entity query `{}` were left out: they are not supported",
                    ty.type_name
                ));
            }
            let entity = ty
                .associated_type("Entity")
                .and_then(|name| self.catalog.resolve(name));
            if let Some((ValueType::Entity(entity), false)) = entity {
                self.insert(&mut queries, ty.simple_name(), ty, query(ty, entity));
            } else {
                self.notes.push(format!(
                    "Entity query `{}` was left out: its entity is not part of this bundle",
                    ty.type_name
                ));
            }
        }
        queries
    }

    /// The format identifies types by their unqualified name, so each name can only occur once.
    fn insert(
        &mut self,
        entries: &mut Map<String, Value>,
        name: &str,
        ty: &SwiftConstType,
        entry: Value,
    ) {
        if entries.contains_key(name) {
            self.notes.push(format!(
                "`{}` was left out: another App Intents type in this bundle is also named `{name}`",
                ty.type_name
            ));
            return;
        }
        entries.insert(name.to_owned(), entry);
    }

    fn action(&mut self, ty: &'a SwiftConstType) -> Result<Value, String> {
        if let Some(name) = UNSUPPORTED_PROTOCOLS.iter().find(|p| ty.conforms_to(p)) {
            return Err(format!("`{name}` is not supported"));
        }
        let mut parameters = Vec::new();
        for property in ty.properties.iter().filter(|p| !p.is_static) {
            if let Some(wrapper) = wrapper(property, "AppIntents.IntentParameter") {
                parameters.push(self.parameter(ty, property, wrapper)?);
            }
        }
        self.note_computed_settings(ty);
        let modes = self.run_modes(ty);
        let output_flags = output_flags(ty);
        let (discoverable, visible) = discoverability(ty, output_flags);
        let mut protocols: BTreeSet<&str> = matching(ty, SYSTEM_PROTOCOLS).collect();
        if modes.supported & (MODE_DEFERRED | MODE_DYNAMIC) != 0 {
            protocols.insert("ForegroundContinuable");
        }
        let protocols: Vec<String> = protocols
            .iter()
            .map(|name| format!("com.apple.link.systemProtocol.{name}"))
            .collect();
        let policy = static_value(ty, "authenticationPolicy").and_then(ConstValue::member);
        let mut action = object(json!({
            "assistantDefinedSchemaTraits": [],
            "assistantDefinedSchemas": [],
            "authenticationPolicy": authentication_policy(policy),
            "identifier": action_identifier(ty),
            "isAuthPolExplicit": policy.is_some(),
            "isDiscoverable": discoverable,
            "mangledTypeNameByBundleIdentifierV2": {},
            "mangledTypeNameV2": ty.mangled_type_name,
            "openAppWhenRun": modes.opens_app,
            "outputFlags": output_flags,
            "parameters": parameters,
            "presentationStyle": 0,
            "requiredCapabilities": [],
            "supportedModes": modes.supported,
            "systemProtocolMetadata": protocol_metadata(&protocols),
            "systemProtocolMetadataV2": protocol_metadata(&protocols),
            "systemProtocols": protocols,
            "title": localized(&self.title(ty, "title")),
            "typeSpecificMetadata": self.target_metadata(ty),
        }));
        action.extend(identity(ty, visible));
        self.add_optional_action_fields(ty, &mut action);
        Ok(Value::Object(action))
    }

    /// Notes settings the compiler could not evaluate, since the default may be more permissive.
    fn note_computed_settings(&mut self, ty: &SwiftConstType) {
        for label in ["authenticationPolicy", "isDiscoverable", "openAppWhenRun"] {
            if static_value(ty, label) == Some(&ConstValue::Runtime) {
                self.notes.push(format!(
                    "App Intent `{}` is registered with the default `{label}`: its own is computed",
                    ty.type_name
                ));
            }
        }
    }

    fn add_optional_action_fields(&mut self, ty: &SwiftConstType, action: &mut Map<String, Value>) {
        if let Some(class_name) = custom_intent_class(ty) {
            action.insert("customIntentClassName".to_owned(), json!(class_name));
        }
        if let Some(description) = ty.static_property("description").and_then(description) {
            action.insert("descriptionMetadata".to_owned(), description);
        }
        if let Some(result) = ty.opaque_same_type("PerformResult", "AppIntents.IntentResult.Value")
            && result != "Swift.Never"
        {
            if let Some((output, _)) = self.catalog.resolve(result) {
                action.insert("outputType".to_owned(), output.describe());
            } else {
                self.notes.push(format!(
                    "The result of App Intent `{}` was left out: its type `{result}` is not supported",
                    ty.type_name
                ));
            }
        }
        let Some(summary) = static_value(ty, "parameterSummary") else {
            return;
        };
        if let Some(configuration) = parameter_summary(summary) {
            action.insert("actionConfiguration".to_owned(), configuration);
        } else {
            self.notes.push(format!(
                "The parameter summary of App Intent `{}` was left out: only a plain `Summary` is supported",
                ty.type_name
            ));
        }
    }

    /// Describes what an `OpenIntent` or `DeleteIntent` acts on.
    fn target_metadata(&mut self, ty: &'a SwiftConstType) -> Vec<Value> {
        let label = if ty.conforms_to("OpenIntent") {
            "target"
        } else if ty.conforms_to("DeleteIntent") {
            "entities"
        } else {
            return Vec::new();
        };
        let target = ty
            .properties
            .iter()
            .find(|property| property.label == label && !property.is_static)
            .and_then(|property| self.catalog.resolve(&property.type_name));
        let target = match target {
            Some((ValueType::Array(member), _)) => *member,
            Some((target, _)) => target,
            None => return Vec::new(),
        };
        let (kind, target, metadata) = match target {
            ValueType::Entity(entity) => ("entityMetadata", entity, self.entity(entity)),
            ValueType::Enumeration(choice) => ("enumMetadata", choice, self.enumeration(choice)),
            _ => return Vec::new(),
        };
        vec![
            json!("LNActionTypeMetadataKeyEntityMetadata"),
            json!({kind: {"wrapper": metadata}}),
            json!("LNActionTypeMetadataKeyEntityType"),
            json!({"string": {"wrapper": target.simple_name()}}),
        ]
    }

    fn parameter(
        &mut self,
        ty: &SwiftConstType,
        property: &ConstProperty,
        wrapper: &ConstCall,
    ) -> Result<Value, String> {
        let name = property.label.as_str();
        let Some((value_type, optional)) = self.catalog.resolve(&property.type_name) else {
            return Err(format!(
                "parameter `{name}` has the type `{}`, which is not supported",
                property.type_name
            ));
        };
        let title = wrapper.argument("title").map_or_else(
            || title_from_identifier(name),
            |title| {
                text_key(title).map_or_else(
                    || {
                        self.notes.push(format!(
                            "Parameter `{name}` of App Intent `{}` is titled after its name: its title is computed",
                            ty.type_name
                        ));
                        title_from_identifier(name)
                    },
                    str::to_owned,
                )
            },
        );
        for option in wrapper.arguments.iter().map(|arg| arg.label.as_str()) {
            if !DESCRIBED_OPTIONS.contains(&option) {
                self.notes.push(format!(
                    "The option `{option}` of parameter `{name}` in App Intent `{}` was left out: it is not supported",
                    ty.type_name
                ));
            }
        }
        let has_provider = wrapper.argument("optionsProvider").is_some();
        let query = wrapper.argument("query");
        let connection = input_connection(wrapper);
        let mut capabilities = default_capability(&value_type, wrapper);
        if query.is_some() {
            capabilities |= HAS_QUERY;
        }
        if has_provider {
            capabilities |= HAS_OPTIONS_PROVIDER;
        }
        let mut parameter = object(json!({
            "capabilities": capabilities,
            "dynamicOptionsSupport": self.dynamic_options(&value_type, wrapper),
            "inputConnectionBehavior": connection,
            "isInput": connection == TAKES_PREVIOUS_RESULT,
            "isOptional": optional,
            "name": name,
            "resolvableInputTypes": value_type.resolvable_inputs(),
            "title": localized(&title),
            "typeSpecificMetadata": value_metadata(&value_type, wrapper),
            "valueType": value_type.describe(),
        }));
        if let Some(text) = wrapper.argument("description").and_then(text_key) {
            parameter.insert("parameterDescription".to_owned(), localized(text));
        }
        if let Some(query) = query.and_then(ConstValue::call) {
            parameter.insert("queryIdentifier".to_owned(), json!(query.type_name));
        }
        Ok(Value::Object(parameter))
    }

    /// Returns where the choices for a parameter come from: 0 for nowhere, 1 for a list the bundle
    /// provides at run time, and 2 for such a list that can also be searched.
    fn dynamic_options(&self, value_type: &ValueType<'_>, wrapper: &ConstCall) -> u8 {
        if wrapper.argument("optionsProvider").is_some() {
            return 1;
        }
        let Some(entity) = value_type.entity() else {
            return 0;
        };
        if entity.conforms_to("TransientAppEntity") {
            return 0;
        }
        let query = wrapper
            .argument("query")
            .and_then(ConstValue::call)
            .map(|query| query.type_name.as_str())
            .or_else(|| entity.associated_type("DefaultQuery"));
        let searchable = query
            .and_then(|name| self.catalog.get(name))
            .is_some_and(|query| query.conforms_to("EntityStringQuery"));
        1 + u8::from(searchable)
    }

    fn entity(&mut self, ty: &SwiftConstType) -> Value {
        let mut properties = Vec::new();
        for property in ty.properties.iter().filter(|p| !p.is_static) {
            let stored = generic_argument(&property.type_name, "AppIntents.EntityProperty")
                .zip(property.label.strip_prefix('_'));
            let Some((value_type, name)) = stored else {
                continue;
            };
            let Some((value_type, optional)) = self.catalog.resolve(value_type) else {
                self.notes.push(format!(
                    "Property `{name}` of App Entity `{}` was left out: its type is not supported",
                    ty.type_name
                ));
                continue;
            };
            let title = property
                .value
                .call()
                .and_then(|call| text_key(call.argument("title")?))
                .map_or_else(|| title_from_identifier(name), str::to_owned);
            properties.push(json!({
                "capabilities": 0,
                "identifier": name,
                "isOptional": optional,
                "title": localized(&title),
                "valueType": value_type.describe(),
            }));
        }
        let protocols: Vec<String> = matching(ty, ENTITY_PROTOCOLS)
            .map(|name| format!("com.apple.appintents.entity.{name}"))
            .collect();
        let transient = ty.conforms_to("TransientAppEntity");
        let mut entity = object(json!({
            "assistantDefinedSchemas": [],
            "displayTypeName": localized(&self.title(ty, "typeDisplayRepresentation")),
            "properties": properties,
            "requiredCapabilities": [],
            "systemProtocolMetadata": protocol_metadata(&protocols),
            "systemProtocolMetadataV2": protocol_metadata(&protocols),
            "transient": transient,
            "typeName": ty.simple_name(),
        }));
        entity.extend(identity(ty, true));
        if !transient && let Some(query) = ty.associated_type("DefaultQuery") {
            entity.insert("defaultQueryIdentifier".to_owned(), json!(query));
        }
        Value::Object(entity)
    }

    fn enumeration(&mut self, ty: &SwiftConstType) -> Value {
        let representations = match static_value(ty, "caseDisplayRepresentations") {
            Some(ConstValue::Dictionary(entries)) => entries.as_slice(),
            _ => &[],
        };
        let mut cases = Vec::with_capacity(ty.cases.len());
        for case in &ty.cases {
            let shown = representations
                .iter()
                .find(|(key, _)| key.member() == Some(case.name.as_str()))
                .and_then(|(_, value)| display_representation(value));
            if shown.is_none() {
                self.notes.push(format!(
                    "Case `{}` of App Enum `{}` is titled after its name: its title is computed",
                    case.name, ty.type_name
                ));
            }
            let shown = shown
                .unwrap_or_else(|| json!({"title": localized(&title_from_identifier(&case.name))}));
            cases.push(json!({"displayRepresentation": shown, "identifier": case.raw_value}));
        }
        let mut entry = object(json!({
            "assistantDefinedSchemas": [],
            "cases": cases,
            "displayTypeName": localized(&self.title(ty, "typeDisplayRepresentation")),
            "identifier": ty.simple_name(),
            "isSystem": false,
        }));
        entry.extend(identity(ty, true));
        Value::Object(entry)
    }

    /// Reads the title of a type from its static property `label`.
    fn title(&mut self, ty: &SwiftConstType, label: &str) -> String {
        let value = static_value(ty, label);
        let key = value.and_then(|value| {
            text_key(value).or_else(|| text_key(value.call()?.argument("name")?))
        });
        if let Some(key) = key {
            return key.to_owned();
        }
        self.notes.push(format!(
            "`{}` is titled after its type name: its `{label}` is computed",
            ty.type_name
        ));
        title_from_identifier(ty.simple_name())
    }

    fn run_modes(&mut self, ty: &SwiftConstType) -> RunModes {
        if let Some(value) = static_value(ty, "supportedModes") {
            if let Some(supported) = intent_modes(value) {
                return RunModes {
                    opens_app: supported & (MODE_FOREGROUND | MODE_DEFERRED) != 0,
                    supported,
                };
            }
            self.notes.push(format!(
                "App Intent `{}` is registered to run in the background: its `supportedModes` is computed",
                ty.type_name
            ));
        }
        let opens_app = static_value(ty, "openAppWhenRun")
            .and_then(ConstValue::literal)
            .map_or_else(
                || FOREGROUND_PROTOCOLS.iter().any(|p| ty.conforms_to(p)),
                |flag| flag == "true",
            );
        let supported = match (ty.conforms_to("ForegroundContinuableIntent"), opens_app) {
            (true, true) => MODE_DEFERRED,
            (true, false) => MODE_DYNAMIC,
            (false, true) => MODE_FOREGROUND,
            (false, false) => MODE_BACKGROUND,
        };
        RunModes {
            opens_app,
            supported,
        }
    }
}

struct RunModes {
    opens_app: bool,
    supported: u8,
}

/// Returns the name iOS stores for configured widgets and shortcuts. An intent that replaces a
/// `SiriKit` one keeps that one's class name, so what people already configured carries over.
fn action_identifier(ty: &SwiftConstType) -> &str {
    custom_intent_class(ty).unwrap_or_else(|| ty.simple_name())
}

fn custom_intent_class(ty: &SwiftConstType) -> Option<&str> {
    if !ty.conforms_to("CustomIntentMigratedAppIntent") {
        return None;
    }
    static_value(ty, "intentClassName")?.literal()
}

fn intent_modes(value: &ConstValue) -> Option<u8> {
    match value {
        ConstValue::Member(name) if name == "background" => Some(MODE_BACKGROUND),
        ConstValue::Member(name) if name == "foreground" => Some(MODE_FOREGROUND),
        ConstValue::MemberCall(name, arguments) if name == "foreground" => {
            match arguments.first()?.value.member()? {
                "immediate" => Some(MODE_FOREGROUND),
                "deferred" => Some(MODE_DEFERRED),
                "dynamic" => Some(MODE_DYNAMIC),
                _ => None,
            }
        }
        ConstValue::Array(items) => items
            .iter()
            .try_fold(0, |modes, item| Some(modes | intent_modes(item)?)),
        _ => None,
    }
}

fn output_flags(ty: &SwiftConstType) -> u8 {
    if ty.associated_type("PerformResult") == Some("Swift.Never") {
        return OUTPUT_NEVER_PERFORMS;
    }
    ty.opaque_requirements("PerformResult")
        .iter()
        .map(|protocol| match protocol.as_str() {
            "AppIntents.OpensIntent" => OUTPUT_OPENS_INTENT,
            "AppIntents.ShowsSnippetView" => OUTPUT_SHOWS_SNIPPET_VIEW,
            "AppIntents.ProvidesDialog" => OUTPUT_PROVIDES_DIALOG,
            "AppIntents.ShowsSnippetIntent" => OUTPUT_SHOWS_SNIPPET_INTENT,
            _ => 0,
        })
        .fold(0, |flags, flag| flags | flag)
}

/// Returns whether Shortcuts offers the intent, and whether its author allows that.
fn discoverability(ty: &SwiftConstType, output_flags: u8) -> (bool, bool) {
    let explicit = static_value(ty, "isDiscoverable").and_then(ConstValue::literal);
    if let Some(flag) = explicit {
        return (flag == "true", flag == "true");
    }
    let returns_value = ty
        .opaque_requirements("PerformResult")
        .iter()
        .any(|protocol| protocol == "AppIntents.ReturnsValue");
    if ty.conforms_to("SnippetIntent") && !returns_value {
        return (false, false);
    }
    let only_configures = output_flags == OUTPUT_NEVER_PERFORMS
        && (ty.conforms_to("WidgetConfigurationIntent")
            || ty.conforms_to("ControlConfigurationIntent"));
    (!only_configures, true)
}

fn authentication_policy(member: Option<&str>) -> u8 {
    match member {
        Some("requiresAuthentication") => 1,
        Some("requiresLocalDeviceAuthentication") => 2,
        _ => 0,
    }
}

fn input_connection(wrapper: &ConstCall) -> u8 {
    let member = wrapper.argument("inputConnectionBehavior");
    match member.and_then(ConstValue::member) {
        Some("never") => 1,
        Some("connectToPreviousIntentResult") => TAKES_PREVIOUS_RESULT,
        _ => 0,
    }
}

fn default_capability(value_type: &ValueType<'_>, wrapper: &ConstCall) -> u8 {
    match wrapper.argument("default") {
        None | Some(ConstValue::Nil) => 0,
        Some(value) if !value_type.is_url() && value_type.encode(value).is_some() => {
            DEFAULT_IS_CONSTANT
        }
        Some(_) => DEFAULT_IS_COMPUTED,
    }
}

/// Lists alternating keys and values for the constant `@Parameter` arguments.
fn value_metadata(value_type: &ValueType<'_>, wrapper: &ConstCall) -> Vec<Value> {
    let mut metadata = Vec::new();
    let mut add = |key: &str, value: Value| metadata.extend([json!(key), value]);
    let default = wrapper.argument("default");
    if let Some(value) = default.and_then(|value| value_type.encode(value)) {
        add("LNValueTypeSpecificMetadataKeyDefaultValue", value);
    }
    if let ValueType::Enumeration(_) = value_type
        && let Some(items) = wrapper
            .argument("supportedValues")
            .and_then(ConstValue::items)
        && let Some(elements) = items
            .iter()
            .map(|item| value_type.encode(item))
            .collect::<Option<Vec<Value>>>()
    {
        add(
            "LNValueTypeMetadataKeyLinkEnumerationSupportedValues",
            json!({"array": {"elements": elements}}),
        );
    }
    if value_type.is_number() {
        let range = wrapper
            .argument("inclusiveRange")
            .and_then(ConstValue::items);
        if let Some([lower, upper]) = range
            && let Some((lower, upper)) = number(lower).zip(number(upper))
        {
            let double = |value: f64| json!({"double": {"wrapper": value}});
            add("LNValueTypeMetadataKeyNumberLowerBound", double(lower));
            add("LNValueTypeMetadataKeyNumberUpperBound", double(upper));
            add(
                "LNValueTypeMetadataKeyNumberRangeType",
                json!({"int": {"wrapper": 0}}),
            );
        }
        let style = wrapper
            .argument("controlStyle")
            .and_then(ConstValue::member);
        if let Some(style) = position(style, &["stepper", "field", "slider"]) {
            add("LNValueTypeMetadataKeyNumberControlStyle", style);
        }
    }
    let kind = wrapper.argument("kind").and_then(ConstValue::member);
    if let Some(kind) = position(kind, &["date", "time", "dateTime"]) {
        add("LNValueTypeMetadataKeyDateFormat", kind);
    }
    if let Some(sizes) = wrapper.argument("size").and_then(collection_sizes) {
        add(
            "LNValueTypeMetadataKeyCollectionSizes",
            json!({"collectionSizes": {"sizes": sizes}}),
        );
    }
    let shown = wrapper.argument("displayName").and_then(ConstValue::call);
    for (label, key) in [
        ("true", "LNValueTypeMetadataKeyBoolTrueDisplayName"),
        ("false", "LNValueTypeMetadataKeyBoolFalseDisplayName"),
    ] {
        if let Some(text) = shown.and_then(|names| text_key(names.argument(label)?)) {
            add(
                key,
                json!({"staticDeferredLocalizedString": {"wrapper": localized(text)}}),
            );
        }
    }
    metadata
}

/// Encodes how many items an array parameter holds, by widget family or for every one (`*`).
fn collection_sizes(value: &ConstValue) -> Option<Map<String, Value>> {
    let size = |value: &ConstValue| {
        let (min, max) = match value {
            ConstValue::Call(range) => (range.argument("min")?, range.argument("max")?),
            fixed => (fixed, fixed),
        };
        let bound = |value: &ConstValue| integer(value.literal()?);
        Some(json!({"max": bound(max)?, "min": bound(min)?}))
    };
    if let ConstValue::Dictionary(families) = value {
        return families
            .iter()
            .map(|(family, value)| Some((family.member()?.to_owned(), size(value)?)))
            .collect();
    }
    Some(Map::from_iter([("*".to_owned(), size(value)?)]))
}

/// Encodes `member` as its position in `known`.
fn position(member: Option<&str>, known: &[&str]) -> Option<Value> {
    let index = known.iter().position(|name| Some(*name) == member)?;
    Some(json!({"int": {"wrapper": index}}))
}

fn query(ty: &SwiftConstType, entity: &SwiftConstType) -> Value {
    const LOOKS_UP_IDENTIFIERS: u8 = 66;
    const MATCHES_TEXT: u8 = 4;
    const LISTS_EVERY_ENTITY: u8 = 1;
    let mut capabilities = LOOKS_UP_IDENTIFIERS;
    if ty.conforms_to("EntityStringQuery") {
        capabilities |= MATCHES_TEXT;
    }
    if ty.conforms_to("EnumerableEntityQuery") {
        capabilities |= LISTS_EVERY_ENTITY;
    }
    let mut query = object(json!({
        "capabilities": capabilities,
        "defaultQueryForEntity":
            entity.associated_type("DefaultQuery") == Some(ty.type_name.as_str()),
        "entityType": entity.simple_name(),
        "fullyQualifiedIdentifier": ty.type_name,
        "identifier": ty.simple_name(),
        "parameters": [],
        "queryType": ty.simple_name(),
        "resultValueType": ValueType::Entity(entity).describe(),
        "sortingOptions": [],
    }));
    query.extend(identity(ty, true));
    query.remove("fullyQualifiedTypeName");
    Value::Object(query)
}

/// Fields every entry has: the names iOS loads the type by, its availability, and its visibility.
fn identity(ty: &SwiftConstType, visible: bool) -> Map<String, Value> {
    object(json!({
        "availabilityAnnotations": availability(ty),
        "effectiveBundleIdentifiers": [],
        "fullyQualifiedTypeName": ty.type_name,
        "mangledTypeName": ty.mangled_type_name,
        "mangledTypeNameByBundleIdentifier": {},
        "visibilityMetadata": {"assistantOnly": false, "isDiscoverable": visible},
    }))
}

fn availability(ty: &SwiftConstType) -> Map<String, Value> {
    let mut platforms = object(json!({"LNPlatformNameWildcard": {"introducedVersion": "*"}}));
    for attribute in &ty.availability_attributes {
        let platform = match attribute.platform.as_str() {
            "iOS" => "LNPlatformNameIOS",
            "macOS" => "LNPlatformNameMACOS",
            "tvOS" => "LNPlatformNameTVOS",
            "visionOS" => "LNPlatformNameVISIONOS",
            "watchOS" => "LNPlatformNameWATCHOS",
            _ => continue,
        };
        let mut versions = Map::new();
        for (key, version) in [
            ("introducedVersion", &attribute.introduced_version),
            ("deprecatedVersion", &attribute.deprecated_version),
            ("obsoletedVersion", &attribute.obsoleted_version),
        ] {
            if let Some(version) = version {
                versions.insert(key.to_owned(), json!(version));
            }
        }
        if attribute.is_unavailable {
            versions.insert("obsoletedVersion".to_owned(), json!("*"));
        }
        platforms.insert(platform.to_owned(), Value::Object(versions));
    }
    platforms
}

/// Encodes an `IntentDescription`. A property of another type does not satisfy the protocol
/// requirement, so iOS never shows it.
fn description(property: &ConstProperty) -> Option<Value> {
    let declared = &property.type_name;
    let declared = generic_argument(declared, "Swift.Optional").unwrap_or(declared);
    if declared != "AppIntents.IntentDescription" {
        return None;
    }
    let call = property.value.call();
    let text = text_key(&property.value)
        .or_else(|| text_key(&call?.arguments.first()?.value))
        .map(localized)?;
    let mut metadata = object(json!({"descriptionText": text, "searchKeywords": []}));
    if let Some(category) = call.and_then(|call| text_key(call.argument("categoryName")?)) {
        let category = json!({"title": localized(category)});
        metadata.insert("categoryName".to_owned(), category);
    }
    Some(Value::Object(metadata))
}

/// Encodes a `DisplayRepresentation`, or returns `None` when its title is computed.
fn display_representation(value: &ConstValue) -> Option<Value> {
    let Some(call) = value.call() else {
        return Some(json!({"title": localized(text_key(value)?)}));
    };
    let title = text_key(call.argument("title")?)?;
    let mut shown = object(json!({"title": localized(title)}));
    if let Some(subtitle) = call.argument("subtitle").and_then(text_key) {
        shown.insert("subtitle".to_owned(), localized(subtitle));
    }
    let symbol = call
        .argument("image")
        .and_then(ConstValue::call)
        .and_then(|image| image.argument("systemName")?.literal());
    if let Some(symbol) = symbol {
        for key in ["image", "imageV2"] {
            let image = json!({"systemImageName": {"_0": symbol}});
            shown.insert(key.to_owned(), image);
        }
    }
    Some(Value::Object(shown))
}

/// Encodes a plain `Summary("Text \(\.$parameter)") { \.$other }`.
fn parameter_summary(value: &ConstValue) -> Option<Value> {
    let call = value.call()?;
    if !call
        .type_name
        .starts_with("AppIntents.IntentParameterSummary<")
    {
        return None;
    }
    let mut format = String::new();
    let mut named = Vec::new();
    let mut others = Vec::new();
    for argument in &call.arguments {
        match &argument.value {
            ConstValue::Literal(text) if argument.label.is_empty() => format.push_str(text),
            ConstValue::Interpolated(segments) => {
                for segment in segments {
                    if let ConstValue::KeyPath(path) = segment {
                        let name = path.strip_prefix('$')?;
                        format.push_str("${");
                        format.push_str(name);
                        format.push('}');
                        named.push(name);
                    } else {
                        format.push_str(segment.literal()?);
                    }
                }
            }
            ConstValue::Builder(members) => {
                for member in members {
                    let ConstValue::KeyPath(path) = member else {
                        return None;
                    };
                    others.push(path.strip_prefix('$')?);
                }
            }
            _ => {}
        }
    }
    let mut summary = object(json!({
        "otherParameterIdentifiers": others,
        "summaryString": {"formatString": format, "parameterIdentifiers": named},
    }));
    if let Some(table) = call.argument("table").and_then(ConstValue::literal) {
        summary.insert("table".to_owned(), json!(table));
    }
    Some(json!({"actionSummary": {"wrapper": summary}}))
}

fn matching<'t>(
    ty: &SwiftConstType,
    table: &'t [(&'t str, &'t str)],
) -> impl Iterator<Item = &'t str> {
    table
        .iter()
        .filter(|(protocol, _)| ty.conforms_to(protocol))
        .map(|(_, name)| *name)
}

/// Lists alternating protocol names and their settings, which are always empty here.
fn protocol_metadata(names: &[String]) -> Vec<Value> {
    names
        .iter()
        .flat_map(|name| [json!(name), json!({"empty": {}})])
        .collect()
}

fn wrapper<'p>(property: &'p ConstProperty, type_name: &str) -> Option<&'p ConstCall> {
    property
        .property_wrappers
        .iter()
        .find(|wrapper| wrapper.type_name == type_name)
}

fn static_value<'t>(ty: &'t SwiftConstType, label: &str) -> Option<&'t ConstValue> {
    ty.static_property(label).map(|property| &property.value)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swift_const_values::parse_swift_const_values;

    /// Describes a type in module `Kit` the way the compiler does, with `fields` added.
    fn swift_type(name: &str, protocols: &[&str], fields: Value) -> Value {
        let conformances: Vec<String> = protocols
            .iter()
            .map(|protocol| format!("AppIntents.{protocol}"))
            .collect();
        let mut ty = object(json!({
            "typeName": format!("Kit.{name}"),
            "mangledTypeName": mangled(name),
            "conformances": conformances,
        }));
        ty.extend(object(fields));
        Value::Object(ty)
    }

    fn mangled(name: &str) -> String {
        format!("3Kit{}{name}V", name.len())
    }

    fn text(label: &str, value: &str) -> Value {
        json!({
            "label": label, "type": "Foundation.LocalizedStringResource",
            "valueKind": "RawLiteral", "value": value,
        })
    }

    fn constant(label: &str, kind: &str, value: &Value) -> Value {
        json!({
            "label": label, "type": "T", "isStatic": "true", "valueKind": kind, "value": value,
        })
    }

    fn title(value: &str) -> Value {
        constant("title", "RawLiteral", &json!(value))
    }

    fn parameter(name: &str, swift_type: &str, arguments: &Value) -> Value {
        json!({
            "label": name, "type": swift_type, "isStatic": "false", "valueKind": "Runtime",
            "propertyWrappers": [{"type": "AppIntents.IntentParameter", "arguments": arguments}],
        })
    }

    fn performs(result: &str) -> Value {
        json!([{
            "typeAliasName": "PerformResult", "substitutedTypeName": format!("some {result}"),
            "opaqueTypeProtocolRequirements": [result],
        }])
    }

    fn never_performs() -> Value {
        json!([{"typeAliasName": "PerformResult", "substitutedTypeName": "Swift.Never"}])
    }

    fn tone() -> Value {
        let entry = |name: &str, kind: &str, value: Value| {
            json!({
                "key": {"valueKind": "Enum", "value": {"name": name}},
                "value": {"valueKind": kind, "value": value},
            })
        };
        let image = json!({
            "label": "image", "valueKind": "InitCall", "value": {
                "type": "AppIntents.DisplayRepresentation.Image",
                "arguments": [
                    {"label": "systemName", "valueKind": "RawLiteral", "value": "star"},
                ],
            },
        });
        let brief = json!({
            "type": "AppIntents.DisplayRepresentation",
            "arguments": [text("title", "Brief"), text("subtitle", "Short"), image],
        });
        swift_type(
            "Tone",
            &["AppEnum"],
            json!({
                "cases": [{"name": "brief", "rawValue": "brief"}, {"name": "full", "rawValue": "2"}],
                "properties": [
                    constant("typeDisplayRepresentation", "RawLiteral", &json!("Tone")),
                    constant("caseDisplayRepresentations", "Dictionary", &json!([
                        entry("full", "RawLiteral", json!("Full")),
                        entry("brief", "InitCall", brief),
                    ])),
                ],
            }),
        )
    }

    fn note_and_query() -> [Value; 2] {
        let note = swift_type(
            "Note",
            &["AppEntity"],
            json!({
                "associatedTypeAliases": [
                    {"typeAliasName": "DefaultQuery", "substitutedTypeName": "Kit.NoteQuery"},
                ],
                "properties": [
                    constant("typeDisplayRepresentation", "RawLiteral", &json!("Note")),
                    {
                        "label": "_body", "isStatic": "false", "valueKind": "InitCall",
                        "type": "AppIntents.EntityProperty<Swift.Optional<Swift.String>>",
                        "value": {"type": "P", "arguments": [text("title", "Body")]},
                    },
                    {
                        "label": "_wordCount", "isStatic": "false", "valueKind": "Runtime",
                        "type": "AppIntents.EntityProperty<Swift.Int>",
                    },
                    {
                        "label": "_length", "isStatic": "false", "valueKind": "Runtime",
                        "type": "AppIntents.EntityProperty<Swift.Duration>",
                    },
                ],
            }),
        );
        let query = swift_type(
            "NoteQuery",
            &["EntityStringQuery", "EntityQuery", "DynamicOptionsProvider"],
            json!({"associatedTypeAliases": [
                {"typeAliasName": "Entity", "substitutedTypeName": "Kit.Note"},
            ]}),
        );
        [note, query]
    }

    struct Rendered {
        data: Value,
        notes: Vec<String>,
    }

    impl Rendered {
        fn action(&self, name: &str) -> &Value {
            &self.data["actions"][name]
        }
    }

    /// Renders `types` as if the executable defined all of them.
    fn render(types: &[Value]) -> Rendered {
        let types = parse(types);
        let linked = types
            .iter()
            .map(|ty| ty.mangled_type_name.clone())
            .collect();
        let metadata = render_app_intents_metadata(&types, &linked);
        let data = metadata.files.first().map_or(Value::Null, |(_, bytes)| {
            serde_json::from_slice(bytes).unwrap()
        });
        Rendered {
            data,
            notes: metadata.notes,
        }
    }

    fn parse(types: &[Value]) -> Vec<SwiftConstType> {
        parse_swift_const_values(json!(types).to_string().as_bytes()).unwrap()
    }

    fn photo_configuration_action() -> Value {
        let input = |value_type: Value| json!({"kindValue": 0, "valueType": value_type});
        let string = json!({"primitive": {"wrapper": {"typeIdentifier": 0}}});
        let int = json!({"primitive": {"wrapper": {"typeIdentifier": 2}}});
        let ints = json!({"array": {"wrapper": {"capabilities": 3, "memberValueType": int}}});
        let widget = "com.apple.link.systemProtocol.WidgetConfiguration";
        json!({
            "assistantDefinedSchemaTraits": [],
            "assistantDefinedSchemas": [],
            "authenticationPolicy": 0,
            "availabilityAnnotations": {"LNPlatformNameWildcard": {"introducedVersion": "*"}},
            "effectiveBundleIdentifiers": [],
            "fullyQualifiedTypeName": "Kit.PhotoConfiguration",
            "identifier": "PhotoConfiguration",
            "isAuthPolExplicit": false,
            "isDiscoverable": true,
            "mangledTypeName": "3Kit18PhotoConfigurationV",
            "mangledTypeNameByBundleIdentifier": {},
            "mangledTypeNameByBundleIdentifierV2": {},
            "mangledTypeNameV2": "3Kit18PhotoConfigurationV",
            "openAppWhenRun": false,
            "outputFlags": 0,
            "parameters": [{
                "capabilities": 8,
                "dynamicOptionsSupport": 1,
                "inputConnectionBehavior": 0,
                "isInput": false,
                "isOptional": true,
                "name": "slot",
                "resolvableInputTypes": [input(string.clone()), input(int), input(ints)],
                "title": {"alternatives": [], "key": "分组"},
                "typeSpecificMetadata": [],
                "valueType": string,
            }],
            "presentationStyle": 0,
            "requiredCapabilities": [],
            "supportedModes": 1,
            "systemProtocolMetadata": [widget, {"empty": {}}],
            "systemProtocolMetadataV2": [widget, {"empty": {}}],
            "systemProtocols": [widget],
            "title": {"alternatives": [], "key": "选择分组"},
            "typeSpecificMetadata": [],
            "visibilityMetadata": {"assistantOnly": false, "isDiscoverable": true},
        })
    }

    #[test]
    fn describes_a_configurable_widget_with_an_options_provider() {
        let provider = json!({
            "label": "optionsProvider", "type": "Kit.SlotOptions",
            "valueKind": "InitCall", "value": {"type": "Kit.SlotOptions", "arguments": []},
        });
        let types = parse(&[
            swift_type(
                "PhotoConfiguration",
                &["WidgetConfigurationIntent", "AppIntent"],
                json!({
                    "associatedTypeAliases": performs("AppIntents.IntentResult"),
                    "properties": [
                        title("选择分组"),
                        parameter(
                            "slot",
                            "Swift.Optional<Swift.String>",
                            &json!([text("title", "分组"), provider]),
                        ),
                    ],
                }),
            ),
            swift_type("SlotOptions", &["DynamicOptionsProvider"], json!({})),
        ]);
        let linked = types
            .iter()
            .map(|ty| ty.mangled_type_name.clone())
            .collect();
        let metadata = render_app_intents_metadata(&types, &linked);

        let [(data_file, data), (version_file, version)] = metadata.files.as_slice() else {
            panic!("expected two files: {metadata:?}");
        };
        assert_eq!(*data_file, "extract.actionsdata");
        assert_eq!(*version_file, "version.json");
        assert_eq!(version, br#"{"toolsVersion":"17F113","version":"3.0"}"#);
        assert_eq!(metadata.notes, Vec::<String>::new());
        let expected = json!({
            "actions": {"PhotoConfiguration": photo_configuration_action()},
            "assistantEntities": [],
            "assistantIntentNegativePhrases": [],
            "assistantIntents": [],
            "autoShortcuts": [],
            "entities": {},
            "enums": [],
            "generator": {"name": "xcode-tools", "version": "17F113"},
            "negativePhrases": [],
            "queries": {},
            "shortcutTileColor": 14,
            "version": 1,
        });
        assert_eq!(serde_json::from_slice::<Value>(data).unwrap(), expected);
    }

    #[test]
    fn describes_defaults_and_limits_of_parameters() {
        let count = json!([
            text("title", "Count"),
            {"label": "default", "valueKind": "RawLiteral", "value": "3"},
            {"label": "controlStyle", "valueKind": "Enum", "value": {"name": "slider"}},
            {"label": "inclusiveRange", "valueKind": "Tuple", "value": [
                {"valueKind": "RawLiteral", "value": "1"}, {"valueKind": "RawLiteral", "value": "9"},
            ]},
        ]);
        let tones = json!([
            text("title", "Tone"),
            text("description", "How it sounds"),
            {"label": "default", "valueKind": "Enum", "value": {"name": "full"}},
            {"label": "currencyCodes", "valueKind": "Array", "value": []},
        ]);
        let started = json!([{"label": "default", "valueKind": "Runtime"}]);
        let rendered = render(&[
            tone(),
            swift_type(
                "Configure",
                &["WidgetConfigurationIntent", "AppIntent"],
                json!({
                    "associatedTypeAliases": never_performs(),
                    "properties": [
                        title("Configure"),
                        parameter("count", "Swift.Int", &count),
                        parameter("tone", "Kit.Tone", &tones),
                        parameter("startedAt", "Foundation.Date", &started),
                    ],
                }),
            ),
        ]);

        let action = rendered.action("Configure");
        assert_eq!(action["outputFlags"], 8);
        assert_eq!(action["isDiscoverable"], false);
        assert_eq!(action["visibilityMetadata"]["isDiscoverable"], true);
        let [count, tone, started] = action["parameters"].as_array().unwrap().as_slice() else {
            panic!("expected three parameters: {action}");
        };
        assert_eq!(count["capabilities"], 1);
        assert_eq!(
            count["typeSpecificMetadata"],
            json!([
                "LNValueTypeSpecificMetadataKeyDefaultValue", {"int": {"wrapper": 3}},
                "LNValueTypeMetadataKeyNumberLowerBound", {"double": {"wrapper": 1.0}},
                "LNValueTypeMetadataKeyNumberUpperBound", {"double": {"wrapper": 9.0}},
                "LNValueTypeMetadataKeyNumberRangeType", {"int": {"wrapper": 0}},
                "LNValueTypeMetadataKeyNumberControlStyle", {"int": {"wrapper": 2}},
            ])
        );
        // An enum default is stored as the raw value of its case.
        assert_eq!(
            tone["typeSpecificMetadata"],
            json!(["LNValueTypeSpecificMetadataKeyDefaultValue", {"string": {"wrapper": "2"}}])
        );
        assert_eq!(tone["parameterDescription"]["key"], "How it sounds");
        assert_eq!(
            tone["valueType"],
            json!({"linkEnumeration": {"wrapper": {"identifier": "Tone"}}})
        );
        assert_eq!(tone["resolvableInputTypes"], json!([]));
        assert_eq!(started["capabilities"], 2);
        assert_eq!(started["typeSpecificMetadata"], json!([]));
        assert_eq!(started["title"]["key"], "Started At");
        let [note] = rendered.notes.as_slice() else {
            panic!("expected one note: {:?}", rendered.notes);
        };
        assert!(note.contains("`currencyCodes`"), "{note}");
    }

    #[test]
    fn describes_enum_cases_in_declaration_order() {
        let rendered = render(&[tone()]);
        let star = json!({"systemImageName": {"_0": "star"}});
        assert_eq!(
            rendered.data["enums"][0],
            json!({
                "assistantDefinedSchemas": [],
                "availabilityAnnotations": {"LNPlatformNameWildcard": {"introducedVersion": "*"}},
                "cases": [
                    {"identifier": "brief", "displayRepresentation": {
                        "title": {"alternatives": [], "key": "Brief"},
                        "subtitle": {"alternatives": [], "key": "Short"},
                        "image": star, "imageV2": star,
                    }},
                    {"identifier": "2", "displayRepresentation": {
                        "title": {"alternatives": [], "key": "Full"},
                    }},
                ],
                "displayTypeName": {"alternatives": [], "key": "Tone"},
                "effectiveBundleIdentifiers": [],
                "fullyQualifiedTypeName": "Kit.Tone",
                "identifier": "Tone",
                "isSystem": false,
                "mangledTypeName": "3Kit4ToneV",
                "mangledTypeNameByBundleIdentifier": {},
                "visibilityMetadata": {"assistantOnly": false, "isDiscoverable": true},
            })
        );
        assert_eq!(rendered.notes, Vec::<String>::new());

        let computed = render(&[swift_type(
            "Mood",
            &["AppEnum"],
            json!({"cases": [{"name": "veryHappy", "rawValue": "h"}]}),
        )]);
        let mood = &computed.data["enums"][0];
        assert_eq!(mood["displayTypeName"]["key"], "Mood");
        assert_eq!(
            mood["cases"][0]["displayRepresentation"]["title"]["key"],
            "Very Happy"
        );
        assert_eq!(computed.notes.len(), 2);
    }

    #[test]
    fn describes_entities_and_their_queries() {
        let [note, query] = note_and_query();
        let open = swift_type(
            "OpenNote",
            &["OpenIntent", "AppIntent"],
            json!({
                "associatedTypeAliases": performs("AppIntents.IntentResult"),
                "properties": [
                    title("Open Note"),
                    parameter("target", "Kit.Note", &json!([text("title", "Note")])),
                ],
            }),
        );
        let rendered = render(&[note, query, open]);

        let entity = &rendered.data["entities"]["Note"];
        assert_eq!(entity["typeName"], "Note");
        assert_eq!(entity["transient"], false);
        assert_eq!(entity["defaultQueryIdentifier"], "Kit.NoteQuery");
        assert_eq!(
            entity["properties"],
            json!([
                {
                    "capabilities": 0, "identifier": "body", "isOptional": true,
                    "title": {"alternatives": [], "key": "Body"},
                    "valueType": {"primitive": {"wrapper": {"typeIdentifier": 0}}},
                },
                {
                    "capabilities": 0, "identifier": "wordCount", "isOptional": false,
                    "title": {"alternatives": [], "key": "Word Count"},
                    "valueType": {"primitive": {"wrapper": {"typeIdentifier": 2}}},
                },
            ])
        );
        let query = &rendered.data["queries"]["NoteQuery"];
        assert_eq!(query["capabilities"], 70);
        assert_eq!(query["defaultQueryForEntity"], true);
        assert_eq!(query["entityType"], "Note");
        assert_eq!(query["fullyQualifiedIdentifier"], "Kit.NoteQuery");
        assert_eq!(query["mangledTypeName"], "3Kit9NoteQueryV");
        assert_eq!(query["fullyQualifiedTypeName"], Value::Null);

        let open = rendered.action("OpenNote");
        assert_eq!(open["parameters"][0]["dynamicOptionsSupport"], 2);
        assert_eq!(open["openAppWhenRun"], true);
        assert_eq!(open["supportedModes"], 2);
        assert_eq!(
            open["typeSpecificMetadata"],
            json!([
                "LNActionTypeMetadataKeyEntityMetadata", {"entityMetadata": {"wrapper": entity}},
                "LNActionTypeMetadataKeyEntityType", {"string": {"wrapper": "Note"}},
            ])
        );
    }

    #[test]
    fn describes_how_and_when_an_intent_runs() {
        let intent = |name: &str, protocols: &[&str], constants: Vec<Value>| {
            let mut properties = vec![title(name)];
            properties.extend(constants);
            let mut conforms = vec!["AppIntent"];
            conforms.extend(protocols);
            swift_type(
                name,
                &conforms,
                json!({
                    "associatedTypeAliases": performs("AppIntents.ProvidesDialog"),
                    "properties": properties,
                }),
            )
        };
        let modes = json!([
            {"valueKind": "MemberReference", "value": {"memberLabel": "background"}},
            {"valueKind": "StaticFunctionCall", "value": {
                "type": "M", "memberLabel": "foreground", "arguments": [
                    {"label": "", "valueKind": "Enum", "value": {"name": "dynamic"}},
                ],
            }},
        ]);
        let policy = json!({"name": "requiresAuthentication"});
        let rendered = render(&[
            intent("Plain", &["LiveActivityIntent"], vec![]),
            intent(
                "Opens",
                &[],
                vec![
                    constant("openAppWhenRun", "RawLiteral", &json!("true")),
                    constant("isDiscoverable", "RawLiteral", &json!("false")),
                    constant("authenticationPolicy", "Enum", &policy),
                ],
            ),
            intent(
                "Continues",
                &[],
                vec![constant("supportedModes", "Array", &modes)],
            ),
        ]);

        let plain = rendered.action("Plain");
        assert_eq!(plain["outputFlags"], 4);
        assert_eq!(plain["supportedModes"], 1);
        assert_eq!(
            plain["systemProtocols"],
            json!(["com.apple.link.systemProtocol.SessionStarting"])
        );
        let opens = rendered.action("Opens");
        assert_eq!(opens["openAppWhenRun"], true);
        assert_eq!(opens["supportedModes"], 2);
        assert_eq!(opens["isDiscoverable"], false);
        assert_eq!(opens["visibilityMetadata"]["isDiscoverable"], false);
        assert_eq!(opens["authenticationPolicy"], 1);
        assert_eq!(opens["isAuthPolExplicit"], true);
        let continues = rendered.action("Continues");
        assert_eq!(continues["supportedModes"], 9);
        assert_eq!(continues["openAppWhenRun"], false);
        assert_eq!(
            continues["systemProtocols"],
            json!(["com.apple.link.systemProtocol.ForegroundContinuable"])
        );
        assert_eq!(rendered.notes, Vec::<String>::new());
    }

    #[test]
    fn says_so_when_a_setting_falls_back_to_its_default() {
        let policy = constant("authenticationPolicy", "Runtime", &Value::Null);
        let rendered = render(&[swift_type(
            "Unlock",
            &["AppIntent"],
            json!({"properties": [title("Unlock"), policy]}),
        )]);
        assert_eq!(rendered.action("Unlock")["authenticationPolicy"], 0);
        let [note] = rendered.notes.as_slice() else {
            panic!("expected one note: {:?}", rendered.notes);
        };
        assert!(note.contains("`Kit.Unlock`"), "{note}");
        assert!(note.contains("`authenticationPolicy`"), "{note}");
    }

    #[test]
    fn describes_availability_by_platform() {
        let intent = swift_type(
            "Recent",
            &["AppIntent"],
            json!({
                "properties": [title("Recent")],
                "availabilityAttributes": [
                    {"platform": "iOS", "introducedVersion": "18.0", "deprecatedVersion": "26.0"},
                    {"platform": "watchOS", "isUnavailable": true},
                    {"platform": "macCatalyst", "introducedVersion": "18.0"},
                ],
            }),
        );
        assert_eq!(
            render(&[intent]).action("Recent")["availabilityAnnotations"],
            json!({
                "LNPlatformNameIOS": {"introducedVersion": "18.0", "deprecatedVersion": "26.0"},
                "LNPlatformNameWATCHOS": {"obsoletedVersion": "*"},
                "LNPlatformNameWildcard": {"introducedVersion": "*"},
            })
        );
    }

    #[test]
    fn describes_summaries_descriptions_and_migrated_names() {
        let summary = json!({
            "type": "AppIntents.IntentParameterSummary<Kit.Old>",
            "arguments": [
                {"label": "", "valueKind": "InterpolatedStringLiteral", "value": {"segments": [
                    {"valueKind": "RawLiteral", "value": "Show "},
                    {"valueKind": "KeyPath", "value": {"path": "$slot"}},
                ]}},
                {"label": "table", "valueKind": "NilLiteral"},
                {"label": "", "valueKind": "Builder", "value": {"members": [
                    {"element": {"valueKind": "KeyPath", "value": {"path": "$size"}}},
                ]}},
            ],
        });
        let description = json!({
            "label": "description", "type": "AppIntents.IntentDescription", "isStatic": "true",
            "valueKind": "InitCall", "value": {
                "type": "AppIntents.IntentDescription",
                "arguments": [text("", "Shows a slot"), text("categoryName", "Photos")],
            },
        });
        let condition = json!({"type": "AppIntents.ParameterSummaryWhenCondition<A>"});
        let rendered = render(&[
            swift_type(
                "Old",
                &["CustomIntentMigratedAppIntent", "AppIntent"],
                json!({"properties": [
                    title("Old"),
                    description,
                    constant("intentClassName", "RawLiteral", &json!("SelectSlotIntent")),
                    constant("parameterSummary", "InitCall", &summary),
                ]}),
            ),
            swift_type(
                "Conditional",
                &["AppIntent"],
                json!({"properties": [
                    title("Conditional"),
                    // Not an `IntentDescription`, so it is unrelated to the protocol.
                    constant("description", "RawLiteral", &json!("Ignored")),
                    constant("parameterSummary", "InitCall", &condition),
                ]}),
            ),
        ]);

        let old = rendered.action("SelectSlotIntent");
        assert_eq!(old["identifier"], "SelectSlotIntent");
        assert_eq!(old["customIntentClassName"], "SelectSlotIntent");
        assert_eq!(old["fullyQualifiedTypeName"], "Kit.Old");
        assert_eq!(
            old["descriptionMetadata"],
            json!({
                "categoryName": {"title": {"alternatives": [], "key": "Photos"}},
                "descriptionText": {"alternatives": [], "key": "Shows a slot"},
                "searchKeywords": [],
            })
        );
        assert_eq!(
            old["actionConfiguration"],
            json!({"actionSummary": {"wrapper": {
                "otherParameterIdentifiers": ["size"],
                "summaryString": {
                    "formatString": "Show ${slot}", "parameterIdentifiers": ["slot"],
                },
            }}})
        );
        let conditional = rendered.action("Conditional");
        assert_eq!(conditional["descriptionMetadata"], Value::Null);
        assert_eq!(conditional["actionConfiguration"], Value::Null);
        let [note] = rendered.notes.as_slice() else {
            panic!("expected one note: {:?}", rendered.notes);
        };
        assert!(note.contains("`Kit.Conditional`"), "{note}");
    }

    #[test]
    fn registers_only_types_the_executable_defines() {
        let reload = || {
            swift_type(
                "Reload",
                &["AppIntent"],
                json!({"properties": [title("R")]}),
            )
        };
        let types = parse(&[reload(), tone()]);

        let only_enum = render_app_intents_metadata(&types, &BTreeSet::from([mangled("Tone")]));
        let data: Value = serde_json::from_slice(&only_enum.files[0].1).unwrap();
        assert_eq!(data["actions"], json!({}));
        assert_eq!(data["enums"][0]["identifier"], "Tone");

        let unrelated = BTreeSet::from(["3Kit4ViewV".to_owned()]);
        assert_eq!(
            render_app_intents_metadata(&types, &unrelated),
            AppIntentsMetadata::default()
        );
    }

    #[test]
    fn leaves_out_what_it_cannot_describe_and_says_so() {
        let mut twin = swift_type(
            "Reload",
            &["AppIntent"],
            json!({"properties": [title("Twin")]}),
        );
        twin["typeName"] = json!("Other.Reload");
        twin["mangledTypeName"] = json!("5Other6ReloadV");
        let rendered = render(&[
            swift_type(
                "Reload",
                &["AppIntent"],
                json!({"properties": [title("Reload")]}),
            ),
            twin,
            swift_type(
                "Measure",
                &["AppIntent"],
                json!({"properties": [
                    title("Measure"),
                    parameter("length", "Foundation.Measurement<Foundation.UnitLength>", &json!([])),
                ]}),
            ),
            swift_type("Phrases", &["AppShortcutsProvider"], json!({})),
        ]);

        let actions = rendered.data["actions"].as_object().unwrap();
        assert_eq!(actions.keys().collect::<Vec<_>>(), ["Reload"]);
        assert_eq!(actions["Reload"]["fullyQualifiedTypeName"], "Kit.Reload");
        assert_eq!(rendered.notes.len(), 3, "{:?}", rendered.notes);
        for name in ["Kit.Measure", "Kit.Phrases", "Other.Reload"] {
            assert!(
                rendered.notes.iter().any(|note| note.contains(name)),
                "{name}: {:?}",
                rendered.notes
            );
        }
    }

    #[test]
    fn output_does_not_depend_on_the_order_of_types() {
        let [note, query] = note_and_query();
        let mut types = vec![tone(), note, query];
        let forward = render(&types);
        types.reverse();
        let backward = render(&types);
        assert_eq!(forward.data.to_string(), backward.data.to_string());
        assert_eq!(forward.notes, backward.notes);
    }
}
