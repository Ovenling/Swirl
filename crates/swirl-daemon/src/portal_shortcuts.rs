//! XDG `GlobalShortcuts` portal adapter.
//!
//! Portal I/O lives on a dedicated worker thread. The public receiver is a
//! bounded calloop event source, so the daemon's pointer/render loop never
//! blocks on D-Bus or on the approval dialog.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::mpsc::TrySendError;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_channel::{Receiver as StopReceiver, Sender as StopSender};
use futures_lite::{StreamExt, future};
use smithay_client_toolkit::reexports::calloop::channel::{Channel, SyncSender, sync_channel};
use thiserror::Error;
use uuid::Uuid;
use zbus::proxy::{OwnerChangedStream, SignalStream};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy};

const PORTAL_DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const GLOBAL_SHORTCUTS_INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const HOST_REGISTRY_INTERFACE: &str = "org.freedesktop.host.portal.Registry";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";
const REQUEST_PATH_PREFIX: &str = "/org/freedesktop/portal/desktop/request";

/// Number of portal lifecycle events retained before the adapter fails closed.
pub const PORTAL_EVENT_CAPACITY: usize = 32;

const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const HEALTHY_SESSION_RESET_AFTER: Duration = Duration::from_secs(30);

/// Desktop identity installed by this repository.
pub const DEFAULT_APP_ID: &str = "ing.ovenl.swirl";

/// Portal registration for one radial menu shortcut.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalShortcutConfig {
    pub app_id: String,
    pub shortcut_id: String,
    pub menu_id: String,
    pub description: String,
    pub preferred_trigger: Option<String>,
}

impl PortalShortcutConfig {
    /// Returns the Phase 0 binding for the built-in menu.
    #[must_use]
    pub fn main_menu() -> Self {
        Self {
            app_id: DEFAULT_APP_ID.to_owned(),
            shortcut_id: "main".to_owned(),
            menu_id: "main".to_owned(),
            description: "Open the radial command menu".to_owned(),
            preferred_trigger: Some("LOGO+space".to_owned()),
        }
    }

    fn validate(&self) -> Result<(), PortalStartError> {
        for (field, value) in [
            ("app_id", self.app_id.as_str()),
            ("shortcut_id", self.shortcut_id.as_str()),
            ("menu_id", self.menu_id.as_str()),
            ("description", self.description.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(PortalStartError::InvalidConfig { field });
            }
        }
        if self
            .preferred_trigger
            .as_deref()
            .is_some_and(|trigger| trigger.trim().is_empty())
        {
            return Err(PortalStartError::InvalidConfig {
                field: "preferred_trigger",
            });
        }
        Ok(())
    }
}

impl Default for PortalShortcutConfig {
    fn default() -> Self {
        Self::main_menu()
    }
}

/// A globally unique activation identity used only to correlate portal signals.
///
/// The daemon maps this token to its own core invocation ID. `generation`
/// changes whenever the portal session is recreated; `ordinal` increments for
/// each accepted `Activated` signal in that generation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PortalActivationToken {
    pub generation: u128,
    pub ordinal: u64,
}

impl fmt::Display for PortalActivationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:032x}:{}", self.generation, self.ordinal)
    }
}

/// Why an active portal press was cancelled without a matching release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortalCancellationReason {
    SessionClosed,
    PortalDisconnected,
    ShortcutRemoved,
}

/// Why the shortcut backend became unavailable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortalUnavailableReason {
    SessionClosed,
    PortalDisconnected,
    ShortcutRemoved,
}

/// Why the shortcut backend is scheduling a fresh portal session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalRetryReason {
    /// The portal explicitly closed the current shortcut session.
    SessionClosed,
    /// The portal owner or one of its signal streams disappeared.
    PortalDisconnected,
    /// A retryable D-Bus transport failure occurred at a known lifecycle stage.
    Transport {
        stage: PortalErrorStage,
        message: String,
    },
}

/// Outcome reported by the portal approval request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortalApprovalResponse {
    Cancelled,
    Failed(u32),
    ShortcutNotGranted,
}

/// Stage associated with a portal adapter error or transport retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortalErrorStage {
    Connect,
    RegisterIdentity,
    ReadVersion,
    CreateSession,
    BindShortcuts,
    SubscribeSignals,
    DecodeSignal,
    Protocol,
}

/// Events delivered to the daemon's calloop event source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalShortcutEvent {
    Ready {
        portal_version: u32,
        shortcut_id: String,
        menu_id: String,
        effective_trigger: Option<String>,
    },
    Pressed {
        shortcut_id: String,
        menu_id: String,
        activation: PortalActivationToken,
        timestamp_ms: u64,
    },
    Released {
        shortcut_id: String,
        menu_id: String,
        activation: PortalActivationToken,
        timestamp_ms: u64,
    },
    Cancelled {
        shortcut_id: String,
        menu_id: String,
        activation: PortalActivationToken,
        reason: PortalCancellationReason,
    },
    /// A transient failure ended the current portal attempt.
    Retrying {
        reason: PortalRetryReason,
        /// One-based retry number. The first retry after startup is attempt 1.
        attempt: u32,
        /// Delay before the next fresh D-Bus connection and portal session.
        delay: Duration,
    },
    ApprovalDenied {
        response: PortalApprovalResponse,
    },
    Unavailable {
        reason: PortalUnavailableReason,
    },
    Error {
        stage: PortalErrorStage,
        message: String,
    },
}

/// Failure to launch the isolated portal worker.
#[derive(Debug, Error)]
pub enum PortalStartError {
    #[error("portal shortcut configuration field {field} must not be empty")]
    InvalidConfig { field: &'static str },
    #[error("failed to spawn portal shortcut worker: {0}")]
    Spawn(#[source] io::Error),
}

/// Failure while joining the portal worker during explicit shutdown.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum PortalShutdownError {
    #[error("portal shortcut worker panicked")]
    WorkerPanicked,
}

/// Owns the portal worker and its cancellation channel.
///
/// Dropping this value requests shutdown and joins the worker. The worker
/// closes any outstanding request or session before disconnecting from D-Bus.
pub struct PortalShortcutBackend {
    stop: StopSender<()>,
    worker: Option<JoinHandle<()>>,
}

impl PortalShortcutBackend {
    /// Starts one portal session and returns its bounded calloop event source.
    ///
    /// Portal connection and approval failures are reported through the event
    /// source because setup happens asynchronously.
    ///
    /// # Errors
    ///
    /// Returns [`PortalStartError::InvalidConfig`] for an empty field or
    /// [`PortalStartError::Spawn`] when the worker thread cannot be created.
    pub fn spawn(
        config: PortalShortcutConfig,
    ) -> Result<(Self, Channel<PortalShortcutEvent>), PortalStartError> {
        config.validate()?;
        let (event_sender, event_source) = sync_channel(PORTAL_EVENT_CAPACITY);
        let (stop, stop_receiver) = async_channel::bounded(1);
        let worker = thread::Builder::new()
            .name("swirl-portal-shortcuts".to_owned())
            .spawn(move || {
                future::block_on(worker_main(config, event_sender, stop_receiver));
            })
            .map_err(PortalStartError::Spawn)?;
        Ok((
            Self {
                stop,
                worker: Some(worker),
            },
            event_source,
        ))
    }

