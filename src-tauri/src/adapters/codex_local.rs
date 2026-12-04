//! Bounded, read-only reader for local Codex rollout session `rate_limits` events.
use crate::model::{AccountQuota, QuotaWindow};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

const MAX_TAIL_BYTES: usize = 256 * 1024;
const MAX_DAY_DIRS: usize = 5;
const MAX_FILES: usize = 5;
const MAX_FUTURE_SKEW_SECS: i64 = 60;

/// Read the freshest `token_count.rate_limits` snapshot from `~/.codex/sessions/YYYY/MM/DD/*.jsonl`.
/// Only applies to official `auth.json` accounts (`official-*`), never multi-account Cockpit/proxy pools.
pub fn fetch_quota(
    root: &Path,
    source_id: &str,
    hud_account_id: &str,
    max_age: std::time::Duration,
    now: DateTime<Utc>,
) -> Option<AccountQuota> {
    if !source_id.starts_with("official-") {
        return None;
    }
    let canonical_root = root.canonicalize().ok()?;
    let canonical_sessions = root.join("sessions").canonicalize().ok()?;
    if !canonical_sessions.starts_with(&canonical_root) || !canonical_sessions.is_dir() {
        return None;
    }
    let max_age_chrono = Duration::from_std(max_age).ok()?;
    let min_ts = now - max_age_chrono;
    let max_ts = now + Duration::seconds(MAX_FUTURE_SKEW_SECS);
    let min_mtime = min_ts - Duration::seconds(MAX_FUTURE_SKEW_SECS);

    let day_dirs = newest_day_dirs(&canonical_sessions, &canonical_root)?;
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for dir in day_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(canonical_file) = path.canonicalize() else {
                continue;
            };
            if !canonical_file.starts_with(&canonical_sessions) {
                continue;
            }
            let Ok(meta) = fs::metadata(&canonical_file) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let modified_utc: DateTime<Utc> = modified.into();
            if modified_utc < min_mtime {
                continue;
            }
            candidates.push((modified, canonical_file));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.truncate(MAX_FILES);

    let mut best: Option<(DateTime<Utc>, AccountQuota)> = None;
    for (_, path) in candidates {
        if let Some((event_ts, quota)) =
            read_latest_from_file(&path, hud_account_id, min_ts, max_ts, now)
        {
            if best.as_ref().is_none_or(|(best_ts, _)| event_ts > *best_ts) {
                best = Some((event_ts, quota));
            }
        }
    }
    best.map(|(_, quota)| quota)
}

fn sorted_subdirs_desc(dir: &Path, root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path().canonicalize().ok()?;
            if path.starts_with(root) && path.is_dir() {
                Some((name, path))
            } else {
                None
            }
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().map(|(_, path)| path).collect()
}

fn newest_day_dirs(sessions_dir: &Path, canonical_root: &Path) -> Option<Vec<PathBuf>> {
    let mut days = Vec::new();
    for year in sorted_subdirs_desc(sessions_dir, canonical_root) {
        for month in sorted_subdirs_desc(&year, canonical_root) {
            for day in sorted_subdirs_desc(&month, canonical_root) {
                days.push(day);
                if days.len() >= MAX_DAY_DIRS {
                    return Some(days);
                }
            }
        }
    }
    Some(days)
}

fn read_latest_from_file(
    path: &Path,
    hud_account_id: &str,
    min_ts: DateTime<Utc>,
    max_ts: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, AccountQuota)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let truncated = len > MAX_TAIL_BYTES as u64;
    if truncated {
        file.seek(SeekFrom::Start(len - MAX_TAIL_BYTES as u64))
            .ok()?;
    }
    let mut bytes = Vec::with_capacity((len as usize).min(MAX_TAIL_BYTES));
    file.take(MAX_TAIL_BYTES as u64).read_to_end(&mut bytes).ok()?;

    let slice = if truncated {
        let pos = bytes.iter().position(|&b| b == b'\n')?;
        &bytes[pos + 1..]
    } else {
        bytes.as_slice()
    };

    let text = String::from_utf8_lossy(slice);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(parsed) = parse_event(&value, hud_account_id, min_ts, max_ts, now) {
            return Some(parsed);
        }
    }
    None
}

