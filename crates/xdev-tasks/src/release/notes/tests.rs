//! Offline release fixtures. Only the Responses API transport is substituted.

use super::*;
use clap::Parser;
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const SECTION: &str =
    "### Breaking changes\n\n- Old flag is gone. Use `--new`.\n\n### Fixed\n\n- A crash.\n";

struct Repo {
    root: TempDir,
    host: Host,
}

impl Repo {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().to_owned();
        let env = [
            ("HOME", directory.to_str().unwrap()),
            ("PATH", "/usr/bin:/bin"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GITHUB_REPOSITORY", "Example/tool"),
            ("GIT_AUTHOR_NAME", "test"),
            ("GIT_AUTHOR_EMAIL", "test"),
            ("GIT_COMMITTER_NAME", "test"),
            ("GIT_COMMITTER_EMAIL", "test"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let repo = Self {
            root,
            host: Host { directory, env },
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo.commit("First release");
        repo.git(&["tag", "v0.1.0"]);
        repo
    }

    fn git(&self, args: &[&str]) {
        history::git(&self.host, args).unwrap();
    }

    fn commit(&self, subject: &str) {
        self.change(subject, "code.txt");
    }

    fn change(&self, subject: &str, path: &str) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.path().join(path))
            .unwrap();
        writeln!(file, "{subject}").unwrap();
        self.git(&["add", path]);
        self.git(&["commit", "--quiet", "-m", subject]);
    }

    fn fake_gh(&mut self, script: &str) {
        let path = self.root.path().join("gh");
        fs::write(
            &path,
            format!("#!/bin/sh\nset -eu\n[ \"$1\" = api ]\n{script}\n"),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        self.host.env.insert(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", self.root.path().display()),
        );
        self.host.env.insert("GH_TOKEN".into(), "fake".into());
        self.host.env.insert("OPENAI_API_KEY".into(), "fake".into());
    }

    fn invoke(
        &self,
        log: &str,
        args: &[&str],
        client: impl FnOnce(&str, &str) -> Option<Value>,
    ) -> (bool, String, String) {
        fs::write(self.root.path().join("CHANGELOG.md"), log).unwrap();
        let cli = crate::Cli::try_parse_from(
            ["xdev-tasks", "release-notes"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap();
        let crate::Task::Release(super::super::Task::ReleaseNotes(args)) = cli.task else {
            panic!()
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run(&args, &self.host, &mut out, &mut err, client).unwrap();
        (
            ok,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn notes(&self, log: &str, version: &str) -> String {
        let (ok, out, err) = self.invoke(log, &[version], |_, _| panic!());
        assert!(ok, "{err}");
        out
    }
}

#[test]
fn upgrade_instructions_stay_visible_and_commits_are_folded() {
    let repo = Repo::new();
    repo.commit("Add a thing");
    repo.change("Plan another thing", "TODO.md");
    let text = repo.notes(
        &format!("# Changelog\n\n## 0.2.0-preview.1\n\n{SECTION}\n## 0.1.0\n\n- Old.\n"),
        "v0.2.0-preview.1",
    );
    let (summary, full) = text.split_once("<details>").unwrap();
    assert!(summary.contains("### Breaking changes\n\n- Old flag is gone."));
    let commit = full
        .lines()
        .find_map(|line| line.strip_prefix("- ")?.strip_suffix(" Add a thing"))
        .unwrap();
    assert!(commit.len() >= 7 && commit.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(text.contains("https://github.com/Example/tool/compare/v0.1.0...v0.2.0-preview.1"));
    assert!(!text.contains("Old."));
    assert!(!text.contains("Plan another thing"));
}

#[test]
fn migrations_and_long_lists() {
    let repo = Repo::new();
    repo.commit("Add snapshots");
    let mut log =
        "## 0.2.0\n\n### Breaking changes\n\n- Upgrade first.\n\n### Added\n\n".to_owned();
    for i in 1..=9 {
        use std::fmt::Write as _;
        writeln!(log, "- Feature {i}.").unwrap();
    }
    let text = repo.notes(&log, "0.2.0");
    let (summary, full) = text.split_once("<details>").unwrap();
    assert!(summary.contains("Upgrade first."));
    assert!(summary.contains("Feature 7."));
    assert!(!summary.contains("Feature 8."));
    assert!(full.contains("Feature 9."));
}

#[test]
fn literal_subjects() {
    let repo = Repo::new();
    repo.commit("Import <Expo/Swift.h> for @someone in __init__");
    assert!(
        repo.notes(&format!("## 0.2.0\n\n{SECTION}"), "0.2.0")
            .contains(r"Import &lt;Expo/Swift.h&gt; for @<!-- -->someone in \_\_init\_\_")
    );
}

#[test]
fn previous_release() {
    let repo = Repo::new();
    repo.commit("Preview work");
    repo.git(&["tag", "v0.2.0-preview.1"]);
    repo.git(&["tag", "image-7"]);
    repo.commit("Final work");
    repo.git(&["tag", "v0.2.0"]);
    let log = format!("## 0.2.0\n\n{SECTION}\n## 0.2.0-preview.2\n\n{SECTION}");
    assert!(
        repo.notes(&log, "0.2.0")
            .contains("/compare/v0.1.0...v0.2.0")
    );
    assert!(
        repo.notes(&log, "0.2.0-preview.2")
            .contains("/compare/v0.2.0-preview.1...v0.2.0-preview.2")
    );
}

#[test]
fn no_matching_changelog_required() {
    let repo = Repo::new();
    for subject in [
        "feat(cli): Show progress (#7)",
        "fix: Retry downloads",
        "perf: Start faster",
        "chore: Update CI",
    ] {
        repo.commit(subject);
    }
    let text = repo.notes("## 0.1.0\n\n- Old.", "0.2.0");
    let (summary, full) = text.split_once("<details>").unwrap();
    assert!(summary.contains("**v0.2.0** · 4 changes from 1 contributor"));
    assert!(summary.contains("Show progress"));
    assert!(!summary.contains("Update CI"));
    assert!(!summary.contains("Old."));
    assert!(full.contains("Update CI"));
    assert!(full.contains("<summary>Full changelog</summary>"));
}

#[test]
fn api_failure_falls_back_to_history() {
    let mut repo = Repo::new();
    repo.commit("fix: Resolve a crash");
    repo.fake_gh("echo fake >&2; exit 1");
    let (ok, out, err) = repo.invoke(
        "",
        &["0.2.0", "--github", "--output", "notes.md"],
        |_, _| None,
    );
    assert!(ok, "{err}");
    assert_eq!(out, "");
    assert!(
        fs::read_to_string(repo.root.path().join("notes.md"))
            .unwrap()
            .contains("Resolve a crash")
    );
    assert!(!err.contains("fake"));
}

#[test]
fn merged_work_once_and_bots_excluded() {
    let mut repo = Repo::new();
    repo.git(&["switch", "-c", "develop"]);
    repo.commit("Add a feature");
    repo.host
        .env
        .insert("GIT_AUTHOR_NAME".into(), "ci[bot]".into());
    repo.commit("Refresh dependencies");
    repo.git(&["switch", "main"]);
    repo.git(&[
        "merge",
        "--no-ff",
        "develop",
        "-m",
        "Merge pull request #8 from Example/develop",
    ]);
    let text = repo.notes("", "0.2.0");
    assert!(text.contains("2 changes from 1 contributor"));
    assert!(!text.contains("Merge pull request"));
    assert!(
        history::commits(&repo.host, "v0.1.0", "HEAD")
            .unwrap()
            .iter()
            .all(|c| c.pull.is_none())
    );
}

fn completed(items: &Value) -> Value {
    json!({"status":"completed","output":[{"content":[{"type":"output_text","text":json!({"highlights":items}).to_string()}]}]})
}

#[test]
fn highlights_limited_and_grounded() {
    let commits = vec![
        Commit {
            sha: "abc".into(),
            subject: "fix(cli): Fix a crash".into(),
            author: "Pat".into(),
            pull: None
        };
        9
    ];
    let items: Vec<_> = (1..=8)
        .map(|i| json!({"label":format!("Change {i}"),"detail":"No crash.","commits":[i]}))
        .collect();
    let render = |items: &Value| summary::render(&commits, &remote::highlights(&completed(items))?);
    let summary = render(&json!(items)).unwrap();
    assert!(summary.contains("- **Change 7.** No crash."));
    assert!(!summary.contains("Change 8"));
    assert!(summary.contains("2 more bug fixes"));
    for id in [json!(0), json!(10), json!(true), json!("1")] {
        assert!(
            render(&json!([{"label":"Change 1","detail":"No crash.","commits":[id]}])).is_none()
        );
    }
}

#[test]
fn github_and_model_enrich_same_range() {
    let mut repo = Repo::new();
    repo.host.env.insert("GIT_AUTHOR_NAME".into(), "Sam".into());
    repo.commit("feat: Save snapshots (#7)");
    repo.host.env.insert("GIT_AUTHOR_NAME".into(), "Joe".into());
    repo.commit("perf: Cache");
    repo.fake_gh(r#"case "$2" in
graphql) printf '%s' '{"data":{"repository":{"pr7":{"body":"Save a snapshot\n## Testing\nPrivate details","author":{"login":"sam","name":"Sam"}}}}}' ;;
repos/Example/tool/releases/generate-notes) echo '{"body":"GitHub list"}' ;;
*) exit 1 ;;
esac"#);
    let (ok, text, err) = repo.invoke("", &["0.2.0", "--github"], |_, source| {
        assert!(source.contains("Save a snapshot"));
        assert!(!source.contains("Private details"));
        Some(completed(
            &json!([{"label":"Snapshots","detail":"Save one.","commits":[1]}]),
        ))
    });
    assert!(ok, "{err}");
    assert!(text.contains("**Snapshots.** Save one."));
    assert!(text.contains("1 more performance improvement"));
    assert!(
        text.split_once("<details>")
            .unwrap()
            .1
            .contains("GitHub list")
    );
}

#[test]
fn squash_and_merge_numbers() {
    let repo = Repo::new();
    repo.commit("feat: One (#5)");
    repo.git(&["switch", "-c", "feature"]);
    repo.commit("Another");
    repo.git(&["switch", "main"]);
    repo.git(&[
        "merge",
        "--no-ff",
        "feature",
        "-m",
        "Merge pull request #9 from Example/feature",
    ]);
    let commits = history::commits(&repo.host, "v0.1.0", "HEAD").unwrap();
    assert_eq!(
        commits.iter().map(|c| c.pull).collect::<Vec<_>>(),
        [Some(5), Some(9)]
    );
}

#[test]
fn invalid_model_output_preserves_local_notes() {
    let mut repo = Repo::new();
    repo.commit("feat: Save work");
    repo.fake_gh(r#"echo '{"body":"Full list"}'"#);
    for response in [
        completed(&json!([{"commits":[99]}])),
        json!(null),
        json!({"status":"completed","output":[null]}),
        completed(&json!({"bad":true})),
    ] {
        let (ok, text, err) = repo.invoke("", &["0.2.0", "--github"], |_, _| Some(response));
        assert!(ok, "{err}");
        assert!(
            text.split_once("<details>")
                .unwrap()
                .0
                .contains("Save work")
        );
        assert!(text.contains("Full list"));
    }
}

#[test]
fn incomplete_summary_is_discarded() {
    assert!(remote::highlights(&json!({"status":"incomplete","output":[]})).is_none());
}

#[test]
fn unclear_changelogs_are_refused() {
    let repo = Repo::new();
    for (log, why) in [
        ("## 0.2.0\n\n## 0.1.0\n\n- Old.\n", "is empty"),
        (
            &format!("## 0.2.0\n\n{SECTION}\n## 0.2.0\n\n{SECTION}"),
            "two sections",
        ),
        (
            "## 0.2.0\n\n### Fixed\n\n- A.\n\n### Added\n\n- B.\n",
            "in this order",
        ),
        ("## 0.2.0\n\n### Misc\n\n- A.\n", "in this order"),
        (
            "## 0.2.0\n\n### Added\n\n### Fixed\n\n- A.\n",
            "without entries",
        ),
        (
            "## 0.2.0\n\n### Added\n\n- A long entry\n  that wraps.\n",
            "on one line",
        ),
        (
            "## 0.2.0\n\n### Added\n\n- One — two.\n",
            "without em dashes",
        ),
    ] {
        let (ok, out, err) = repo.invoke(log, &[], |_, _| panic!());
        assert!(!ok);
        assert_eq!(out, "");
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn code_blocks_keep_their_lines() {
    let repo = Repo::new();
    let log = "## 0.2.0\n\n### Added\n\n- Run:\n\n  ```sh\n  one\n  two\n  ```\n- Next.\n";
    let (ok, _, err) = repo.invoke(log, &[], |_, _| panic!());
    assert!(ok);
    assert_eq!(err, "");
}

#[test]
fn unicode_and_size_limits_count_characters() {
    let mut commit = Commit {
        sha: "test".into(),
        subject: format!("更新!:\u{3000}{} (#12)", "界".repeat(241)),
        author: "Pat".into(),
        pull: None,
    };
    assert_eq!(history::squash(&commit.subject).unwrap().1, 12);
    assert_eq!(
        summary::local(&[commit.clone()]),
        format!("- **Breaking change.** {}", "界".repeat(240))
    );
    commit.subject = "界".repeat(501);
    let pulls = remote::Pulls::new();
    remote::summarize(&[commit.clone()], &pulls, "", |_, source| {
        assert_eq!(source, format!("[1] {} ", "界".repeat(500)));
        Some(completed(&json!([])))
    })
    .unwrap();
    assert!(remote::summarize(&vec![commit.clone(); 201], &pulls, "", |_, _| panic!()).is_none());
    let commits = [commit];
    let release = Release {
        version: "1",
        previous: "v0",
        reference: "abc",
        repo: "Example/tool",
        commits: &commits,
    };
    let short = release.render(1, "", "", "", &"界".repeat(50_000));
    assert!(short.contains("- test"));
    let long = release.render(1, "", "", "", &"界".repeat(NOTES_LIMIT));
    assert!(!long.contains("- test"));
    assert!(long.contains("https://github.com/Example/tool/compare/v0...v1"));
}

#[test]
fn malformed_pr_author_falls_back_without_disclosing_errors() {
    let mut repo = Repo::new();
    repo.commit("feat: Save work (#7)");
    repo.fake_gh(r#"echo '{"data":{"repository":{"pr7":{"author":{"login":false}}}}}'"#);
    let (ok, text, err) = repo.invoke("", &["0.2.0", "--github"], |_, _| None);
    assert!(ok);
    assert!(text.contains("1 change from 1 contributor"));
    assert!(text.contains("**New.** Save work"));
    assert!(err.contains("Could not read some PRs"));
    assert!(!err.contains("fake"));
}

#[test]
fn ref_selects_the_end_of_the_range_and_origin_supplies_the_repository() {
    let mut repo = Repo::new();
    repo.host.env.remove("GITHUB_REPOSITORY");
    repo.git(&["remote", "add", "origin", "git@github.com:Example/tool.git"]);
    repo.commit("Selected");
    repo.commit("Later");
    let (ok, text, err) = repo.invoke("", &["0.2.0", "--ref", "HEAD^"], |_, _| panic!());
    assert!(ok, "{err}");
    assert!(text.contains("Example/tool/compare/v0.1.0...v0.2.0"));
    assert!(text.contains("Selected"));
    assert!(!text.contains("Later"));
    let (ok, out, err) = repo.invoke("", &["0.2.0", "--ref", "absent"], |_, _| panic!());
    assert!(!ok);
    assert_eq!(out, "");
    assert!(err.starts_with("release notes: git rev-parse"));
}

#[test]
fn malformed_highlight_shapes_and_multiline_text_are_rejected() {
    let commits = [Commit {
        sha: "abc".into(),
        subject: "feat: Save".into(),
        author: "Pat".into(),
        pull: None,
    }];
    for item in [
        json!(["Label", "Detail", [1]]),
        json!({"label":null,"detail":"Detail","commits":[1]}),
        json!({"label":"Label","detail":"one\ntwo","commits":[1]}),
        json!({"label":"x".repeat(81),"detail":"Detail","commits":[1]}),
        json!({"label":"Label","detail":"x".repeat(241),"commits":[1]}),
        json!({"label":"Label","detail":"Detail","commits":[]}),
    ] {
        let response = completed(&json!([item]));
        assert!(
            remote::summarize(&commits, &remote::Pulls::new(), "", |_, _| Some(response)).is_none()
        );
    }
}
