use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

use crate::state::{AppState, Provider};
use crate::usage::{self, UsageSnapshot};

/// Wakes the poll loop early for an immediate refresh (tray "Refresh now" / UI button).
pub struct RefreshSignal(pub Arc<Notify>);

const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How often the providers the widget isn't showing are polled, for their
/// status files and history.
const HIDDEN_POLL_INTERVAL_MS: i64 = 5 * 60_000;
/// A single failed poll usually self-heals by the next tick, so while good
/// data is on screen the error state is held back until this many polls in a
/// row have failed. With nothing good to show, an error surfaces immediately.
const ERROR_GRACE_POLLS: u32 = 3;
/// The fallback probe consumes quota, so even when enabled it never fires
/// more than once per this interval while the usage endpoint stays down.
const PROBE_MIN_INTERVAL_MS: i64 = 5 * 60_000;
/// Successive delays before retrying the usage endpoint after an HTTP 429 —
/// its per-account bucket stays exhausted if it keeps being hit every tick.
/// Other failures (network blips) retry at the normal poll interval.
const BACKOFF_STEPS_MS: [i64; 4] = [2 * 60_000, 4 * 60_000, 8 * 60_000, 15 * 60_000];
const OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_BETA: &str = "oauth-2025-04-20";

/// Delay before the `n`th consecutive rate-limited attempt is retried, plus
/// up to 30s of clock-derived jitter so the app doesn't stay synchronized
/// with other pollers of the same account (Claude Code polls this too).
fn backoff_ms(consecutive_429s: u32, now_ms: i64) -> i64 {
    let idx = (consecutive_429s.saturating_sub(1) as usize).min(BACKOFF_STEPS_MS.len() - 1);
    BACKOFF_STEPS_MS[idx] + now_ms % 30_000
}

