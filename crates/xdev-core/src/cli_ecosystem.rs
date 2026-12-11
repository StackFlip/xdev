//! CLI parsers for Stage 5.1 multi-framework and auxiliary ecosystem subcommands.
//!
//! Covers `xdev xcodebuild`, `xdev fastlane`, `xdev carthage`, and `xdev pods` without reading
//! ambient process globals.

use std::path::{Path, PathBuf};

use crate::cli::Command;
use crate::ecosystem::{CarthageAction, parse_xcodebuild_args};
use crate::error::{ErrorCode, XdevError};
use crate::model::OutputFormat;

/// Subcommands supported by `xdev pods`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PodsAction {
    /// Run `pod install` with isolated Linux shims (or native `CocoaPods` on macOS).
    Install,
    /// Inspect `Podfile` read-only and emit the resolved [`crate::ecosystem::CocoaPodsPlan`].
    Plan,
}

impl PodsAction {
    /// Canonical subcommand name (`install` or `plan`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Plan => "plan",
        }
    }
}

/// Parses `xdev xcodebuild [args...]` into [`Command::Xcodebuild`].
///
/// # Errors
///
/// Returns [`XdevError`] when `args` exceed bounds or contain invalid `xcodebuild` flags.
pub fn parse_xcodebuild_command(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    if args.len() == 1 && args.first().is_some_and(|a| a == "-h" || a == "--help") {
        return Ok(Command::Help);
    }
    let parsed = parse_xcodebuild_args(args)?;
    Ok(Command::Xcodebuild {
        raw_args: args.to_vec(),
        cwd: default_dir.to_path_buf(),
        parsed,
    })
}

/// Parses `xdev fastlane <lane> [dir] [--json]` into [`Command::Fastlane`].
///
/// # Errors
///
/// Returns [`XdevError`] when `<lane>` is missing, unknown flags are supplied, or extra
/// positional arguments are passed.
pub fn parse_fastlane_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut lane: Option<String> = None;
    let mut project_dir = default_dir.to_path_buf();
    let mut dir_set = false;
    let mut output_format = OutputFormat::Human;

    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for fastlane: '{other}'"),
                ));
            }
            pos => {
                if lane.is_none() {
                    lane = Some(pos.to_owned());
                } else if !dir_set {
                    project_dir = PathBuf::from(pos);
                    dir_set = true;
                } else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for fastlane: '{pos}'"),
                    ));
                }
            }
        }
    }

    let Some(lane_name) = lane.filter(|s| !s.is_empty()) else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "fastlane requires `<lane>` (usage: `xdev fastlane <lane> [dir] [--json]`)",
        ));
    };

    Ok(Command::Fastlane {
        lane: lane_name,
        project_dir,
        output_format,
    })
}

/// Parses `xdev carthage <bootstrap|update|plan> [dir] [--json]` into [`Command::Carthage`].
///
/// # Errors
///
/// Returns [`XdevError`] when the action is missing or unsupported, or extra flags/args fail
/// validation.
pub fn parse_carthage_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut action: Option<CarthageAction> = None;
    let mut project_dir = default_dir.to_path_buf();
    let mut dir_set = false;
    let mut output_format = OutputFormat::Human;

    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for carthage: '{other}'"),
                ));
            }
            pos => {
                if action.is_none() {
                    action = Some(parse_carthage_action(pos)?);
                } else if !dir_set {
                    project_dir = PathBuf::from(pos);
                    dir_set = true;
                } else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for carthage: '{pos}'"),
                    ));
                }
            }
        }
    }

    let Some(selected) = action else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "carthage requires `<bootstrap|update|plan>` (usage: `xdev carthage <bootstrap|update|plan> [dir] [--json]`)",
        ));
    };

    Ok(Command::Carthage {
        action: selected,
        project_dir,
        output_format,
    })
}

fn parse_carthage_action(raw: &str) -> Result<CarthageAction, XdevError> {
    match raw {
        "bootstrap" => Ok(CarthageAction::Bootstrap),
        "update" => Ok(CarthageAction::Update),
        "plan" => Ok(CarthageAction::Plan),
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unsupported carthage action '{other}' (expected bootstrap, update, or plan)"),
        )),
    }
}

/// Parses `xdev pods <install|plan> [dir] [--json]` into [`Command::Pods`].
///
/// # Errors
///
/// Returns [`XdevError`] when the action is missing or unsupported, or extra flags/args fail
/// validation.
pub fn parse_pods_args(args: &[String], default_dir: &Path) -> Result<Command, XdevError> {
    let mut action: Option<PodsAction> = None;
    let mut project_dir = default_dir.to_path_buf();
    let mut dir_set = false;
    let mut output_format = OutputFormat::Human;

    for token in args {
        match token.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--json" => output_format = OutputFormat::Json,
            other if other.starts_with('-') => {
                return Err(XdevError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown flag for pods: '{other}'"),
                ));
            }
            pos => {
                if action.is_none() {
                    action = Some(parse_pods_action(pos)?);
                } else if !dir_set {
                    project_dir = PathBuf::from(pos);
                    dir_set = true;
                } else {
                    return Err(XdevError::new(
                        ErrorCode::InvalidArgument,
                        format!("unexpected positional argument for pods: '{pos}'"),
                    ));
                }
            }
        }
    }

    let Some(selected) = action else {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "pods requires `<install|plan>` (usage: `xdev pods <install|plan> [dir] [--json]`)",
        ));
    };

    Ok(Command::Pods {
        action: selected,
        project_dir,
        output_format,
    })
}

fn parse_pods_action(raw: &str) -> Result<PodsAction, XdevError> {
    match raw {
        "install" => Ok(PodsAction::Install),
        "plan" => Ok(PodsAction::Plan),
        other => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            format!("unsupported pods action '{other}' (expected install or plan)"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_ecosystem_subcommands_and_rejects_invalid_inputs() {
        let default = Path::new("/proj");

        let Command::Xcodebuild { parsed, .. } = parse_xcodebuild_command(
            &vec_args(&["-project", "App.xcodeproj", "-list", "--json"]),
            default,
        )
        .unwrap() else {
            panic!("expected Xcodebuild");
        };
        assert_eq!(parsed.mode, crate::ecosystem::XcodebuildMode::List);
        assert!(parsed.json);

        let Command::Fastlane {
            lane,
            project_dir,
            output_format,
        } = parse_fastlane_args(&vec_args(&["beta", "mobile", "--json"]), default).unwrap()
        else {
            panic!("expected Fastlane");
        };
        assert_eq!(lane, "beta");
        assert_eq!(project_dir, PathBuf::from("mobile"));
        assert_eq!(output_format, OutputFormat::Json);
        assert!(parse_fastlane_args(&vec_args(&[]), default).is_err());

        let Command::Carthage { action, .. } =
            parse_carthage_args(&vec_args(&["bootstrap", "--json"]), default).unwrap()
        else {
            panic!("expected Carthage");
        };
        assert_eq!(action, CarthageAction::Bootstrap);
        assert!(parse_carthage_args(&vec_args(&["invalid"]), default).is_err());

        let Command::Pods { action, .. } =
            parse_pods_args(&vec_args(&["plan", "ios", "--json"]), default).unwrap()
        else {
            panic!("expected Pods");
        };
        assert_eq!(action, PodsAction::Plan);
        assert!(parse_pods_args(&vec_args(&["update"]), default).is_err());
    }
}
