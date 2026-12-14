//! Pure-Rust String Catalog compiler and symbol generator (`xcstringstool`).
//!
//! Implements the `xcstringstool compile` and `xcstringstool generate-symbols --language swift`
//! CLI contract required by Swift Build when compiling Apple packages on Linux.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};

use plist::{Dictionary, Value as PlistValue};
use serde_json::{Map, Value as JsonValue};

/// Maximum accepted `.xcstrings` JSON input size (32 MiB).
pub const XCSTRINGS_BYTES_MAX: u64 = 32 * 1024 * 1024;

/// Maximum variation nesting depth tolerated in `.xcstrings` validation.
const MAX_VARIATION_DEPTH: usize = 8;

/// Maximum keys compiled per catalog as a safety bound.
const MAX_CATALOG_KEYS: usize = 131_072;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompileFormat {
    StringsAndStringsdict,
    StringsdictOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SerializationFormat {
    Text,
    Binary,
}

#[derive(Debug)]
struct CompileArgs {
    input: PathBuf,
    output_directory: PathBuf,
    format: CompileFormat,
    languages: Vec<String>,
    serialization_format: SerializationFormat,
    dry_run: bool,
}

#[derive(Debug)]
struct GenerateSymbolsArgs {
    input: PathBuf,
    output_directory: PathBuf,
    languages: Vec<String>,
}

#[derive(Debug)]
enum XcstringsCommand {
    Compile(CompileArgs),
    GenerateSymbols(GenerateSymbolsArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiagLevel {
    Warning,
    Error,
}

#[derive(Debug, Clone)]
struct Diagnostic {
    level: DiagLevel,
    message: String,
}

impl Diagnostic {
    fn warning(message: String) -> Self {
        Self {
            level: DiagLevel::Warning,
            message,
        }
    }

    fn error(message: String) -> Self {
        Self {
            level: DiagLevel::Error,
            message,
        }
    }

    const fn label(&self) -> &'static str {
        match self.level {
            DiagLevel::Warning => "warning",
            DiagLevel::Error => "error",
        }
    }
}

/// Runs `xcstringstool` (`compile` or `generate-symbols`) writing results to `stdout` and errors
/// to `stderr`.
///
/// Returns `0` on success or `1` on CLI, I/O, catalog, or validation errors.
pub fn run_xcstringstool(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let parsed = match parse_xcstrings_command(args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            drop(writeln!(stderr, "error: {msg}"));
            return 1;
        }
    };

    match parsed {
        XcstringsCommand::Compile(cmd_args) => run_compile(&cmd_args, stdout, stderr),
        XcstringsCommand::GenerateSymbols(cmd_args) => run_generate_symbols(&cmd_args, stderr),
    }
}

fn parse_xcstrings_command(args: &[String]) -> Result<XcstringsCommand, String> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(
            "missing xcstringstool subcommand (`compile` or `generate-symbols`)".to_owned(),
        );
    };
    let rest = args.get(1..).unwrap_or_default();
    match subcmd {
        "compile" => parse_compile_args(rest).map(XcstringsCommand::Compile),
        "generate-symbols" => {
            parse_generate_symbols_args(rest).map(XcstringsCommand::GenerateSymbols)
        }
        other => Err(format!("unsupported xcstringstool subcommand '{other}'")),
    }
}

fn take_flag_value(args: &[String], idx: usize, flag: &str) -> Result<(String, usize), String> {
    if let Some((_, rhs)) = args.get(idx).and_then(|raw| raw.split_once('=')) {
        if rhs.is_empty() {
            return Err(format!("missing value for {flag}"));
        }
        return Ok((rhs.to_owned(), idx + 1));
    }
    let val = args
        .get(idx + 1)
        .ok_or_else(|| format!("missing value for {flag}"))?;
    Ok((val.clone(), idx + 2))
}

fn flag_name(raw: &str) -> &str {
    raw.split_once('=').map_or(raw, |(name, _)| name)
}

fn parse_compile_format(raw: &str) -> Result<CompileFormat, String> {
    match raw {
        "stringsAndStringsdict" => Ok(CompileFormat::StringsAndStringsdict),
        "stringsdictOnly" => Ok(CompileFormat::StringsdictOnly),
        other => Err(format!("unsupported format '{other}'")),
    }
}

fn parse_serialization_format(raw: &str) -> Result<SerializationFormat, String> {
    match raw {
        "text" => Ok(SerializationFormat::Text),
        "binary" => Ok(SerializationFormat::Binary),
        other => Err(format!("unsupported serialization format '{other}'")),
    }
}

fn parse_compile_args(args: &[String]) -> Result<CompileArgs, String> {
    let mut input: Option<PathBuf> = None;
    let mut output_directory: Option<PathBuf> = None;
    let mut format = CompileFormat::StringsAndStringsdict;
    let mut languages = Vec::new();
    let mut serialization_format = SerializationFormat::Text;
    let mut dry_run = false;
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        match flag_name(tok.as_str()) {
            "-o" | "--output-directory" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                output_directory = Some(PathBuf::from(val));
                idx = next;
            }
            "-f" | "--format" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                format = parse_compile_format(&val)?;
                idx = next;
            }
            "-l" | "--language" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                languages.push(val);
                idx = next;
            }
            "--serialization-format" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                serialization_format = parse_serialization_format(&val)?;
                idx = next;
            }
            "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--force-build-all-strings" => {
                idx += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("unsupported compile flag '{other}'"));
            }
            pos => {
                if input.is_some() {
                    return Err(format!("unexpected extra input argument '{pos}'"));
                }
                input = Some(PathBuf::from(pos));
                idx += 1;
            }
        }
    }

    Ok(CompileArgs {
        input: input.ok_or_else(|| "missing input .xcstrings path".to_owned())?,
        output_directory: output_directory
            .ok_or_else(|| "missing required --output-directory flag".to_owned())?,
        format,
        languages,
        serialization_format,
        dry_run,
    })
}

fn parse_generate_symbols_args(args: &[String]) -> Result<GenerateSymbolsArgs, String> {
    let mut input: Option<PathBuf> = None;
    let mut output_directory: Option<PathBuf> = None;
    let mut languages = Vec::new();
    let mut idx = 0usize;

    while let Some(tok) = args.get(idx) {
        match flag_name(tok.as_str()) {
            "-o" | "--output-directory" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                output_directory = Some(PathBuf::from(val));
                idx = next;
            }
            "-l" | "--language" => {
                let (val, next) = take_flag_value(args, idx, tok)?;
                languages.push(val);
                idx = next;
            }
            other if other.starts_with('-') => {
                return Err(format!("unsupported generate-symbols flag '{other}'"));
            }
            pos => {
                if input.is_some() {
                    return Err(format!("unexpected extra input argument '{pos}'"));
                }
                input = Some(PathBuf::from(pos));
                idx += 1;
            }
        }
    }

    Ok(GenerateSymbolsArgs {
        input: input.ok_or_else(|| "missing input .xcstrings path".to_owned())?,
        output_directory: output_directory
            .ok_or_else(|| "missing required --output-directory flag".to_owned())?,
        languages,
    })
}