pub fn spawn(app: AppHandle) {
    let notify = app.state::<RefreshSignal>().0.clone();
    tauri::async_runtime::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("tokometer/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("failed to build http client");
        let mut last_probe_ms: i64 = 0;
        let mut consecutive_failures: u32 = 0;
        let mut claude_backoff = ClaudeBackoff::default();
        let mut last_revision = u64::MAX;
        // Separate from Claude's schedule: manual refresh and provider switching
        // must not bypass a Codex server cooldown for the same account.
        let mut codex_cooldown: CodexCooldown = None;
        let mut next_hidden_ms: i64 = 0;
        let mut refreshed = false;
        crate::status_file::remove_misnamed(&app);
        loop {
            // Provider visibility reflects local use, independent of API health.
            publish_availability(&app, Provider::Claude, crate::credentials::is_present());
            publish_availability(&app, Provider::Codex, crate::codex::is_present());
            let (provider, revision, probe_enabled) = {
                let state = app.state::<AppState>();
                let s = state.0.lock().unwrap();
                (s.provider, s.provider_revision, s.probe_fallback)
            };
            let now = usage::now_ms();
            let switched = revision != last_revision;
            claude_backoff.wake(provider, switched, std::mem::take(&mut refreshed));
            if switched {
                if last_revision != u64::MAX {
                    // The provider now hidden was on screen until this switch.
                    next_hidden_ms = now + HIDDEN_POLL_INTERVAL_MS;
                }
                last_revision = revision;
                consecutive_failures = 0;
            }
            let try_oauth = claude_backoff.due(now);
            let outcome = match provider {
                Provider::Claude => {
                    let probe_allowed =
                        probe_enabled && now - last_probe_ms >= PROBE_MIN_INTERVAL_MS;
                    poll_once(&client, try_oauth, probe_allowed).await
                }
                Provider::Codex => {
                    match poll_codex(&client, &mut codex_cooldown).await {
                        Some(result) => {
                            let mut outcome = PollOutcome::done(result.snapshot, false, false);
                            outcome.transient = result.transient;
                            outcome
                        }
                        None => {
                            // Switching back clears last_usage. Show the pause instead of
                            // leaving the widget stuck on "Loading" until the next request.
                            let snapshot =
                                codex_cooldown.as_ref().and_then(|(scope, deadline, _)| {
                                    let state = app.state::<AppState>();
                                    let s = state.0.lock().unwrap();
                                    if s.last_usage
                                        .as_ref()
                                        .is_some_and(|last| &last.scope == scope)
                                    {
                                        return None;
                                    }
                                    let mut paused = crate::codex::error(
                                        "Codex usage paused — waiting before retrying".into(),
                                        Some(scope),
                                    );
                                    paused.retry_at = Some(*deadline);
                                    Some(paused)
                                });
                            PollOutcome {
                                snapshot,
                                probed: false,
                                oauth_rate_limited: false,
                                transient: false,
                            }
                        }
                    }
                }
            };
            // A provider change invalidates the result; keep any account-specific Codex cooldown.
            if !app
                .state::<AppState>()
                .0
                .lock()
                .unwrap()
                .accepts_poll(provider, revision)
            {
                continue;
            }
            if outcome.probed {
                last_probe_ms = usage::now_ms();
            }
            if try_oauth && provider == Provider::Claude {
                claude_backoff.record(outcome.oauth_rate_limited, usage::now_ms());
            }
            if let Some(mut snapshot) = outcome.snapshot {
                let (status, recorded) = {
                    let state = app.state::<AppState>();
                    let mut s = state.0.lock().unwrap();
                    if !s.accepts_poll(provider, revision) {
                        continue;
                    }
                    let same_account = s
                        .last_usage
                        .as_ref()
                        .filter(|p| p.scope == snapshot.scope && p.provider == snapshot.provider);
                    if same_account.is_none() {
                        consecutive_failures = 0;
                    }
                    if snapshot.status == "ok" {
                        consecutive_failures = 0;
                    } else {
                        consecutive_failures += 1;
                    }
                    let hold_error = snapshot.status != "ok"
                        && consecutive_failures < ERROR_GRACE_POLLS
                        && same_account.is_some_and(|p| p.status == "ok")
                        // Authentication errors should immediately give actionable guidance.
                        && provider == Provider::Claude;
                    if hold_error {
                        (None, false)
                    } else {
                        if let Some(previous) = same_account {
                            retain_previous(&mut snapshot, previous);
                            snapshot.recovering =
                                codex_grace(&snapshot, outcome.transient, consecutive_failures);
                        }
                        s.last_usage = Some(snapshot.clone());
                        let (status, recorded) = record(&app, &snapshot);
                        let _ = app.emit("usage://update", &snapshot);
                        (Some(status), recorded)
                    }
                };
                if let Some(status) = status {
                    crate::state::save(&app);
                    crate::status_file::write(&app, &status);
                    if recorded {
                        crate::history::save(&app);
                    }
                    // Render the current state, in case a provider switch happened after publication.
                    crate::tray::refresh(&app);
                }
            }
            let mut hidden = app
                .state::<AppState>()
                .0
                .lock()
                .unwrap()
                .background_providers();
            for unchecked in Provider::ALL {
                if unchecked != provider && !hidden.contains(&unchecked) {
                    crate::status_file::remove(&app, unchecked);
                }
            }
            let now = usage::now_ms();
            if hidden.is_empty() {
                next_hidden_ms = 0;
            } else if now >= next_hidden_ms {
                next_hidden_ms = now + HIDDEN_POLL_INTERVAL_MS;
            } else {
                hidden.clear();
            }
            refreshed = wait_or_refresh(&notify, async {
                for hidden in hidden {
                    poll_hidden(
                        &app,
                        &client,
                        hidden,
                        &mut claude_backoff,
                        &mut codex_cooldown,
                    )
                    .await;
                }
            })
            .await;
        }
    });
}

/// Retry schedule for Claude's usage endpoint.
#[derive(Default)]
struct ClaudeBackoff {
    rate_limited_polls: u32,
    next_oauth_ms: i64,
}

impl ClaudeBackoff {
    /// Switching to Claude, or refreshing while it is shown, retries at once.
    /// While Codex is shown, Claude's schedule stands.
    fn wake(&mut self, shown: Provider, switched: bool, refreshed: bool) {
        if shown != Provider::Claude {
            return;
        }
        if switched {
            *self = Self::default();
        } else if refreshed {
            self.next_oauth_ms = 0;
        }
    }