    /// Requests cancellation, closes the portal session, and joins the worker.
    ///
    /// # Errors
    ///
    /// Returns [`PortalShutdownError::WorkerPanicked`] if the isolated worker
    /// panicked. The cancellation request is still sent before joining it.
    pub fn shutdown(&mut self) -> Result<(), PortalShutdownError> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        let _ = self.stop.try_send(());
        self.stop.close();
        worker.thread().unpark();
        worker
            .join()
            .map_err(|_| PortalShutdownError::WorkerPanicked)
    }
}

impl Drop for PortalShortcutBackend {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[derive(Debug)]
enum WorkerError {
    Stopped,
    DeliveryClosed,
    Retry {
        reason: PortalRetryReason,
        ready_for: Option<Duration>,
    },
    Fatal {
        stage: PortalErrorStage,
        message: String,
    },
}

impl WorkerError {
    fn retry(reason: PortalRetryReason) -> Self {
        Self::Retry {
            reason,
            ready_for: None,
        }
    }

    fn retry_transport(stage: PortalErrorStage, error: impl fmt::Display) -> Self {
        Self::retry(PortalRetryReason::Transport {
            stage,
            message: error.to_string(),
        })
    }

    fn fatal(stage: PortalErrorStage, error: impl fmt::Display) -> Self {
        Self::Fatal {
            stage,
            message: error.to_string(),
        }
    }

    fn after_ready_for(self, duration: Duration) -> Self {
        match self {
            Self::Retry { reason, .. } => Self::Retry {
                reason,
                ready_for: Some(duration),
            },
            error => error,
        }
    }
}

fn portal_operation_error(stage: PortalErrorStage, error: zbus::Error) -> WorkerError {
    if is_retryable_zbus_error(&error) {
        WorkerError::retry_transport(stage, error)
    } else {
        WorkerError::fatal(stage, error)
    }
}

fn is_retryable_zbus_error(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::InputOutput(_) => true,
        zbus::Error::MethodError(name, _, _) => is_retryable_dbus_error_name(name.as_str()),
        zbus::Error::FDO(error) => is_retryable_fdo_error(error),
        _ => false,
    }
}

fn is_retryable_fdo_error(error: &zbus::fdo::Error) -> bool {
    match error {
        zbus::fdo::Error::ZBus(error) => is_retryable_zbus_error(error),
        zbus::fdo::Error::NoMemory(_)
        | zbus::fdo::Error::ServiceUnknown(_)
        | zbus::fdo::Error::NameHasNoOwner(_)
        | zbus::fdo::Error::NoReply(_)
        | zbus::fdo::Error::IOError(_)
        | zbus::fdo::Error::NoServer(_)
        | zbus::fdo::Error::Timeout(_)
        | zbus::fdo::Error::NoNetwork(_)
        | zbus::fdo::Error::LimitsExceeded(_)
        | zbus::fdo::Error::Disconnected(_)
        | zbus::fdo::Error::TimedOut(_) => true,
        _ => false,
    }
}

fn is_retryable_dbus_error_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.NoMemory"
            | "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.IOError"
            | "org.freedesktop.DBus.Error.NoServer"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.NoNetwork"
            | "org.freedesktop.DBus.Error.LimitsExceeded"
            | "org.freedesktop.DBus.Error.Disconnected"
            | "org.freedesktop.DBus.Error.TimedOut"
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RetrySchedule {
    attempt: u32,
    delay: Duration,
}

#[derive(Debug, Default)]
struct RetryBackoff {
    consecutive_failures: u32,
}

impl RetryBackoff {
    fn schedule(&mut self, ready_for: Option<Duration>) -> RetrySchedule {
        if ready_for.is_some_and(|duration| duration >= HEALTHY_SESSION_RESET_AFTER) {
            self.consecutive_failures = 0;
        }
        let attempt = self.consecutive_failures.saturating_add(1);
        self.consecutive_failures = attempt;
        let exponent = attempt.saturating_sub(1).min(31);
        let factor = 1_u32 << exponent;
        let delay = INITIAL_RETRY_DELAY
            .saturating_mul(factor)
            .min(MAX_RETRY_DELAY);
        RetrySchedule { attempt, delay }
    }
}

#[derive(Debug)]
enum WaitOutcome<T> {
    Stopped,
    Complete(T),
}

async fn wait_or_stop<T>(
    stop: &StopReceiver<()>,
    operation: impl Future<Output = T>,
) -> Result<T, WorkerError> {
    let stopped = async {
        let _ = stop.recv().await;
        WaitOutcome::Stopped
    };
    let completed = async { WaitOutcome::Complete(operation.await) };
    match future::race(stopped, completed).await {
        WaitOutcome::Stopped => Err(WorkerError::Stopped),
        WaitOutcome::Complete(result) => Ok(result),
    }
}

fn deliver(
    sender: &SyncSender<PortalShortcutEvent>,
    event: PortalShortcutEvent,
) -> Result<(), WorkerError> {
    sender.try_send(event).map_err(|error| match error {
        TrySendError::Full(_) | TrySendError::Disconnected(_) => WorkerError::DeliveryClosed,
    })
}

async fn worker_main(
    config: PortalShortcutConfig,
    events: SyncSender<PortalShortcutEvent>,
    stop: StopReceiver<()>,
) {
    let mut backoff = RetryBackoff::default();
    loop {
        match Box::pin(portal_lifecycle(&config, &events, &stop)).await {
            Ok(()) | Err(WorkerError::Stopped | WorkerError::DeliveryClosed) => return,
            Err(WorkerError::Retry { reason, ready_for }) => {
                let schedule = backoff.schedule(ready_for);
                if deliver(
                    &events,
                    PortalShortcutEvent::Retrying {
                        reason,
                        attempt: schedule.attempt,
                        delay: schedule.delay,
                    },
                )
                .is_err()
                {
                    return;
                }
                if wait_for_retry(&stop, schedule.delay).is_err() {
                    return;
                }
            }
            Err(WorkerError::Fatal { stage, message }) => {
                let _ = deliver(&events, PortalShortcutEvent::Error { stage, message });
                return;
            }
        }
    }
}

fn wait_for_retry(stop: &StopReceiver<()>, delay: Duration) -> Result<(), WorkerError> {
    wait_for_retry_with(stop, delay, || {})
}

