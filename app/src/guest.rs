//! Guest mode of Agio Sync. A PC with no activation key is a guest of the Vault and may fetch prices a few
//! times a day. The Vault counts the fetches and enforces the limit; this module decides when the app may ask, and reads
//! what the Vault answers. A fetch is the download of new price data: a pass that finds nothing new uses none.

use agio_sync_core::api::ApiError;
use agio_sync_core::bridge::GuestAccess;
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

/// Wait between two automatic fetches of a guest. The two fetches of a day are spread over the day, so the first
/// automatic pass does not use both; "Sync now" may use whatever is left at any time. A linked account has no such
/// spacing: its window (two fetches an hour) is the Vault's rule, and the 30-minute automatic passes fit in it.
pub fn automatic_spacing() -> Duration {
    Duration::hours(12)
}

/// How long a guest waits when the Vault gives no time at all (an answer without `next_fetch_at` or `Retry-After`).
fn fallback_wait() -> Duration {
    Duration::minutes(30)
}

/// What the app remembers of a guest's access, from the last answer of the Vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestState {
    /// Fetches a guest gets in a rolling day, as the Vault says it in its answer; `None` when it does not say.
    pub fetches_limit: Option<u32>,
    /// Fetches left in the rolling day; `None` when the Vault does not say.
    pub fetches_left: Option<u32>,
    pub last_fetch_at: Option<DateTime<Utc>>,
    /// The time the Vault names for the next fetch, when it refused one.
    pub next_fetch_at: Option<DateTime<Utc>>,
    /// The length of the window of `fetches_limit`, in seconds, as the Vault says it.
    pub period_seconds: Option<u64>,
    /// A linked account (its window is the Vault's), not a guest. See `automatic_spacing`.
    pub account: bool,
}

/// What the main window shows of a guest: the fetches left and when the next automatic update may happen.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GuestView {
    pub fetches_left: Option<u32>,
    /// The fetches of a day, from the Vault; `None` until an answer has said it.
    pub fetches_total: Option<u32>,
    /// RFC 3339 (UTC) time of the next automatic update; `None` when an update may go now.
    pub next_update_utc: Option<String>,
}

