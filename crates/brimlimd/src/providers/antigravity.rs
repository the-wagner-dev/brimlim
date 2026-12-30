//! Google Antigravity.
//!
//! The app keeps no usage on disk, but runs a local server for its own
//! clients and leaves the address and a token for it in
//! `~/.gemini/antigravity/daemon/hub_*.json`, readable only by the user. We
//! ask that server one question: how much quota is left. The percentages are
//! Google's own, so they are `official`.
//!
//! That token opens the server's whole interface, including calls that spend
//! things (it can claim a banked quota reset). So the one method we call is a
//! constant, the client can reach nothing but loopback, and the token is
//! neither logged nor kept.
//!
//! What it is working on is not reported: the server would only tell us along
//! with the contents of the conversations, which are none of our business.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{PollCtx, UsageProvider, mtime};
use crate::model::{Activity, Fidelity, Reading, Status, Usage, Window};
use crate::util::{paths, proc};

const QUOTA_METHOD: &str = "exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary";
const TOKEN_HEADER: &str = "x-codeium-csrf-token";
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);

type Outcome = Result<Usage, (Status, String)>;

pub struct AntigravityProvider {
    http: reqwest::Client,
    min_interval: Duration,
    last: Mutex<Option<(Instant, Outcome)>>,
}

impl AntigravityProvider {
    pub fn new(min_interval: Duration) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            // A proxy or a redirect would carry the token off this machine.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            min_interval,
            last: Mutex::new(None),
        })
    }

    /// The previous answer, while it is too early to ask again.
    fn recent(&self) -> Option<Outcome> {
        let last = self.last.lock().ok()?;
        let (at, outcome) = last.as_ref()?;
        let wait = match outcome {
            Ok(_) => self.min_interval,
            Err(_) => RETRY_AFTER_FAILURE,
        };
        (at.elapsed() < wait).then(|| outcome.clone())
    }

    async fn fetch(&self, server: &Server) -> Outcome {
        let failed = |message: String| (Status::Error, message);
        let response = self
            .http
            .post(server.url())
            .header(TOKEN_HEADER, &server.csrf_token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|_| failed("Antigravity did not answer".to_owned()))?;

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err((Status::NeedsAuth, "Sign in to Antigravity".to_owned()));
        }
        if !status.is_success() {
            return Err(failed(format!(
                "Antigravity refused: HTTP {}",
                status.as_u16()
            )));
        }
        let summary: QuotaAnswer = response
            .json()
            .await
            .map_err(|_| failed("Antigravity's answer was unreadable".to_owned()))?;
        summary
            .usage()
            .ok_or_else(|| failed("Antigravity reported no quota".to_owned()))
    }
}

#[async_trait]
impl UsageProvider for AntigravityProvider {
    fn id(&self) -> &str {
        "antigravity"
    }

    fn label(&self) -> &str {
        "Antigravity"
    }

    fn is_installed(&self) -> bool {
        paths::antigravity_dir().is_dir()
    }

    async fn poll(&self, ctx: &PollCtx) -> Reading {
        let outcome = match self.recent().filter(|_| !ctx.force) {
            Some(outcome) => outcome,
            None => match Server::find(&paths::antigravity_dir().join("daemon")) {
                Some(server) => {
                    let outcome = self.fetch(&server).await;
                    if let Ok(mut last) = self.last.lock() {
                        *last = Some((Instant::now(), outcome.clone()));
                    }
                    outcome
                }
                None => Err((Status::Stale, "Antigravity is not running".to_owned())),
            },
        };
        match outcome {
            Ok(usage) => Reading {
                usage: Some(usage),
                status: Status::Ok,
                message: None,
                activity: Activity::Idle,
                sessions: Vec::new(),
            },
            Err((status, message)) => Reading::empty(status, message),
        }
    }
}

/// Where the running app is listening. Not `Debug`, because of the token.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Server {
    pid: i32,
    http_port: u16,
    csrf_token: String,
}

impl Server {
    /// The newest record whose process is still there. A crashed app leaves
    /// its file behind, and its port may since belong to somebody else.
    fn find(dir: &Path) -> Option<Self> {
        let mut records: Vec<_> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        records.sort_by_key(|path| std::cmp::Reverse(mtime(path)));
        records.iter().find_map(|path| {
            let raw = std::fs::read_to_string(path).ok()?;
            let server: Self = serde_json::from_str(&raw).ok()?;
            proc::is_alive(server.pid).then_some(server)
        })
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/{QUOTA_METHOD}", self.http_port)
    }
}