fn wait_for_retry_with(
    stop: &StopReceiver<()>,
    delay: Duration,
    mut before_park: impl FnMut(),
) -> Result<(), WorkerError> {
    let deadline = Instant::now()
        .checked_add(delay)
        .ok_or_else(|| WorkerError::fatal(PortalErrorStage::Protocol, "retry deadline overflow"))?;
    loop {
        match stop.try_recv() {
            Ok(()) | Err(async_channel::TryRecvError::Closed) => {
                return Err(WorkerError::Stopped);
            }
            Err(async_channel::TryRecvError::Empty) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        before_park();
        thread::park_timeout(deadline.saturating_duration_since(now));
    }
}

async fn portal_lifecycle(
    config: &PortalShortcutConfig,
    events: &SyncSender<PortalShortcutEvent>,
    stop: &StopReceiver<()>,
) -> Result<(), WorkerError> {
    let connection = wait_or_stop(stop, Connection::session())
        .await?
        .map_err(|error| portal_operation_error(PortalErrorStage::Connect, error))?;

    register_host_identity(&connection, config, stop).await?;

    let global = wait_or_stop(
        stop,
        Proxy::new(
            &connection,
            PORTAL_DESTINATION,
            PORTAL_PATH,
            GLOBAL_SHORTCUTS_INTERFACE,
        ),
    )
    .await?
    .map_err(|error| portal_operation_error(PortalErrorStage::Connect, error))?;
    let portal_version = wait_or_stop(stop, global.get_property::<u32>("version"))
        .await?
        .map_err(|error| portal_operation_error(PortalErrorStage::ReadVersion, error))?;
    validate_portal_version(portal_version)?;
    // Subscribe before creating or binding a session so fast portal responses
    // and an immediate first activation cannot outrun the worker.
    let mut portal_signals = wait_or_stop(stop, global.receive_all_signals())
        .await?
        .map_err(|error| portal_operation_error(PortalErrorStage::SubscribeSignals, error))?;
    let mut owner_changes = wait_or_stop(stop, global.receive_owner_changed())
        .await?
        .map_err(|error| portal_operation_error(PortalErrorStage::SubscribeSignals, error))?;

    let session_handle = Box::pin(create_session_handle(
        &connection,
        &global,
        &mut owner_changes,
        stop,
    ))
    .await?;

    let session = wait_or_stop(
        stop,
        Proxy::new(
            &connection,
            PORTAL_DESTINATION,
            session_handle.clone(),
            SESSION_INTERFACE,
        ),
    )
    .await?
    .map_err(|error| portal_operation_error(PortalErrorStage::CreateSession, error))?;
    let mut closed_signals = wait_or_stop(stop, session.receive_signal("Closed"))
        .await?
        .map_err(|error| portal_operation_error(PortalErrorStage::SubscribeSignals, error))?;

    let bind_wait = Box::pin(wait_for_bind(
        bind_shortcut(&connection, &global, &session_handle, config, stop),
        &mut closed_signals,
        &mut owner_changes,
    ))
    .await;
    let outcome = match bind_wait {
        BindWait::Finished(Ok(BindOutcome::Ready { effective_trigger })) => {
            deliver(
                events,
                PortalShortcutEvent::Ready {
                    portal_version,
                    shortcut_id: config.shortcut_id.clone(),
                    menu_id: config.menu_id.clone(),
                    effective_trigger,
                },
            )?;
            let ready_at = Instant::now();
            signal_loop(
                &session_handle,
                &mut portal_signals,
                &mut closed_signals,
                &mut owner_changes,
                config,
                events,
                stop,
            )
            .await
            .map_err(|error| error.after_ready_for(ready_at.elapsed()))
        }
        BindWait::Finished(Ok(BindOutcome::Denied(response))) => {
            deliver(events, PortalShortcutEvent::ApprovalDenied { response })?;
            Ok(())
        }
        BindWait::Finished(Err(error)) => Err(error),
        BindWait::SessionClosed(Some(_)) => {
            Err(WorkerError::retry(PortalRetryReason::SessionClosed))
        }
        BindWait::SessionClosed(None) | BindWait::OwnerChanged => {
            Err(WorkerError::retry(PortalRetryReason::PortalDisconnected))
        }
    };

    // Never await cleanup after cancellation or backpressure: dropping the
    // connection closes the session by specification and lets `shutdown` join
    // promptly. Ordinary terminal paths still request a polite close.
    if should_close_session(&outcome) {
        let _ = session.call_noreply("Close", &()).await;
    }
    outcome
}

fn should_close_session(outcome: &Result<(), WorkerError>) -> bool {
    !matches!(
        outcome,
        Err(WorkerError::Stopped | WorkerError::DeliveryClosed | WorkerError::Retry { .. })
    )
}

#[derive(Debug)]
enum CreateWait {
    Finished(Result<PortalResponse, WorkerError>),
    OwnerChanged,
}

async fn create_session_handle(
    connection: &Connection,
    global: &Proxy<'_>,
    owner_changes: &mut OwnerChangedStream<'_>,
    stop: &StopReceiver<()>,
) -> Result<OwnedObjectPath, WorkerError> {
    let wait = Box::pin(wait_for_create(
        create_session(connection, global, stop),
        owner_changes,
    ))
    .await;
    let response = resolve_create_wait(wait)?;
    classify_create_response(response)
}

fn classify_create_response(response: PortalResponse) -> Result<OwnedObjectPath, WorkerError> {
    match response {
        PortalResponse {
            code: 0,
            mut results,
        } => extract_session_handle(&mut results),
        PortalResponse { code, .. } => Err(WorkerError::fatal(
            PortalErrorStage::CreateSession,
            format!("portal create-session request returned nonzero response code {code}"),
        )),
    }
}

async fn wait_for_create(
    create: impl Future<Output = Result<PortalResponse, WorkerError>>,
    owner_changes: &mut OwnerChangedStream<'_>,
) -> CreateWait {
    future::race(async { CreateWait::Finished(create.await) }, async {
        let _ = owner_changes.next().await;
        CreateWait::OwnerChanged
    })
    .await
}

fn resolve_create_wait(wait: CreateWait) -> Result<PortalResponse, WorkerError> {
    match wait {
        CreateWait::Finished(result) => result,
        CreateWait::OwnerChanged => Err(WorkerError::retry(PortalRetryReason::PortalDisconnected)),
    }
}

#[derive(Debug)]
enum BindWait {
    Finished(Result<BindOutcome, WorkerError>),
    SessionClosed(Option<zbus::Message>),
    OwnerChanged,
}

async fn wait_for_bind(
    bind: impl Future<Output = Result<BindOutcome, WorkerError>>,
    closed_signals: &mut SignalStream<'static>,
    owner_changes: &mut OwnerChangedStream<'_>,
) -> BindWait {
    future::race(
        async { BindWait::Finished(bind.await) },
        future::race(
            async { BindWait::SessionClosed(closed_signals.next().await) },
            async {
                let _ = owner_changes.next().await;
                BindWait::OwnerChanged
            },
        ),
    )
    .await
}

fn validate_portal_version(version: u32) -> Result<(), WorkerError> {
    if version >= 1 {
        return Ok(());
    }
    Err(WorkerError::fatal(
        PortalErrorStage::ReadVersion,
        format!("unsupported GlobalShortcuts portal version {version}"),
    ))
}

async fn register_host_identity(
    connection: &Connection,
    config: &PortalShortcutConfig,
    stop: &StopReceiver<()>,
) -> Result<(), WorkerError> {
    let registry = wait_or_stop(
        stop,
        Proxy::new(
            connection,
            PORTAL_DESTINATION,
            PORTAL_PATH,
            HOST_REGISTRY_INTERFACE,
        ),
    )
    .await?
    .map_err(|error| portal_operation_error(PortalErrorStage::RegisterIdentity, error))?;
    let options = HashMap::<&str, Value<'_>>::new();
    match wait_or_stop(
        stop,
        registry.call::<_, _, ()>("Register", &(&config.app_id, options)),
    )
    .await?
    {
        Ok(()) => Ok(()),
        Err(error) if is_legacy_registry_error(&error) => Ok(()),
        Err(error) => Err(portal_operation_error(
            PortalErrorStage::RegisterIdentity,
            error,
        )),
    }
}

fn is_legacy_registry_error(error: &zbus::Error) -> bool {
    matches!(
        error,
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.UnknownMethod"
            )
    )
}

