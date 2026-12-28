//! Linking this PC to a player's account, from the window's sign-in. The PC asks the Vault for a code, opens the account
//! page with it in the default browser, and follows the code on its own thread until the browser confirms it, the code
//! expires, or the player cancels. That thread asks at the interval the Vault gives, with one request at a time, and it
//! keeps going while the window is hidden. The window only reads the state; it never asks the Vault itself.

use crate::{activation, background, endpoint, guest, update, AppState};
use agio_sync_core::api::ApiError;
use agio_sync_core::bridge::GuestAccess;
use agio_sync_core::config::SecretToken;
use agio_sync_core::link::{LinkClient, LinkState as VaultLinkState, UnlinkOutcome};
use agio_sync_core::logging::{Logger, TraceContext};
use serde::Serialize;
use serde_json::json;
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// The public account page. The address is built from these constants only: the Vault's answer never names the page
/// that is opened.
const ACCOUNT_ORIGIN: &str = "https://agioah.com";
const ACCOUNT_PATH: &str = "/account";
/// The longest a poll thread sleeps before it checks again whether it is still the current one (cancel or a new code).
const SLEEP_STEP: Duration = Duration::from_millis(250);
/// Failed polls in a row that end the sign in as offline. One failed answer is retried at the next interval.
const MAX_POLL_FAILURES: u32 = 3;
/// The longest code the app accepts from the Vault; the real codes are nine characters.
const MAX_CODE_LENGTH: usize = 32;
/// The event the main window listens to: this PC's link changed on the Vault's answer, so the window reads it again.
pub const LINK_CHANGED_EVENT: &str = "link-changed";

/// Where the sign in stands, as the window needs it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    /// No sign in is running and none has ended since the last start.
    #[default]
    Idle,
    /// A code is waiting for the browser.
    Waiting,
    /// The browser confirmed the code: this PC is linked.
    Linked,
    /// The code ran out or was never confirmed.
    Expired,
    /// The Vault refused the link: the account has its two PCs already.
    MaxDevices,
    /// The Vault could not be reached (transport/network failure).
    Offline,
    /// The Vault answered with a non-transport error (such as 404 or 5xx).
    ServiceError,
}

/// The sign in of this run. `generation` changes with every start and cancel: a poll thread whose number is no longer
/// the current one stops without a word.
#[derive(Debug, Default)]
pub struct LinkMemory {
    phase: Phase,
    code: Option<String>,
    deadline: Option<Instant>,
    generation: u64,
}

impl LinkMemory {
    /// Starts waiting for `code`. Returns the generation of the new poll thread.
    pub fn begin(&mut self, code: String, deadline: Instant) -> u64 {
        self.generation += 1;
        self.phase = Phase::Waiting;
        self.code = Some(code);
        self.deadline = Some(deadline);
        self.generation
    }

    /// Ends the current sign in in `phase` (`Idle` when the player cancelled or the account was unlinked, a refusal
    /// otherwise). Any poll thread of it stops.
    pub fn end_with(&mut self, phase: Phase) {
        self.generation += 1;
        self.phase = phase;
        self.code = None;
        self.deadline = None;
    }

    /// Sets the result of the sign in `generation`. A result for an older generation is dropped, and so is one for a
    /// sign in that is no longer waiting. Returns whether it was set.
    pub fn finish(&mut self, generation: u64, phase: Phase) -> bool {
        if generation != self.generation || self.phase != Phase::Waiting {
            return false;
        }
        self.phase = phase;
        self.code = None;
        self.deadline = None;
        true
    }

    pub fn is_current(&self, generation: u64) -> bool {
        generation == self.generation && self.phase == Phase::Waiting
    }

    /// The phase as the window reads it at `now`: a code past its deadline is expired even before the thread says so.
    pub fn effective(&self, now: Instant) -> Phase {
        match self.deadline {
            Some(deadline) if self.phase == Phase::Waiting && now >= deadline => Phase::Expired,
            _ => self.phase,
        }
    }
}

/// What the link needs while the app runs: its memory, and the gate that keeps one request to the Vault at a time.
#[derive(Default)]
pub struct LinkShared {
    memory: Mutex<LinkMemory>,
    poll_gate: Mutex<()>,
    /// Held for the whole of a start, so a second click while one runs is refused instead of starting a second code.
    start_gate: Mutex<()>,
}

/// The start gate, or `None` when another start holds it. A poisoned gate is taken again: it guards no data.
fn take_start_gate(gate: &Mutex<()>) -> Option<MutexGuard<'_, ()>> {
    match gate.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Runs `f` on the sign in memory. The lock is held only for `f`: the Vault is never asked while it is held.