fn parse_time(text: Option<&str>) -> Option<DateTime<Utc>> {
    text.and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

/// The fetch state of an access block: a guest or a linked account. `None` for an activation key (no fetch limit) and
/// for an answer without access.
pub fn state_from_access(access: Option<&GuestAccess>) -> Option<GuestState> {
    let access = access?;
    let account = match access.kind.as_str() {
        "guest" => false,
        "account" => true,
        _ => return None,
    };
    Some(GuestState {
        fetches_limit: access.fetches_limit,
        fetches_left: access.fetches_left,
        last_fetch_at: parse_time(access.last_fetch_at.as_deref()),
        next_fetch_at: parse_time(access.next_fetch_at.as_deref()),
        period_seconds: access.period_seconds,
        account,
    })
}

/// When the Vault refused a fetch: the time it names, else the `Retry-After` seconds from `now`, else a short wait.
pub fn limit_wait(
    now: DateTime<Utc>,
    next_fetch_at: Option<&str>,
    retry_after_secs: Option<u64>,
) -> DateTime<Utc> {
    if let Some(time) = parse_time(next_fetch_at) {
        return time;
    }
    match retry_after_secs.and_then(|secs| i64::try_from(secs).ok()) {
        Some(secs) => now + Duration::seconds(secs),
        None => now + fallback_wait(),
    }
}

/// The state after the Vault refused a fetch: none left, until the time of the refusal. The limit, its window and the
/// kind of licence are kept from the state before the refusal, since a refusal does not say them.
pub fn state_after_limit(
    now: DateTime<Utc>,
    err: &ApiError,
    previous: Option<&GuestState>,
) -> Option<GuestState> {
    match err {
        ApiError::GuestLimit {
            next_fetch_at,
            retry_after_secs,
            ..
        } => Some(GuestState {
            fetches_limit: previous.and_then(|state| state.fetches_limit),
            fetches_left: Some(0),
            last_fetch_at: None,
            next_fetch_at: Some(limit_wait(now, next_fetch_at.as_deref(), *retry_after_secs)),
            period_seconds: previous.and_then(|state| state.period_seconds),
            account: previous.is_some_and(|state| state.account),
        }),
        _ => None,
    }
}

/// When this guest may fetch next, if not now. The time the Vault names always holds. An automatic pass also waits
/// `automatic_spacing` after the last fetch. `None` means a pass may fetch now, and also when the app knows nothing.
pub fn wait_until(
    now: DateTime<Utc>,
    state: &GuestState,
    automatic: bool,
) -> Option<DateTime<Utc>> {
    if let Some(next) = state.next_fetch_at.filter(|next| *next > now) {
        return Some(next);
    }
    if automatic && !state.account {
        if let Some(due) = state.last_fetch_at.map(|last| last + automatic_spacing()) {
            if due > now {
                return Some(due);
            }
        }
    }
    None
}

impl GuestView {
    /// The view of a guest at `now`: the next automatic update is the wait of an automatic pass, if any.
    pub fn from_state(state: &GuestState, now: DateTime<Utc>) -> Self {
        Self {
            fetches_left: state.fetches_left,
            fetches_total: state.fetches_limit,
            next_update_utc: wait_until(now, state, true)
                .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state a guest had before a refusal: two fetches a day, one left.
    fn previous() -> GuestState {
        GuestState {
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some(at(8, 0)),
            next_fetch_at: None,
            period_seconds: Some(86_400),
            account: false,
        }
    }

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-23T{hour:02}:{minute:02}:00Z"))
            .expect("time")
            .with_timezone(&Utc)
    }

    fn access(kind: &str, fetches_left: Option<u32>, next: Option<&str>) -> GuestAccess {
        GuestAccess {
            plan: "free".to_owned(),
            kind: kind.to_owned(),
            fetches_limit: Some(2),
            fetches_left,
            last_fetch_at: Some("2026-12-23T08:00:00Z".to_owned()),
            next_fetch_at: next.map(str::to_owned),
            period_seconds: None,
        }
    }

    #[test]
    fn a_key_licence_is_not_a_guest_and_has_no_limit() {
        assert_eq!(state_from_access(Some(&access("key", None, None))), None);
        assert_eq!(state_from_access(None), None);
    }

    #[test]
    fn a_guest_answer_is_read_with_its_times() {
        let state = state_from_access(Some(&access(
            "guest",
            Some(1),
            Some("2026-12-24T08:00:00Z"),
        )))
        .expect("guest state");
        assert_eq!(state.fetches_limit, Some(2));
        assert_eq!(state.fetches_left, Some(1));
        assert_eq!(state.last_fetch_at, Some(at(8, 0)));
        assert_eq!(
            state.next_fetch_at,
            Some(
                DateTime::parse_from_rfc3339("2026-12-24T08:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
    }

    #[test]
    fn an_automatic_pass_waits_twelve_hours_after_the_last_fetch() {
        let state = GuestState {
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some(at(8, 0)),
            next_fetch_at: None,
            period_seconds: None,
            account: false,
        };
        assert_eq!(wait_until(at(9, 0), &state, true), Some(at(20, 0)));
        assert_eq!(wait_until(at(20, 0), &state, true), None);
    }

    #[test]
    fn a_linked_account_reads_its_hourly_window_and_is_not_spaced() {
        let state = state_from_access(Some(&GuestAccess {
            plan: "free".to_owned(),
            kind: "account".to_owned(),
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some("2026-12-23T08:00:00Z".to_owned()),
            next_fetch_at: None,
            period_seconds: Some(3600),
        }))
        .expect("account state");
        assert!(state.account);
        assert_eq!(state.period_seconds, Some(3600));
        assert_eq!(wait_until(at(8, 30), &state, true), None);
    }

    #[test]
    fn a_guest_answer_has_the_daily_window_and_the_spacing() {
        let state = state_from_access(Some(&GuestAccess {
            plan: "free".to_owned(),
            kind: "guest".to_owned(),
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some("2026-12-23T08:00:00Z".to_owned()),
            next_fetch_at: None,
            period_seconds: Some(86_400),
        }))
        .expect("guest state");
        assert!(!state.account);
        assert_eq!(state.period_seconds, Some(86_400));
        assert_eq!(wait_until(at(9, 0), &state, true), Some(at(20, 0)));
    }

    #[test]
    fn a_limit_keeps_the_account_kind_and_its_window() {
        let mut account = previous();
        account.account = true;
        account.period_seconds = Some(3600);
        let limit = ApiError::GuestLimit {
            code: "limit_reached".to_owned(),
            next_fetch_at: Some("2026-12-23T10:00:00Z".to_owned()),
            retry_after_secs: None,
        };
        let state = state_after_limit(at(9, 0), &limit, Some(&account)).expect("limit state");
        assert!(state.account);
        assert_eq!(state.period_seconds, Some(3600));
    }

    #[test]
    fn sync_now_is_not_spaced_and_may_use_the_remaining_fetch() {
        let state = GuestState {
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some(at(8, 0)),
            next_fetch_at: None,
            period_seconds: None,
            account: false,
        };
        assert_eq!(wait_until(at(9, 0), &state, false), None);
    }

    #[test]
    fn nothing_is_fetched_before_the_time_the_vault_names_even_for_sync_now() {
        let state = GuestState {
            fetches_limit: Some(2),
            fetches_left: Some(0),
            last_fetch_at: None,
            next_fetch_at: Some(at(23, 0)),
            period_seconds: None,
            account: false,
        };
        assert_eq!(wait_until(at(22, 0), &state, false), Some(at(23, 0)));
        assert_eq!(wait_until(at(23, 0), &state, false), None);
    }

    #[test]
    fn a_limit_answer_reads_the_named_time_or_the_retry_after_seconds() {
        let named = ApiError::GuestLimit {
            code: "guest_limit_reached".to_owned(),
            next_fetch_at: Some("2026-12-24T08:00:00Z".to_owned()),
            retry_after_secs: Some(60),
        };
        let state = state_after_limit(at(9, 0), &named, Some(&previous())).expect("limit state");
        assert_eq!(state.fetches_left, Some(0));
        assert_eq!(
            state.next_fetch_at,
            Some(
                DateTime::parse_from_rfc3339("2026-12-24T08:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );

        let retry_only = ApiError::GuestLimit {
            code: "guest_ip_limit_reached".to_owned(),
            next_fetch_at: None,
            retry_after_secs: Some(3600),
        };
        let state =
            state_after_limit(at(9, 0), &retry_only, Some(&previous())).expect("limit state");
        assert_eq!(state.next_fetch_at, Some(at(10, 0)));
    }

    #[test]
    fn a_failure_that_is_not_a_limit_leaves_the_guest_state_alone() {
        assert_eq!(
            state_after_limit(
                at(9, 0),
                &ApiError::Transport("timeout".to_owned()),
                Some(&previous())
            ),
            None
        );
    }

    /// The wording the main window and the welcome step use, in both languages. A key that is missing would show its
    /// name on screen, so each one is looked up in both locale files.
    #[test]
    fn the_guest_wording_exists_in_both_languages() {
        const KEYS: [&str; 6] = [
            "wizard.guest_limit",
            "guest.fetches_left",
            "guest.fetches_left_one",
            "guest.fetches_left_only",
            "guest.fetches_left_only_one",
            "guest.next_update",
        ];
        for (lang, raw) in [
            ("es", include_str!("../../ui/locales/es.json")),
            ("en", include_str!("../../ui/locales/en.json")),
        ] {
            let strings: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(raw).expect("locale parses");
            for key in KEYS {
                assert!(strings.contains_key(key), "{lang} lacks {key}");
            }
        }
    }

    #[test]
    fn the_view_shows_the_next_automatic_update() {
        let state = GuestState {
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some(at(8, 0)),
            next_fetch_at: None,
            period_seconds: None,
            account: false,
        };
        let view = GuestView::from_state(&state, at(9, 0));
        assert_eq!(view.fetches_left, Some(1));
        assert_eq!(view.fetches_total, Some(2));
        assert_eq!(
            view.next_update_utc.as_deref(),
            Some("2026-12-23T20:00:00Z")
        );
    }
}