#[derive(Debug)]
struct PortalResponse {
    code: u32,
    results: HashMap<String, OwnedValue>,
}

async fn create_session(
    connection: &Connection,
    global: &Proxy<'_>,
    stop: &StopReceiver<()>,
) -> Result<PortalResponse, WorkerError> {
    let handle_token = random_token("create");
    let session_token = random_token("session");
    let mut options = HashMap::<&str, Value<'_>>::new();
    options.insert("handle_token", Value::from(handle_token.as_str()));
    options.insert("session_handle_token", Value::from(session_token.as_str()));
    portal_request(
        connection,
        global,
        "CreateSession",
        &options,
        &handle_token,
        PortalErrorStage::CreateSession,
        stop,
    )
    .await
}

#[derive(Debug)]
enum BindOutcome {
    Ready { effective_trigger: Option<String> },
    Denied(PortalApprovalResponse),
}

async fn bind_shortcut(
    connection: &Connection,
    global: &Proxy<'_>,
    session_handle: &OwnedObjectPath,
    config: &PortalShortcutConfig,
    stop: &StopReceiver<()>,
) -> Result<BindOutcome, WorkerError> {
    let handle_token = random_token("bind");
    let mut properties = HashMap::<&str, Value<'_>>::new();
    properties.insert("description", Value::from(config.description.as_str()));
    if let Some(trigger) = config.preferred_trigger.as_deref() {
        properties.insert("preferred_trigger", Value::from(trigger));
    }
    let shortcuts = vec![(config.shortcut_id.as_str(), properties)];
    let mut options = HashMap::<&str, Value<'_>>::new();
    options.insert("handle_token", Value::from(handle_token.as_str()));
    let body = (&**session_handle, shortcuts, "", options);
    let response = portal_request(
        connection,
        global,
        "BindShortcuts",
        &body,
        &handle_token,
        PortalErrorStage::BindShortcuts,
        stop,
    )
    .await?;

    classify_bind_response(response, &config.shortcut_id)
}

fn classify_bind_response(
    response: PortalResponse,
    shortcut_id: &str,
) -> Result<BindOutcome, WorkerError> {
    match response.code {
        0 => match effective_trigger(response.results, shortcut_id)? {
            ShortcutBinding::Bound { effective_trigger } => {
                Ok(BindOutcome::Ready { effective_trigger })
            }
            ShortcutBinding::Missing => Ok(BindOutcome::Denied(
                PortalApprovalResponse::ShortcutNotGranted,
            )),
        },
        1 => Ok(BindOutcome::Denied(PortalApprovalResponse::Cancelled)),
        2 => Ok(BindOutcome::Denied(PortalApprovalResponse::Failed(2))),
        code => Err(WorkerError::fatal(
            PortalErrorStage::BindShortcuts,
            format!("portal bind request returned unexpected response code {code}"),
        )),
    }
}

async fn portal_request<B>(
    connection: &Connection,
    global: &Proxy<'_>,
    method: &'static str,
    body: &B,
    handle_token: &str,
    stage: PortalErrorStage,
    stop: &StopReceiver<()>,
) -> Result<PortalResponse, WorkerError>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let predicted_path = predicted_request_path(connection, handle_token)?;
    let (request, mut responses) =
        subscribe_request(connection, predicted_path.clone(), stage, stop).await?;

    let returned_path =
        match wait_or_stop(stop, global.call::<_, _, OwnedObjectPath>(method, body)).await {
            Ok(Ok(path)) => path,
            Ok(Err(error)) => {
                close_request(&request).await;
                return Err(portal_operation_error(stage, error));
            }
            Err(WorkerError::Stopped) => return Err(WorkerError::Stopped),
            Err(error) => return Err(error),
        };

    if let Err(error) = validate_returned_request_path(&predicted_path, &returned_path, stage) {
        close_request(&request).await;
        return Err(error);
    }

    let message = match wait_or_stop(stop, responses.next()).await {
        Ok(Some(message)) => message,
        Ok(None) => {
            close_request(&request).await;
            return Err(WorkerError::retry_transport(
                stage,
                "portal request response stream ended",
            ));
        }
        Err(WorkerError::Stopped) => return Err(WorkerError::Stopped),
        Err(error) => return Err(error),
    };
    let (code, results) = message
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .map_err(|error| WorkerError::fatal(stage, error))?;
    Ok(PortalResponse { code, results })
}

fn validate_returned_request_path(
    predicted: &OwnedObjectPath,
    returned: &OwnedObjectPath,
    stage: PortalErrorStage,
) -> Result<(), WorkerError> {
    if returned == predicted {
        return Ok(());
    }
    Err(WorkerError::fatal(
        stage,
        format!(
            "portal returned request handle {returned}, expected pre-subscribed handle {predicted}"
        ),
    ))
}

async fn subscribe_request(
    connection: &Connection,
    path: OwnedObjectPath,
    stage: PortalErrorStage,
    stop: &StopReceiver<()>,
) -> Result<(Proxy<'static>, SignalStream<'static>), WorkerError> {
    let request = wait_or_stop(
        stop,
        Proxy::new(connection, PORTAL_DESTINATION, path, REQUEST_INTERFACE),
    )
    .await?
    .map_err(|error| portal_operation_error(stage, error))?;
    let responses = wait_or_stop(stop, request.receive_signal("Response"))
        .await?
        .map_err(|error| portal_operation_error(stage, error))?;
    Ok((request, responses))
}

async fn close_request(request: &Proxy<'_>) {
    let _ = request.call_noreply("Close", &()).await;
}

