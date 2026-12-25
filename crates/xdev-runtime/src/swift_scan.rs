//! Finds imports and the `@main` entry point in Swift and Objective-C sources without a compiler.

use std::collections::BTreeSet;

const ACCESS_MODIFIERS: [&str; 6] = [
    "public",
    "package",
    "internal",
    "fileprivate",
    "private",
    "open",
];
const IMPORT_KINDS: [&str; 8] = [
    "typealias",
    "struct",
    "class",
    "enum",
    "protocol",
    "let",
    "var",
    "func",
];

/// What a target's manifest entry depends on in its sources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SourceFacts {
    /// Top-level names of all imported modules.
    pub imports: BTreeSet<String>,
    /// Safe `(module, subpath)` pairs from `#import <Module/Subpath>` or `#include <Module/Subpath>`.
    pub header_includes: BTreeSet<(String, String)>,
    /// Whether a type is annotated `@main`.
    pub has_main: bool,
}

impl SourceFacts {
    /// Adds the imports and entry point of one Swift file.
    pub(crate) fn scan_swift(&mut self, source: &str) {
        let code = blank_comments_and_strings(source);
        self.has_main |= has_main_attribute(&code);
        let statements = code.split(['\n', '\r', ';']);
        self.imports.extend(statements.filter_map(swift_import));
    }

    /// Adds the modules one C-family file includes with `@import X` or `#import <X/...>`.
    pub(crate) fn scan_objc(&mut self, source: &str) {
        for line in source.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("@import ") {
                if let Some(module) = rest
                    .split(['.', ';'])
                    .next()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    self.imports.insert(module.to_owned());
                }
                continue;
            }
            let Some(angle) = line.strip_prefix('#').and_then(|rest| {
                let rest = rest.trim_start();
                rest.strip_prefix("import")
                    .or_else(|| rest.strip_prefix("include"))
                    .and_then(|path| path.trim_start().strip_prefix('<'))
            }) else {
                continue;
            };
            let Some(inside) = angle.split_once('>').map(|(inside, _)| inside) else {
                continue;
            };
            let Some((module, subpath)) = inside.split_once('/') else {
                continue;
            };
            let module = module.trim();
            if module.is_empty() {
                continue;
            }
            self.imports.insert(module.to_owned());
            let subpath = subpath.trim();
            if is_safe_header_subpath(subpath) {
                self.header_includes
                    .insert((module.to_owned(), subpath.to_owned()));
            }
        }
    }
}

fn is_safe_header_subpath(subpath: &str) -> bool {
    !subpath.is_empty()
        && subpath.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
                })
        })
}

const fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

fn has_main_attribute(code: &str) -> bool {
    code.match_indices("@main").any(|(start, attribute)| {
        let after = code.as_bytes().get(start + attribute.len());
        after.is_none_or(|byte| !is_identifier_byte(*byte))
    })
}

/// Returns the module of an import statement such as `@testable internal import struct Kit.Part`.
fn swift_import(statement: &str) -> Option<String> {
    let mut words = statement.split_whitespace().peekable();
    while words
        .next_if(|word| word.starts_with('@') || ACCESS_MODIFIERS.contains(word))
        .is_some()
    {}
    if words.next()? != "import" {
        return None;
    }
    let first = words.next()?;
    let path = if IMPORT_KINDS.contains(&first) {
        words.next().unwrap_or(first)
    } else {
        first
    };
    let module = path.split('.').next()?.trim_matches('`');
    (!module.is_empty() && module.bytes().all(is_identifier_byte)).then(|| module.to_owned())
}

/// Replaces comments and string literals by spaces, keeping line breaks.
fn blank_comments_and_strings(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(first) = rest.chars().next() {
        let skipped = literal_or_comment_len(rest);
        if skipped == 0 {
            out.push(first);
            rest = rest.get(first.len_utf8()..).unwrap_or_default();
            continue;
        }
        let (blanked, tail) = rest.split_at_checked(skipped).unwrap_or((rest, ""));
        out.push(' ');
        out.extend(blanked.chars().filter(|ch| *ch == '\n'));
        rest = tail;
    }
    out
}

/// Returns the byte length of the comment or string literal that `text` starts with, or zero.
fn literal_or_comment_len(text: &str) -> usize {
    if text.starts_with("//") {
        return text.find('\n').unwrap_or(text.len());
    }
    if text.starts_with("/*") {
        return block_comment_len(text);
    }
    let hashes = text.bytes().take_while(|byte| *byte == b'#').count();
    let body = text.get(hashes..).unwrap_or_default();
    let quotes = if body.starts_with("\"\"\"") {
        3
    } else if body.starts_with('"') {
        1
    } else {
        return 0;
    };
    let open = hashes + quotes;
    let close = format!("{}{}", "\"".repeat(quotes), "#".repeat(hashes));
    open + string_body_len(text.get(open..).unwrap_or_default(), &close, quotes == 1)
}