fn load_xcstrings_catalog(path: &Path) -> Result<(String, Map<String, JsonValue>), String> {
    let file =
        File::open(path).map_err(|err| format!("failed reading {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed stating {}: {err}", path.display()))?;
    if meta.len() > XCSTRINGS_BYTES_MAX {
        return Err(format!(
            "{} exceeds {XCSTRINGS_BYTES_MAX} bytes",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(XCSTRINGS_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed reading {}: {err}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > XCSTRINGS_BYTES_MAX {
        return Err(format!(
            "{} exceeded {XCSTRINGS_BYTES_MAX} bytes while reading",
            path.display()
        ));
    }
    let root: JsonValue = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid JSON in {}: {err}", path.display()))?;
    let obj = root
        .as_object()
        .ok_or_else(|| format!("root of {} must be a JSON object", path.display()))?;
    let source = obj
        .get("sourceLanguage")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| format!("{} is missing `sourceLanguage`", path.display()))?
        .to_owned();
    let strings = obj
        .get("strings")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    if strings.len() > MAX_CATALOG_KEYS {
        return Err(format!(
            "{} exceeds maximum {MAX_CATALOG_KEYS} keys",
            path.display()
        ));
    }
    Ok((source, strings))
}

#[derive(Debug, Clone)]
struct FormatSpec<'a> {
    start: usize,
    end: usize,
    pos: Option<&'a str>,
    flags_width_prec: &'a str,
    name: Option<&'a str>,
    length: Option<&'a str>,
    conv: char,
}

impl FormatSpec<'_> {
    fn full_conv(&self) -> String {
        let mut out = String::from(self.length.unwrap_or(""));
        out.push(self.conv);
        out
    }

    fn is_numeric(&self) -> bool {
        matches!(
            self.conv,
            'd' | 'D'
                | 'i'
                | 'u'
                | 'U'
                | 'x'
                | 'X'
                | 'o'
                | 'O'
                | 'f'
                | 'e'
                | 'E'
                | 'g'
                | 'G'
                | 'a'
                | 'A'
        )
    }
}

fn is_valid_conversion_byte(b: u8) -> bool {
    matches!(
        b,
        b'@' | b'd'
            | b'D'
            | b'i'
            | b'u'
            | b'U'
            | b'x'
            | b'X'
            | b'o'
            | b'O'
            | b'f'
            | b'e'
            | b'E'
            | b'g'
            | b'G'
            | b'c'
            | b'C'
            | b's'
            | b'S'
            | b'p'
            | b'a'
            | b'A'
    )
}

fn scan_length_modifier(bytes: &[u8], idx: usize) -> Option<&'static str> {
    match (bytes.get(idx).copied(), bytes.get(idx + 1).copied()) {
        (Some(b'h'), Some(b'h')) => Some("hh"),
        (Some(b'l'), Some(b'l')) => Some("ll"),
        (Some(b'h'), _) => Some("h"),
        (Some(b'l'), _) => Some("l"),
        (Some(b'q'), _) => Some("q"),
        (Some(b'z'), _) => Some("z"),
        (Some(b't'), _) => Some("t"),
        (Some(b'j'), _) => Some("j"),
        (Some(b'L'), _) => Some("L"),
        _ => None,
    }
}

fn scan_flags_width_prec(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    while bytes
        .get(idx)
        .is_some_and(|b| matches!(b, b'-' | b'+' | b' ' | b'#' | b'0'))
    {
        idx += 1;
    }
    while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
        idx += 1;
    }
    if bytes.get(idx).copied() == Some(b'.') {
        let mut prec = idx + 1;
        let dot_digits_start = prec;
        while bytes.get(prec).is_some_and(u8::is_ascii_digit) {
            prec += 1;
        }
        if prec > dot_digits_start {
            idx = prec;
        } else {
            idx += 1;
        }
    }
    idx
}

fn scan_named_token_end(bytes: &[u8], open_paren: usize) -> Option<usize> {
    if bytes.get(open_paren).copied() != Some(b'(') {
        return None;
    }
    let mut idx = open_paren + 1;
    while let Some(b) = bytes.get(idx).copied() {
        if b == b')' {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn scan_pos_prefix(text: &str, after_pct: usize) -> (Option<&str>, usize) {
    let bytes = text.as_bytes();
    let mut digits = after_pct;
    while bytes.get(digits).is_some_and(u8::is_ascii_digit) {
        digits += 1;
    }
    if digits > after_pct && bytes.get(digits).copied() == Some(b'$') {
        return (text.get(after_pct..digits), digits + 1);
    }
    (None, after_pct)
}

fn parse_format_spec_at(text: &str, start: usize) -> Option<FormatSpec<'_>> {
    let bytes = text.as_bytes();
    if bytes.get(start).copied() != Some(b'%') {
        return None;
    }
    let (pos, flags_start) = scan_pos_prefix(text, start + 1);
    let after_width = scan_flags_width_prec(bytes, flags_start);
    let flags_width_prec = text.get(flags_start..after_width).unwrap_or("");
    let (name, mut cursor) = if bytes.get(after_width).copied() == Some(b'(') {
        let close = scan_named_token_end(bytes, after_width)?;
        (text.get(after_width + 1..close), close + 1)
    } else {
        (None, after_width)
    };
    let length = scan_length_modifier(bytes, cursor);
    if let Some(len_str) = length {
        cursor += len_str.len();
    }
    let conv_byte = bytes.get(cursor).copied()?;
    if !is_valid_conversion_byte(conv_byte) {
        return None;
    }
    Some(FormatSpec {
        start,
        end: cursor + 1,
        pos,
        flags_width_prec,
        name,
        length,
        conv: char::from(conv_byte),
    })
}

fn collect_format_specs(text: &str) -> Vec<FormatSpec<'_>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes.get(idx).copied() != Some(b'%') {
            idx += 1;
            continue;
        }
        if bytes.get(idx + 1).copied() == Some(b'%') {
            idx += 2;
            continue;
        }
        if let Some(spec) = parse_format_spec_at(text, idx) {
            idx = spec.end;
            out.push(spec);
        } else {
            idx += 1;
        }
    }
    out
}

fn strip_named_format_args(text: &str) -> String {
    let specs = collect_format_specs(text);
    if !specs.iter().any(|s| s.name.is_some()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for spec in specs {
        if let Some(prefix) = text.get(cursor..spec.start) {
            out.push_str(prefix);
        }
        if spec.name.is_some() {
            out.push('%');
            if let Some(pos) = spec.pos {
                out.push_str(pos);
                out.push('$');
            }
            out.push_str(spec.flags_width_prec);
            if let Some(len) = spec.length {
                out.push_str(len);
            }
            out.push(spec.conv);
        } else if let Some(raw) = text.get(spec.start..spec.end) {
            out.push_str(raw);
        }
        cursor = spec.end;
    }
    if let Some(tail) = text.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn first_numeric_value_type(text: &str) -> Option<String> {
    collect_format_specs(text)
        .into_iter()
        .find(|spec| spec.conv != '@')
        .map(|spec| spec.full_conv())
}

fn count_non_at_numeric_specs(text: &str) -> Vec<FormatSpec<'_>> {
    collect_format_specs(text)
        .into_iter()
        .filter(FormatSpec::is_numeric)
        .collect()
}

#[derive(Debug, Clone)]
struct NamedPlaceholder<'a> {
    pos: Option<&'a str>,
    name: &'a str,
    conv_after_paren: Option<&'a str>,
}

fn scan_named_placeholder_at(text: &str, start: usize) -> Option<(NamedPlaceholder<'_>, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start).copied() != Some(b'%') {
        return None;
    }
    let (pos, flags_start) = scan_pos_prefix(text, start + 1);
    let after_width = scan_flags_width_prec(bytes, flags_start);
    let close = scan_named_token_end(bytes, after_width)?;
    let name = text.get(after_width + 1..close)?;
    let conv_start = close + 1;
    let length = scan_length_modifier(bytes, conv_start);
    let conv_idx = conv_start + length.map_or(0, str::len);
    let conv_after_paren = bytes
        .get(conv_idx)
        .copied()
        .filter(|b| is_valid_conversion_byte(*b))
        .and_then(|_| text.get(conv_start..=conv_idx));
    Some((
        NamedPlaceholder {
            pos,
            name,
            conv_after_paren,
        },
        conv_start,
    ))
}