fn predicted_request_path(
    connection: &Connection,
    handle_token: &str,
) -> Result<OwnedObjectPath, WorkerError> {
    let unique_name = connection.unique_name().ok_or_else(|| {
        WorkerError::fatal(
            PortalErrorStage::Protocol,
            "session bus connection has no unique name",
        )
    })?;
    let sender = unique_name
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    OwnedObjectPath::try_from(format!("{REQUEST_PATH_PREFIX}/{sender}/{handle_token}"))
        .map_err(|error| WorkerError::fatal(PortalErrorStage::Protocol, error))
}

fn random_token(prefix: &str) -> String {
    format!("radial_{prefix}_{}", Uuid::new_v4().simple())
}

fn extract_session_handle(
    results: &mut HashMap<String, OwnedValue>,
) -> Result<OwnedObjectPath, WorkerError> {
    let value = results.remove("session_handle").ok_or_else(|| {
        WorkerError::fatal(
            PortalErrorStage::CreateSession,
            "successful response omitted session_handle",
        )
    })?;
    let path = String::try_from(value)
        .map_err(|error| WorkerError::fatal(PortalErrorStage::CreateSession, error))?;
    OwnedObjectPath::try_from(path)
        .map_err(|error| WorkerError::fatal(PortalErrorStage::CreateSession, error))
}

fn effective_trigger(
    mut results: HashMap<String, OwnedValue>,
    expected_shortcut_id: &str,
) -> Result<ShortcutBinding, WorkerError> {
    let value = results.remove("shortcuts").ok_or_else(|| {
        WorkerError::fatal(
            PortalErrorStage::BindShortcuts,
            "successful response omitted shortcuts",
        )
    })?;
    let shortcuts = Vec::<(String, HashMap<String, OwnedValue>)>::try_from(value)
        .map_err(|error| WorkerError::fatal(PortalErrorStage::BindShortcuts, error))?;
    find_shortcut_binding(
        shortcuts,
        expected_shortcut_id,
        PortalErrorStage::BindShortcuts,
    )
}

fn find_shortcut_binding(
    shortcuts: Vec<(String, HashMap<String, OwnedValue>)>,
    expected_shortcut_id: &str,
    error_stage: PortalErrorStage,
) -> Result<ShortcutBinding, WorkerError> {
    for (shortcut_id, mut properties) in shortcuts {
        if shortcut_id != expected_shortcut_id {
            continue;
        }
        let trigger = properties
            .remove("trigger_description")
            .map(String::try_from)
            .transpose()
            .map_err(|error| WorkerError::fatal(error_stage, error))?;
        return Ok(ShortcutBinding::Bound {
            effective_trigger: trigger,
        });
    }
    Ok(ShortcutBinding::Missing)
}

#[derive(Debug, Eq, PartialEq)]
enum ShortcutBinding {
    Missing,
    Bound { effective_trigger: Option<String> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShortcutSignalKind {
    Activated,
    Deactivated,
}

#[derive(Debug)]
struct RawShortcutSignal {
    session_handle: OwnedObjectPath,
    shortcut_id: String,
    timestamp_ms: u64,
}

fn decode_shortcut_signal(
    message: &zbus::Message,
) -> Result<Option<(ShortcutSignalKind, RawShortcutSignal)>, WorkerError> {
    let kind = match message
        .header()
        .member()
        .map(zbus::names::MemberName::as_str)
    {
        Some("Activated") => ShortcutSignalKind::Activated,
        Some("Deactivated") => ShortcutSignalKind::Deactivated,
        _ => return Ok(None),
    };
    let (session_handle, shortcut_id, timestamp_ms, _options) = message
        .body()
        .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
        .map_err(|error| WorkerError::fatal(PortalErrorStage::DecodeSignal, error))?;
    Ok(Some((
        kind,
        RawShortcutSignal {
            session_handle,
            shortcut_id,
            timestamp_ms,
        },
    )))
}

fn decode_shortcuts_changed(
    message: &zbus::Message,
    expected_shortcut_id: &str,
) -> Result<(OwnedObjectPath, ShortcutBinding), WorkerError> {
    let (session_handle, shortcuts) = message
        .body()
        .deserialize::<(OwnedObjectPath, Vec<(String, HashMap<String, OwnedValue>)>)>()
        .map_err(|error| WorkerError::fatal(PortalErrorStage::DecodeSignal, error))?;
    let binding = find_shortcut_binding(
        shortcuts,
        expected_shortcut_id,
        PortalErrorStage::DecodeSignal,
    )?;
    Ok((session_handle, binding))
}

struct SignalCorrelator<'a> {
    generation: u128,
    next_ordinal: u64,
    active: Option<ActivePortalActivation>,
    session_handle: &'a OwnedObjectPath,
    config: &'a PortalShortcutConfig,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActivePortalActivation {
    token: PortalActivationToken,
    activated_at_ms: u64,
}

impl<'a> SignalCorrelator<'a> {
    fn new(session_handle: &'a OwnedObjectPath, config: &'a PortalShortcutConfig) -> Self {
        Self {
            generation: Uuid::new_v4().as_u128(),
            next_ordinal: 1,
            active: None,
            session_handle,
            config,
        }
    }

    fn handle(
        &mut self,
        kind: ShortcutSignalKind,
        signal: &RawShortcutSignal,
    ) -> Result<Option<PortalShortcutEvent>, WorkerError> {
        if &signal.session_handle != self.session_handle
            || signal.shortcut_id != self.config.shortcut_id
        {
            return Ok(None);
        }
        match kind {
            ShortcutSignalKind::Activated => {
                if self.active.is_some() {
                    return Ok(None);
                }
                let activation = PortalActivationToken {
                    generation: self.generation,
                    ordinal: self.next_ordinal,
                };
                self.next_ordinal = self.next_ordinal.checked_add(1).ok_or_else(|| {
                    WorkerError::fatal(
                        PortalErrorStage::Protocol,
                        "portal activation ordinal exhausted",
                    )
                })?;
                self.active = Some(ActivePortalActivation {
                    token: activation,
                    activated_at_ms: signal.timestamp_ms,
                });
                Ok(Some(PortalShortcutEvent::Pressed {
                    shortcut_id: self.config.shortcut_id.clone(),
                    menu_id: self.config.menu_id.clone(),
                    activation,
                    timestamp_ms: signal.timestamp_ms,
                }))
            }
            ShortcutSignalKind::Deactivated => {
                let Some(active) = self.active else {
                    return Ok(None);
                };
                if signal.timestamp_ms < active.activated_at_ms {
                    return Ok(None);
                }
                self.active = None;
                Ok(Some(PortalShortcutEvent::Released {
                    shortcut_id: self.config.shortcut_id.clone(),
                    menu_id: self.config.menu_id.clone(),
                    activation: active.token,
                    timestamp_ms: signal.timestamp_ms,
                }))
            }
        }
    }

