//! Pure-Rust proxy for Darwin Swift compiler plugin servers (`swift-plugin-server`).
//!
//! Forwards all length-prefixed JSON RPC frames verbatim to the configured host server and, only
//! when `SwiftUIMacros` (`EntryMacro`, `peer` role) rejects an optional `@Entry` property with
//! `"Property missing a default value"`, retries that single expansion with ` = nil` appended so
//! Linux `OpenAppleMacrosServer` matches Apple's implicit optional `@Entry` default behavior.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::Value;
use xdev_core::overlay::retry_interrupted;

/// Maximum accepted Swift plugin RPC frame payload size (64 MiB).
pub const MAX_PLUGIN_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

const MISSING_DEFAULT_VALUE_MSG: &str = "Property missing a default value";

fn read_exact_or_eof(reader: &mut dyn Read, buf: &mut [u8]) -> Result<bool, String> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let Some(tail) = buf.get_mut(offset..) else {
            break;
        };
        let n = retry_interrupted(|| reader.read(tail))
            .map_err(|err| format!("plugin frame read error: {err}"))?;
        if n == 0 {
            if offset == 0 {
                return Ok(false);
            }
            return Err("truncated plugin frame".to_owned());
        }
        offset += n;
    }
    Ok(true)
}

/// Reads one 8-byte little-endian length-prefixed plugin frame, returning `Ok(None)` at clean EOF.
///
/// # Errors
///
/// Returns an error string on truncated frames, payloads exceeding [`MAX_PLUGIN_MESSAGE_BYTES`],
/// or underlying I/O failures.
pub fn read_plugin_frame(reader: &mut dyn Read) -> Result<Option<Vec<u8>>, String> {
    let mut hdr = [0u8; 8];
    if !read_exact_or_eof(reader, &mut hdr)? {
        return Ok(None);
    }
    let raw_len = u64::from_le_bytes(hdr);
    let len = usize::try_from(raw_len)
        .map_err(|_| format!("plugin frame length overflows usize: {raw_len}"))?;
    if len > MAX_PLUGIN_MESSAGE_BYTES {
        return Err(format!(
            "plugin frame length {len} exceeds {MAX_PLUGIN_MESSAGE_BYTES} byte limit"
        ));
    }
    if len == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut payload = vec![0u8; len];
    if !read_exact_or_eof(reader, &mut payload)? {
        return Err("truncated plugin frame payload".to_owned());
    }
    Ok(Some(payload))
}

/// Writes one 8-byte little-endian length-prefixed plugin frame and flushes `writer`.
///
/// # Errors
///
/// Returns an error string if the payload length overflows `u64` or writing/flushing fails.
pub fn write_plugin_frame(writer: &mut dyn Write, payload: &[u8]) -> Result<(), String> {
    let len = u64::try_from(payload.len())
        .map_err(|_| "plugin frame length exceeds u64 range".to_owned())?;
    retry_interrupted(|| writer.write_all(&len.to_le_bytes()))
        .and_then(|()| retry_interrupted(|| writer.write_all(payload)))
        .and_then(|()| retry_interrupted(|| writer.flush()))
        .map_err(|err| format!("plugin frame write error: {err}"))
}

#[derive(Debug, Default, Clone, Copy)]
struct BracketDepth {
    paren: usize,
    bracket: usize,
    brace: usize,
    angle: usize,
}

impl BracketDepth {
    const fn is_top_level(self) -> bool {
        self.paren == 0 && self.bracket == 0 && self.brace == 0 && self.angle == 0
    }

    const fn step_non_angle(&mut self, byte: u8) {
        match byte {
            b'(' => self.paren += 1,
            b')' => self.paren = self.paren.saturating_sub(1),
            b'[' => self.bracket += 1,
            b']' => self.bracket = self.bracket.saturating_sub(1),
            b'{' => self.brace += 1,
            b'}' => self.brace = self.brace.saturating_sub(1),
            _ => {}
        }
    }
}

fn is_swift_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn skip_string_literal(bytes: &[u8], mut idx: usize) -> usize {
    while let Some(b) = bytes.get(idx).copied() {
        idx += 1;
        if b == b'\\' {
            if bytes.get(idx).is_some() {
                idx += 1;
            }
            continue;
        }
        if b == b'"' {
            break;
        }
    }
    idx
}