fn with_memory<T>(app: &AppHandle, f: impl FnOnce(&mut LinkMemory) -> T) -> T {
    let state = app.state::<AppState>();
    let mut memory = state
        .link
        .memory
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    f(&mut memory)
}

fn logger_of(app: &AppHandle) -> Logger {
    app.state::<AppState>().logger.clone()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The account page, with the code when there is one. Only the constant origin and the code's characters are used.
pub fn account_url(code: Option<&str>) -> String {
    match code {
        Some(code) => format!("{ACCOUNT_ORIGIN}{ACCOUNT_PATH}?link={code}"),
        None => format!("{ACCOUNT_ORIGIN}{ACCOUNT_PATH}"),
    }
}

/// A code the app can put in an address: letters, digits and dashes only.
pub fn is_link_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_CODE_LENGTH
        && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The name of a phase in the answer of `poll_link_status`. The window handles `pending`, `linked`, `expired`,
/// `max_devices_reached` and `offline`; anything else is ignored there.
fn poll_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Idle => "idle",
        Phase::Waiting => "pending",
        Phase::Linked => "linked",
        Phase::Expired => "expired",
        Phase::MaxDevices => "max_devices_reached",
        Phase::Offline => "offline",
        Phase::ServiceError => "service_error",
    }
}

/// The `link_state` of `get_account_status`, which the window turns into its sign-in screens.
fn link_state_name(phase: Phase) -> Option<&'static str> {
    match phase {
        Phase::Idle | Phase::Linked => None,
        Phase::Waiting => Some("waiting"),
        Phase::Expired => Some("expired"),
        Phase::MaxDevices => Some("max_devices"),
        Phase::Offline => Some("offline"),
        Phase::ServiceError => Some("service_error"),
    }
}

/// Opens `url` in the default browser. Only an https address is opened, and the shell picks the browser the player
/// set in Windows. The address is never logged.
fn open_in_browser(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("only an https address is opened".to_owned());
    }
    shell_open(url)
}

/// `ShellExecuteW` with the verb `open`: the default browser gets the address as its only argument. No window owner, no
/// parameters and no working folder are passed, and no folder window opens.
#[cfg(windows)]
fn shell_open(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb = wide("open");
    let file = wide(url);
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that live for the call. The other pointers are null, which
    // the function accepts: no owner window, no parameters, no working folder.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // A value above 32 means the shell started the action; anything else is an error code.
    let code = result as usize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("the shell did not open the address (code {code})"))
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(not(windows))]
fn shell_open(_url: &str) -> Result<(), String> {
    Err("opening the browser is only supported on Windows".to_owned())
}

/// The client for this PC's token, or the reason there is none. The token never reaches the log.
fn client_for(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
) -> Result<LinkClient, String> {
    let token = activation::load_token(app).ok_or_else(|| {
        logger.warn("link", "link_without_token", trace, 0, json!({}));
        "this PC has no token".to_owned()
    })?;
    let machine_id = activation::load_or_create_machine_id(app)?;
    let base = endpoint::server_url().map_err(|err| err.to_string())?;
    let secret = SecretToken::new(token).map_err(|err| err.to_string())?;
    LinkClient::new(base, secret, machine_id).map_err(|err| err.to_string())
}