    fn due(&self, now: i64) -> bool {
        now >= self.next_oauth_ms
    }

    fn record(&mut self, rate_limited: bool, now: i64) {
        if rate_limited {
            self.rate_limited_polls += 1;
            self.next_oauth_ms = now + backoff_ms(self.rate_limited_polls, now);
        } else {
            *self = Self::default();
        }
    }
}

/// The Codex account that must not be polled, until when (epoch ms), and its
/// consecutive rate-limited polls.
type CodexCooldown = Option<(String, i64, u32)>;

/// Polls Codex and keeps its cooldown; `None` while that is running.
async fn poll_codex(
    client: &reqwest::Client,
    cooldown: &mut CodexCooldown,
) -> Option<crate::codex::PollResult> {
    let paused = cooldown
        .as_ref()
        .map(|(scope, at, _)| (scope.as_str(), *at));
    let mut result = crate::codex::poll(client, paused).await?;
    let same_account = cooldown
        .as_ref()
        .filter(|(scope, _, _)| scope == &result.snapshot.scope);
    if result.rate_limited {
        let count = same_account.map_or(0, |(_, _, n)| *n).saturating_add(1);
        let deadline = codex_retry_deadline(count, usage::now_ms(), result.snapshot.retry_at);
        result.snapshot.retry_at = Some(deadline);
        *cooldown = Some((result.snapshot.scope.clone(), deadline, count));
    } else if let Some(deadline) = result.snapshot.retry_at {
        *cooldown = Some((result.snapshot.scope.clone(), deadline, 0));
    } else if same_account.is_some() {
        *cooldown = None;
    }
    Some(result)
}

/// Polls the provider the widget isn't showing, for its status file and
/// history. Never uses Claude's quota-consuming probe. A failure changes
/// nothing: readers go by the age of the last reading.
async fn poll_hidden(
    app: &AppHandle,
    client: &reqwest::Client,
    provider: Provider,
    claude_backoff: &mut ClaudeBackoff,
    codex_cooldown: &mut CodexCooldown,
) {
    let snapshot = match provider {
        Provider::Claude => {
            if !claude_backoff.due(usage::now_ms()) {
                return;
            }
            let outcome = poll_once(client, true, false).await;
            claude_backoff.record(outcome.oauth_rate_limited, usage::now_ms());
            outcome.snapshot
        }
        Provider::Codex => poll_codex(client, codex_cooldown)
            .await
            .map(|result| result.snapshot),
    };
    let Some(snapshot) = snapshot.filter(|s| s.status == "ok") else {
        return;
    };
    let (status, recorded) = record(app, &snapshot);
    crate::status_file::write(app, &status);
    if recorded {
        crate::history::save(app);
    }
}

/// Adds a reading to the history; its status file, and whether it was added.
fn record(app: &AppHandle, snapshot: &UsageSnapshot) -> (crate::status_file::StatusFile, bool) {
    let log = app.state::<crate::history::HistoryLog>();
    let mut samples = log.0.lock().unwrap();
    let now = usage::now_ms();
    let recorded = crate::history::record(&mut samples, snapshot, now);
    (crate::status_file::build(snapshot, &samples, now), recorded)
}

fn publish_availability(app: &AppHandle, provider: Provider, available: bool) {
    let updated = {
        let state = app.state::<AppState>();
        let mut s = state.0.lock().unwrap();
        s.available_providers
            .update(provider, available)
            .then(|| (s.layout, s.effective_scale()))
    };
    if let Some((layout, scale)) = updated {
        crate::commands::resize_main(app, layout, scale);
        crate::tray::emit_state(app);
    }
}

/// Stale values survive failures/restarts, but never cross account or provider boundaries.
fn retain_previous(snapshot: &mut UsageSnapshot, previous: &UsageSnapshot) {
    if snapshot.provider != previous.provider || snapshot.scope != previous.scope {
        return;
    }
    if snapshot.status == "ok" {
        usage::carry_missing_windows(snapshot, previous);
    } else {
        snapshot.last_success_at = if previous.status == "ok" {
            Some(previous.fetched_at)
        } else {
            previous.last_success_at
        };
        snapshot.windows = previous
            .windows
            .iter()
            .cloned()
            .map(|mut w| {
                w.stale = true;
                w
            })
            .collect();
    }
}