fn collect_explicit_positions(cases: &BTreeMap<String, PlistValue>) -> BTreeSet<usize> {
    let mut used = BTreeSet::new();
    for val in cases.values() {
        let Some(text) = val.as_string() else {
            continue;
        };
        let bytes = text.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes.get(idx).copied() == Some(b'%') {
                let (pos_opt, next) = scan_pos_prefix(text, idx + 1);
                if let Some(pos_str) = pos_opt
                    && let Ok(num) = pos_str.parse::<usize>()
                {
                    used.insert(num);
                    idx = next;
                    continue;
                }
            }
            idx += 1;
        }
    }
    used
}

#[derive(Debug, Clone)]
struct AssignedNamedArg {
    position: usize,
    spec: Option<String>,
    bare: bool,
}

fn next_free_position(used: &BTreeSet<usize>, names: &BTreeMap<String, AssignedNamedArg>) -> usize {
    let mut nxt = 1usize;
    while used.contains(&nxt) || names.values().any(|entry| entry.position == nxt) {
        nxt += 1;
    }
    nxt
}

fn collect_named_arg_positions(
    cases: &BTreeMap<String, PlistValue>,
    used: &BTreeSet<usize>,
) -> BTreeMap<String, AssignedNamedArg> {
    let mut names: BTreeMap<String, AssignedNamedArg> = BTreeMap::new();
    for val in cases.values() {
        let Some(text) = val.as_string() else {
            continue;
        };
        let bytes = text.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes.get(idx).copied() != Some(b'%') {
                idx += 1;
                continue;
            }
            if bytes.get(idx + 1).copied() == Some(b'%') {
                idx += 2;
                continue;
            }
            if let Some((holder, end)) = scan_named_placeholder_at(text, idx) {
                if !names.contains_key(holder.name) {
                    let position = next_free_position(used, &names);
                    names.insert(
                        holder.name.to_owned(),
                        AssignedNamedArg {
                            position,
                            spec: holder.conv_after_paren.map(str::to_owned),
                            bare: holder.pos.is_none(),
                        },
                    );
                }
                idx = end;
            } else {
                idx += 1;
            }
        }
    }
    names
}

fn rewrite_plural_text(
    text: &str,
    names: &BTreeMap<String, AssignedNamedArg>,
    single_unnumbered_spec: Option<&str>,
) -> String {
    let specs = collect_format_specs(text);
    if !specs.iter().any(|s| s.name.is_some()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for spec in specs {
        if let Some(prefix) = text.get(cursor..spec.start) {
            out.push_str(prefix);
        }
        if let Some(name) = spec.name {
            let full_conv = spec.full_conv();
            if let Some(single_spec) = single_unnumbered_spec {
                out.push('%');
                out.push_str(single_spec);
            } else if let Some(pos) = spec.pos {
                out.push('%');
                out.push_str(pos);
                out.push('$');
                out.push_str(&full_conv);
            } else if let Some(entry) = names.get(name)
                && let Some(sp) = entry.spec.as_deref()
            {
                out.push('%');
                out.push_str(&entry.position.to_string());
                out.push('$');
                out.push_str(sp);
            } else if let Some(raw) = text.get(spec.start..spec.end) {
                out.push_str(raw);
            }
        } else if let Some(raw) = text.get(spec.start..spec.end) {
            out.push_str(raw);
        }
        cursor = spec.end;
    }
    if let Some(tail) = text.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn is_int_spec_str(spec: &str) -> bool {
    spec.bytes().last().is_some_and(|b| {
        matches!(
            b,
            b'd' | b'D' | b'i' | b'u' | b'U' | b'x' | b'X' | b'o' | b'O'
        )
    })
}

fn positionalize_plural_cases(
    cases: BTreeMap<String, PlistValue>,
    src_count: Option<&str>,
) -> (BTreeMap<String, PlistValue>, String, Option<String>) {
    let used = collect_explicit_positions(&cases);
    let names = collect_named_arg_positions(&cases, &used);
    let mut count_name = src_count.map(str::to_owned);
    if count_name.is_none() {
        count_name = names
            .iter()
            .find(|(_, arg)| arg.spec.as_deref().is_some_and(is_int_spec_str))
            .map(|(k, _)| k.clone());
    }

    if names.len() == 1 && used.is_empty() {
        let single_spec = count_name
            .as_deref()
            .and_then(|name| names.get(name))
            .and_then(|arg| arg.spec.as_deref());
        let rewritten = cases
            .into_iter()
            .map(|(case_key, val)| match val {
                PlistValue::String(s) if single_spec.is_some() => (
                    case_key,
                    PlistValue::String(rewrite_plural_text(&s, &names, single_spec)),
                ),
                other => (case_key, other),
            })
            .collect();
        return (rewritten, "%#@value@".to_owned(), count_name);
    }

    let rewritten = cases
        .into_iter()
        .map(|(case_key, val)| match val {
            PlistValue::String(s) => (
                case_key,
                PlistValue::String(rewrite_plural_text(&s, &names, None)),
            ),
            other => (case_key, other),
        })
        .collect();

    let fmt_key = count_name
        .as_deref()
        .and_then(|name| names.get(name))
        .filter(|arg| arg.bare)
        .map_or_else(
            || "%#@value@".to_owned(),
            |arg| format!("%{}$#@value@", arg.position),
        );
    (rewritten, fmt_key, count_name)
}

fn node_unit_value(node: &JsonValue, strip: bool) -> Option<String> {
    let raw = node
        .get("stringUnit")
        .and_then(|u| u.get("value"))
        .and_then(JsonValue::as_str)?;
    Some(if strip {
        strip_named_format_args(raw)
    } else {
        raw.to_owned()
    })
}

fn make_plural_dict(cases: BTreeMap<String, PlistValue>, fmt: &str) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.insert(
        "NSStringFormatSpecTypeKey".to_owned(),
        PlistValue::String("NSStringPluralRuleType".to_owned()),
    );
    dict.insert(
        "NSStringFormatValueTypeKey".to_owned(),
        PlistValue::String(fmt.to_owned()),
    );
    for (case_key, val) in cases {
        dict.insert(case_key, val);
    }
    dict
}

fn build_rule_cases(
    variations: &Map<String, JsonValue>,
    strip: bool,
    depth: usize,
) -> Option<(&'static str, BTreeMap<String, PlistValue>)> {
    if depth >= MAX_VARIATION_DEPTH {
        return None;
    }
    if let Some(plural) = variations.get("plural").and_then(JsonValue::as_object) {
        let mut cases = BTreeMap::new();
        for (case_key, node) in plural {
            if let Some(val) = render_variation_leaf(node, strip, depth + 1) {
                cases.insert(case_key.clone(), val);
            }
        }
        return Some(("plural", cases));
    }
    if let Some(device) = variations.get("device").and_then(JsonValue::as_object) {
        let mut cases = BTreeMap::new();
        for (case_key, node) in device {
            if let Some(val) = render_variation_leaf(node, strip, depth + 1) {
                cases.insert(case_key.clone(), val);
            }
        }
        return Some(("device", cases));
    }
    None
}

fn render_variation_leaf(node: &JsonValue, strip: bool, depth: usize) -> Option<PlistValue> {
    if node.get("variations").is_some() {
        return build_entry_for_depth(node, None, None, depth).0;
    }
    node_unit_value(node, strip).map(PlistValue::String)
}

fn build_substitutions_entry(
    loc: &JsonValue,
    subs: &Map<String, JsonValue>,
    depth: usize,
) -> (Option<PlistValue>, Option<String>) {
    let mut fmt_key = node_unit_value(loc, true).unwrap_or_default();
    let mut entry = Dictionary::new();
    for (name, sub) in subs {
        let spec = sub
            .get("formatSpecifier")
            .and_then(JsonValue::as_str)
            .unwrap_or("d");
        let arg_num = sub.get("argNum").and_then(JsonValue::as_u64);
        let pos = arg_num.map_or_else(String::new, |n| format!("{n}$"));
        if arg_num.is_some() {
            fmt_key = fmt_key.replace(&format!("%#@{name}@"), &format!("%{pos}#@{name}@"));
        }
        if let Some(vars) = sub.get("variations").and_then(JsonValue::as_object)
            && let Some(("plural", raw_cases)) = build_rule_cases(vars, true, depth + 1)
        {
            let replacement = format!("%{pos}{spec}");
            let cases = raw_cases
                .into_iter()
                .map(|(k, val)| match val {
                    PlistValue::String(s) => {
                        (k, PlistValue::String(s.replace("%arg", &replacement)))
                    }
                    other => (k, other),
                })
                .collect();
            entry.insert(
                name.clone(),
                PlistValue::Dictionary(make_plural_dict(cases, spec)),
            );
        }
    }
    entry.insert(
        "NSStringLocalizedFormatKey".to_owned(),
        PlistValue::String(fmt_key),
    );
    (Some(PlistValue::Dictionary(entry)), None)
}

fn build_entry_for(
    loc: &JsonValue,
    fallback_fmt: Option<&str>,
    src_count: Option<&str>,
) -> (Option<PlistValue>, Option<String>) {
    build_entry_for_depth(loc, fallback_fmt, src_count, 0)
}

fn build_entry_for_depth(
    loc: &JsonValue,
    fallback_fmt: Option<&str>,
    src_count: Option<&str>,
    depth: usize,
) -> (Option<PlistValue>, Option<String>) {
    if depth >= MAX_VARIATION_DEPTH {
        return (None, None);
    }
    if let Some(subs) = loc.get("substitutions").and_then(JsonValue::as_object) {
        return build_substitutions_entry(loc, subs, depth);
    }
    let Some(vars) = loc.get("variations").and_then(JsonValue::as_object) else {
        return (None, None);
    };
    let is_plural = vars.get("plural").is_some();
    let Some((kind, raw_cases)) = build_rule_cases(vars, !is_plural, depth + 1) else {
        return (None, None);
    };
    match kind {
        "plural" => {
            let (cases, fmt_key, count_name) = positionalize_plural_cases(raw_cases, src_count);
            let sample = cases
                .get("other")
                .and_then(PlistValue::as_string)
                .or_else(|| cases.values().find_map(PlistValue::as_string))
                .unwrap_or("");
            let fmt = first_numeric_value_type(sample)
                .or_else(|| fallback_fmt.map(str::to_owned))
                .unwrap_or_else(|| "d".to_owned());
            let mut outer = Dictionary::new();
            outer.insert(
                "NSStringLocalizedFormatKey".to_owned(),
                PlistValue::String(fmt_key),
            );
            outer.insert(
                "value".to_owned(),
                PlistValue::Dictionary(make_plural_dict(cases, &fmt)),
            );
            (Some(PlistValue::Dictionary(outer)), count_name)
        }
        "device" => {
            let mut dev_dict = Dictionary::new();
            for (k, v) in raw_cases {
                dev_dict.insert(k, v);
            }
            let mut outer = Dictionary::new();
            outer.insert(
                "NSStringDeviceSpecificRuleType".to_owned(),
                PlistValue::Dictionary(dev_dict),
            );
            (Some(PlistValue::Dictionary(outer)), None)
        }
        _ => (None, None),
    }
}

fn text_has_named_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes.get(idx).copied() == Some(b'%') {
            if bytes.get(idx + 1).copied() == Some(b'%') {
                idx += 2;
                continue;
            }
            if scan_named_placeholder_at(text, idx).is_some() {
                return true;
            }
        }
        idx += 1;
    }
    false
}