#[derive(Deserialize)]
struct QuotaAnswer {
    response: Option<QuotaSummary>,
}

#[derive(Deserialize)]
struct QuotaSummary {
    #[serde(default)]
    groups: Vec<QuotaGroup>,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaGroup {
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaBucket {
    #[serde(default)]
    display_name: String,
    /// "weekly", "5h".
    #[serde(default)]
    window: String,
    /// Absent means not reported, which is not the same as nothing left.
    remaining_fraction: Option<f64>,
    #[serde(default)]
    disabled: bool,
    reset_time: Option<DateTime<Utc>>,
}

impl QuotaAnswer {
    fn usage(&self) -> Option<Usage> {
        let summary = self.response.as_ref()?;
        let grouped = summary.groups.iter().flat_map(|group| {
            group
                .buckets
                .iter()
                .map(|b| (group.display_name.as_str(), b))
        });
        let mut windows: Vec<Window> = grouped.filter_map(|(g, b)| b.to_model(g)).collect();
        if windows.is_empty() {
            windows = summary
                .buckets
                .iter()
                .filter_map(|b| b.to_model(""))
                .collect();
        }
        (!windows.is_empty()).then(|| Usage::from_windows(windows, Fidelity::Official))
    }
}

impl QuotaBucket {
    fn to_model(&self, group: &str) -> Option<Window> {
        if self.disabled {
            return None;
        }
        // The server's own label is "Weekly Limit Remaining", which next to a
        // percentage *used* would say the opposite of what we show.
        let window = match self.window.as_str() {
            "weekly" => "Weekly",
            "" => &self.display_name,
            other => other,
        };
        let group = group
            .strip_suffix(" Models")
            .or_else(|| group.strip_suffix(" models"))
            .unwrap_or(group);
        let name = if group.is_empty() {
            window.to_owned()
        } else {
            format!("{group} · {window}")
        };
        Some(Window {
            name,
            percent: (1.0 - self.remaining_fraction?).clamp(0.0, 1.0),
            resets_at: self.reset_time,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded from Antigravity 2.43.1, trimmed of its descriptions.
    const RECORDED: &str = include_str!("../../fixtures/antigravity-quota.json");

    fn usage(raw: &str) -> Option<Usage> {
        serde_json::from_str::<QuotaAnswer>(raw).unwrap().usage()
    }

    #[test]
    fn what_is_left_is_published_as_what_is_used() {
        let usage = usage(RECORDED).unwrap();
        let names: Vec<_> = usage.windows.iter().map(|w| w.name.as_str()).collect();

        assert_eq!(
            names,
            [
                "Gemini · Weekly",
                "Gemini · 5h",
                "Claude and GPT · Weekly",
                "Claude and GPT · 5h"
            ]
        );
        assert_eq!(usage.headline_percent, Some(0.25));
        assert_eq!(usage.windows[1].percent, 0.0);
        assert!(usage.windows[0].resets_at.is_some());
        assert!(usage.windows[2].resets_at.is_none());
    }

    #[test]
    fn an_unreported_or_disabled_bucket_is_not_an_exhausted_one() {
        for bucket in [
            r#"{"window":"weekly"}"#,
            r#"{"window":"weekly","remainingFraction":0,"disabled":true}"#,
        ] {
            let raw = format!(r#"{{"response":{{"groups":[{{"buckets":[{bucket}]}}]}}}}"#);
            assert!(usage(&raw).is_none(), "{bucket}");
        }
        assert!(usage("{}").is_none());
    }

    #[test]
    fn a_record_left_by_a_dead_process_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let record = |pid: i32| format!(r#"{{"pid":{pid},"httpPort":1,"csrfToken":"fake"}}"#);

        std::fs::write(dir.path().join("hub_1.json"), record(i32::MAX)).unwrap();
        assert!(Server::find(dir.path()).is_none());

        let own = std::process::id() as i32;
        std::fs::write(dir.path().join("hub_2.json"), record(own)).unwrap();
        let server = Server::find(dir.path()).unwrap();
        assert_eq!(server.pid, own);
        assert!(server.url().starts_with("http://127.0.0.1:1/"));
    }
}