/// The answer of `start_link`. `error` is set when the Vault refused the link for a reason the window shows; a refusal
/// the window cannot show is an error of the command instead.
#[derive(Debug, Clone, Serialize)]
pub struct StartOut {
    pub code: Option<String>,
    pub expires_in: Option<u64>,
    pub poll_seconds: Option<u64>,
    /// A refusal the window shows with a screen of its own (see `start_refusal` and `registration_refusal`).
    pub error: Option<&'static str>,
    /// Whether the default browser opened with the code. When it did not, the window offers to open it again.
    pub browser_opened: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkStatusOut {
    pub state: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccessOut {
    pub fetches_limit: Option<u32>,
    pub fetches_left: Option<u32>,
    pub last_fetch_at: Option<String>,
    pub next_fetch_at: Option<String>,
    pub period_seconds: Option<u64>,
}

/// What the window shows of the licence of this PC.
#[derive(Debug, Clone, Serialize)]
pub struct AccountStatusOut {
    /// `account`, `guest` or `license`.
    pub kind: &'static str,
    pub access: Option<AccessOut>,
    pub link_state: Option<&'static str>,
    pub link_code: Option<String>,
}

fn rfc3339(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn access_out(state: &guest::GuestState) -> AccessOut {
    AccessOut {
        fetches_limit: state.fetches_limit,
        fetches_left: state.fetches_left,
        last_fetch_at: state.last_fetch_at.map(rfc3339),
        next_fetch_at: state.next_fetch_at.map(rfc3339),
        period_seconds: state.period_seconds,
    }
}

/// Starts a sign in: registers this PC as a guest when it has no token yet, asks the Vault for a code, opens the
/// account page with it, and starts the poll thread. Only one start runs at a time; a start while another runs is
/// refused with `busy`, so a double click makes one link.
#[tauri::command]
pub async fn start_link(app: AppHandle) -> Result<StartOut, String> {
    tauri::async_runtime::spawn_blocking(move || start_blocking(&app))
        .await
        .map_err(|err| err.to_string())?
}

/// Whether a `start` error means the stored device token was rejected (401) and should trigger guest re-registration.
fn should_recover_unauthorized(err: &ApiError) -> bool {
    matches!(err, ApiError::Unauthorized { .. })
}

/// Whether `err` is an actual network/transport failure (as opposed to an HTTP response like 404/5xx).
fn is_transport_error(err: &ApiError) -> bool {
    matches!(err, ApiError::Transport(_))
}

/// The refusals of the Vault's start that the window shows with a screen of their own: the account has its two PCs,
/// this PC already has a key, the Vault asks it to wait a minute, or a non-transport HTTP/service error. Only an actual
/// transport failure returns `None` (routing to the offline screen).
fn start_refusal(err: &ApiError) -> Option<&'static str> {
    if should_recover_unauthorized(err) {
        return Some("unauthorized");
    }
    if let Some(code) = err.error_code() {
        match code {
            "max_devices_reached" => return Some("max_devices_reached"),
            "has_key" => return Some("has_key"),
            "rate_limited" => return Some("rate_limited"),
            _ => {}
        }
    }
    if is_transport_error(err) {
        None
    } else {
        Some("service_error")
    }
}

/// The refusals of this PC's registration that the window shows with a screen of their own: the guest limit of the PC
/// or of its address, a build the Vault no longer accepts, a rate limit, a 4xx refusal, or a non-transport HTTP/service
/// error. Only an actual transport failure returns `None` (routing to the offline screen).
fn registration_refusal(err: &ApiError) -> Option<&'static str> {
    match err {
        ApiError::GuestLimit { .. } => Some("guest_limit"),
        ApiError::UpdateRequired { .. } => Some("update_required"),
        ApiError::HttpStatus { status: 429, .. } => Some("rate_limited"),
        ApiError::HttpStatus { status, .. } if (400..500).contains(status) => Some("refused"),
        ApiError::Transport(_) => None,
        _ => Some("service_error"),
    }
}

fn start_blocking(app: &AppHandle) -> Result<StartOut, String> {
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let state = app.state::<AppState>();
    let Some(_start) = take_start_gate(&state.link.start_gate) else {
        logger.info(
            "link",
            "link_start_ignored",
            &trace,
            0,
            json!({ "reason": "busy" }),
        );
        return Err("busy".to_owned());
    };
    let started = Instant::now();
    logger.info("link", "link_start_requested", &trace, 0, json!({}));
    // A PC with no token registers as a guest first: the same registration as the sync pass, under the same gate, so
    // the two never register twice. A key device keeps its token, and the Vault answers the start for it.
    match activation::ensure_guest_token(app, &logger) {
        Ok(access) => {
            if let Some(access) = access {
                background::set_guest(app, guest::state_from_access(Some(&access)));
            }
        }
        Err(err) => {
            return match registration_refusal(&err) {
                Some(refusal) => Ok(registration_refused(
                    app, &logger, &trace, started, refusal, &err,
                )),
                None => start_failed(app, &logger, &trace, started, &err),
            };
        }
    }
    let mut client = match client_for(app, &logger, &trace) {
        Ok(client) => client,
        Err(err) => {
            with_memory(app, |m| m.end_with(Phase::Offline));
            logger.error(
                "link",
                "link_start_failed",
                &trace,
                0,
                json!({ "error": err }),
            );
            return Err(err);
        }
    };
    let start_result = match client.start(&trace.child_span()) {
        Err(ref err)
            if should_recover_unauthorized(err)
                && activation::clear_stale_guest_token(app, &logger) =>
        {
            match activation::ensure_guest_token(app, &logger) {
                Ok(access) => {
                    if let Some(access) = access {
                        background::set_guest(app, guest::state_from_access(Some(&access)));
                    }
                    match client_for(app, &logger, &trace) {
                        Ok(fresh) => {
                            client = fresh;
                            client.start(&trace.child_span())
                        }
                        Err(err) => {
                            with_memory(app, |m| m.end_with(Phase::Offline));
                            logger.error(
                                "link",
                                "link_start_failed",
                                &trace,
                                elapsed_ms(started),
                                json!({ "error": err }),
                            );
                            return Err(err);
                        }
                    }
                }
                Err(err) => {
                    return match registration_refusal(&err) {
                        Some(refusal) => Ok(registration_refused(
                            app, &logger, &trace, started, refusal, &err,
                        )),
                        None => start_failed(app, &logger, &trace, started, &err),
                    };
                }
            }
        }
        other => other,
    };
    match start_result {
        Ok(start) => {
            let duration_ms = elapsed_ms(started);
            if !is_link_code(&start.code) {
                with_memory(app, |m| m.end_with(Phase::Offline));
                logger.error(
                    "link",
                    "link_start_failed",
                    &trace,
                    duration_ms,
                    json!({ "reason": "invalid_code" }),
                );
                return Err("the Vault sent an invalid link code".to_owned());
            }
            let poll = Duration::from_secs(start.poll_seconds.max(1));
            let deadline = Instant::now() + Duration::from_secs(start.expires_in);
            let code = start.code.clone();
            let generation = with_memory(app, |m| m.begin(code, deadline));
            logger.info(
                "link",
                "link_started",
                &trace,
                duration_ms,
                json!({ "expires_in": start.expires_in, "poll_seconds": start.poll_seconds }),
            );
            let browser_opened = match open_in_browser(&account_url(Some(&start.code))) {
                Ok(()) => true,
                Err(err) => {
                    // The window still shows the code, and offers to open the browser again without a new one.
                    logger.error(
                        "link",
                        "link_browser_failed",
                        &trace,
                        0,
                        json!({ "error": err }),
                    );
                    false
                }
            };
            spawn_poll(
                app.clone(),
                client,
                generation,
                poll,
                deadline,
                trace.clone(),
            );
            Ok(StartOut {
                code: Some(start.code),
                expires_in: Some(start.expires_in),
                poll_seconds: Some(start.poll_seconds),
                error: None,
                browser_opened,
            })
        }
        Err(err) => match start_refusal(&err) {
            Some(refusal) => {
                let phase = if refusal == "max_devices_reached" {
                    Phase::MaxDevices
                } else {
                    Phase::Idle
                };
                Ok(refuse_start(
                    app, &logger, &trace, started, refusal, phase, &err,
                ))
            }
            None => start_failed(app, &logger, &trace, started, &err),
        },
    }
}

/// A start the Vault or the registration refused: the sign in ends in `phase`, the refusal is logged, and the window
/// shows its screen. The start is not an error of the command.
fn refuse_start(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
    started: Instant,
    refusal: &'static str,
    phase: Phase,
    err: &ApiError,
) -> StartOut {
    with_memory(app, |m| m.end_with(phase));
    logger.warn(
        "link",
        "link_refused",
        trace,
        elapsed_ms(started),
        json!({ "reason": refusal, "status": err.status_code(), "code": err.error_code() }),
    );
    StartOut {
        code: None,
        expires_in: None,
        poll_seconds: None,
        error: Some(refusal),
        browser_opened: false,
    }
}

/// A refused registration. A guest limit keeps the limits the Vault named, and an old build is sent to its update
/// (the window then shows the update screen).
fn registration_refused(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
    started: Instant,
    refusal: &'static str,
    err: &ApiError,
) -> StartOut {
    match err {
        ApiError::GuestLimit { .. } => {
            let previous = background::guest_state(app);
            let state = guest::state_after_limit(chrono::Utc::now(), err, previous.as_ref());
            background::set_guest(app, state);
        }
        ApiError::UpdateRequired { latest_version } => {
            update::on_update_required(app, latest_version)
        }
        _ => {}
    }
    refuse_start(app, logger, trace, started, refusal, Phase::Idle, err)
}

/// A start that failed for a reason the window shows as offline: the sign in ends and the error goes to the caller.
fn start_failed(
    app: &AppHandle,
    logger: &Logger,
    trace: &TraceContext,
    started: Instant,
    err: &ApiError,
) -> Result<StartOut, String> {
    with_memory(app, |m| m.end_with(Phase::Offline));
    logger.error(
        "link",
        "link_start_failed",
        trace,
        elapsed_ms(started),
        json!({ "error": err.to_string(), "status": err.status_code(), "code": err.error_code() }),
    );
    Err(err.to_string())
}

/// The thread that follows one code. One request at a time: the gate is held for each request, and the thread checks
/// after each wait that it is still the current one and that the code has not run out.
fn spawn_poll(
    app: AppHandle,
    client: LinkClient,
    generation: u64,
    poll: Duration,
    deadline: Instant,
    trace: TraceContext,
) {
    std::thread::spawn(move || run_poll(&app, &client, generation, poll, deadline, &trace));
}

fn run_poll(
    app: &AppHandle,
    client: &LinkClient,
    generation: u64,
    poll: Duration,
    deadline: Instant,
    trace: &TraceContext,
) {
    let logger = logger_of(app);
    let mut failures: u32 = 0;
    loop {
        let wake = Instant::now() + poll;
        while Instant::now() < wake {
            if !with_memory(app, |m| m.is_current(generation)) {
                logger.info("link", "link_poll_stopped", trace, 0, json!({}));
                return;
            }
            std::thread::sleep(SLEEP_STEP.min(wake.saturating_duration_since(Instant::now())));
        }
        if !with_memory(app, |m| m.is_current(generation)) {
            logger.info("link", "link_poll_stopped", trace, 0, json!({}));
            return;
        }
        if Instant::now() >= deadline {
            if with_memory(app, |m| m.finish(generation, Phase::Expired)) {
                logger.info("link", "link_expired", trace, 0, json!({}));
            }
            return;
        }
        let poll_trace = trace.child_span();
        let started = Instant::now();
        // One request at a time: the gate is held for the request, and for nothing else.
        let answer = {
            let state = app.state::<AppState>();
            let _gate = state
                .link
                .poll_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            client.status(&poll_trace)
        };
        match answer {
            Ok(status) => {
                failures = 0;
                match status.state {
                    VaultLinkState::Pending => logger.debug(
                        "link",
                        "link_poll_pending",
                        &poll_trace,
                        elapsed_ms(started),
                        json!({}),
                    ),
                    VaultLinkState::Linked => {
                        on_linked(
                            app,
                            generation,
                            status.access.as_ref(),
                            &poll_trace,
                            started,
                        );
                        return;
                    }
                    VaultLinkState::Expired => {
                        if with_memory(app, |m| m.finish(generation, Phase::Expired)) {
                            logger.info(
                                "link",
                                "link_expired",
                                &poll_trace,
                                elapsed_ms(started),
                                json!({}),
                            );
                        }
                        return;
                    }
                    VaultLinkState::MaxDevicesReached => {
                        if with_memory(app, |m| m.finish(generation, Phase::MaxDevices)) {
                            logger.warn(
                                "link",
                                "link_max_devices",
                                &poll_trace,
                                elapsed_ms(started),
                                json!({ "reason": "poll" }),
                            );
                        }
                        return;
                    }
                    VaultLinkState::Unknown => {
                        // Not an error: the Vault may have a newer state. The code keeps being followed until it
                        // is confirmed, refused or expired.
                        logger.warn(
                            "link",
                            "link_status_unknown",
                            &poll_trace,
                            elapsed_ms(started),
                            json!({}),
                        );
                    }
                }
            }
            Err(err) if err.is_device_revoked() => {
                // The account page removed this PC: it is not linked any more, and the sign in ends here.
                logger.warn(
                    "link",
                    "link_device_revoked",
                    &poll_trace,
                    elapsed_ms(started),
                    json!({ "status": err.status_code(), "code": err.error_code() }),
                );
                forget_link_here(app);
                return;
            }
            Err(err) => {
                failures += 1;
                logger.warn(
                    "link",
                    "link_poll_failed",
                    &poll_trace,
                    elapsed_ms(started),
                    json!({
                        "failures": failures,
                        "error": err.to_string(),
                        "status": err.status_code(),
                        "code": err.error_code(),
                    }),
                );
                if failures >= MAX_POLL_FAILURES {
                    let phase = if is_transport_error(&err) {
                        Phase::Offline
                    } else {
                        Phase::ServiceError
                    };
                    if with_memory(app, |m| m.finish(generation, phase)) {
                        logger.error(
                            "link",
                            if phase == Phase::Offline {
                                "link_offline"
                            } else {
                                "link_service_error"
                            },
                            &poll_trace,
                            0,
                            json!({
                                "failures": failures,
                                "status": err.status_code(),
                                "code": err.error_code(),
                            }),
                        );
                    }
                    return;
                }
            }
        }
    }
}

/// The browser confirmed the code. The PC is an account now, with the Vault's limits, even when the player cancelled
/// meanwhile: the Vault has linked it.
fn on_linked(
    app: &AppHandle,
    generation: u64,
    access: Option<&GuestAccess>,
    trace: &TraceContext,
    started: Instant,
) {
    activation::record_account(app, true);
    if let Some(state) = guest::state_from_access(access) {
        background::set_guest(app, Some(state));
    }
    if with_memory(app, |m| m.finish(generation, Phase::Linked)) {
        logger_of(app).info("link", "link_linked", trace, elapsed_ms(started), json!({}));
    }
}

/// The state of the sign in, for the window's poll. Reads memory only: the thread does the asking.
#[tauri::command]
pub fn poll_link_status(app: AppHandle) -> Result<LinkStatusOut, String> {
    let phase = with_memory(&app, |m| m.effective(Instant::now()));
    Ok(LinkStatusOut {
        state: poll_name(phase),
    })
}

/// Stops the sign in: the thread stops, and the code is no longer waited for. The Vault lets it expire.
#[tauri::command]
pub fn cancel_link(app: AppHandle) -> Result<(), String> {
    let was_waiting = with_memory(&app, |m| {
        let waiting = m.effective(Instant::now()) == Phase::Waiting;
        m.end_with(Phase::Idle);
        waiting
    });
    if was_waiting {
        logger_of(&app).info("link", "link_cancelled", &TraceContext::new(), 0, json!({}));
    }
    Ok(())
}

/// The licence of this PC and the sign in, for the window. Its fetch limits come from the last answer of the Vault.
#[tauri::command]
pub fn get_account_status(app: AppHandle) -> Result<AccountStatusOut, String> {
    let (phase, code) = with_memory(&app, |m| (m.effective(Instant::now()), m.code.clone()));
    Ok(AccountStatusOut {
        kind: activation::access_kind(&app),
        access: background::guest_state(&app).as_ref().map(access_out),
        link_state: link_state_name(phase),
        link_code: if phase == Phase::Waiting { code } else { None },
    })
}

/// Opens the browser again with the code that is waiting, when the first opening failed. No new code is asked for.
#[tauri::command]
pub fn reopen_link_browser(app: AppHandle) -> Result<(), String> {
    let code = with_memory(&app, |m| match m.effective(Instant::now()) {
        Phase::Waiting => m.code.clone(),
        _ => None,
    });
    let Some(code) = code else {
        return Err("no code is waiting".to_owned());
    };
    let logger = logger_of(&app);
    match open_in_browser(&account_url(Some(&code))) {
        Ok(()) => {
            logger.info(
                "link",
                "link_browser_reopened",
                &TraceContext::new(),
                0,
                json!({}),
            );
            Ok(())
        }
        Err(err) => {
            logger.error(
                "link",
                "link_browser_failed",
                &TraceContext::new(),
                0,
                json!({ "error": err, "reason": "reopen" }),
            );
            Err(err)
        }
    }
}

/// Signs out: the Vault moves this PC back to a guest licence, and the window returns to the visitor state.
#[tauri::command]
pub async fn unlink_account(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || unlink_blocking(&app))
        .await
        .map_err(|err| err.to_string())?
}

