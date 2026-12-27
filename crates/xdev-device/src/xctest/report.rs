//! Test callbacks and portable `JUnit` results.
use super::dtx::{Frame, field, invalid, rejected};
use crate::debugger::diagnostic;
use crate::error::{DeviceError, Result};
use plist::Value;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Skipped,
}
#[derive(Debug, serde::Serialize)]
pub struct Case {
    pub name: String,
    pub status: Status,
    pub seconds: f64,
    pub issue: Option<String>,
}
#[derive(Debug, Default, serde::Serialize)]
pub struct Report {
    pub cases: Vec<Case>,
    pub suite_failed: bool,
    #[serde(skip)]
    began: bool,
    #[serde(skip)]
    complete: bool,
    #[serde(skip)]
    suites: Vec<usize>,
    #[serde(skip)]
    issues: std::collections::BTreeMap<String, String>,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    active: std::collections::BTreeSet<String>,
}
#[derive(serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event<'a> {
    Started {
        name: String,
    },
    Finished {
        case: &'a Case,
    },
    Console {
        text: String,
    },
    Issue {
        name: String,
        message: String,
    },
    Attachment {
        extension: &'static str,
        #[serde(skip)]
        data: &'a [u8],
    },
}
impl std::fmt::Debug for Event<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("XCTest event")
    }
}
pub(super) type Sink<'a> = dyn FnMut(Event<'_>) -> Result<()> + 'a;
fn xml(s: &str) -> String {
    s.chars().filter(|c| matches!(c,'\t'|'\r'|'\n'|' '..='\u{d7ff}'|'\u{e000}'..='\u{fffd}'|'\u{10000}'..='\u{10ffff}')).collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
impl Report {
    /// Only a completed selection with a failed case can be retried.
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.complete
            && self.active.is_empty()
            && self.suites.is_empty()
            && self.issues.is_empty()
            && self.cases.iter().any(|c| c.status == Status::Failed)
    }
    #[must_use]
    pub fn passed(&self) -> bool {
        self.complete
            && self.suites.is_empty()
            && !self.suite_failed
            && self.active.is_empty()
            && self.issues.is_empty()
            && self.cases.iter().any(|c| c.status == Status::Passed)
            && !self.cases.iter().any(|c| c.status == Status::Failed)
    }
    #[must_use]
    pub fn junit(&self) -> String {
        let count = |status| self.cases.iter().filter(|c| c.status == status).count();
        let error = !self.passed() && count(Status::Failed) == 0;
        let mut out = format!(
            "<testsuite name=\"XCTest\" tests=\"{}\" failures=\"{}\" skipped=\"{}\" errors=\"{}\">\n",
            self.cases.len().saturating_add(usize::from(error)),
            count(Status::Failed),
            count(Status::Skipped),
            u8::from(error)
        );
        for case in &self.cases {
            let _written = write!(
                out,
                "<testcase name=\"{}\" time=\"{}\">",
                xml(&case.name),
                case.seconds
            );
            match case.status {
                Status::Passed => (),
                Status::Skipped => out.push_str("<skipped/>"),
                Status::Failed => {
                    let _written = write!(
                        out,
                        "<failure message=\"{}\"/>",
                        xml(case.issue.as_deref().unwrap_or("failed"))
                    );
                }
            }
            out.push_str("</testcase>\n");
        }
        if error {
            out.push_str(r#"<testcase name="runner"><error message="XCTest did not complete successfully"/></testcase>"#);
        }
        out.push_str("</testsuite>\n");
        out
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > 16 * 1024 * 1024
            || self.cases.len() >= 100_000
            || self.issues.len() >= 10_000
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub(super) fn record(&mut self, f: &Frame, sink: &mut Sink<'_>) -> Result<bool> {
        let method = f.selector();
        let a = &f.args;
        if method == super::wire::XCT_DID_BEGIN_TEST_PLAN {
            if self.began || !self.cases.is_empty() {
                return Err(invalid());
            }
            self.began = true;
        }
        if method == super::wire::XCT_DID_FINISH_TEST_PLAN {
            self.complete = self.began;
            return Ok(true);
        }
        if fatal(method) {
            return Err(rejected());
        }
        if (method.contains("logMessage")
            || method.contains("logDebugMessage")
            || method.contains("outputReceived"))
            && let Some(text) = a.first().and_then(Value::as_string)
        {
            sink(Event::Console {
                text: diagnostic(text),
            })?;
        }
        if method.contains("didFinishActivity")
            || method.contains("Attachment")
            || method.contains("didRecordIssue")
        {
            for value in a {
                attachments(value, sink, 24)?;
            }
        }
        if method.contains("testSuite") {
            self.suite(method, a)?;
        }
        if !method.contains("testCase") || method.contains("Activity") {
            return Ok(false);
        }
        self.record_case(method, a, sink)?;
        Ok(false)
    }
    fn suite(&mut self, method: &str, a: &[Value]) -> Result<()> {
        if method.contains("didStart") {
            if self.suites.len() >= 128 {
                return Err(invalid());
            }
            self.suites.push(self.cases.len());
        } else if method.contains("didFinish") {
            let before = self.suites.pop().ok_or_else(invalid)?;
            let count = |index: usize| {
                a.get(index)
                    .and_then(Value::as_unsigned_integer)
                    .ok_or_else(invalid)
            };
            let (fail, unexpected) = if method.contains("skipCount") {
                (4, 6)
            } else {
                (3, 4)
            };
            self.suite_failed |= count(fail)? > 0
                || count(unexpected)? > 0
                || count(2)? > self.cases.len().saturating_sub(before) as u64;
        } else if method.contains("didRecordIssue") {
            self.suite_failed = true;
        }
        Ok(())
    }
    fn record_case(&mut self, method: &str, a: &[Value], sink: &mut Sink<'_>) -> Result<()> {
        let (name, offset) = identifier(a)?;
        self.charge(name.len())?;
        if method.contains("DidStart") || method.contains("didStart") {
            if !self.began || !self.active.insert(name.clone()) {
                return Err(invalid());
            }
            sink(Event::Started { name })?;
        } else if method.contains("DidFail") || method.contains("didRecordIssue") {
            let issue = a.get(offset).ok_or_else(invalid)?;
            let message = diagnostic(
                issue
                    .as_string()
                    .or_else(|| field(issue, "compact-description").and_then(Value::as_string))
                    .unwrap_or("test failed"),
            );
            self.charge(message.len())?;
            self.issues.insert(name.clone(), message.clone());
            sink(Event::Issue { name, message })?;
        } else if method.contains("DidFinish") || method.contains("didFinishWithStatus") {
            if !self.active.remove(&name) {
                return Err(invalid());
            }
            let issue = self.issues.remove(&name);
            let status = match a.get(offset).and_then(Value::as_string) {
                Some("passed" | "success" | "expected failure") if issue.is_none() => {
                    Status::Passed
                }
                Some("skipped" | "disabled") if issue.is_none() => Status::Skipped,
                _ => Status::Failed,
            };
            let seconds = a
                .get(offset.saturating_add(1))
                .and_then(Value::as_real)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_default();
            let case = Case {
                name,
                status,
                seconds,
                issue,
            };
            sink(Event::Finished { case: &case })?;
            self.cases.push(case);
        }
        Ok(())
    }
}

fn identifier(args: &[Value]) -> Result<(String, usize)> {
    let first = args.first().ok_or_else(invalid)?;
    if let Some(class) = first.as_string() {
        let method = args.get(1).and_then(Value::as_string).ok_or_else(invalid)?;
        return Ok((diagnostic(&format!("{class}/{method}")), 2));
    }
    let parts = field(first, "c")
        .or_else(|| field(first, "components"))
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let name = parts
        .iter()
        .filter_map(Value::as_string)
        .collect::<Vec<_>>()
        .join("/");
    if name.is_empty() {
        return Err(DeviceError::protocol("empty test identifier"));
    }
    Ok((diagnostic(&name), 1))
}
fn extension(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if data.starts_with(&[255, 216, 255]) {
        "jpg"
    } else {
        "bin"
    }
}
fn attachments(v: &Value, sink: &mut Sink<'_>, depth: u8) -> Result<()> {
    let next = depth.checked_sub(1).ok_or_else(invalid)?;
    match v {
        Value::Dictionary(d) => {
            for (k, v) in d {
                if matches!(
                    k.as_str(),
                    "payload" | "data" | "attachmentPayload" | "screenshot"
                ) && let Some(data) = v.as_data()
                {
                    let extension = extension(data);
                    sink(Event::Attachment { extension, data })?;
                } else {
                    attachments(v, sink, next)?;
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                attachments(v, sink, next)?;
            }
        }
        _ => (),
    }
    Ok(())
}

pub(super) fn fatal(method: &str) -> bool {
    [
        "didFailToBootstrap",
        "initializationForUITestingDidFail",
        "didCrash",
        "didStall",
        "processDidTerminate",
        "processWithPID:terminatedWithExitCode:orCrashingSignal:",
        "applicationDidTerminateUnexpectedly",
        "didFailToLaunch",
        "didAbort",
    ]
    .iter()
    .any(|s| method.contains(s))
}
