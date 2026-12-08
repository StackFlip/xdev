//! Bounded, non-recursive glob matcher supporting `*`, `?`, `**`, and `{a,b}` brace expansion.
//!
//! Used for CocoaPods `source_files` / `exclude_files` and Expo `spm.config.json` patterns.

/// Maximum number of expanded patterns produced by brace expansion.
pub const GLOB_EXPANSIONS_MAX: usize = 64;

/// Maximum DP table cells allowed for a single pattern-path match (bounds pathological inputs).
const GLOB_WORK_STEPS_MAX: usize = 16_384;

/// Returns `true` when `path` matches `pattern` (POSIX `/` separator, supports `**` and `{a,b}`).
#[must_use]
pub fn matches_glob(path: &str, pattern: &str) -> bool {
    let normalized_path = path.trim_start_matches("./");
    let normalized_pattern = pattern.trim_start_matches("./");
    let expanded = expand_braces(normalized_pattern);
    for candidate in expanded {
        if matches_single_pattern(normalized_path, &candidate) {
            return true;
        }
    }
    false
}

/// Expands top-level `{a,b,c}` brace groups iteratively up to [`GLOB_EXPANSIONS_MAX`].
#[must_use]
pub fn expand_braces(pattern: &str) -> Vec<String> {
    let mut current = vec![pattern.to_owned()];

    for _ in 0..8 {
        let (next, expanded_any) = expand_brace_pass(&current);
        current = next;
        if !expanded_any {
            break;
        }
    }

    current
}

fn expand_brace_pass(items: &[String]) -> (Vec<String>, bool) {
    let mut next = Vec::new();
    let mut expanded_any = false;

    for item in items {
        let Some(parts) = split_first_brace_group(item) else {
            if next.len() < GLOB_EXPANSIONS_MAX {
                next.push(item.clone());
            }
            continue;
        };
        expanded_any = true;
        for alt in parts.alternatives {
            if next.len() >= GLOB_EXPANSIONS_MAX {
                break;
            }
            next.push(format!("{}{alt}{}", parts.prefix, parts.suffix));
        }
    }

    (next, expanded_any)
}

struct BraceSplit<'a> {
    prefix: &'a str,
    alternatives: Vec<&'a str>,
    suffix: &'a str,
}

fn split_first_brace_group(input: &str) -> Option<BraceSplit<'_>> {
    let open = input.find('{')?;
    let after_open = input.get(open + 1..)?;
    let rel_close = after_open.find('}')?;
    let close = open + 1 + rel_close;

    let prefix = input.get(..open)?;
    let inner = input.get(open + 1..close)?;
    let suffix = input.get(close + 1..)?;

    let alternatives: Vec<&str> = inner.split(',').collect();
    if alternatives.is_empty() {
        return None;
    }

    Some(BraceSplit {
        prefix,
        alternatives,
        suffix,
    })
}

fn matches_single_pattern(path: &str, pattern: &str) -> bool {
    let pattern_segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let target_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let pattern_count = pattern_segments.len();
    let target_count = target_segments.len();
    if pattern_count.saturating_mul(target_count) > GLOB_WORK_STEPS_MAX {
        return false;
    }

    let mut dp = vec![false; target_count + 1];
    if let Some(first) = dp.get_mut(0) {
        *first = true;
    }

    for pattern_segment in &pattern_segments {
        let mut next = vec![false; target_count + 1];
        if *pattern_segment == "**" {
            let mut matched = false;
            for idx in 0..=target_count {
                if dp.get(idx).copied().unwrap_or(false) {
                    matched = true;
                }
                if let Some(cell) = next.get_mut(idx) {
                    *cell = matched;
                }
            }
        } else {
            for idx in 0..target_count {
                if !dp.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                let Some(target_segment) = target_segments.get(idx) else {
                    continue;
                };
                if matches_segment(target_segment, pattern_segment)
                    && let Some(cell) = next.get_mut(idx + 1)
                {
                    *cell = true;
                }
            }
        }
        dp = next;
    }

    dp.get(target_count).copied().unwrap_or(false)
}

fn matches_segment(text: &str, pattern: &str) -> bool {
    let t_bytes = text.as_bytes();
    let p_bytes = pattern.as_bytes();
    let mut t_idx: usize = 0;
    let mut p_idx: usize = 0;
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while t_idx < t_bytes.len() {
        let p_ch = p_bytes.get(p_idx).copied();
        let t_ch = t_bytes.get(t_idx).copied();

        if p_ch == Some(b'?') || (p_ch.is_some() && p_ch == t_ch) {
            t_idx += 1;
            p_idx += 1;
        } else if p_ch == Some(b'*') {
            star_idx = Some(p_idx);
            match_idx = t_idx;
            p_idx += 1;
        } else if let Some(star) = star_idx {
            p_idx = star + 1;
            match_idx += 1;
            t_idx = match_idx;
        } else {
            return false;
        }
    }

    while p_bytes.get(p_idx).copied() == Some(b'*') {
        p_idx += 1;
    }

    p_idx == p_bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cocoapods_and_expo_patterns() {
        assert!(matches_glob(
            "ios/EXUpdates/AppController.swift",
            "**/*.{h,m,mm,swift}"
        ));
        assert!(matches_glob("AppDelegate.swift", "*.swift"));
        assert!(!matches_glob("nested/AppDelegate.swift", "*.swift"));
        assert!(matches_glob("AppDelegate.swift", "**/*.swift"));
        assert!(matches_glob(
            "KeyboardControllerNative/Foo.swift",
            "KeyboardControllerNative/**"
        ));
        assert!(matches_glob("a/b/c/foo.S", "**/*.S"));
        assert!(!matches_glob("a/b/c/foo.c", "**/*.S"));
    }

    #[test]
    fn handles_question_mark_and_empty_edge_cases() {
        assert!(matches_glob("v1.h", "v?.h"));
        assert!(!matches_glob("v12.h", "v?.h"));
        assert!(!matches_glob("foo.m", ""));
        assert!(matches_glob("./ios/Foo.m", "ios/*.m"));
    }

    #[test]
    fn brace_expansion_is_bounded() {
        let many = "{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}{m,n}";
        let expanded = expand_braces(many);
        assert!(expanded.len() <= GLOB_EXPANSIONS_MAX);
    }
}