fn validate_variations(
    variations: &Map<String, JsonValue>,
    lang: &str,
    key: &str,
    where_prefix: &str,
    top: bool,
    depth: usize,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if depth >= MAX_VARIATION_DEPTH {
        return out;
    }
    if let Some(plural) = variations.get("plural").and_then(JsonValue::as_object) {
        let mut any_num_ref = false;
        for (case_name, node) in plural {
            if node.get("variations").is_some() {
                out.push(Diagnostic::error(format!(
                    "Plural case cannot be further varied ({lang}: {key}|==|{where_prefix}plural.{case_name})"
                )));
                continue;
            }
            let raw = node_unit_value(node, true).unwrap_or_default();
            let specs = count_non_at_numeric_specs(&raw);
            if top
                && specs.len() > 1
                && let Some(first) = specs.first()
            {
                out.push(Diagnostic::warning(format!(
                    "Cannot reliably infer argument number for plural variation because %{} is used in multiple positions. Use an explicit substitution instead. ({lang}: {key})",
                    first.conv
                )));
            }
            if !specs.is_empty() || text_has_named_placeholder(&raw) {
                any_num_ref = true;
            }
        }
        if top && !any_num_ref {
            out.push(Diagnostic::error(format!(
                "Plural variation requires referencing the number in the string. To maintain grammatical correctness for strings that do not reference the number of items, use separate top-level strings for one and greater than one. ({lang}: {key})"
            )));
        }
    }
    if let Some(device) = variations.get("device").and_then(JsonValue::as_object) {
        for node in device.values() {
            if let Some(sub_vars) = node.get("variations").and_then(JsonValue::as_object) {
                out.extend(validate_variations(
                    sub_vars,
                    lang,
                    key,
                    where_prefix,
                    top,
                    depth + 1,
                ));
            }
        }
    }
    out
}

fn validate_substitutions(loc: &JsonValue, lang: &str, key: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let Some(subs) = loc.get("substitutions").and_then(JsonValue::as_object) else {
        return out;
    };
    for (name, sub) in subs {
        let Some(kind) = sub.get("variations").and_then(JsonValue::as_object) else {
            continue;
        };
        if !kind.is_empty() && !kind.contains_key("plural") {
            out.push(Diagnostic::error(format!(
                "Cannot reference substitution '{name}' from here because it is not a plain string or plural variation ({lang}: {key})"
            )));
        } else if kind.contains_key("plural") {
            out.extend(validate_variations(
                kind,
                lang,
                key,
                &format!("substitutions.{name}."),
                false,
                0,
            ));
        }
    }
    out
}

fn collect_target_languages(
    source: &str,
    strings: &Map<String, JsonValue>,
    filter: &[String],
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    found.insert(source.to_owned());
    for entry in strings.values() {
        if let Some(locs) = entry.get("localizations").and_then(JsonValue::as_object) {
            for lang in locs.keys() {
                found.insert(lang.clone());
            }
        }
    }
    if filter.is_empty() {
        return found;
    }
    let allowed: BTreeSet<&str> = filter.iter().map(String::as_str).collect();
    found
        .into_iter()
        .filter(|lang| allowed.contains(lang.as_str()))
        .collect()
}

fn collect_source_plural_hints(
    source: &str,
    strings: &Map<String, JsonValue>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut src_types = BTreeMap::new();
    let mut src_counts = BTreeMap::new();
    for (key, entry) in strings {
        let Some(src_loc) = entry.get("localizations").and_then(|l| l.get(source)) else {
            continue;
        };
        if src_loc.get("variations").is_none() && src_loc.get("substitutions").is_none() {
            continue;
        }
        let (built, count_name) = build_entry_for(src_loc, None, None);
        if let Some(PlistValue::Dictionary(dict)) = built
            && let Some(PlistValue::Dictionary(val_dict)) = dict.get("value")
            && let Some(fmt_type) = val_dict
                .get("NSStringFormatValueTypeKey")
                .and_then(PlistValue::as_string)
        {
            src_types.insert(key.clone(), fmt_type.to_owned());
        }
        if let Some(name) = count_name {
            src_counts.insert(key.clone(), name);
        }
    }
    (src_types, src_counts)
}