fn unlink_blocking(app: &AppHandle) -> Result<(), String> {
    let logger = logger_of(app);
    let trace = TraceContext::new();
    let client = client_for(app, &logger, &trace).inspect_err(|err| {
        logger.error("link", "unlink_failed", &trace, 0, json!({ "error": err }));
    })?;
    let started = Instant::now();
    let outcome = client.unlink(&trace.child_span()).map_err(|err| {
        logger.error(
            "link",
            "unlink_failed",
            &trace,
            elapsed_ms(started),
            json!({ "error": err.to_string(), "status": err.status_code(), "code": err.error_code() }),
        );
        err.to_string()
    })?;
    // Both answers leave this PC without an account: a removed PC (`401` or `403 device_revoked`) is not linked either.
    forget_link_here(app);
    match outcome {
        UnlinkOutcome::Unlinked => logger.info(
            "link",
            "unlink_done",
            &trace,
            elapsed_ms(started),
            json!({ "outcome": "unlinked" }),
        ),
        UnlinkOutcome::AlreadyRemoved => logger.warn(
            "link",
            "unlink_already_removed",
            &trace,
            elapsed_ms(started),
            json!({ "outcome": "already_removed" }),
        ),
    }
    Ok(())
}

/// The local result of a link the Vault no longer has (signed out, or removed on the account page): the sign in ends,
/// the stored state says this PC is not an account, and the window goes back to the guest licence.
pub(crate) fn forget_link_here(app: &AppHandle) {
    with_memory(app, |m| m.end_with(Phase::Idle));
    activation::record_account(app, false);
    background::forget_guest(app);
    if let Err(err) = app.emit(LINK_CHANGED_EVENT, ()) {
        logger_of(app).warn(
            "link",
            "link_changed_not_sent",
            &TraceContext::new(),
            0,
            json!({ "error": err.to_string() }),
        );
    }
}