fn parse_event(
    value: &Value,
    hud_account_id: &str,
    min_ts: DateTime<Utc>,
    max_ts: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, AccountQuota)> {
    if value.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = value.get("payload")?.as_object()?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let rate_limits = payload.get("rate_limits")?.as_object()?;
    let event_ts = value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))?;
    if event_ts < min_ts || event_ts > max_ts {
        return None;
    }

    let rate_value = Value::Object(rate_limits.clone());
    let mut windows = vec![
        parse_window(rate_limits.get("primary"), "base", "primary"),
        parse_window(rate_limits.get("secondary"), "base", "secondary"),
    ];
    if !windows.iter().any(|w| w.remaining_percent.is_some()) {
        return None;
    }

    let weekly_only = windows
        .iter()
        .any(|window| window.duration_seconds == Some(604_800) && window.measurement == "percent")
        && ["primary", "secondary"]
            .iter()
            .any(|kind| rate_limits.get(*kind).is_none_or(Value::is_null));
    if weekly_only {
        for (window, kind) in windows.iter_mut().zip(["primary", "secondary"]) {
            if rate_limits.get(kind).is_none_or(Value::is_null) {
                window.applicability = "not_applicable".into();
            }
        }
    }

    let base_coverage_complete = windows.iter().all(|window| {
        window.applicability == "not_applicable"
            || (window.applicability == "required"
                && window.measurement == "percent"
                && window.remaining_percent.is_some()
                && window.duration_seconds.is_some())
    });
    let has_exhausted = windows.iter().any(|window| window.exhausted == Some(true));
    let provider_allowed = base_coverage_complete.then_some(!has_exhausted);
    let blocking_reason = if base_coverage_complete && has_exhausted {
        "quota_windows"
    } else if provider_allowed == Some(true) {
        "none"
    } else {
        "unknown"
    }
    .to_owned();

    let observed = timestamp(event_ts);
    let valid_until = event_ts
        .checked_add_signed(Duration::seconds(300))
        .map(timestamp);

    Some((
        event_ts,
        AccountQuota {
            calibration: None,
            five_hour_weekly_ratio: None,
            plan_type: super::providers::plan_type(&rate_value),
            account_id: hud_account_id.to_owned(),
            origin: "network".into(),
            freshness: "fresh".into(),
            status: "ok".into(),
            last_success_at: Some(observed.clone()),
            last_attempt_at: Some(timestamp(now)),
            observed_at: Some(observed),
            valid_until,
            provider_allowed,
            base_coverage_complete,
            blocking_reason,
            reset_credits_available: None,
            windows,
            error: None,
        },
    ))
}

fn parse_window(value: Option<&Value>, scope: &str, kind: &str) -> QuotaWindow {
    let object = value.and_then(Value::as_object);
    let remaining = object
        .and_then(|window| window.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))
        .map(|used| 100.0 - used);
    let duration = object
        .and_then(|window| window.get("window_minutes"))
        .and_then(Value::as_u64)
        .and_then(|mins| mins.checked_mul(60))
        .filter(|duration| *duration > 0 && *duration <= 9_007_199_254_740_991);
    let resets_at = object
        .and_then(|window| window.get("resets_at"))
        .and_then(Value::as_i64)
        .filter(|seconds| (0..=253_402_300_799).contains(seconds))
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .map(timestamp);
    QuotaWindow {
        retained_at: None,
        id: format!("{}-{kind}", scope.replace(':', "-")),
        scope: scope.into(),
        kind: kind.into(),
        label: if kind == "primary" {
            "主窗口"
        } else {
            "次窗口"
        }
        .into(),
        duration_seconds: duration,
        applicability: if object.is_some() {
            "required"
        } else {
            "unknown"
        }
        .into(),
        measurement: if remaining.is_some() {
            "percent"
        } else {
            "unknown"
        }
        .into(),
        remaining_percent: remaining,
        exhausted: remaining.map(|percent| percent <= 0.0),
        resets_at,
    }
}