fn is_manual_fallback(
    source: &str,
    lang: &str,
    entry: &JsonValue,
    locs: Option<&Map<String, JsonValue>>,
) -> bool {
    if entry.get("extractionState").and_then(JsonValue::as_str) != Some("manual") {
        return false;
    }
    let src = locs.and_then(|m| m.get(source));
    if lang == source && src.is_none() {
        return true;
    }
    if lang != source
        && let Some(src_loc) = src
    {
        let src_has_rule =
            src_loc.get("variations").is_some() || src_loc.get("substitutions").is_some();
        let src_has_spec = node_unit_value(src_loc, false)
            .is_some_and(|val| !collect_format_specs(&val).is_empty());
        return src_has_rule || src_has_spec;
    }
    false
}

struct CompileKeyCtx<'a> {
    source: &'a str,
    lang: &'a str,
    key: &'a str,
    fallback_fmt: Option<&'a str>,
    src_count: Option<&'a str>,
}

struct LangCompileOut<'a> {
    strings: &'a mut Dictionary,
    stringsdict: &'a mut Dictionary,
    diags: &'a mut Vec<Diagnostic>,
}

enum FallbackDeviceOutcome {
    Replaced(JsonValue),
    Done,
    Unchanged,
}

fn split_device_other_fallback(
    loc: &JsonValue,
    ctx: &CompileKeyCtx<'_>,
    out: &mut LangCompileOut<'_>,
) -> FallbackDeviceOutcome {
    let Some(device) = loc
        .get("variations")
        .and_then(|v| v.get("device"))
        .and_then(JsonValue::as_object)
    else {
        return FallbackDeviceOutcome::Unchanged;
    };
    let Some(other_node) = device.get("other") else {
        return FallbackDeviceOutcome::Unchanged;
    };
    if other_node.get("variations").is_some() {
        out.diags.push(Diagnostic::error(format!(
            "Fallback value cannot be further varied ({}: {}|==|device.other)",
            ctx.lang, ctx.key
        )));
        return FallbackDeviceOutcome::Done;
    }
    if let Some(other_val) = node_unit_value(other_node, true) {
        out.strings
            .insert(ctx.key.to_owned(), PlistValue::String(other_val));
    }
    let filtered_dev: Map<String, JsonValue> = device
        .iter()
        .filter(|(k, _)| k.as_str() != "other")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !filtered_dev.is_empty()
        && let Some(mut cloned) = loc.as_object().cloned()
    {
        let mut vars_obj = Map::new();
        vars_obj.insert("device".to_owned(), JsonValue::Object(filtered_dev));
        cloned.insert("variations".to_owned(), JsonValue::Object(vars_obj));
        return FallbackDeviceOutcome::Replaced(JsonValue::Object(cloned));
    }
    FallbackDeviceOutcome::Done
}

fn compile_present_loc(loc: &JsonValue, ctx: &CompileKeyCtx<'_>, out: &mut LangCompileOut<'_>) {
    let mut probs = Vec::new();
    if let Some(vars) = loc.get("variations").and_then(JsonValue::as_object) {
        probs.extend(validate_variations(
            vars,
            ctx.lang,
            ctx.key,
            "",
            ctx.lang == ctx.source,
            0,
        ));
    }
    if loc.get("substitutions").is_some() {
        probs.extend(validate_substitutions(loc, ctx.lang, ctx.key));
    }
    let has_err = probs.iter().any(|d| d.level == DiagLevel::Error);
    out.diags.extend(probs);
    if has_err {
        return;
    }
    if ctx.lang == ctx.source
        && loc.get("variations").is_none()
        && loc.get("substitutions").is_none()
        && loc
            .get("stringUnit")
            .and_then(|u| u.get("state"))
            .and_then(JsonValue::as_str)
            == Some("new")
    {
        return;
    }

    let adjusted_loc = match split_device_other_fallback(loc, ctx, out) {
        FallbackDeviceOutcome::Done => return,
        FallbackDeviceOutcome::Replaced(val) => Some(val),
        FallbackDeviceOutcome::Unchanged => None,
    };
    let effective_loc = adjusted_loc.as_ref().unwrap_or(loc);
    let (entry, _) = build_entry_for(effective_loc, ctx.fallback_fmt, ctx.src_count);
    if let Some(val) = entry {
        out.stringsdict.insert(ctx.key.to_owned(), val);
    } else if let Some(plain) = node_unit_value(effective_loc, true) {
        out.strings
            .insert(ctx.key.to_owned(), PlistValue::String(plain));
    }
}

fn compile_tables(
    source: &str,
    strings: &Map<String, JsonValue>,
    languages: &[String],
) -> (BTreeMap<String, (Dictionary, Dictionary)>, Vec<Diagnostic>) {
    let langs = collect_target_languages(source, strings, languages);
    let (src_types, src_counts) = collect_source_plural_hints(source, strings);
    let mut diags = Vec::new();
    let mut sorted_keys: Vec<&String> = strings.keys().collect();
    sorted_keys.sort();

    let mut out = BTreeMap::new();
    for lang in langs {
        let mut st = Dictionary::new();
        let mut sd = Dictionary::new();
        for key in &sorted_keys {
            let Some(entry) = strings.get(key.as_str()) else {
                continue;
            };
            let locs = entry.get("localizations").and_then(JsonValue::as_object);
            let Some(loc) = locs.and_then(|m| m.get(&lang)) else {
                if is_manual_fallback(source, &lang, entry, locs) {
                    st.insert((*key).clone(), PlistValue::String((*key).clone()));
                }
                continue;
            };
            let key_ctx = CompileKeyCtx {
                source,
                lang: &lang,
                key,
                fallback_fmt: src_types.get(key.as_str()).map(String::as_str),
                src_count: src_counts.get(key.as_str()).map(String::as_str),
            };
            let mut lang_out = LangCompileOut {
                strings: &mut st,
                stringsdict: &mut sd,
                diags: &mut diags,
            };
            compile_present_loc(loc, &key_ctx, &mut lang_out);
        }
        out.insert(lang, (st, sd));
    }
    (out, diags)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn resolve_dry_run_output_path(path: &Path) -> PathBuf {
    if let Some(parent) = path.parent()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return canon_parent.join(name);
    }
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_lexical(&abs)
}

fn write_plist_output(
    path: &Path,
    dict: &Dictionary,
    fmt: SerializationFormat,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed creating {}: {err}", parent.display()))?;
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!("refusing symlink output path {}", path.display()));
    }
    let value = PlistValue::Dictionary(dict.clone());
    let mut bytes = Vec::new();
    match fmt {
        SerializationFormat::Text => {
            value
                .to_writer_xml(&mut bytes)
                .map_err(|err| format!("failed serializing XML plist {}: {err}", path.display()))?;
            bytes.push(b'\n');
        }
        SerializationFormat::Binary => {
            plist::to_writer_binary(&mut bytes, &value).map_err(|err| {
                format!("failed serializing binary plist {}: {err}", path.display())
            })?;
        }
    }
    fs::write(path, &bytes).map_err(|err| format!("failed writing {}: {err}", path.display()))
}

fn run_compile(args: &CompileArgs, stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let (source, strings) = match load_xcstrings_catalog(&args.input) {
        Ok(val) => val,
        Err(msg) => {
            drop(writeln!(stderr, "error: {msg}"));
            return 1;
        }
    };
    let table_stem = args
        .input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Localizable");
    let (tables, diags) = compile_tables(&source, &strings, &args.languages);

    let mut planned: Vec<(PathBuf, Dictionary)> = Vec::new();
    for (lang, (mut st, mut sd)) in tables {
        if args.format == CompileFormat::StringsdictOnly {
            for (k, v) in st {
                sd.insert(k, v);
            }
            st = Dictionary::new();
        }
        let lproj = args.output_directory.join(format!("{lang}.lproj"));
        if !st.is_empty() {
            planned.push((lproj.join(format!("{table_stem}.strings")), st));
        }
        if !sd.is_empty() {
            planned.push((lproj.join(format!("{table_stem}.stringsdict")), sd));
        }
    }

    for diag in &diags {
        drop(writeln!(
            stderr,
            "{}: {}: {}",
            args.input.display(),
            diag.label(),
            diag.message
        ));
    }
    let has_errors = diags.iter().any(|d| d.level == DiagLevel::Error);

    if args.dry_run {
        for (path, _) in &planned {
            let resolved = resolve_dry_run_output_path(path);
            if writeln!(stdout, "{}", resolved.display()).is_err() {
                return 1;
            }
        }
        return u8::from(has_errors);
    }

    for (path, dict) in &planned {
        if let Err(msg) = write_plist_output(path, dict, args.serialization_format) {
            drop(writeln!(stderr, "error: {msg}"));
            return 1;
        }
    }
    u8::from(has_errors)
}