/// Opens the account page without a code: the "manage my PCs" button of a refused link.
#[tauri::command]
pub fn open_account_page(app: AppHandle) -> Result<(), String> {
    open_in_browser(&account_url(None)).inspect_err(|err| {
        logger_of(&app).error(
            "link",
            "account_page_failed",
            &TraceContext::new(),
            0,
            json!({ "error": err }),
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "https://agioah.com";

    fn deadline_in(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    #[test]
    fn the_address_is_built_from_the_constant_host_and_the_code_only() {
        assert_eq!(
            account_url(Some("ABCD-2345")),
            format!("{HOST}/account?link=ABCD-2345")
        );
        assert_eq!(account_url(None), format!("{HOST}/account"));
    }

    #[test]
    fn a_code_with_anything_but_letters_digits_and_dashes_is_refused() {
        assert!(is_link_code("ABCD-2345"));
        assert!(!is_link_code(""));
        assert!(!is_link_code("ABCD&evil=1"));
        assert!(!is_link_code("AB CD"));
        assert!(!is_link_code(&"A".repeat(MAX_CODE_LENGTH + 1)));
    }

    #[test]
    fn a_new_code_gets_a_new_generation_and_the_old_one_stops() {
        let mut memory = LinkMemory::default();
        let first = memory.begin("AAAA-1111".to_owned(), deadline_in(600));
        assert!(memory.is_current(first));
        let second = memory.begin("BBBB-2222".to_owned(), deadline_in(600));
        assert!(!memory.is_current(first), "the old poll must stop");
        assert!(memory.is_current(second));
        assert!(
            !memory.finish(first, Phase::Linked),
            "an old poll cannot set the result"
        );
        assert!(memory.finish(second, Phase::Linked));
        assert_eq!(memory.effective(Instant::now()), Phase::Linked);
    }

    #[test]
    fn cancel_ends_the_wait_and_a_late_answer_is_dropped() {
        let mut memory = LinkMemory::default();
        let generation = memory.begin("AAAA-1111".to_owned(), deadline_in(600));
        memory.end_with(Phase::Idle);
        assert!(!memory.is_current(generation));
        assert!(!memory.finish(generation, Phase::Linked));
        assert_eq!(memory.effective(Instant::now()), Phase::Idle);
    }

    #[test]
    fn a_code_past_its_deadline_reads_as_expired_before_the_thread_says_so() {
        let mut memory = LinkMemory::default();
        let past = Instant::now();
        let generation = memory.begin("AAAA-1111".to_owned(), past);
        assert_eq!(
            memory.effective(Instant::now() + Duration::from_secs(1)),
            Phase::Expired
        );
        assert!(memory.finish(generation, Phase::Expired));
        assert_eq!(memory.effective(Instant::now()), Phase::Expired);
    }

    #[test]
    fn a_waiting_code_is_not_expired_before_its_deadline() {
        let mut memory = LinkMemory::default();
        memory.begin("AAAA-1111".to_owned(), deadline_in(600));
        assert_eq!(memory.effective(Instant::now()), Phase::Waiting);
    }

    fn refused(code: &str, status: u16) -> ApiError {
        ApiError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: "Refused.".to_owned(),
        }
    }

    #[test]
    fn a_start_refusal_has_its_own_screen_and_only_transport_stays_offline() {
        assert_eq!(
            start_refusal(&refused("max_devices_reached", 403)),
            Some("max_devices_reached")
        );
        assert_eq!(start_refusal(&refused("has_key", 409)), Some("has_key"));
        assert_eq!(
            start_refusal(&refused("rate_limited", 429)),
            Some("rate_limited")
        );
        assert_eq!(
            start_refusal(&refused("something_else", 500)),
            Some("service_error")
        );
        assert_eq!(
            start_refusal(&ApiError::NotFound {
                status: 404,
                code: None,
                message: "Not Found".to_owned()
            }),
            Some("service_error")
        );
        assert_eq!(
            start_refusal(&ApiError::InvalidResponse("bad json".to_owned())),
            Some("service_error")
        );
        assert_eq!(start_refusal(&ApiError::Transport("down".to_owned())), None);
    }

    #[test]
    fn a_registration_refusal_has_its_own_screen_and_only_transport_is_offline() {
        let guest_limit = ApiError::GuestLimit {
            code: "guest_ip_limit_reached".to_owned(),
            next_fetch_at: None,
            retry_after_secs: None,
        };
        assert_eq!(registration_refusal(&guest_limit), Some("guest_limit"));
        assert_eq!(
            registration_refusal(&ApiError::UpdateRequired {
                latest_version: "1.0.0".to_owned()
            }),
            Some("update_required")
        );
        assert_eq!(
            registration_refusal(&refused("rate_limited", 429)),
            Some("rate_limited")
        );
        assert_eq!(
            registration_refusal(&refused("banned", 403)),
            Some("refused")
        );
        assert_eq!(
            registration_refusal(&ApiError::Transport("down".to_owned())),
            None
        );
        assert_eq!(
            registration_refusal(&refused("boom", 500)),
            Some("service_error")
        );
        assert_eq!(
            registration_refusal(&ApiError::NotFound {
                status: 404,
                code: None,
                message: "Not Found".to_owned()
            }),
            Some("service_error")
        );
    }

    #[test]
    fn a_second_start_while_one_runs_is_refused_so_a_double_click_makes_one_link() {
        let gate = Mutex::new(());
        let first = take_start_gate(&gate);
        assert!(first.is_some());
        assert!(
            take_start_gate(&gate).is_none(),
            "a second start must not run"
        );
        drop(first);
        assert!(take_start_gate(&gate).is_some());
    }

    #[test]
    fn only_an_https_address_is_ever_opened() {
        assert!(open_in_browser("http://agioah.com/account").is_err());
        assert!(open_in_browser("file:///C:/Windows/System32").is_err());
        assert!(open_in_browser("javascript:alert(1)").is_err());
    }

    #[test]
    fn a_stopped_sign_in_reads_as_idle_for_the_window() {
        assert_eq!(poll_name(Phase::Idle), "idle");
    }

    #[test]
    fn the_window_names_match_the_states_it_handles() {
        assert_eq!(poll_name(Phase::Waiting), "pending");
        assert_eq!(poll_name(Phase::Linked), "linked");
        assert_eq!(poll_name(Phase::Expired), "expired");
        assert_eq!(poll_name(Phase::MaxDevices), "max_devices_reached");
        assert_eq!(poll_name(Phase::Offline), "offline");
        assert_eq!(poll_name(Phase::ServiceError), "service_error");
        assert_eq!(link_state_name(Phase::Waiting), Some("waiting"));
        assert_eq!(link_state_name(Phase::MaxDevices), Some("max_devices"));
        assert_eq!(link_state_name(Phase::Offline), Some("offline"));
        assert_eq!(link_state_name(Phase::ServiceError), Some("service_error"));
        assert_eq!(link_state_name(Phase::Linked), None);
        assert_eq!(link_state_name(Phase::Idle), None);
    }

    #[test]
    fn a_linked_account_shows_its_window_with_the_times_of_the_vault() {
        let state = guest::state_from_access(Some(&GuestAccess {
            plan: "free".to_owned(),
            kind: "account".to_owned(),
            fetches_limit: Some(2),
            fetches_left: Some(1),
            last_fetch_at: Some("2026-12-25T08:00:00Z".to_owned()),
            next_fetch_at: None,
            period_seconds: Some(3600),
        }))
        .expect("account state");
        let out = access_out(&state);
        assert_eq!(out.fetches_limit, Some(2));
        assert_eq!(out.period_seconds, Some(3600));
        assert_eq!(out.last_fetch_at.as_deref(), Some("2026-12-25T08:00:00Z"));
        assert_eq!(out.next_fetch_at, None);
    }

    #[test]
    fn only_unauthorized_start_errors_trigger_guest_token_recovery() {
        let unauthorized = ApiError::Unauthorized {
            status: 401,
            code: Some("unauthorized".to_owned()),
            message: "Unauthorized".to_owned(),
        };
        assert!(should_recover_unauthorized(&unauthorized));
        assert_eq!(start_refusal(&unauthorized), Some("unauthorized"));
        assert!(!should_recover_unauthorized(&refused("rate_limited", 429)));
        assert!(!should_recover_unauthorized(&refused("boom", 500)));
        assert!(!should_recover_unauthorized(&ApiError::Transport(
            "down".to_owned()
        )));
    }
}
