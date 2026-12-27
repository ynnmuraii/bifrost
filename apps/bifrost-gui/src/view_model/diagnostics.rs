//! A read-only check can run even when the service won't start. Only the matching
//! executable inspects the profile; the GUI never probes devices or network ports.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt;
use ui_text::{Key, Lang};

use super::{Events, GuiEvent, Launch};

const MAX_REPORT: usize = 256 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Scan {
    #[default]
    Idle,
    Running,
    Ready(Arc<Report>),
    Unavailable,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Report {
    schema_version: u32,
    app_version: String,
    language: String,
    pub checks: Vec<Check>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Check {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Skipped,
    Warn,
    Unknown,
    Fail,
}

impl Status {
    pub fn label(self) -> Key {
        match self {
            Self::Pass => Key::DoctorStatusPass,
            Self::Skipped => Key::DoctorStatusSkipped,
            Self::Warn => Key::DoctorStatusWarn,
            Self::Unknown => Key::DoctorStatusUnknown,
            Self::Fail => Key::DoctorStatusFail,
        }
    }
}

impl Check {
    /// A failed probe and a probe that couldn't run are different situations.
    pub fn suggestion(&self) -> Key {
        if self.status == Status::Unknown {
            return Key::ScanUndecided;
        }
        match self.id.as_str() {
            "session.portals" | "session.capabilities" => Key::ScanPermissions,
            "session.backend" | "session.x11" => Key::ScanSession,
            "core.input_listener" | "core.clipboard_listener" | "core.discovery" | "core.ports" => {
                Key::ScanPorts
            }
            "system.clock" => Key::ScanClock,
            "system.tray" => Key::ScanTray,
            "build.release_key" => Key::ScanUpdateKey,
            "paths.trust_store" | "paths.identity_key" | "paths.portal_restore" => Key::ScanPrivate,
            "paths.config" => Key::ScanConfig,
            _ => Key::ScanDetailsHint,
        }
    }
}

impl Report {
    pub fn current_language(&self, lang: Lang) -> bool {
        self.language == lang.code()
    }

    fn parse(bytes: &[u8], code: i32, lang: Lang) -> Option<Self> {
        let mut report: Report = serde_json::from_slice(bytes).ok()?;
        if report.schema_version != 1
            || report.app_version != protocol::app_version()
            || !report.current_language(lang)
            || report.checks.is_empty()
            || code != i32::from(report.checks.iter().any(|c| c.status == Status::Fail))
        {
            return None;
        }
        report
            .checks
            .sort_by_key(|check| std::cmp::Reverse(check.status));
        Some(report)
    }
}

pub(super) fn start(launch: &Launch, lang: Lang, events: &Events) {
    let mut command = tokio::process::Command::new(&launch.program);
    command
        .args(&launch.flags)
        .args(["doctor", "--json", "--lang", lang.code()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let events = events.clone();
    tokio::spawn(async move {
        let check = async {
            let mut child = command.spawn().ok()?;
            let mut body = Vec::new();
            child
                .stdout
                .take()?
                .take(MAX_REPORT as u64 + 1)
                .read_to_end(&mut body)
                .await
                .ok()?;
            if body.len() > MAX_REPORT {
                return None;
            }
            Report::parse(&body, child.wait().await.ok()?.code()?, lang)
        };
        let scan = match tokio::time::timeout(Duration::from_secs(10), check).await {
            Ok(Some(report)) => Scan::Ready(Arc::new(report)),
            _ => Scan::Unavailable,
        };
        let _ = events.send(GuiEvent::Diagnostics(scan)).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_unknown_schema_and_mismatched_results_and_keep_skips_distinct() {
        let json = |schema, status| {
            serde_json::to_vec(&serde_json::json!({
            "schema_version":schema,"app_version":protocol::app_version(),"language":"en",
            "checks":[{"id":"session.x11","title":"X11","detail":"not needed","status":"skipped"},
              {"id":"core.input_listener","title":"Input","detail":"busy","status":status}]
        })).unwrap()
        };
        assert!(Report::parse(&json(2, "fail"), 1, Lang::En).is_none());
        assert!(Report::parse(&json(1, "fail"), 0, Lang::En).is_none());
        assert!(Report::parse(&json(1, "pass"), 1, Lang::En).is_none());
        assert!(Report::parse(&json(1, "other"), 0, Lang::En).is_none());
        assert!(Report::parse(&json(1, "fail"), 1, Lang::Ru).is_none());
        let report = Report::parse(&json(1, "fail"), 1, Lang::En).unwrap();
        assert_eq!(report.checks[0].suggestion(), Key::ScanPorts);
        assert_eq!(report.checks[1].status, Status::Skipped);
        let unknown = Report::parse(&json(1, "unknown"), 0, Lang::En).unwrap();
        assert_eq!(unknown.checks[0].suggestion(), Key::ScanUndecided);
    }
}
