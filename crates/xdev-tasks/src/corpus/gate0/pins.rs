//! Use TOML source spans so unrelated whitespace, comments and line endings survive.
use super::{super::manifest, Row};
use crate::{Result, TaskError};
use serde::Deserialize;
use std::io::Write;
use std::path::Path;
use toml::Spanned;

#[derive(Deserialize)]
struct Document {
    app: Vec<Pin>,
}
#[derive(Deserialize)]
struct Pin {
    id: Spanned<String>,
    subdir: Option<Spanned<String>>,
    commit: Option<Spanned<String>>,
}

fn update(text: &mut String, heads: &std::collections::BTreeMap<&str, &str>) -> Result<usize> {
    let doc: Document = toml::from_str(text).map_err(|e| TaskError::new(e.to_string()))?;
    let mut count = 0;
    for pin in doc.app.into_iter().rev() {
        let Some(sha) = heads.get(pin.id.get_ref().as_str()) else {
            continue;
        };
        if let Some(commit) = pin.commit {
            text.replace_range(commit.span(), &format!("\"{sha}\""));
        } else {
            let end = pin.subdir.as_ref().unwrap_or(&pin.id).span().end;
            let rest = text
                .get(end..)
                .ok_or_else(|| TaskError::new("invalid TOML span"))?;
            let line = rest.split_once('\n').map_or(rest, |(line, _)| line);
            let newline = if line.ends_with('\r') { "\r\n" } else { "\n" };
            text.insert_str(
                end + line.trim_end_matches('\r').len(),
                &format!("{newline}commit = \"{sha}\""),
            );
        }
        count += 1;
    }
    Ok(count)
}

pub(super) fn write(path: &Path, rows: &[Row<'_>]) -> Result<usize> {
    let heads: std::collections::BTreeMap<_, _> = rows
        .iter()
        .filter(|r| manifest::valid_sha(&r.head_sha))
        .map(|r| (r.id, r.head_sha.as_str()))
        .collect();
    if heads.is_empty() {
        return Ok(0);
    }
    let path = path.canonicalize()?;
    let mut text = manifest::read(&path)?;
    let count = update(&mut text, &heads)?;
    manifest::parse(&text, super::super::Gate::Zero)?;
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| TaskError::new("missing manifest parent"))?,
    )?;
    temp.as_file()
        .set_permissions(path.metadata()?.permissions())?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(count)
}

#[test]
fn preserves_comments_spacing_crlf_and_unselected_entries() {
    let mut text = String::from(
        "# inventory\r\n[[app]]\r\nid='C01'\r\ncommit  =  '' # pin\r\n[[app]]\r\nid='C02'\r\nsubdir='app' # insert\r\n[[app]]\r\nid='C03'\r\ncommit=''",
    );
    let sha = "a".repeat(40);
    let expected = text
        .replace("'' # pin", &format!("\"{sha}\" # pin"))
        .replace("# insert", &format!("# insert\r\ncommit = \"{sha}\""));
    assert_eq!(
        update(
            &mut text,
            &[("C01", sha.as_str()), ("C02", sha.as_str())].into()
        )
        .unwrap(),
        2
    );
    assert_eq!(text, expected);
}
