//! Claude's usage as the desktop app wrote it down.
//!
//! The app asks the server for plan usage itself and appends each answer to
//! `~/.config/Claude/plan-usage-history.json`, in plain text, for its own
//! usage chart. Those are the server's percentages with only the key names
//! shortened, so a reading taken from there is as `official` as one we fetch
//! — and needs no token, which is what a desktop-only user does not have
//! anywhere we could read it.
//!
//! What the file does not carry is when a window resets. So the frontends
//! show no reset time, and it falls to this module to refuse a sample that
//! may describe a window that is already over.

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::Deserialize;
use std::collections::HashMap;

use crate::model::{Fidelity, Usage, Window, fraction_from_percent};
use crate::util::paths;

/// The only layout we know how to read. Another one is not guessed at.
const VERSION: u32 = 2;

/// The app's short keys, the names we publish, and how old a sample may be
/// before its window can no longer be trusted to be the same one.
const WINDOWS: [(&str, &str, i64); 4] = [
    ("fh", "Session", 5),
    ("sd", "Weekly", 12),
    ("so", "Weekly Opus", 12),
    ("sn", "Weekly Sonnet", 12),
];

#[derive(Deserialize)]
struct History {
    version: u32,
    samples: Vec<Sample>,
}

#[derive(Deserialize)]
struct Sample {
    /// Milliseconds since the epoch, when the server answered.
    t: i64,
    u: HashMap<String, f64>,
}

/// The app's newest reading, or `None` if there is no app, no file, or
/// nothing in it recent enough to describe a window still running.
pub fn latest_usage() -> Option<Usage> {
    let raw = std::fs::read_to_string(paths::claude_desktop_dir().join("plan-usage-history.json"));
    parse(&raw.ok()?, Utc::now())
}

fn parse(raw: &str, now: DateTime<Utc>) -> Option<Usage> {
    let history: History = serde_json::from_str(raw).ok()?;
    if history.version != VERSION {
        return None;
    }
    let sample = history.samples.iter().max_by_key(|sample| sample.t)?;
    let read_at = Utc.timestamp_millis_opt(sample.t).single()?;
    let age = now.signed_duration_since(read_at);

    let windows: Vec<Window> = WINDOWS
        .iter()
        .filter(|(_, _, hours)| age < Duration::hours(*hours))
        .filter_map(|(key, name, _)| {
            Some(Window {
                name: (*name).to_owned(),
                percent: fraction_from_percent(*sample.u.get(*key)?),
                resets_at: None,
            })
        })
        .collect();
    if windows.is_empty() {
        return None;
    }

    let mut usage = Usage::from_windows(windows, Fidelity::Official);
    // The age is the sample's, not ours: re-reading an old file does not
    // make the number in it any newer.
    usage.read_at = read_at;
    Some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: &str = include_str!("../../fixtures/claude-desktop-usage.json");

    fn after_last_sample(age: Duration) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(1798535349451).unwrap() + age
    }

    #[test]
    fn the_newest_sample_is_published_with_its_own_age() {
        let usage = parse(RECORDED, after_last_sample(Duration::minutes(3))).unwrap();
        let names: Vec<_> = usage.windows.iter().map(|w| w.name.as_str()).collect();

        assert_eq!(names, ["Session", "Weekly", "Weekly Opus"]);
        assert_eq!(usage.headline_percent, Some(0.58));
        assert_eq!(usage.fidelity, Fidelity::Official);
        assert_eq!(usage.read_at, after_last_sample(Duration::zero()));
        assert!(usage.windows.iter().all(|w| w.resets_at.is_none()));
    }

    #[test]
    fn a_window_that_may_be_over_is_dropped_before_the_longer_ones() {
        let usage = parse(RECORDED, after_last_sample(Duration::hours(6))).unwrap();
        assert!(usage.windows.iter().all(|w| w.name != "Session"));

        assert!(parse(RECORDED, after_last_sample(Duration::hours(13))).is_none());
    }

    #[test]
    fn a_file_we_do_not_understand_yields_nothing() {
        let now = after_last_sample(Duration::zero());
        for raw in [
            "",
            "{}",
            r#"{"version":2,"samples":[]}"#,
            r#"{"version":2,"samples":[{"t":1798535349451,"u":{"xu":9}}]}"#,
            &RECORDED.replace(r#""version":2"#, r#""version":3"#),
        ] {
            assert!(parse(raw, now).is_none(), "{raw:.40}");
        }
    }
}
