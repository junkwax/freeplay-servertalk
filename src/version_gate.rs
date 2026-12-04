//! Refuses matchmaking to clients older than the newest Freeplay release.
//!
//! Peers only pair on an exact `app_version` match, so an outdated client
//! never errors: it just sits in a queue nobody on the current build can
//! reach. Turning it away with a link to the download page is the honest
//! answer.
//!
//! The required version follows GitHub's releases for `CLIENT_RELEASE_REPO`
//! on its own, so shipping a client needs no server redeploy. A release only
//! becomes required `VERSION_GATE_GRACE_MINS` after it is published:
//! release.yml publishes the release when the Windows job finishes and the
//! Linux/macOS assets land minutes later, and players on those platforms
//! must not be locked out before their download exists.
//!
//! `MIN_APP_VERSION` pins the requirement by hand instead (and disables the
//! GitHub poll). With neither source available the gate stays open: a
//! GitHub outage must not take matchmaking down with it.

use crate::{error::AppError, state::AppState};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use std::sync::{Arc, RwLock};

const POLL_SECS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct Required {
    pub version: (u32, u32, u32),
    /// As written in the release tag, minus the leading `v`.
    pub label: String,
}

#[derive(Clone, Default)]
pub struct VersionGate {
    required: Arc<RwLock<Option<Required>>>,
}

impl VersionGate {
    pub fn required(&self) -> Option<Required> {
        self.required.read().ok().and_then(|r| r.clone())
    }

    fn set(&self, req: Option<Required>) {
        if let Ok(mut slot) = self.required.write() {
            if *slot != req {
                if let Some(r) = &req {
                    tracing::info!("[version-gate] matchmaking now requires v{}", r.label);
                }
                *slot = req;
            }
        }
    }
}

/// Leading `major.minor.patch` of a version string. Accepts a `v` prefix and
/// ignores any suffix (`0.11.0-3-gabc`, `0.11.0-dirty`), so a dev build of
/// the current release passes. Missing minor/patch read as 0.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?;
    let mut parts = core.split('.').filter(|p| !p.is_empty());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |p| p.parse().ok())?;
    let patch = parts.next().map_or(Some(0), |p| p.parse().ok())?;
    Some((major, minor, patch))
}

pub fn releases_url(repo: &str) -> String {
    format!("https://github.com/{repo}/releases/latest")
}

/// Call at the top of every handler that puts a player in front of an
/// opponent. Anything unparseable is treated as outdated: every shipped
/// client sends a plain `X.Y.Z`.
pub fn check(state: &AppState, app_version: &str) -> Result<(), AppError> {
    let Some(req) = state.version_gate.required() else {
        return Ok(());
    };
    if parse_version(app_version).is_some_and(|v| v >= req.version) {
        return Ok(());
    }
    let url = releases_url(&state.config.client_release_repo);
    let have = if app_version.trim().is_empty() {
        "an older version".to_string()
    } else {
        format!("v{}", app_version.trim().trim_start_matches(['v', 'V']))
    };
    Err(AppError::UpgradeRequired {
        // Clients before this gate print the server's text verbatim inside
        // their own failure line, so the message has to stand on its own
        // and carry the link.
        message: format!(
            "Update required: online play needs Freeplay v{} (you have {have}). Download it from {url}",
            req.label
        ),
        latest_version: req.label,
        download_url: url,
    })
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    published_at: Option<DateTime<Utc>>,
}

/// Newest stable release that has been out for at least `grace`.
fn pick_required(releases: &[GhRelease], now: DateTime<Utc>, grace: Duration) -> Option<Required> {
    releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter(|r| r.published_at.is_some_and(|p| p + grace <= now))
        .filter_map(|r| {
            let version = parse_version(&r.tag_name)?;
            let label = r.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
            Some(Required { version, label })
        })
        .max_by_key(|r| r.version)
}

async fn fetch(state: &AppState) -> anyhow::Result<Vec<GhRelease>> {
    let url = format!(
        "https://api.github.com/repos/{}/releases?per_page=20",
        state.config.client_release_repo
    );
    let resp = state
        .http
        .get(&url)
        // GitHub rejects API requests without a User-Agent.
        .header("User-Agent", "freeplay-signaling-server")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.json().await?)
}

pub fn spawn(state: AppState) {
    if let Some(pin) = state.config.min_app_version.clone() {
        match parse_version(&pin) {
            Some(version) => state.version_gate.set(Some(Required {
                version,
                label: pin.trim().trim_start_matches(['v', 'V']).to_string(),
            })),
            None => tracing::error!("[version-gate] MIN_APP_VERSION {pin:?} is not X.Y.Z; gate open"),
        }
        return;
    }
    if state.config.client_release_repo.is_empty() {
        tracing::info!("[version-gate] CLIENT_RELEASE_REPO empty; gate disabled");
        return;
    }
    let grace = Duration::minutes(state.config.version_gate_grace_mins);
    tokio::spawn(async move {
        loop {
            match fetch(&state).await {
                // Keep the last good answer on failure rather than reopening
                // the gate for the length of a GitHub blip.
                Ok(releases) => match pick_required(&releases, Utc::now(), grace) {
                    Some(req) => state.version_gate.set(Some(req)),
                    None => tracing::warn!("[version-gate] no eligible release found"),
                },
                Err(e) => tracing::warn!("[version-gate] release fetch failed: {e:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(POLL_SECS)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(tag: &str, mins_ago: i64, now: DateTime<Utc>) -> GhRelease {
        GhRelease {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            published_at: Some(now - Duration::minutes(mins_ago)),
        }
    }

    #[test]
    fn parses_client_versions() {
        assert_eq!(parse_version("0.11.0"), Some((0, 11, 0)));
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_version("0.11.0-3-gabc123"), Some((0, 11, 0)));
        assert_eq!(parse_version("0.11"), Some((0, 11, 0)));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("dev"), None);
        // Numeric, not lexical: 0.10 is newer than 0.9.
        assert!(parse_version("0.10.0") > parse_version("0.9.1"));
    }

    #[test]
    fn a_release_inside_its_grace_window_is_not_required_yet() {
        let now = Utc::now();
        let releases = vec![rel("v0.12.0", 5, now), rel("v0.11.0", 3 * 24 * 60, now)];
        let req = pick_required(&releases, now, Duration::minutes(30)).unwrap();
        assert_eq!(req.label, "0.11.0");
        let req = pick_required(&releases, now, Duration::minutes(1)).unwrap();
        assert_eq!(req.label, "0.12.0");
    }

    #[test]
    fn drafts_and_prereleases_never_become_required() {
        let now = Utc::now();
        let mut pre = rel("v0.13.0", 999, now);
        pre.prerelease = true;
        let mut draft = rel("v0.14.0", 999, now);
        draft.draft = true;
        let releases = vec![pre, draft, rel("v0.11.0", 999, now)];
        assert_eq!(
            pick_required(&releases, now, Duration::zero()).unwrap().label,
            "0.11.0"
        );
    }
}