    fn cancel(&mut self, reason: PortalCancellationReason) -> Option<PortalShortcutEvent> {
        let activation = self.active.take()?.token;
        Some(PortalShortcutEvent::Cancelled {
            shortcut_id: self.config.shortcut_id.clone(),
            menu_id: self.config.menu_id.clone(),
            activation,
            reason,
        })
    }
}

#[derive(Debug)]
enum IncomingSignal {
    Stopped,
    Portal(Option<zbus::Message>),
    SessionClosed(Option<zbus::Message>),
    OwnerChanged,
}

async fn signal_loop(
    session_handle: &OwnedObjectPath,
    portal_signals: &mut SignalStream<'static>,
    closed_signals: &mut SignalStream<'static>,
    owner_changes: &mut OwnerChangedStream<'_>,
    config: &PortalShortcutConfig,
    events: &SyncSender<PortalShortcutEvent>,
    stop: &StopReceiver<()>,
) -> Result<(), WorkerError> {
    let mut correlator = SignalCorrelator::new(session_handle, config);

    loop {
        match next_signal(stop, portal_signals, closed_signals, owner_changes).await {
            IncomingSignal::Stopped => return Err(WorkerError::Stopped),
            IncomingSignal::Portal(Some(message)) => {
                let removed = match process_portal_signal(&message, &mut correlator, events) {
                    Ok(removed) => removed,
                    Err(error) => {
                        emit_cancel(
                            &mut correlator,
                            events,
                            PortalCancellationReason::PortalDisconnected,
                        )?;
                        return Err(error);
                    }
                };
                if removed {
                    return finish_unavailable(
                        &mut correlator,
                        events,
                        PortalCancellationReason::ShortcutRemoved,
                        PortalUnavailableReason::ShortcutRemoved,
                    );
                }
            }
            IncomingSignal::Portal(None)
            | IncomingSignal::OwnerChanged
            | IncomingSignal::SessionClosed(None) => {
                return finish_retry(
                    &mut correlator,
                    events,
                    PortalCancellationReason::PortalDisconnected,
                    PortalRetryReason::PortalDisconnected,
                );
            }
            IncomingSignal::SessionClosed(Some(_message)) => {
                return finish_retry(
                    &mut correlator,
                    events,
                    PortalCancellationReason::SessionClosed,
                    PortalRetryReason::SessionClosed,
                );
            }
        }
    }
}

async fn next_signal(
    stop: &StopReceiver<()>,
    portal_signals: &mut SignalStream<'static>,
    closed_signals: &mut SignalStream<'static>,
    owner_changes: &mut OwnerChangedStream<'_>,
) -> IncomingSignal {
    future::race(
        async {
            let _ = stop.recv().await;
            IncomingSignal::Stopped
        },
        future::race(
            async { IncomingSignal::Portal(portal_signals.next().await) },
            future::race(
                async { IncomingSignal::SessionClosed(closed_signals.next().await) },
                async {
                    let _ = owner_changes.next().await;
                    IncomingSignal::OwnerChanged
                },
            ),
        ),
    )
    .await
}

fn process_portal_signal(
    message: &zbus::Message,
    correlator: &mut SignalCorrelator<'_>,
    events: &SyncSender<PortalShortcutEvent>,
) -> Result<bool, WorkerError> {
    if message
        .header()
        .member()
        .map(zbus::names::MemberName::as_str)
        == Some("ShortcutsChanged")
    {
        let (session_handle, binding) =
            decode_shortcuts_changed(message, &correlator.config.shortcut_id)?;
        return Ok(
            session_handle == *correlator.session_handle && binding == ShortcutBinding::Missing
        );
    }
    if let Some((kind, signal)) = decode_shortcut_signal(message)?
        && let Some(event) = correlator.handle(kind, &signal)?
    {
        deliver(events, event)?;
    }
    Ok(false)
}

fn finish_unavailable(
    correlator: &mut SignalCorrelator<'_>,
    events: &SyncSender<PortalShortcutEvent>,
    cancellation_reason: PortalCancellationReason,
    unavailable_reason: PortalUnavailableReason,
) -> Result<(), WorkerError> {
    emit_cancel(correlator, events, cancellation_reason)?;
    deliver(
        events,
        PortalShortcutEvent::Unavailable {
            reason: unavailable_reason,
        },
    )
}

fn finish_retry(
    correlator: &mut SignalCorrelator<'_>,
    events: &SyncSender<PortalShortcutEvent>,
    cancellation_reason: PortalCancellationReason,
    retry_reason: PortalRetryReason,
) -> Result<(), WorkerError> {
    emit_cancel(correlator, events, cancellation_reason)?;
    Err(WorkerError::retry(retry_reason))
}

fn emit_cancel(
    correlator: &mut SignalCorrelator<'_>,
    events: &SyncSender<PortalShortcutEvent>,
    reason: PortalCancellationReason,
) -> Result<(), WorkerError> {
    if let Some(event) = correlator.cancel(reason) {
        deliver(events, event)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(value.to_owned()).expect("valid test object path")
    }

    fn config() -> PortalShortcutConfig {
        PortalShortcutConfig::main_menu()
    }

    fn raw(session: &str, shortcut_id: &str, timestamp_ms: u64) -> RawShortcutSignal {
        RawShortcutSignal {
            session_handle: path(session),
            shortcut_id: shortcut_id.to_owned(),
            timestamp_ms,
        }
    }

    fn owned_string(value: &str) -> OwnedValue {
        OwnedValue::try_from(Value::from(value.to_owned())).expect("owned string value")
    }

    #[test]
    fn default_binding_uses_xdg_logo_trigger_and_stable_identity() {
        let config = config();
        assert_eq!(config.app_id, DEFAULT_APP_ID);
        assert_eq!(config.shortcut_id, "main");
        assert_eq!(config.menu_id, "main");
        assert_eq!(config.preferred_trigger.as_deref(), Some("LOGO+space"));
    }

    #[test]
    fn bound_subset_requires_the_exact_shortcut_and_reads_effective_trigger() {
        let mut other_properties = HashMap::new();
        other_properties.insert("trigger_description".to_owned(), owned_string("Alt+Space"));
        assert_eq!(
            find_shortcut_binding(
                vec![("other".to_owned(), other_properties)],
                "main",
                PortalErrorStage::BindShortcuts,
            )
            .expect("valid subset"),
            ShortcutBinding::Missing
        );

        let mut main_properties = HashMap::new();
        main_properties.insert(
            "trigger_description".to_owned(),
            owned_string("Super+Space"),
        );
        assert_eq!(
            find_shortcut_binding(
                vec![("main".to_owned(), main_properties)],
                "main",
                PortalErrorStage::BindShortcuts,
            )
            .expect("valid binding"),
            ShortcutBinding::Bound {
                effective_trigger: Some("Super+Space".to_owned()),
            }
        );
    }

    #[test]
    fn bind_response_codes_are_terminal_application_outcomes_or_malformed() {
        assert!(matches!(
            classify_bind_response(
                PortalResponse {
                    code: 1,
                    results: HashMap::new(),
                },
                "main",
            ),
            Ok(BindOutcome::Denied(PortalApprovalResponse::Cancelled))
        ));
        assert!(matches!(
            classify_bind_response(
                PortalResponse {
                    code: 2,
                    results: HashMap::new(),
                },
                "main",
            ),
            Ok(BindOutcome::Denied(PortalApprovalResponse::Failed(2)))
        ));
        assert!(matches!(
            classify_bind_response(
                PortalResponse {
                    code: 3,
                    results: HashMap::new(),
                },
                "main",
            ),
            Err(WorkerError::Fatal {
                stage: PortalErrorStage::BindShortcuts,
                ..
            })
        ));
    }

    #[test]
    fn bounded_delivery_fails_closed_when_consumer_stalls() {
        let (sender, _source) = sync_channel(1);
        deliver(
            &sender,
            PortalShortcutEvent::ApprovalDenied {
                response: PortalApprovalResponse::Cancelled,
            },
        )
        .expect("first event fits");
        assert!(matches!(
            deliver(
                &sender,
                PortalShortcutEvent::Retrying {
                    reason: PortalRetryReason::PortalDisconnected,
                    attempt: 1,
                    delay: INITIAL_RETRY_DELAY,
                },
            ),
            Err(WorkerError::DeliveryClosed)
        ));
    }

    #[test]
    fn owner_loss_during_session_creation_is_retryable_without_terminal_event() {
        assert!(matches!(
            resolve_create_wait(CreateWait::OwnerChanged),
            Err(WorkerError::Retry {
                reason: PortalRetryReason::PortalDisconnected,
                ready_for: None,
            })
        ));
    }

    #[test]
    fn create_session_nonzero_response_codes_fail_closed_without_retrying() {
        for code in [1, 2, 3] {
            assert!(matches!(
                classify_create_response(PortalResponse {
                    code,
                    results: HashMap::new(),
                }),
                Err(WorkerError::Fatal {
                    stage: PortalErrorStage::CreateSession,
                    ..
                })
            ));
        }
    }

    #[test]
    fn retry_backoff_is_exponential_and_saturates_at_thirty_seconds() {
        let mut backoff = RetryBackoff::default();
        let expected_delays_ms = [250, 500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000];

        for (index, expected_delay_ms) in expected_delays_ms.into_iter().enumerate() {
            let schedule = backoff.schedule(None);
            assert_eq!(
                schedule.attempt,
                u32::try_from(index + 1).expect("small index")
            );
            assert_eq!(schedule.delay, Duration::from_millis(expected_delay_ms));
        }
    }

    #[test]
    fn brief_ready_session_does_not_reset_flapping_backoff() {
        let mut backoff = RetryBackoff::default();
        assert_eq!(backoff.schedule(None).attempt, 1);
        assert_eq!(
            backoff.schedule(Some(
                HEALTHY_SESSION_RESET_AFTER
                    .checked_sub(Duration::from_nanos(1))
                    .expect("healthy threshold exceeds one nanosecond"),
            )),
            RetrySchedule {
                attempt: 2,
                delay: Duration::from_millis(500),
            }
        );
    }

    #[test]
    fn stable_ready_session_resets_backoff() {
        let mut backoff = RetryBackoff::default();
        assert_eq!(backoff.schedule(None).attempt, 1);
        assert_eq!(backoff.schedule(None).attempt, 2);
        assert_eq!(
            backoff.schedule(Some(HEALTHY_SESSION_RESET_AFTER)),
            RetrySchedule {
                attempt: 1,
                delay: INITIAL_RETRY_DELAY,
            }
        );
    }

    #[test]
    fn retry_wait_is_unparked_by_shutdown_well_before_maximum_delay() {
        let (stop, stop_receiver) = async_channel::bounded(1);
        let park_barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker_barrier = std::sync::Arc::clone(&park_barrier);
        let worker = thread::spawn(move || {
            wait_for_retry_with(&stop_receiver, MAX_RETRY_DELAY, || {
                worker_barrier.wait();
            })
        });
        park_barrier.wait();

        let shutdown_started = Instant::now();
        stop.try_send(()).expect("stop channel should be open");
        worker.thread().unpark();
        let result = worker.join().expect("retry worker should not panic");

        assert!(matches!(result, Err(WorkerError::Stopped)));
        assert!(shutdown_started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn transport_error_classification_is_explicit_and_fail_closed_by_default() {
        let retryable = portal_operation_error(
            PortalErrorStage::Connect,
            io::Error::new(io::ErrorKind::ConnectionRefused, "portal unavailable").into(),
        );
        assert!(matches!(
            retryable,
            WorkerError::Retry {
                reason: PortalRetryReason::Transport {
                    stage: PortalErrorStage::Connect,
                    ..
                },
                ready_for: None,
            }
        ));

        assert!(matches!(
            portal_operation_error(PortalErrorStage::Connect, zbus::Error::Unsupported),
            WorkerError::Fatal {
                stage: PortalErrorStage::Connect,
                ..
            }
        ));
        assert!(is_retryable_dbus_error_name(
            "org.freedesktop.DBus.Error.ServiceUnknown"
        ));
        assert!(!is_retryable_dbus_error_name(
            "org.freedesktop.DBus.Error.AccessDenied"
        ));
    }

    #[test]
    fn request_handle_mismatch_fails_closed() {
        let predicted = path("/org/freedesktop/portal/desktop/request/test/predicted");
        let returned = path("/org/freedesktop/portal/desktop/request/test/returned");
        assert!(
            validate_returned_request_path(
                &predicted,
                &predicted,
                PortalErrorStage::CreateSession,
            )
            .is_ok()
        );
        assert!(matches!(
            validate_returned_request_path(&predicted, &returned, PortalErrorStage::CreateSession,),
            Err(WorkerError::Fatal {
                stage: PortalErrorStage::CreateSession,
                ..
            })
        ));
    }

    #[test]
    fn rejects_pre_v1_global_shortcuts_portal() {
        assert!(matches!(
            validate_portal_version(0),
            Err(WorkerError::Fatal {
                stage: PortalErrorStage::ReadVersion,
                ..
            })
        ));
        assert!(validate_portal_version(1).is_ok());
        assert!(validate_portal_version(2).is_ok());
    }

    #[test]
    fn shortcut_removal_cancels_exact_token_before_unavailable() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        let pressed = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 100),
            )
            .expect("press accepted")
            .expect("press event");
        let PortalShortcutEvent::Pressed { activation, .. } = pressed else {
            panic!("expected press")
        };
        let (sender, source) = sync_channel(2);
        finish_unavailable(
            &mut correlator,
            &sender,
            PortalCancellationReason::ShortcutRemoved,
            PortalUnavailableReason::ShortcutRemoved,
        )
        .expect("terminal events delivered");

        assert!(matches!(
            source.try_recv().expect("cancellation first"),
            PortalShortcutEvent::Cancelled {
                activation: cancelled,
                reason: PortalCancellationReason::ShortcutRemoved,
                ..
            } if cancelled == activation
        ));
        assert_eq!(
            source.try_recv().expect("unavailable second"),
            PortalShortcutEvent::Unavailable {
                reason: PortalUnavailableReason::ShortcutRemoved,
            }
        );
    }