fn skip_line_comment(bytes: &[u8], mut idx: usize) -> usize {
    while let Some(b) = bytes.get(idx).copied() {
        idx += 1;
        if b == b'\n' {
            break;
        }
    }
    idx
}

fn skip_block_comment(bytes: &[u8], mut idx: usize) -> usize {
    let mut depth = 1usize;
    while depth > 0 {
        if bytes.get(idx..idx + 2) == Some(b"/*") {
            depth += 1;
            idx += 2;
        } else if bytes.get(idx..idx + 2) == Some(b"*/") {
            depth -= 1;
            idx += 2;
        } else if bytes.get(idx).is_some() {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}

fn matches_var_keyword_at(bytes: &[u8], idx: usize) -> bool {
    if bytes.get(idx..idx + 3) != Some(b"var") {
        return false;
    }
    let prev_ok = idx
        .checked_sub(1)
        .and_then(|prev| bytes.get(prev).copied())
        .is_none_or(|b| !is_swift_ident_char(b) && b != b'`');
    let next_ok = bytes
        .get(idx + 3)
        .copied()
        .is_none_or(|b| !is_swift_ident_char(b) && b != b'`');
    prev_ok && next_ok
}

fn has_top_level_arrow(type_str: &str) -> bool {
    let bytes = type_str.as_bytes();
    let mut depth = BracketDepth::default();
    let mut idx = 0usize;
    while let Some(b) = bytes.get(idx).copied() {
        if let Some(next) = skip_non_code_token(bytes, idx) {
            idx = next;
            continue;
        }
        if bytes.get(idx..idx + 2) == Some(b"->") {
            if depth.is_top_level() {
                return true;
            }
            idx += 2;
            continue;
        }
        match b {
            b'<' => depth.angle += 1,
            b'>' => depth.angle = depth.angle.saturating_sub(1),
            _ => depth.step_non_angle(b),
        }
        idx += 1;
    }
    false
}

fn is_balanced_optional_generic(after_kw: &str) -> bool {
    if !after_kw.starts_with('<') || !after_kw.ends_with('>') {
        return false;
    }
    let bytes = after_kw.as_bytes();
    let mut depth = BracketDepth::default();
    let mut idx = 0usize;
    while let Some(b) = bytes.get(idx).copied() {
        if bytes.get(idx..idx + 2) == Some(b"->") {
            idx += 2;
            continue;
        }
        match b {
            b'<' => depth.angle += 1,
            b'>' => depth.angle = depth.angle.saturating_sub(1),
            _ => depth.step_non_angle(b),
        }
        idx += 1;
        if idx < bytes.len() && depth.angle == 0 {
            return false;
        }
    }
    depth.is_top_level()
}

fn is_swift_optional_type(type_str: &str) -> bool {
    if type_str.is_empty() || has_top_level_arrow(type_str) {
        return false;
    }
    if type_str.ends_with('?') || type_str.ends_with('!') {
        return true;
    }
    let unprefixed = type_str.strip_prefix("Swift.").unwrap_or(type_str).trim();
    let Some(after_kw) = unprefixed.strip_prefix("Optional") else {
        return false;
    };
    is_balanced_optional_generic(after_kw.trim_start())
}

fn skip_non_code_token(bytes: &[u8], idx: usize) -> Option<usize> {
    if bytes.get(idx..idx + 2) == Some(b"//") {
        return Some(skip_line_comment(bytes, idx + 2));
    }
    if bytes.get(idx..idx + 2) == Some(b"/*") {
        return Some(skip_block_comment(bytes, idx + 2));
    }
    if bytes.get(idx) == Some(&b'"') {
        return Some(skip_string_literal(bytes, idx + 1));
    }
    None
}

struct DeclBoundary {
    colon_idx: usize,
    last_code_end: usize,
}

fn scan_optional_var_decl(bytes: &[u8]) -> Option<DeclBoundary> {
    let mut depth = BracketDepth::default();
    let mut seen_var = false;
    let mut colon_idx: Option<usize> = None;
    let mut last_code_end = 0usize;
    let mut idx = 0usize;

    while let Some(b) = bytes.get(idx).copied() {
        if b.is_ascii_whitespace() {
            idx += 1;
            continue;
        }
        if bytes.get(idx..idx + 2) == Some(b"//") {
            idx = skip_line_comment(bytes, idx + 2);
            continue;
        }
        if bytes.get(idx..idx + 2) == Some(b"/*") {
            idx = skip_block_comment(bytes, idx + 2);
            continue;
        }
        if b == b'"' {
            idx = skip_string_literal(bytes, idx + 1);
            last_code_end = idx;
            continue;
        }
        if bytes.get(idx..idx + 2) == Some(b"->") {
            idx += 2;
            last_code_end = idx;
            continue;
        }
        if depth.is_top_level() {
            if !seen_var && matches_var_keyword_at(bytes, idx) {
                seen_var = true;
            } else if seen_var {
                if matches!(b, b'=' | b'{') || (colon_idx.is_some() && b == b',') {
                    return None;
                }
                if colon_idx.is_none() && b == b':' {
                    colon_idx = Some(idx);
                }
            }
        }
        match b {
            b'<' if colon_idx.is_some() => depth.angle += 1,
            b'>' if colon_idx.is_some() => depth.angle = depth.angle.saturating_sub(1),
            _ => depth.step_non_angle(b),
        }
        idx += 1;
        last_code_end = idx;
    }

    colon_idx.map(|colon| DeclBoundary {
        colon_idx: colon,
        last_code_end,
    })
}

/// Appends ` = nil` to a `SwiftUI` `@Entry` declaration source snippet when it declares an
/// optional `var` type without an explicit initializer or accessor block.
#[must_use]
pub fn rewrite_optional_entry_decl_source(source: &str) -> Option<String> {
    let boundary = scan_optional_var_decl(source.as_bytes())?;
    let type_slice = source
        .get(boundary.colon_idx + 1..boundary.last_code_end)?
        .trim();
    if !is_swift_optional_type(type_slice) {
        return None;
    }
    let head = source.get(..boundary.last_code_end)?;
    let tail = source.get(boundary.last_code_end..)?;
    Some(format!("{head} = nil{tail}"))
}

/// Returns `true` when `resp_bytes` encodes an `expandMacroResult` diagnostic complaining that an
/// `@Entry` property lacks a default value.
#[must_use]
pub fn response_has_missing_default_diagnostic(resp_bytes: &[u8]) -> bool {
    let needle = MISSING_DEFAULT_VALUE_MSG.as_bytes();
    if !resp_bytes.windows(needle.len()).any(|win| win == needle) {
        return false;
    }
    let Ok(val) = serde_json::from_slice::<Value>(resp_bytes) else {
        return false;
    };
    let Some(diags) = val
        .pointer("/expandMacroResult/diagnostics")
        .and_then(Value::as_array)
    else {
        return false;
    };
    diags
        .iter()
        .any(|diag| diag.get("message").and_then(Value::as_str) == Some(MISSING_DEFAULT_VALUE_MSG))
}

/// Rewrites an `expandAttachedMacro` JSON request targeting `SwiftUIMacros.EntryMacro` (`peer`
/// role) to include ` = nil` when `declSyntax.source` declares an uninitialized optional `var`.
#[must_use]
pub fn try_rewrite_optional_entry_request(req_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut val = serde_json::from_slice::<Value>(req_bytes).ok()?;
    let ea = val.get_mut("expandAttachedMacro")?.as_object_mut()?;
    if ea.get("macroRole").and_then(Value::as_str) != Some("peer") {
        return None;
    }
    let macro_obj = ea.get("macro")?.as_object()?;
    if macro_obj.get("moduleName").and_then(Value::as_str) != Some("SwiftUIMacros")
        || macro_obj.get("typeName").and_then(Value::as_str) != Some("EntryMacro")
    {
        return None;
    }
    let source = ea
        .get("declSyntax")
        .and_then(|ds| ds.get("source"))
        .and_then(Value::as_str)?;
    let rewritten = rewrite_optional_entry_decl_source(source)?;
    let decl_obj = ea.get_mut("declSyntax")?.as_object_mut()?;
    decl_obj.insert("source".to_owned(), Value::String(rewritten));
    serde_json::to_vec(&val).ok()
}

/// Proxies length-prefixed JSON RPC frames between Swift compiler client streams and plugin server
/// streams, falling back with an explicit `= nil` retry only when `EntryMacro` rejects an optional.
///
/// # Errors
///
/// Returns an error string on framing errors, size limit violations, unexpected server EOF, or I/O
/// failures.
pub fn proxy_plugin_stream(
    client_in: &mut dyn Read,
    client_out: &mut dyn Write,
    server_in: &mut dyn Write,
    server_out: &mut dyn Read,
) -> Result<(), String> {
    while let Some(req) = read_plugin_frame(client_in)? {
        write_plugin_frame(server_in, &req)?;
        let Some(mut resp) = read_plugin_frame(server_out)? else {
            return Err("plugin server closed stdout before replying".to_owned());
        };
        if response_has_missing_default_diagnostic(&resp)
            && let Some(retry_req) = try_rewrite_optional_entry_request(&req)
        {
            write_plugin_frame(server_in, &retry_req)?;
            if let Some(retry_resp) = read_plugin_frame(server_out)? {
                resp = retry_resp;
            }
        }
        write_plugin_frame(client_out, &resp)?;
    }
    Ok(())
}

fn finish_child_process(mut child: Child) -> Result<u8, String> {
    let status = child
        .wait()
        .map_err(|err| format!("failed waiting for plugin server: {err}"))?;
    Ok(status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1))
}

/// Spawns `args[0]` (`OpenAppleMacrosServer`) with trailing args forwarded and proxies RPC
/// frames between `stdin`/`stdout` and the child process.
pub fn run_swift_plugin_server_proxy(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(real_server) = args.first() else {
        drop(writeln!(
            stderr,
            "xdev __darwin-tool swift-plugin-server: missing target server path"
        ));
        return 1;
    };
    let rest = args.get(1..).unwrap_or_default();
    let mut child = match Command::new(Path::new(real_server))
        .args(rest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            drop(writeln!(
                stderr,
                "failed to launch plugin server {real_server}: {err}"
            ));
            return 1;
        }
    };
    let Some(mut server_in) = child.stdin.take() else {
        drop(writeln!(stderr, "plugin server child missing stdin pipe"));
        drop(child.kill());
        return 1;
    };
    let Some(mut server_out) = child.stdout.take() else {
        drop(writeln!(stderr, "plugin server child missing stdout pipe"));
        drop(child.kill());
        return 1;
    };

    let proxy_res = proxy_plugin_stream(stdin, stdout, &mut server_in, &mut server_out);
    drop(server_in);
    let child_code = finish_child_process(child);
    if let Err(msg) = proxy_res {
        drop(writeln!(stderr, "swift-plugin-server proxy error: {msg}"));
        if let Err(wait_err) = child_code {
            drop(writeln!(stderr, "{wait_err}"));
        }
        return 1;
    }
    match child_code {
        Ok(code) => code,
        Err(msg) => {
            drop(writeln!(stderr, "{msg}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::*;

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_plugin_frame(&mut out, payload).unwrap();
        out
    }

    #[test]
    fn rewrites_optional_swiftui_entry_decls_and_ignores_non_optionals() {
        for (src, expected) in [
            (
                "\n  @Entry var clerkFooterHostBottomInset: CGFloat?",
                Some("\n  @Entry var clerkFooterHostBottomInset: CGFloat? = nil"),
            ),
            (
                "\n  @Entry public var clerkHostBackAction: ClerkHostBackAction?",
                Some("\n  @Entry public var clerkHostBackAction: ClerkHostBackAction? = nil"),
            ),
            (
                "\n  @Entry public var optGeneric: Optional<String>",
                Some("\n  @Entry public var optGeneric: Optional<String> = nil"),
            ),
            (
                "\n  @Entry var fqOpt: Swift.Optional<Foo.Bar>",
                Some("\n  @Entry var fqOpt: Swift.Optional<Foo.Bar> = nil"),
            ),
            (
                "\n  @Entry var optClosure: (() -> Void)?",
                Some("\n  @Entry var optClosure: (() -> Void)? = nil"),
            ),
            (
                "\n  @Entry var sendableClosure: (@Sendable () -> Void)?",
                Some("\n  @Entry var sendableClosure: (@Sendable () -> Void)? = nil"),
            ),
            (
                "\n  @Entry var iuoString: String!",
                Some("\n  @Entry var iuoString: String! = nil"),
            ),
            (
                "\n  @Entry var trailingLineComment: Int? // note with = and {",
                Some("\n  @Entry var trailingLineComment: Int? = nil // note with = and {"),
            ),
            (
                "\n  @Entry var trailingBlock: Int? /* comment = nil */",
                Some("\n  @Entry var trailingBlock: Int? = nil /* comment = nil */"),
            ),
        ] {
            assert_eq!(
                rewrite_optional_entry_decl_source(src).as_deref(),
                expected,
                "case: {src}"
            );
        }

        for negative in [
            "\n  @Entry var count: Int",
            "\n  @Entry var callback: () -> Int?",
            "\n  @Entry var wrapped: Result<Int?, Error>",
            "\n  @Entry public var withDefault: Int? = nil",
            "\n  @Entry var computed: Int? { get { nil } }",
            "\n  @Entry var inferred = Optional(1)",
            "\n  @Entry var multiA: Int?, multiB: Int?",
        ] {
            assert_eq!(
                rewrite_optional_entry_decl_source(negative),
                None,
                "unexpected rewrite for: {negative}"
            );
        }
    }

    fn entry_macro_req(source: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "expandAttachedMacro": {
                "macro": {"moduleName": "SwiftUIMacros", "name": "Entry ", "typeName": "EntryMacro"},
                "macroRole": "peer",
                "declSyntax": {"kind": "declaration", "source": source}
            }
        }))
        .unwrap()
    }

    fn read_all_frames(bytes: Vec<u8>) -> Vec<Vec<u8>> {
        let mut reader = Cursor::new(bytes);
        let mut out = Vec::new();
        while let Some(frame_bytes) = read_plugin_frame(&mut reader).unwrap() {
            out.push(frame_bytes);
        }
        out
    }

    #[test]
    fn proxy_stream_retries_optional_entry_and_passes_other_messages_verbatim() {
        let cap_req = serde_json::to_vec(&json!({
            "getCapability": {"capability": {"protocolVersion": 8}}
        }))
        .unwrap();
        let entry_opt_req = entry_macro_req("\n  @Entry public var item: Foo?");
        let entry_non_opt_req = entry_macro_req("\n  @Entry var count: Int");

        let cap_resp = serde_json::to_vec(
            &json!({"getCapabilityResult": {"capability": {"protocolVersion": 8}}}),
        )
        .unwrap();
        let missing_diag_resp = serde_json::to_vec(&json!({
            "expandMacroResult": {
                "diagnostics": [{"message": "Property missing a default value", "severity": "error"}],
                "expandedSource": ""
            }
        }))
        .unwrap();
        let retry_ok_resp = serde_json::to_vec(&json!({
            "expandMacroResult": {
                "diagnostics": [],
                "expandedSource": "private struct __Key_item { static var defaultValue: Foo? = nil }"
            }
        }))
        .unwrap();

        let client_stream = [
            frame(&cap_req),
            frame(&entry_opt_req),
            frame(&entry_non_opt_req),
        ]
        .concat();
        let server_resp_stream = [
            frame(&cap_resp),
            frame(&missing_diag_resp),
            frame(&retry_ok_resp),
            frame(&missing_diag_resp),
        ]
        .concat();

        let mut client_out = Vec::new();
        let mut server_in = Vec::new();
        proxy_plugin_stream(
            &mut Cursor::new(client_stream),
            &mut client_out,
            &mut server_in,
            &mut Cursor::new(server_resp_stream),
        )
        .unwrap();

        assert_eq!(
            read_all_frames(client_out),
            vec![cap_resp, retry_ok_resp, missing_diag_resp]
        );
        let sent = read_all_frames(server_in);
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[0], cap_req);
        assert_eq!(sent[1], entry_opt_req);
        let sent3_json: Value = serde_json::from_slice(&sent[2]).unwrap();
        assert_eq!(
            sent3_json["expandAttachedMacro"]["declSyntax"]["source"].as_str(),
            Some("\n  @Entry public var item: Foo? = nil")
        );
        assert_eq!(sent[3], entry_non_opt_req);
    }
}