fn timestamp(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_rollout(root: &Path, rel: &str, lines: &[Value]) -> PathBuf {
        let path = root.join("sessions").join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{body}\n")).unwrap();
        path
    }

    #[test]
    fn reads_fresh_official_session_rate_limits_and_skips_non_official() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let event_ts = (now - Duration::seconds(20)).to_rfc3339();
        let reset_primary = (now + Duration::hours(3)).timestamp();
        let reset_secondary = (now + Duration::days(5)).timestamp();
        write_rollout(
            dir.path(),
            "2026/12/04/rollout-1.jsonl",
            &[json!({
                "timestamp": event_ts,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "plan_type": "plus",
                        "primary": {"used_percent": 42.5, "window_minutes": 300, "resets_at": reset_primary},
                        "secondary": {"used_percent": 15.0, "window_minutes": 10080, "resets_at": reset_secondary}
                    }
                }
            })],
        );

        assert!(fetch_quota(
            dir.path(),
            "cockpit-account",
            "hud-1",
            std::time::Duration::from_secs(300),
            now
        )
        .is_none());

        let quota = fetch_quota(
            dir.path(),
            "official-abc",
            "hud-1",
            std::time::Duration::from_secs(300),
            now,
        )
        .unwrap();
        assert_eq!(quota.origin, "network");
        assert_eq!(quota.status, "ok");
        assert_eq!(quota.freshness, "fresh");
        assert_eq!(quota.plan_type.as_deref(), Some("plus"));
        assert!(quota.base_coverage_complete);
        assert_eq!(quota.provider_allowed, Some(true));
        assert_eq!(quota.windows[0].remaining_percent, Some(57.5));
        assert_eq!(quota.windows[0].duration_seconds, Some(18000));
        assert_eq!(quota.windows[1].remaining_percent, Some(85.0));
        assert_eq!(quota.windows[1].duration_seconds, Some(604800));
    }

    #[test]
    fn ignores_stale_events_and_handles_weekly_only_shape() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let stale_ts = (now - Duration::seconds(600)).to_rfc3339();
        write_rollout(
            dir.path(),
            "2026/12/04/rollout-stale.jsonl",
            &[json!({
                "timestamp": stale_ts,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "primary": {"used_percent": 10.0, "window_minutes": 300, "resets_at": now.timestamp()}
                    }
                }
            })],
        );
        assert!(fetch_quota(
            dir.path(),
            "official-abc",
            "hud-1",
            std::time::Duration::from_secs(300),
            now
        )
        .is_none());

        let fresh_ts = (now - Duration::seconds(10)).to_rfc3339();
        write_rollout(
            dir.path(),
            "2026/12/04/rollout-weekly.jsonl",
            &[json!({
                "timestamp": fresh_ts,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "primary": null,
                        "secondary": {"used_percent": 25.0, "window_minutes": 10080, "resets_at": (now + Duration::days(3)).timestamp()}
                    }
                }
            })],
        );
        let quota = fetch_quota(
            dir.path(),
            "official-abc",
            "hud-1",
            std::time::Duration::from_secs(300),
            now,
        )
        .unwrap();
        assert!(quota.base_coverage_complete);
        assert_eq!(quota.windows[0].applicability, "not_applicable");
        assert_eq!(quota.windows[1].remaining_percent, Some(75.0));
    }

    #[test]
    fn reads_latest_event_from_oversized_jsonl_tail() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let path = dir.path().join("sessions/2026/12/04/rollout-big.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let padding_line = format!(
            "{{\"timestamp\":\"{}\",\"type\":\"response_item\",\"pad\":\"{}\"}}\n",
            (now - Duration::seconds(50)).to_rfc3339(),
            "x".repeat(2048)
        );
        let mut content = padding_line.repeat(180); // > 256 KiB
        let fresh_ts = (now - Duration::seconds(5)).to_rfc3339();
        content.push_str(
            &json!({
                "timestamp": fresh_ts,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "primary": {"used_percent": 20.0, "window_minutes": 300, "resets_at": (now + Duration::hours(4)).timestamp()},
                        "secondary": {"used_percent": 5.0, "window_minutes": 10080, "resets_at": (now + Duration::days(6)).timestamp()}
                    }
                }
            })
            .to_string(),
        );
        content.push('\n');
        fs::write(&path, content).unwrap();

        let quota = fetch_quota(
            dir.path(),
            "official-abc",
            "hud-1",
            std::time::Duration::from_secs(300),
            now,
        )
        .unwrap();
        assert_eq!(quota.windows[0].remaining_percent, Some(80.0));
        assert_eq!(quota.windows[1].remaining_percent, Some(95.0));
    }
}