fn block_comment_len(text: &str) -> usize {
    let mut depth = 0usize;
    let mut position = 0usize;
    while let Some(rest) = text.get(position..).filter(|rest| !rest.is_empty()) {
        if rest.starts_with("/*") {
            depth += 1;
            position += 2;
        } else if rest.starts_with("*/") {
            depth = depth.saturating_sub(1);
            position += 2;
            if depth == 0 {
                return position;
            }
        } else {
            position += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    text.len()
}

/// Length of a string literal after its opening quotes. A single-line literal ends with its line at
/// the latest, so an interpolation with nested quotes cannot swallow the rest of the file.
fn string_body_len(body: &str, close: &str, single_line: bool) -> usize {
    let is_raw = close.ends_with('#');
    let mut position = 0usize;
    while let Some(rest) = body.get(position..).filter(|rest| !rest.is_empty()) {
        if rest.starts_with(close) {
            return position + close.len();
        }
        if single_line && rest.starts_with('\n') {
            return position;
        }
        let mut chars = rest.chars();
        let first = chars.next().map_or(1, char::len_utf8);
        let escaped = if !is_raw && rest.starts_with('\\') {
            chars
                .next()
                .filter(|ch| *ch != '\n')
                .map_or(0, char::len_utf8)
        } else {
            0
        };
        position += first + escaped;
    }
    body.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn swift(source: &str) -> SourceFacts {
        let mut facts = SourceFacts::default();
        facts.scan_swift(source);
        facts
    }

    fn names(facts: &SourceFacts) -> Vec<&str> {
        facts.imports.iter().map(String::as_str).collect()
    }

    #[test]
    fn finds_every_form_of_swift_import() {
        let facts = swift(
            "import A\ninternal import B\npublic import C; private import D\n\
             @_exported import E\n@preconcurrency import F\n@testable import G\n\
             @_spi(Private) @_implementationOnly import H.Sub\nfileprivate import I\n\
             package import struct J.Part\nimport func K.run // import Comment\n\
             \timport   L\r\nimport A\n",
        );
        assert_eq!(
            names(&facts),
            ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L"]
        );
        assert!(!facts.has_main);
    }

    #[test]
    fn ignores_comments_strings_and_lookalikes() {
        let facts = swift(
            r##"
// import Line
/* outer /* import Nested */
import Block
@main */
let one = "import Quoted @main \" still"
let nested = "\(name(of: "x"))"
import Real
let many = """
import Multi
@main
"""
let raw = #"""
import Raw "quoted"
"""#
let important = importer
@mainActor func run() {}
@MainActor func act() {}
"##,
        );
        assert_eq!(names(&facts), ["Real"]);
        assert!(!facts.has_main);
    }

    #[test]
    fn finds_the_entry_point() {
        assert!(swift("import WidgetKit\n\n@main\nstruct Bundle0: WidgetBundle {}").has_main);
        assert!(swift("@available(iOS 17, *) @main struct B {}").has_main);
        assert!(!swift("final class NotificationService {}").has_main);
        assert!(!swift("/* unterminated @main").has_main);
        assert!(!swift("\"unterminated @main").has_main);
    }

    #[test]
    fn finds_objective_c_modules() {
        let mut facts = SourceFacts::default();
        facts.scan_objc(
            "#import <OneSignalExtension/OneSignalExtension.h>\n# include <React/RCT.h>\n\
             #import <openssl/evp.h>\n#include <openssl/sub/kdf.h>\n#import <openssl/../secret.h>\n\
             @import UserNotifications;\n@import UIKit.UIView;\n#import \"Local/Local.h\"\n\
             #import <stdio.h>\n",
        );
        assert_eq!(
            names(&facts),
            [
                "OneSignalExtension",
                "React",
                "UIKit",
                "UserNotifications",
                "openssl"
            ]
        );
        assert_eq!(
            facts.header_includes,
            BTreeSet::from([
                (
                    "OneSignalExtension".to_owned(),
                    "OneSignalExtension.h".to_owned()
                ),
                ("React".to_owned(), "RCT.h".to_owned()),
                ("openssl".to_owned(), "evp.h".to_owned()),
                ("openssl".to_owned(), "sub/kdf.h".to_owned()),
            ])
        );
    }
}