const SWIFT_KEYWORDS: &[&str] = &[
    "associatedtype",
    "borrowing",
    "class",
    "consuming",
    "deinit",
    "enum",
    "extension",
    "fileprivate",
    "func",
    "import",
    "init",
    "inout",
    "internal",
    "let",
    "nonisolated",
    "open",
    "operator",
    "private",
    "precedencegroup",
    "protocol",
    "public",
    "rethrows",
    "static",
    "struct",
    "subscript",
    "typealias",
    "var",
    "break",
    "case",
    "catch",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "fallthrough",
    "for",
    "guard",
    "if",
    "in",
    "repeat",
    "return",
    "throw",
    "switch",
    "where",
    "while",
    "Any",
    "as",
    "await",
    "false",
    "is",
    "nil",
    "self",
    "Self",
    "super",
    "throws",
    "true",
    "try",
];

fn word_runs(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_all_upper(word: &str) -> bool {
    let mut has_cased = false;
    for ch in word.chars() {
        if ch.is_lowercase() {
            return false;
        }
        if ch.is_uppercase() {
            has_cased = true;
        }
    }
    has_cased
}

fn capitalize_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    for ch in first.to_uppercase() {
        out.push(ch);
    }
    for ch in chars {
        for low in ch.to_lowercase() {
            out.push(low);
        }
    }
    out
}

fn camel_case_words(words: &[String]) -> String {
    let mut out = String::new();
    for (idx, raw) in words.iter().enumerate() {
        let word = if is_all_upper(raw) {
            capitalize_word(raw)
        } else {
            raw.clone()
        };
        let mut chars = word.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if idx == 0 {
            for ch in first.to_lowercase() {
                out.push(ch);
            }
        } else {
            for ch in first.to_uppercase() {
                out.push(ch);
            }
        }
        out.push_str(chars.as_str());
    }
    out
}

fn strip_specs_for_identifier(key: &str) -> String {
    let specs = collect_format_specs(key);
    if specs.is_empty() {
        return key.replace(['\'', '\u{2019}'], "");
    }
    let mut replaced = String::with_capacity(key.len());
    let mut cursor = 0usize;
    for spec in specs {
        if let Some(prefix) = key.get(cursor..spec.start) {
            replaced.push_str(prefix);
        }
        replaced.push(' ');
        cursor = spec.end;
    }
    if let Some(tail) = key.get(cursor..) {
        replaced.push_str(tail);
    }
    replaced.replace(['\'', '\u{2019}'], "")
}

fn swift_identifier(key: &str) -> String {
    let stripped = strip_specs_for_identifier(key);
    let words = word_runs(&stripped);
    let name = camel_case_words(&words);
    let non_empty = if name.is_empty() {
        "string".to_owned()
    } else {
        name
    };
    if non_empty.chars().next().is_some_and(char::is_numeric) {
        return format!("_{non_empty}");
    }
    if SWIFT_KEYWORDS.contains(&non_empty.as_str()) {
        return format!("`{non_empty}`");
    }
    non_empty
}

fn swift_param_type(length: Option<&str>, conv: char) -> &'static str {
    match conv {
        'd' | 'D' | 'i' => match length {
            Some("hh") => "Int8",
            Some("h") => "Int16",
            None => "Int32",
            _ => "Int",
        },
        'u' | 'U' | 'x' | 'X' | 'o' | 'O' => match length {
            Some("hh") => "UInt8",
            Some("h") => "UInt16",
            None => "UInt32",
            _ => "UInt",
        },
        'f' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A' => {
            if length.is_none() {
                "Float"
            } else {
                "Double"
            }
        }
        'c' => "CChar",
        'C' => "UInt16",
        's' => "UnsafePointer<CChar>",
        'S' => "UnsafePointer<UInt16>",
        'p' => "UnsafeRawPointer",
        _ => "String",
    }
}

fn split_fmt_spec(fmt: &str) -> (Option<&str>, char) {
    let len = scan_length_modifier(fmt.as_bytes(), 0);
    let offset = len.map_or(0, str::len);
    let conv = fmt
        .as_bytes()
        .get(offset)
        .copied()
        .filter(|b| is_valid_conversion_byte(*b))
        .map_or('d', char::from);
    (len, conv)
}

#[derive(Debug, Clone)]
struct SwiftArg {
    label: Option<String>,
    var: String,
    typ: &'static str,
    specifier: String,
}