fn codex_retry_deadline(count: u32, now: i64, server: Option<i64>) -> i64 {
    now.saturating_add(backoff_ms(count, now))
        .max(server.unwrap_or(now))
}

fn codex_grace(snapshot: &UsageSnapshot, transient: bool, failures: u32) -> bool {
    snapshot.provider == Provider::Codex
        && snapshot.status != "ok"
        && transient
        && snapshot.retry_at.is_none()
        && failures < ERROR_GRACE_POLLS
        && !snapshot.windows.is_empty()
        && snapshot
            .last_success_at
            .is_some_and(|at| usage::now_ms().saturating_sub(at) < 5 * 60_000)
}

/// Sleep one poll interval while `hidden_poll` runs; returns true when woken
/// early by a manual refresh or a provider switch. The end of the sleep drops
/// an unfinished `hidden_poll`, so it never delays the provider shown. Codex
/// still honors its account cooldown when woken early.
async fn wait_or_refresh(notify: &Notify, hidden_poll: impl Future<Output = ()>) -> bool {
    let wait = tokio::time::timeout(POLL_INTERVAL, notify.notified());
    tokio::pin!(wait);
    tokio::select! {
        biased;
        woken = &mut wait => woken.is_ok(),
        () = hidden_poll => wait.await.is_ok(),
    }
}

enum OauthError {
    RateLimited(String),
    Other(String),
}

struct PollOutcome {
    /// `None` when neither request was due this tick.
    snapshot: Option<UsageSnapshot>,
    /// Whether the (quota-consuming) messages probe was attempted,
    /// so the loop can rate-limit it.
    probed: bool,
    /// Whether the usage endpoint answered HTTP 429, so the loop can back off.
    oauth_rate_limited: bool,
    transient: bool,
}

impl PollOutcome {
    fn done(snapshot: UsageSnapshot, probed: bool, oauth_rate_limited: bool) -> Self {
        Self {
            snapshot: Some(snapshot),
            probed,
            oauth_rate_limited,
            transient: false,
        }
    }
}

async fn poll_once(client: &reqwest::Client, try_oauth: bool, probe_allowed: bool) -> PollOutcome {
    let creds = match crate::credentials::read() {
        Ok(c) => c,
        Err(e) => return PollOutcome::done(UsageSnapshot::error(e), false, false),
    };
    let mut rate_limited = false;
    let oauth_err = if try_oauth {
        match fetch_oauth(client, &creds.token).await {
            Ok(snapshot) => return PollOutcome::done(snapshot, false, false),
            Err(OauthError::RateLimited(msg)) => {
                rate_limited = true;
                msg
            }
            Err(OauthError::Other(msg)) => msg,
        }
    } else {
        "oauth usage: backing off after HTTP 429".into()
    };
    if probe_allowed {
        let snapshot = match fetch_messages(client, &creds.token).await {
            Ok(snapshot) => snapshot,
            // Only blame the token once the request has actually failed —
            // Claude Code refreshes it in the background, so a stale
            // `expiresAt` usually resolves itself by the next poll.
            Err(_) if creds.looks_expired() => UsageSnapshot::error(
                "token expired — open Claude Code to refresh it, or run `claude login`".into(),
            ),
            Err(probe_err) => UsageSnapshot::error(format!("{oauth_err}; fallback: {probe_err}")),
        };
        return PollOutcome::done(snapshot, true, rate_limited);
    }
    if !try_oauth {
        return PollOutcome {
            snapshot: None,
            probed: false,
            oauth_rate_limited: false,
            transient: false,
        };
    }
    // A 429 says nothing about the token, so don't surface expiry over it.
    let snapshot = if creds.looks_expired() && !rate_limited {
        UsageSnapshot::error(
            "token expired — open Claude Code to refresh it, or run `claude login`".into(),
        )
    } else {
        UsageSnapshot::error(oauth_err)
    };
    PollOutcome::done(snapshot, false, rate_limited)
}