    #[test]
    fn transient_disconnect_cancels_exact_token_without_terminal_unavailable() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        correlator.generation = 11;
        let pressed = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 100),
            )
            .expect("press accepted")
            .expect("press event");
        let PortalShortcutEvent::Pressed { activation, .. } = pressed else {
            panic!("expected press")
        };
        let (sender, source) = sync_channel(2);
        let result = finish_retry(
            &mut correlator,
            &sender,
            PortalCancellationReason::PortalDisconnected,
            PortalRetryReason::PortalDisconnected,
        );

        assert!(matches!(
            result,
            Err(WorkerError::Retry {
                reason: PortalRetryReason::PortalDisconnected,
                ready_for: None,
            })
        ));
        assert!(matches!(
            source.try_recv().expect("cancellation first"),
            PortalShortcutEvent::Cancelled {
                activation: cancelled,
                reason: PortalCancellationReason::PortalDisconnected,
                ..
            } if cancelled == activation
        ));
        assert!(matches!(
            source.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn rejects_empty_required_fields() {
        let mut config = config();
        config.menu_id.clear();
        assert!(matches!(
            config.validate(),
            Err(PortalStartError::InvalidConfig { field: "menu_id" })
        ));
    }

    #[test]
    fn correlates_press_and_release_with_exact_typed_token() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        correlator.generation = 7;

        let pressed = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 100),
            )
            .expect("signal accepted")
            .expect("press event");
        let PortalShortcutEvent::Pressed { activation, .. } = pressed else {
            panic!("expected press")
        };
        assert_eq!(
            activation,
            PortalActivationToken {
                generation: 7,
                ordinal: 1,
            }
        );

        let released = correlator
            .handle(
                ShortcutSignalKind::Deactivated,
                &raw(session.as_str(), "main", 140),
            )
            .expect("signal accepted")
            .expect("release event");
        assert!(matches!(
            released,
            PortalShortcutEvent::Released {
                activation: released_token,
                timestamp_ms: 140,
                ..
            } if released_token == activation
        ));
    }

    #[test]
    fn ignores_duplicate_activation_but_retains_down_state() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        let first = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 1),
            )
            .expect("signal accepted")
            .expect("press event");
        assert!(
            correlator
                .handle(
                    ShortcutSignalKind::Activated,
                    &raw(session.as_str(), "main", 2),
                )
                .expect("duplicate is valid")
                .is_none()
        );
        let released = correlator
            .handle(
                ShortcutSignalKind::Deactivated,
                &raw(session.as_str(), "main", 3),
            )
            .expect("release accepted")
            .expect("release event");
        let PortalShortcutEvent::Pressed {
            activation: press_token,
            ..
        } = first
        else {
            panic!("expected press")
        };
        assert!(matches!(
            released,
            PortalShortcutEvent::Released { activation, .. } if activation == press_token
        ));
    }

    #[test]
    fn filters_wrong_session_and_shortcut_exactly() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        assert!(
            correlator
                .handle(
                    ShortcutSignalKind::Activated,
                    &raw(
                        "/org/freedesktop/portal/desktop/session/other/session",
                        "main",
                        1
                    )
                )
                .expect("wrong session is ignored")
                .is_none()
        );
        assert!(
            correlator
                .handle(
                    ShortcutSignalKind::Activated,
                    &raw(session.as_str(), "other", 2),
                )
                .expect("wrong shortcut is ignored")
                .is_none()
        );
        assert!(correlator.active.is_none());
    }

    #[test]
    fn ignores_stray_deactivation() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        assert!(
            correlator
                .handle(
                    ShortcutSignalKind::Deactivated,
                    &raw(session.as_str(), "main", 5),
                )
                .expect("stray release is valid")
                .is_none()
        );
    }

    #[test]
    fn earlier_deactivation_does_not_consume_down_state() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        let pressed = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 100),
            )
            .expect("press accepted")
            .expect("press event");
        let PortalShortcutEvent::Pressed {
            activation: press_token,
            ..
        } = pressed
        else {
            panic!("expected press")
        };

        assert!(
            correlator
                .handle(
                    ShortcutSignalKind::Deactivated,
                    &raw(session.as_str(), "main", 99),
                )
                .expect("earlier release is ignored safely")
                .is_none()
        );
        let released = correlator
            .handle(
                ShortcutSignalKind::Deactivated,
                &raw(session.as_str(), "main", 101),
            )
            .expect("later release accepted")
            .expect("release event");
        assert!(matches!(
            released,
            PortalShortcutEvent::Released { activation, .. } if activation == press_token
        ));
    }

    #[test]
    fn cancellation_consumes_the_exact_active_token() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut correlator = SignalCorrelator::new(&session, &config);
        let pressed = correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 10),
            )
            .expect("press accepted")
            .expect("press event");
        let PortalShortcutEvent::Pressed {
            activation: press_token,
            ..
        } = pressed
        else {
            panic!("expected press")
        };
        assert!(matches!(
            correlator.cancel(PortalCancellationReason::SessionClosed),
            Some(PortalShortcutEvent::Cancelled {
                activation,
                reason: PortalCancellationReason::SessionClosed,
                ..
            }) if activation == press_token
        ));
        assert!(
            correlator
                .cancel(PortalCancellationReason::SessionClosed)
                .is_none()
        );
    }

    #[test]
    fn tokens_are_not_reused_across_worker_generations() {
        let session = path("/org/freedesktop/portal/desktop/session/test/session");
        let config = config();
        let mut first = SignalCorrelator::new(&session, &config);
        let mut second = SignalCorrelator::new(&session, &config);
        first.generation = 1;
        second.generation = 2;
        let token = |correlator: &mut SignalCorrelator<'_>| match correlator
            .handle(
                ShortcutSignalKind::Activated,
                &raw(session.as_str(), "main", 1),
            )
            .expect("press accepted")
            .expect("press event")
        {
            PortalShortcutEvent::Pressed { activation, .. } => activation,
            _ => panic!("expected press"),
        };
        assert_ne!(token(&mut first), token(&mut second));
    }

    #[test]
    fn activation_token_display_is_stable() {
        let token = PortalActivationToken {
            generation: 0xabu128,
            ordinal: 42,
        };
        assert_eq!(token.to_string(), "000000000000000000000000000000ab:42");
    }
}