fn merge_substitution_args(subs: &Map<String, JsonValue>, args: &mut BTreeMap<usize, SwiftArg>) {
    for (idx, (sub_name, sub_val)) in subs.iter().enumerate() {
        let pos = sub_val
            .get("argNum")
            .and_then(JsonValue::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(idx + 1);
        let words = word_runs(sub_name);
        let camel = camel_case_words(&words);
        let label = (!camel.is_empty()).then_some(camel);
        let var = label.clone().unwrap_or_else(|| format!("arg{pos}"));
        let fmt = sub_val
            .get("formatSpecifier")
            .and_then(JsonValue::as_str)
            .unwrap_or("d");
        let (len, conv) = split_fmt_spec(fmt);
        args.insert(
            pos,
            SwiftArg {
                label,
                var,
                typ: swift_param_type(len, conv),
                specifier: format!("%{fmt}"),
            },
        );
    }
}

fn collect_swift_args(
    key: &str,
    locs: Option<&Map<String, JsonValue>>,
    source: &str,
) -> Vec<SwiftArg> {
    let mut order = vec![source.to_owned()];
    if let Some(map) = locs {
        let mut extras: Vec<String> = map
            .keys()
            .filter(|lang| lang.as_str() != source)
            .cloned()
            .collect();
        extras.sort();
        order.extend(extras);
    }
    let submap = order.iter().find_map(|lang| {
        locs.and_then(|m| m.get(lang))
            .and_then(|v| v.get("substitutions"))
            .and_then(JsonValue::as_object)
    });

    let mut args: BTreeMap<usize, SwiftArg> = BTreeMap::new();
    for (idx, spec) in collect_format_specs(key).into_iter().enumerate() {
        let pos = idx + 1;
        args.insert(
            pos,
            SwiftArg {
                label: None,
                var: format!("arg{pos}"),
                typ: swift_param_type(spec.length, spec.conv),
                specifier: format!("%{}{}", spec.flags_width_prec, spec.full_conv()),
            },
        );
    }
    if let Some(src_val) = locs
        .and_then(|m| m.get(source))
        .and_then(|loc| node_unit_value(loc, false))
    {
        for (idx, spec) in collect_format_specs(&src_val).into_iter().enumerate() {
            let pos = idx + 1;
            args.entry(pos).or_insert_with(|| SwiftArg {
                label: None,
                var: format!("arg{pos}"),
                typ: swift_param_type(spec.length, spec.conv),
                specifier: format!("%{}{}", spec.flags_width_prec, spec.full_conv()),
            });
        }
    }
    if let Some(subs) = submap {
        merge_substitution_args(subs, &mut args);
    }
    args.into_values().collect()
}

fn swift_string_literal(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

fn render_swift_symbol(key: &str, entry: &JsonValue, stem: &str, source: &str) -> String {
    let mut lines = vec!["    /**".to_owned()];
    if let Some(comment) = entry.get("comment").and_then(JsonValue::as_str) {
        for line in comment.split('\n') {
            lines.push(format!("     {line}"));
        }
        lines.push("     ".to_owned());
    }
    lines.push(format!(
        "     Localized string for key \u{201c}{key}\u{201d} in table \u{201c}{stem}.xcstrings\u{201d}."
    ));
    lines.push("     */".to_owned());

    let ident = swift_identifier(key);
    let lit = swift_string_literal(key);
    let locs = entry.get("localizations").and_then(JsonValue::as_object);
    let args = collect_swift_args(key, locs, source);
    if args.is_empty() {
        lines.push(format!(
            "    static var {ident}: LocalizedStringResource {{"
        ));
        lines.push(format!(
            "        LocalizedStringResource(\"{lit}\", table: \"{stem}\", bundle: resourceBundleDescription)"
        ));
        lines.push("    }".to_owned());
        return lines.join("\n");
    }

    let params: Vec<String> = args
        .iter()
        .map(|arg| {
            if arg.label.is_some() {
                format!("{}: {}", arg.var, arg.typ)
            } else {
                format!("_ {}: {}", arg.var, arg.typ)
            }
        })
        .collect();
    let default_val: String = args
        .iter()
        .map(|arg| {
            if arg.typ == "String" {
                format!("\\({})", arg.var)
            } else {
                format!("\\({}, specifier: \"{}\")", arg.var, arg.specifier)
            }
        })
        .collect();
    lines.push(format!(
        "    static func {ident}({}) -> LocalizedStringResource {{",
        params.join(", ")
    ));
    lines.push(format!(
        "        LocalizedStringResource(\"{lit}\", defaultValue: \"{default_val}\", table: \"{stem}\", bundle: resourceBundleDescription)"
    ));
    lines.push("    }".to_owned());
    lines.join("\n")
}

fn collect_unique_manual_entries<'a>(
    strings: &'a Map<String, JsonValue>,
    stem: &str,
    stderr: &mut dyn Write,
) -> Vec<(&'a str, &'a JsonValue)> {
    let mut keys: Vec<&String> = strings.keys().collect();
    keys.sort();
    let manual: Vec<(&str, &JsonValue)> = keys
        .into_iter()
        .filter_map(|key| {
            let entry = strings.get(key.as_str())?;
            (entry.get("extractionState").and_then(JsonValue::as_str) == Some("manual"))
                .then_some((key.as_str(), entry))
        })
        .collect();
    if manual.is_empty() {
        return Vec::new();
    }

    let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (key, _) in &manual {
        groups.entry(swift_identifier(key)).or_default().push(*key);
    }
    let mut clashes = BTreeSet::new();
    for (ident, members) in &groups {
        if members.len() > 1 {
            drop(writeln!(
                stderr,
                "warning: {stem}.xcstrings: no symbol '{ident}' for keys {members:?} (same name)"
            ));
            clashes.insert(ident.as_str());
        }
    }
    manual
        .into_iter()
        .filter(|(key, _)| !clashes.contains(swift_identifier(key).as_str()))
        .collect()
}

fn stem_enum_name(stem: &str) -> String {
    let pascal: String = word_runs(stem)
        .into_iter()
        .map(|w| {
            let mut chars = w.chars();
            let Some(first) = chars.next() else {
                return String::new();
            };
            let mut part = String::new();
            for ch in first.to_uppercase() {
                part.push(ch);
            }
            part.push_str(chars.as_str());
            part
        })
        .collect();
    if pascal.is_empty() {
        "Strings".to_owned()
    } else {
        pascal
    }
}

fn render_swift_symbols(
    source: &str,
    strings: &Map<String, JsonValue>,
    file_name: &str,
    stem: &str,
    stderr: &mut dyn Write,
) -> String {
    let filtered = collect_unique_manual_entries(strings, stem, stderr);
    if filtered.is_empty() {
        return String::new();
    }
    let members: Vec<String> = filtered
        .into_iter()
        .map(|(k, e)| render_swift_symbol(k, e, stem, source))
        .collect();
    let body = members.join("\n\n");
    let header = format!(
        "//\n// GeneratedStringSymbols_{stem}.swift\n// Auto-Generated symbols for localized strings defined in \u{201c}{file_name}\u{201d}.\n//\n\nimport Foundation\n\n#if SWIFT_PACKAGE\nprivate nonisolated let resourceBundle = Foundation.Bundle.module\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nprivate nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.atURL(resourceBundle.bundleURL)\n#else\nprivate class ResourceBundleClass {{}}\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nprivate nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.forClass(ResourceBundleClass.self)\n#endif\n"
    );

    if stem == "Localizable" {
        return format!(
            "{header}\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nnonisolated extension LocalizedStringResource {{\n{body}\n}}\n"
        );
    }
    let enum_name = stem_enum_name(stem);
    let indented = body
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{header}\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nnonisolated extension LocalizedStringResource {{\n    /// Namespace for strings in file \u{201c}{file_name}\u{201d}.\n    enum {enum_name} {{\n{indented}\n    }}\n}}\n"
    )
}

fn run_generate_symbols(args: &GenerateSymbolsArgs, stderr: &mut dyn Write) -> u8 {
    if args.languages.as_slice() != ["swift"] {
        drop(writeln!(
            stderr,
            "error: only --language swift is supported"
        ));
        return 1;
    }
    let (source, strings) = match load_xcstrings_catalog(&args.input) {
        Ok(val) => val,
        Err(msg) => {
            drop(writeln!(stderr, "error: {msg}"));
            return 1;
        }
    };
    let file_name = args
        .input
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Localizable.xcstrings");
    let stem = args
        .input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Localizable");
    if let Err(err) = fs::create_dir_all(&args.output_directory) {
        drop(writeln!(
            stderr,
            "error: failed creating {}: {err}",
            args.output_directory.display()
        ));
        return 1;
    }
    let out_path = args
        .output_directory
        .join(format!("GeneratedStringSymbols_{stem}.swift"));
    if fs::symlink_metadata(&out_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        drop(writeln!(
            stderr,
            "error: refusing symlink output path {}",
            out_path.display()
        ));
        return 1;
    }
    let rendered = render_swift_symbols(&source, &strings, file_name, stem, stderr);
    if let Err(err) = fs::write(&out_path, rendered.as_bytes()) {
        drop(writeln!(
            stderr,
            "error: failed writing {}: {err}",
            out_path.display()
        ));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    const SAMPLE_CATALOG: &str = r#"{
  "sourceLanguage" : "en",
  "strings" : {
    "Hello" : {
      "localizations" : {
        "es" : {
          "stringUnit" : { "state" : "translated", "value" : "Hola" }
        }
      }
    },
    "FreshKey" : {
      "localizations" : {
        "en" : {
          "stringUnit" : { "state" : "new", "value" : "FreshKey" }
        }
      }
    },
    "ManualOnly" : {
      "extractionState" : "manual"
    },
    "UsedLimit %(used)lld of %1$(limit)lld" : {
      "localizations" : {
        "en" : {
          "stringUnit" : { "state" : "translated", "value" : "Used %(used)lld of %2$(limit)lld" }
        }
      }
    },
    "Items %lld" : {
      "localizations" : {
        "en" : {
          "variations" : {
            "plural" : {
              "one" : { "stringUnit" : { "state" : "translated", "value" : "%(count)lld item" } },
              "other" : { "stringUnit" : { "state" : "translated", "value" : "%(count)lld items" } }
            }
          }
        }
      }
    },
    "DeviceMsg" : {
      "localizations" : {
        "en" : {
          "variations" : {
            "device" : {
              "iphone" : { "stringUnit" : { "state" : "translated", "value" : "Tap phone" } },
              "other" : { "stringUnit" : { "state" : "translated", "value" : "Click screen" } }
            }
          }
        }
      }
    }
  }
}"#;

    #[test]
    fn compiles_dry_run_paths() {
        let dir = TempDir::new().unwrap();
        let input = dir.path().join("Localizable.xcstrings");
        let out_dir = dir.path().join("compiled");
        fs::write(&input, SAMPLE_CATALOG).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let dry_code = run_xcstringstool(
            &[
                "compile".to_owned(),
                "--dry-run".to_owned(),
                "--output-directory".to_owned(),
                out_dir.to_string_lossy().into_owned(),
                input.to_string_lossy().into_owned(),
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(dry_code, 0);
        assert_eq!(stderr, Vec::<u8>::new());
        let dry_txt = String::from_utf8(stdout).unwrap();
        assert!(dry_txt.contains("en.lproj/Localizable.strings"));
        assert!(dry_txt.contains("en.lproj/Localizable.stringsdict"));
        assert!(dry_txt.contains("es.lproj/Localizable.strings"));
        assert!(!out_dir.exists());
    }

    #[test]
    fn compiles_xml_tables() {
        let dir = TempDir::new().unwrap();
        let input = dir.path().join("Localizable.xcstrings");
        let out_dir = dir.path().join("compiled");
        fs::write(&input, SAMPLE_CATALOG).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let xml_code = run_xcstringstool(
            &[
                "compile".to_owned(),
                "--serialization-format".to_owned(),
                "text".to_owned(),
                "-o".to_owned(),
                out_dir.to_string_lossy().into_owned(),
                input.to_string_lossy().into_owned(),
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(xml_code, 0);

        let en_strings =
            PlistValue::from_file(out_dir.join("en.lproj/Localizable.strings")).unwrap();
        let en_st = en_strings.as_dictionary().unwrap();
        assert_eq!(
            en_st.get("ManualOnly").and_then(PlistValue::as_string),
            Some("ManualOnly")
        );
        assert!(en_st.get("FreshKey").is_none());
        assert_eq!(
            en_st
                .get("UsedLimit %(used)lld of %1$(limit)lld")
                .and_then(PlistValue::as_string),
            Some("Used %lld of %2$lld")
        );
        assert_eq!(
            en_st.get("DeviceMsg").and_then(PlistValue::as_string),
            Some("Click screen")
        );

        let en_stringsdict =
            PlistValue::from_file(out_dir.join("en.lproj/Localizable.stringsdict")).unwrap();
        let items_dict = en_stringsdict.as_dictionary().unwrap()["Items %lld"]
            .as_dictionary()
            .unwrap();
        assert_eq!(
            items_dict["NSStringLocalizedFormatKey"].as_string(),
            Some("%#@value@")
        );
        assert_eq!(
            items_dict["value"].as_dictionary().unwrap()["one"].as_string(),
            Some("%lld item")
        );
        let dev_dict = en_stringsdict.as_dictionary().unwrap()["DeviceMsg"]
            .as_dictionary()
            .unwrap()["NSStringDeviceSpecificRuleType"]
            .as_dictionary()
            .unwrap();
        assert_eq!(dev_dict["iphone"].as_string(), Some("Tap phone"));
        assert!(dev_dict.get("other").is_none());
    }

    #[test]
    fn compiles_filtered_binary_table() {
        let dir = TempDir::new().unwrap();
        let input = dir.path().join("Localizable.xcstrings");
        let bin_dir = dir.path().join("bin-out");
        fs::write(&input, SAMPLE_CATALOG).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let bin_code = run_xcstringstool(
            &[
                "compile".to_owned(),
                "--serialization-format".to_owned(),
                "binary".to_owned(),
                "-l".to_owned(),
                "es".to_owned(),
                "-o".to_owned(),
                bin_dir.to_string_lossy().into_owned(),
                input.to_string_lossy().into_owned(),
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(bin_code, 0);
        assert!(!bin_dir.join("en.lproj").exists());
        let bin_bytes = fs::read(bin_dir.join("es.lproj/Localizable.strings")).unwrap();
        assert!(bin_bytes.starts_with(b"bplist00"));
        let parsed_bin = PlistValue::from_reader(Cursor::new(&bin_bytes)).unwrap();
        assert_eq!(
            parsed_bin
                .as_dictionary()
                .unwrap()
                .get("Hello")
                .and_then(PlistValue::as_string),
            Some("Hola")
        );
    }

    #[test]
    fn generates_swift_symbols_for_manual_keys_with_clash_and_namespace() {
        let dir = TempDir::new().unwrap();
        let input = dir.path().join("CustomStrings.xcstrings");
        let out_dir = dir.path().join("symbols");
        fs::write(
            &input,
            r#"{
  "sourceLanguage": "en",
  "strings": {
    "continue": { "extractionState": "manual" },
    "3 items": { "extractionState": "manual" },
    "Hello %@ %lld": { "extractionState": "manual" },
    "Cancel": { "extractionState": "manual" },
    "CANCEL": { "extractionState": "manual" },
    "AutoExtracted": {}
  }
}"#,
        )
        .unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_xcstringstool(
            &[
                "generate-symbols".to_owned(),
                "--language".to_owned(),
                "swift".to_owned(),
                "--output-directory".to_owned(),
                out_dir.to_string_lossy().into_owned(),
                input.to_string_lossy().into_owned(),
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0);
        let warn = String::from_utf8(stderr).unwrap();
        assert!(warn.contains("no symbol 'cancel'"));
        let generated =
            fs::read_to_string(out_dir.join("GeneratedStringSymbols_CustomStrings.swift")).unwrap();
        assert!(generated.contains("enum CustomStrings {"));
        assert!(generated.contains("static var `continue`: LocalizedStringResource"));
        assert!(generated.contains("static var _3Items: LocalizedStringResource"));
        assert!(generated.contains("static func hello(_ arg1: String, _ arg2: Int)"));
        assert!(!generated.contains("cancel"));
        assert!(!generated.contains("AutoExtracted"));
    }

    #[test]
    fn handles_substitutions_and_stringsdict_only() {
        let dir = TempDir::new().unwrap();
        let input = dir.path().join("Localizable.xcstrings");
        let out_dir = dir.path().join("out");
        fs::write(
            &input,
            r#"{
  "sourceLanguage": "en",
  "strings": {
    "Plain": {
      "localizations": { "en": { "stringUnit": { "state": "translated", "value": "Plain text" } } }
    },
    "Files %lld in %@": {
      "localizations": {
        "en": {
          "stringUnit": { "state": "translated", "value": "%#@files@ in %2$@" },
          "substitutions": {
            "files": {
              "argNum": 1,
              "formatSpecifier": "lld",
              "variations": {
                "plural": {
                  "one": { "stringUnit": { "state": "translated", "value": "%arg file" } },
                  "other": { "stringUnit": { "state": "translated", "value": "%arg files" } }
                }
              }
            }
          }
        }
      }
    }
  }
}"#,
        )
        .unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_xcstringstool(
            &[
                "compile".to_owned(),
                "-f".to_owned(),
                "stringsdictOnly".to_owned(),
                "-o".to_owned(),
                out_dir.to_string_lossy().into_owned(),
                input.to_string_lossy().into_owned(),
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(code, 0);
        assert!(!out_dir.join("en.lproj/Localizable.strings").exists());
        let sd = PlistValue::from_file(out_dir.join("en.lproj/Localizable.stringsdict")).unwrap();
        let dict = sd.as_dictionary().unwrap();
        assert_eq!(dict["Plain"].as_string(), Some("Plain text"));
        let files_entry = dict["Files %lld in %@"].as_dictionary().unwrap();
        assert_eq!(
            files_entry["NSStringLocalizedFormatKey"].as_string(),
            Some("%1$#@files@ in %2$@")
        );
        let rule = files_entry["files"].as_dictionary().unwrap();
        assert_eq!(rule["other"].as_string(), Some("%1$lld files"));
    }
}