/// Primary: the OAuth usage endpoint — free, no tokens consumed.
async fn fetch_oauth(client: &reqwest::Client, token: &str) -> Result<UsageSnapshot, OauthError> {
    let resp = client
        .get(OAUTH_USAGE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", ANTHROPIC_BETA)
        .send()
        .await
        .map_err(|e| OauthError::Other(format!("oauth usage: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(OauthError::RateLimited(format!(
            "oauth usage: HTTP {status}"
        )));
    }
    if !status.is_success() {
        return Err(OauthError::Other(format!("oauth usage: HTTP {status}")));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| OauthError::Other(format!("oauth usage body: {e}")))?;
    usage::from_oauth_body(&body)
        .ok_or_else(|| OauthError::Other("oauth usage: unexpected body shape".into()))
}

/// Fallback: minimal 1-token probe, reading the rate-limit response headers
/// (exactly what Clawdmeter's daemon does). Only used when the usage endpoint
/// fails, and can be disabled — it spends a sliver of the quota it measures.
async fn fetch_messages(client: &reqwest::Client, token: &str) -> Result<UsageSnapshot, String> {
    let payload = serde_json::json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let resp = client
        .post(MESSAGES_URL)
        .bearer_auth(token)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", ANTHROPIC_BETA)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("messages probe: {e}"))?;
    // Rate-limit headers are present even on 429 — parse regardless of status.
    usage::from_ratelimit_headers(resp.headers()).ok_or_else(|| {
        format!(
            "messages probe: no ratelimit headers (HTTP {})",
            resp.status()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_waits_longer_after_each_rate_limit_until_one_poll_is_not_limited() {
        let mut backoff = ClaudeBackoff::default();
        assert!(backoff.due(0));
        backoff.record(true, 0);
        assert!(!backoff.due(BACKOFF_STEPS_MS[0] - 1));
        assert!(backoff.due(BACKOFF_STEPS_MS[0]));
        backoff.record(true, 0);
        assert!(!backoff.due(BACKOFF_STEPS_MS[1] - 1));
        backoff.record(false, 0);
        assert!(backoff.due(0));
        backoff.record(true, 0);
        assert!(backoff.due(BACKOFF_STEPS_MS[0]));
    }

    #[test]
    fn claude_backoff_is_only_cut_short_while_claude_is_shown() {
        let limited = || {
            let mut backoff = ClaudeBackoff::default();
            backoff.record(true, 0);
            backoff.record(true, 0);
            backoff
        };
        let mut backoff = limited();
        backoff.wake(Provider::Codex, true, true);
        backoff.wake(Provider::Codex, false, true);
        backoff.wake(Provider::Claude, false, false);
        assert!(!backoff.due(BACKOFF_STEPS_MS[1] - 1));

        backoff.wake(Provider::Claude, false, true);
        assert!(backoff.due(0));
        assert_eq!(backoff.rate_limited_polls, 2);

        let mut backoff = limited();
        backoff.wake(Provider::Claude, true, true);
        assert!(backoff.due(0));
        assert_eq!(backoff.rate_limited_polls, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hidden_poll_never_changes_the_interval() {
        let notify = Notify::new();
        for secs in [0, 40, 90] {
            let start = tokio::time::Instant::now();
            let hidden = tokio::time::sleep(Duration::from_secs(secs));
            assert!(!wait_or_refresh(&notify, hidden).await);
            let waited = start.elapsed();
            assert!(
                waited >= POLL_INTERVAL && waited < POLL_INTERVAL + Duration::from_secs(1),
                "{secs}s poll: waited {waited:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_interrupts_a_hidden_poll_and_the_sleep_after_it() {
        for hidden_secs in [5, 30] {
            let notify = Notify::new();
            let start = tokio::time::Instant::now();
            let (woken, ()) = tokio::join!(
                wait_or_refresh(
                    &notify,
                    tokio::time::sleep(Duration::from_secs(hidden_secs))
                ),
                async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    notify.notify_one();
                }
            );
            assert!(woken);
            assert!(start.elapsed() < Duration::from_secs(11));
        }
    }

    #[test]
    fn failures_preserve_only_the_same_accounts_windows_and_never_record_them() {
        let mut previous = UsageSnapshot::ok(
            "codex-oauth",
            vec![usage::LimitWindow {
                id: usage::ID_SESSION.into(),
                label: "5h".into(),
                utilization: 21.0,
                reset_at: Some(1789170838),
                stale: false,
                window_seconds: Some(18000),
            }],
        );
        previous.provider = Provider::Codex;
        previous.scope = "codex:a".into();
        let mut failed = crate::codex::error("expired".into(), Some("codex:a"));
        retain_previous(&mut failed, &previous);
        assert_eq!(failed.windows[0].utilization, 21.0);
        assert!(failed.windows[0].stale);
        assert!(!crate::history::record(
            &mut Vec::new(),
            &failed,
            usage::now_ms()
        ));
        let restored: UsageSnapshot =
            serde_json::from_str(&serde_json::to_string(&failed).unwrap()).unwrap();
        let mut again = crate::codex::error("expired".into(), Some("codex:a"));
        retain_previous(&mut again, &restored);
        assert_eq!(again.windows.len(), 1);
        assert_eq!(again.last_success_at, Some(previous.fetched_at));
        assert_eq!(restored.last_success_at, Some(previous.fetched_at));
        let mut other = crate::codex::error("expired".into(), Some("codex:b"));
        retain_previous(&mut other, &previous);
        assert!(other.windows.is_empty());
        assert!(other.last_success_at.is_none());
        let mut claude = UsageSnapshot::error("offline".into());
        retain_previous(&mut claude, &previous);
        assert!(claude.windows.is_empty());
    }

    #[test]
    fn codex_grace_requires_recent_same_account_data_and_only_transient_failures() {
        let mut snapshot = crate::codex::error("temporary".into(), Some("codex:a"));
        snapshot.last_success_at = Some(usage::now_ms());
        // No reading to display means errors must surface immediately.
        assert!(!codex_grace(&snapshot, true, 1));
        snapshot.windows.push(usage::LimitWindow {
            id: usage::ID_SESSION.into(),
            label: "5h".into(),
            utilization: 21.0,
            reset_at: None,
            stale: true,
            window_seconds: Some(18000),
        });
        assert!(codex_grace(&snapshot, true, 1));
        assert!(codex_grace(&snapshot, true, 2));
        assert!(!codex_grace(&snapshot, true, 3));
        assert!(!codex_grace(&snapshot, false, 1)); // auth / malformed data
        snapshot.retry_at = Some(usage::now_ms() + 60_000);
        assert!(!codex_grace(&snapshot, true, 1)); // server-requested pause
        snapshot.retry_at = None;
        snapshot.last_success_at = Some(usage::now_ms() - 5 * 60_000);
        assert!(!codex_grace(&snapshot, true, 1));
        snapshot.last_success_at = None; // old saved error has no known age
        assert!(!codex_grace(&snapshot, true, 1));
    }

    #[test]
    fn codex_backoff_never_shortens_a_server_requested_pause() {
        assert_eq!(codex_retry_deadline(1, 30_000, Some(900_000)), 900_000);
        assert_eq!(codex_retry_deadline(1, 30_000, Some(31_000)), 150_000);
        assert_eq!(codex_retry_deadline(1, 30_000, None), 150_000);
    }

    #[test]
    fn backoff_doubles_then_caps() {
        // Jitter is now_ms % 30_000; a multiple of 30s makes it zero.
        let now = 30_000;
        assert_eq!(backoff_ms(1, now), 2 * 60_000);
        assert_eq!(backoff_ms(2, now), 4 * 60_000);
        assert_eq!(backoff_ms(3, now), 8 * 60_000);
        assert_eq!(backoff_ms(4, now), 15 * 60_000);
        assert_eq!(backoff_ms(99, now), 15 * 60_000);
    }

    #[test]
    fn backoff_jitter_stays_under_thirty_seconds() {
        for now in [0, 1, 12_345, 29_999, 61_234] {
            let d = backoff_ms(1, now);
            assert!((2 * 60_000..2 * 60_000 + 30_000).contains(&d), "delay {d}");
        }
    }

    #[test]
    fn backoff_handles_zero_count() {
        // Defensive: a zero count (never happens in the loop) uses the first step.
        assert_eq!(backoff_ms(0, 0), 2 * 60_000);
    }
}
