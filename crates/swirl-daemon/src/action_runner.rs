//! Shell-free action spawning, serialized keyboard input, and nonblocking completion.
//!
//! [`ActionRunner::spawn`] starts a validated [`Action`] without invoking a
//! shell. The caller is responsible for invoking it only after the overlay-hide
//! acknowledgement. [`ActionRunner::reap_finished`] uses
//! [`Child::try_wait`](std::process::Child::try_wait), so it is safe to call
//! from a single-threaded event-loop callback.

use crate::input_actions::{self, InputError};
use std::ffi::OsStr;
use std::io;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use swirl_core::menu::{
    Action, DesktopEntryValidationError, OpenValidationError, validate_desktop_entry_id,
    validate_open_target,
};
use swirl_core::session::InvocationId;

/// Default limit on children that may be awaiting completion at once.
pub const DEFAULT_MAX_RUNNING_ACTIONS: usize = 32;

/// Suggested interval for polling while at least one action is running.
pub const DEFAULT_REAP_INTERVAL: Duration = Duration::from_millis(50);

const MISSING_EXECUTABLE: &str = "<missing>";
const BLANK_EXECUTABLE: &str = "<blank>";
#[cfg(unix)]
const GTK_LAUNCH_ENV: &str = "SWIRL_GTK_LAUNCH";
#[cfg(unix)]
const GIO_ENV: &str = "SWIRL_GIO";
#[cfg(unix)]
const DEFAULT_GTK_LAUNCH: &str = "gtk-launch";
#[cfg(unix)]
const DEFAULT_GIO: &str = "gio";

/// Executables used to implement desktop-integrated actions.
///
/// Direct [`Action::Exec`] actions do not use these tools. On Linux the default reads
/// `SWIRL_GTK_LAUNCH` and `SWIRL_GIO`, falling back to
/// `gtk-launch` and `gio` respectively. Explicit construction is useful for a
/// hermetic installation or test without introducing a shell command string.
/// Windows always uses the native application handler and ignores overrides.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionTools {
    gtk_launch: String,
    gio: String,
}

impl ActionTools {
    /// Creates an explicit desktop-entry launcher and default-handler opener.
    #[must_use]
    pub fn new(gtk_launch: impl Into<String>, gio: impl Into<String>) -> Self {
        Self {
            gtk_launch: gtk_launch.into(),
            gio: gio.into(),
        }
    }

    /// Reads tool overrides from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        #[cfg(unix)]
        {
            Self::from_lookup(|variable| std::env::var(variable).ok())
        }
        #[cfg(windows)]
        {
            Self::new("windows-application", "windows-open")
        }
    }

    /// Returns the executable used for [`Action::DesktopEntry`].
    #[must_use]
    pub fn gtk_launch(&self) -> &str {
        &self.gtk_launch
    }

    /// Returns the executable used for [`Action::Open`].
    #[must_use]
    pub fn gio(&self) -> &str {
        &self.gio
    }

    #[cfg(unix)]
    fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Self {
        Self::new(
            lookup(GTK_LAUNCH_ENV).unwrap_or_else(|| DEFAULT_GTK_LAUNCH.to_owned()),
            lookup(GIO_ENV).unwrap_or_else(|| DEFAULT_GIO.to_owned()),
        )
    }
}

impl Default for ActionTools {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Opaque identifier assigned to one launch attempt.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ActionTicket(u64);

impl ActionTicket {
    /// Returns the wire- and log-friendly numeric identifier.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Stable metadata used to correlate an action with its selected leaf.
///
/// It intentionally cannot contain the action's argument vector.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionContext {
    /// Invocation whose hide acknowledgement authorized this launch.
    pub invocation_id: InvocationId,
    /// Stable ID of the selected leaf.
    pub leaf_id: String,
}

impl ActionContext {
    /// Creates action correlation metadata without retaining any argv data.
    #[must_use]
    pub fn new(invocation_id: InvocationId, leaf_id: impl Into<String>) -> Self {
        Self {
            invocation_id,
            leaf_id: leaf_id.into(),
        }
    }
}

/// Why an action could not be spawned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnError {
    /// Keyboard input was invalid or another keyboard action is in progress.
    InputBusyOrInvalid,
    /// Script callbacks must be resolved by the scripting worker first.
    ScriptCallback,
    /// The action had no executable element.
    EmptyArgv,
    /// The executable contained only whitespace.
    BlankExecutable,
    /// A desktop-file ID failed the bounded core validation rules.
    InvalidDesktopEntry {
        /// Content-free reason for rejecting the ID.
        reason: DesktopEntryValidationError,
    },
    /// A default-handler target failed the bounded core validation rules.
    InvalidOpen {
        /// Content-free reason for rejecting the target.
        reason: OpenValidationError,
    },
    /// The configured concurrent-child limit was already reached.
    AtCapacity {
        /// Maximum number of children the runner accepts at once.
        limit: usize,
    },
    /// The operating system rejected the spawn request.
    Os {
        /// Stable, portable classification of the error.
        kind: io::ErrorKind,
        /// Platform error number, when one was supplied.
        raw_os_error: Option<i32>,
    },
}

/// The terminal outcome of an action launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionOutcome {
    /// An input action failed, timed out, or was cancelled.
    InputError(InputError),
    /// The process exited successfully.
    Success,
    /// The process exited unsuccessfully with a numeric status.
    ExitCode {
        /// Process exit status.
        code: i32,
    },
    /// The process was terminated by a Unix signal.
    Signaled {
        /// Unix signal number.
        signal: i32,
    },
    /// No child was started.
    SpawnError(SpawnError),
}

/// A completed launch, including stable correlation data.
///
/// The runner retains no argument strings after spawning. Consequently this
/// report contains the executable basename but never its arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionReport {
    /// Runner-assigned launch identifier.
    pub ticket: ActionTicket,
    /// Invocation and leaf identifiers supplied to [`ActionRunner::spawn`].
    pub context: ActionContext,
    /// Executable basename, with any directory prefix removed.
    pub executable: String,
    /// How the action completed or why it failed to start.
    pub outcome: ActionOutcome,
    /// Elapsed time from immediately before spawning through completion.
    pub duration: Duration,
}

/// A nonblocking wait error for a child that remains tracked for a later poll.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReapError {
    /// Runner-assigned launch identifier.
    pub ticket: ActionTicket,
    /// Invocation and leaf identifiers; never argv data.
    pub context: ActionContext,
    /// Executable basename; arguments are never retained.
    pub executable: String,
    /// Stable, portable classification of the error.
    pub kind: io::ErrorKind,
    /// Platform error number, when one was supplied.
    pub raw_os_error: Option<i32>,
}

/// Results from one nonblocking child-reaping pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReapBatch {
    /// Actions that reached a terminal state during this pass.
    pub completed: Vec<ActionReport>,
    /// Children whose status could not be read and remain tracked.
    pub errors: Vec<ReapError>,
}

impl ReapBatch {
    /// Returns whether this pass produced no reports or wait errors.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.completed.is_empty() && self.errors.is_empty()
    }
}

/// Bounded process owner for a single-threaded event loop.
///
/// Immediately before each spawn, the runner marks every file descriptor from
/// 3 upward close-on-exec with the thread-safe `close_fds` helper. This covers
/// the daemon control socket and any other internal descriptors without a
/// racy `pre_exec` callback.
pub struct ActionRunner {
    input: Option<RunningInput>,
    stop_input: Arc<AtomicBool>,
    running: Vec<RunningAction>,
    max_running: usize,
    next_ticket: u64,
    tools: ActionTools,
}

impl ActionRunner {
    /// Creates a runner with [`DEFAULT_MAX_RUNNING_ACTIONS`] child slots.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit_and_tools(DEFAULT_MAX_RUNNING_ACTIONS, ActionTools::from_env())
    }

    /// Creates a runner with an explicit concurrent-child limit.
    ///
    /// A limit of zero is valid and causes every spawn to return an
    /// [`SpawnError::AtCapacity`] report.
    #[must_use]
    pub fn with_limit(max_running: usize) -> Self {
        Self::with_limit_and_tools(max_running, ActionTools::from_env())
    }

    /// Creates a runner with explicit desktop-integration tools.
    #[must_use]
    pub fn with_tools(tools: ActionTools) -> Self {
        Self::with_limit_and_tools(DEFAULT_MAX_RUNNING_ACTIONS, tools)
    }

    /// Creates a runner with an explicit child limit and integration tools.
    ///
    /// A limit of zero is valid and causes every otherwise-valid spawn to
    /// return a [`SpawnError::AtCapacity`] report.
    #[must_use]
    pub fn with_limit_and_tools(max_running: usize, tools: ActionTools) -> Self {
        Self {
            input: None,
            stop_input: Arc::new(AtomicBool::new(false)),
            running: Vec::new(),
            max_running,
            next_ticket: 1,
            tools,
        }
    }

    /// Spawns an action directly, with null standard streams.
    ///
    /// This function never invokes a shell. On success, it stores only the
    /// child handle, executable basename, start time, and `context`. On
    /// failure, it returns a complete report immediately and starts no child.
    ///
    /// # Errors
    ///
    /// Returns an [`ActionReport`] whose outcome is
    /// [`ActionOutcome::SpawnError`] when the action is invalid, the runner is
    /// at capacity, or the operating system rejects the spawn request.
    pub fn spawn(
        &mut self,
        context: ActionContext,
        action: &Action,
    ) -> Result<ActionTicket, ActionReport> {
        self.spawn_with_files(context, action, &[])
    }

    pub(crate) fn spawn_with_files(
        &mut self,
        context: ActionContext,
        action: &Action,
        files: &[PathBuf],
    ) -> Result<ActionTicket, ActionReport> {
        self.spawn_targeted(
            context,
            action,
            files,
            #[cfg(windows)]
            swirl_windows::actions::Foreground::capture(),
        )
    }

    /// Start an action with the focus identity captured before showing the menu.
    ///
    /// # Errors
    /// Returns a content-free report when the action cannot be started.
    #[cfg(windows)]
    pub fn spawn_for_window(
        &mut self,
        context: ActionContext,
        action: &Action,
        files: &[PathBuf],
        target: Option<swirl_windows::actions::Foreground>,
    ) -> Result<ActionTicket, ActionReport> {
        self.spawn_targeted(context, action, files, target)
    }

    fn spawn_targeted(
        &mut self,
        context: ActionContext,
        action: &Action,
        files: &[PathBuf],
        #[cfg(windows)] target: Option<swirl_windows::actions::Foreground>,
    ) -> Result<ActionTicket, ActionReport> {
        debug_assert!(files.is_empty() || matches!(action, Action::Exec { .. }));
        let started_at = Instant::now();
        let ticket = self.allocate_ticket();
        let executable = action_executable_name_with_tools(action, &self.tools);

        let failure = validate_spawn_action(action, &self.tools)
            .err()
            .or_else(|| {
                (self.running_count() >= self.max_running).then_some(SpawnError::AtCapacity {
                    limit: self.max_running,
                })
            });
        if let Some(error) = failure {
            return Err(spawn_error_report(
                ticket, context, executable, started_at, error,
            ));
        }

        if let Action::Input { sequence } = action {
            if self.input.is_some() {
                return Err(spawn_error_report(
                    ticket,
                    context,
                    executable,
                    started_at,
                    SpawnError::InputBusyOrInvalid,
                ));
            }
            let sequence = sequence.clone();
            let stop = Arc::clone(&self.stop_input);
            let handle = std::thread::Builder::new()
                .name("swirl-keyboard".into())
                .spawn(move || {
                    input_actions::execute(
                        &sequence,
                        &stop,
                        #[cfg(windows)]
                        target,
                    )
                });
            return match handle {
                Ok(handle) => {
                    self.input = Some(RunningInput {
                        ticket,
                        context,
                        executable,
                        started_at,
                        handle,
                    });
                    Ok(ticket)
                }
                Err(error) => Err(spawn_error_report(
                    ticket,
                    context,
                    executable,
                    started_at,
                    SpawnError::Os {
                        kind: error.kind(),
                        raw_os_error: error.raw_os_error(),
                    },
                )),
            };
        }
        #[cfg(unix)]
        let launched = {
            let mut command = command_for_action(action, &self.tools);
            command.args(files);
            close_fds::set_fds_cloexec_threadsafe(3, &[]);
            command.spawn()
        };
        #[cfg(windows)]
        let launched = WindowsLaunch::start(action, files);
        match launched {
            Ok(child) => {
                self.running.push(RunningAction {
                    ticket,
                    context,
                    executable,
                    child,
                    started_at,
                });
                Ok(ticket)
            }
            Err(error) => {
                let error = SpawnError::Os {
                    kind: error.kind(),
                    raw_os_error: error.raw_os_error(),
                };
                Err(spawn_error_report(
                    ticket, context, executable, started_at, error,
                ))
            }
        }
    }

    /// Reaps every child that has already completed without blocking.
    ///
    /// A child whose `try_wait` call fails remains owned by the runner so a
    /// later pass can still reap it. Reports are emitted in runner insertion
    /// order among the children observed as complete in this pass.
    #[must_use]
    pub fn reap_finished(&mut self) -> ReapBatch {
        let mut completed = Vec::new();
        let mut errors = Vec::new();
        if self
            .input
            .as_ref()
            .is_some_and(|input| input.handle.is_finished())
            && let Some(input) = self.input.take()
        {
            let outcome = match input.handle.join() {
                Ok(Ok(())) => ActionOutcome::Success,
                Ok(Err(error)) => ActionOutcome::InputError(error),
                Err(_) => ActionOutcome::InputError(InputError::BackendFailed),
            };
            completed.push(ActionReport {
                ticket: input.ticket,
                context: input.context,
                executable: input.executable,
                outcome,
                duration: input.started_at.elapsed(),
            });
        }
        let mut index = 0;

        while index < self.running.len() {
            #[cfg(unix)]
            let result = self.running[index]
                .child
                .try_wait()
                .map(|status| status.map(outcome_from_status));
            #[cfg(windows)]
            let result = self.running[index].child.poll();
            match result {
                Ok(Some(outcome)) => {
                    let running = self.running.remove(index);
                    completed.push(ActionReport {
                        ticket: running.ticket,
                        context: running.context,
                        executable: running.executable,
                        outcome,
                        duration: running.started_at.elapsed(),
                    });
                }
                Ok(None) => index += 1,
                Err(error) => {
                    errors.push(ReapError {
                        ticket: self.running[index].ticket,
                        context: self.running[index].context.clone(),
                        executable: self.running[index].executable.clone(),
                        kind: error.kind(),
                        raw_os_error: error.raw_os_error(),
                    });
                    index += 1;
                }
            }
        }

        completed.sort_by_key(|report| report.ticket);
        ReapBatch { completed, errors }
    }

    /// Returns the number of children still awaiting completion.
    #[must_use]
    pub fn running_count(&self) -> usize {
        self.running.len() + usize::from(self.input.is_some())
    }

    /// Returns whether at least one child is awaiting completion.
    #[must_use]
    pub fn has_running(&self) -> bool {
        !self.running.is_empty() || self.input.is_some()
    }

    /// Whether the input worker currently owns a keyboard action.
    #[must_use]
    pub fn input_running(&self) -> bool {
        self.input.is_some()
    }

    fn allocate_ticket(&mut self) -> ActionTicket {
        let ticket = ActionTicket(self.next_ticket);
        self.next_ticket = self.next_ticket.wrapping_add(1).max(1);
        ticket
    }
}

impl Default for ActionRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ActionRunner {
    fn drop(&mut self) {
        self.stop_input.store(true, Ordering::Relaxed);
        if let Some(input) = self.input.take() {
            let _ = input.handle.join();
        }
    }
}

struct RunningInput {
    ticket: ActionTicket,
    context: ActionContext,
    executable: String,
    started_at: Instant,
    handle: JoinHandle<Result<(), InputError>>,
}

struct RunningAction {
    ticket: ActionTicket,
    context: ActionContext,
    executable: String,
    #[cfg(unix)]
    child: Child,
    #[cfg(windows)]
    child: WindowsLaunch,
    started_at: Instant,
}

fn validate_spawn_action(action: &Action, tools: &ActionTools) -> Result<(), SpawnError> {
    let program = match action {
        Action::Exec { argv } => {
            let Some(program) = argv.first() else {
                return Err(SpawnError::EmptyArgv);
            };
            program
        }
        Action::DesktopEntry { id } => {
            validate_desktop_entry_id(id)
                .map_err(|reason| SpawnError::InvalidDesktopEntry { reason })?;
            &tools.gtk_launch
        }
        Action::Open { target } => {
            validate_open_target(target).map_err(|reason| SpawnError::InvalidOpen { reason })?;
            &tools.gio
        }
        Action::Input { sequence } => {
            return input_actions::validate(sequence).map_err(|_| SpawnError::InputBusyOrInvalid);
        }
        Action::Callback { .. } => return Err(SpawnError::ScriptCallback),
    };

    if program.trim().is_empty() {
        Err(SpawnError::BlankExecutable)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn command_for_action(action: &Action, tools: &ActionTools) -> Command {
    let mut command = match action {
        Action::Exec { argv } => {
            let mut command = Command::new(&argv[0]);
            command.args(&argv[1..]);
            command
        }
        Action::DesktopEntry { id } => {
            let mut command = Command::new(&tools.gtk_launch);
            command.args(["--", id]);
            command
        }
        Action::Open { target } => {
            let mut command = Command::new(&tools.gio);
            command.args(["open", "--", target]);
            command
        }
        Action::Input { .. } | Action::Callback { .. } => unreachable!("non-process action"),
    };
    command
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .env_remove("SWIRL_FONT")
        .env_remove(GTK_LAUNCH_ENV)
        .env_remove(GIO_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(unix)]
pub(crate) fn action_executable_name(action: &Action) -> String {
    action_executable_name_with_tools(action, &ActionTools::from_env())
}

fn action_executable_name_with_tools(action: &Action, tools: &ActionTools) -> String {
    let executable = match action {
        Action::Exec { argv } => argv.first().map(String::as_str),
        Action::DesktopEntry { .. } => Some(tools.gtk_launch.as_str()),
        Action::Open { .. } => Some(tools.gio.as_str()),
        Action::Input { .. } => Some("keyboard-input"),
        Action::Callback { .. } => None,
    };
    executable_name(executable)
}

fn executable_name(executable: Option<&str>) -> String {
    let Some(executable) = executable else {
        return MISSING_EXECUTABLE.to_owned();
    };
    if executable.trim().is_empty() {
        return BLANK_EXECUTABLE.to_owned();
    }
    let resolved_self;
    let executable = if executable == "/proc/self/exe" {
        resolved_self = std::env::current_exe().ok();
        resolved_self
            .as_deref()
            .unwrap_or_else(|| Path::new(executable))
    } else {
        Path::new(executable)
    };
    executable
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(BLANK_EXECUTABLE)
        .to_owned()
}

fn spawn_error_report(
    ticket: ActionTicket,
    context: ActionContext,
    executable: String,
    started_at: Instant,
    error: SpawnError,
) -> ActionReport {
    ActionReport {
        ticket,
        context,
        executable,
        outcome: ActionOutcome::SpawnError(error),
        duration: started_at.elapsed(),
    }
}

fn outcome_from_status(status: ExitStatus) -> ActionOutcome {
    #[cfg(unix)]
    if let Some(signal) = status.signal() {
        return ActionOutcome::Signaled { signal };
    }
    if status.success() {
        ActionOutcome::Success
    } else {
        ActionOutcome::ExitCode {
            code: status
                .code()
                .expect("non-signaled process has an exit code"),
        }
    }
}

#[cfg(windows)]
enum WindowsLaunch {
    Process(Child),
    // Shell activation may reuse an existing process or wait on a DDE server.
    // Perform lookup and activation on a bounded worker, away from the UI.
    Shell(Option<JoinHandle<io::Result<()>>>),
}

#[cfg(windows)]
impl WindowsLaunch {
    fn start(action: &Action, files: &[PathBuf]) -> io::Result<Self> {
        use std::os::windows::process::CommandExt;
        let (name, installed) = match action {
            Action::Exec { argv } => {
                // Rust implicitly invokes cmd.exe for batch files. Do not let
                // a file-drop action put untrusted file names in a shell string.
                if Path::new(&argv[0]).extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd")
                }) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                return Command::new(&argv[0])
                    .args(&argv[1..])
                    .args(files)
                    .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map(Self::Process);
            }
            Action::DesktopEntry { id } => (id.clone(), true),
            Action::Open { target } => (target.clone(), false),
            Action::Input { .. } | Action::Callback { .. } => unreachable!("not a process action"),
        };
        std::thread::Builder::new()
            .name("swirl-open".into())
            .spawn(move || {
                if installed {
                    let path =
                        crate::desktop::application_path(&name).ok_or(io::ErrorKind::NotFound)?;
                    swirl_windows::actions::open(path.as_os_str())
                } else {
                    swirl_windows::actions::open(OsStr::new(&name))
                }
            })
            .map(|worker| Self::Shell(Some(worker)))
    }

    fn poll(&mut self) -> io::Result<Option<ActionOutcome>> {
        match self {
            Self::Process(child) => child
                .try_wait()
                .map(|status| status.map(outcome_from_status)),
            Self::Shell(worker) => {
                if !worker.as_ref().is_some_and(JoinHandle::is_finished) {
                    return Ok(None);
                }
                let result = worker
                    .take()
                    .expect("checked worker")
                    .join()
                    .unwrap_or_else(|_| Err(io::ErrorKind::Other.into()));
                Ok(Some(match result {
                    Ok(()) => ActionOutcome::Success,
                    Err(error) => ActionOutcome::SpawnError(SpawnError::Os {
                        kind: error.kind(),
                        raw_os_error: error.raw_os_error(),
                    }),
                }))
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::env;
    use std::fs::File;
    use std::io::Read;
    use std::process;
    use std::thread;

    use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
    use rustix::process::{Pid, Signal, kill_process};

    use super::*;

    const HELPER_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn command_preserves_arguments_without_shell_interpretation() {
        let action = Action::exec([
            "example-tool".to_owned(),
            "two words".to_owned(),
            "$(not-a-command)".to_owned(),
            "$HOME".to_owned(),
            "*.txt".to_owned(),
            ";".to_owned(),
            "'quoted'".to_owned(),
            "line one\nline two".to_owned(),
        ]);
        let command = command_for_action(&action, &test_tools());

        assert_eq!(command.get_program(), OsStr::new("example-tool"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("two words"),
                OsStr::new("$(not-a-command)"),
                OsStr::new("$HOME"),
                OsStr::new("*.txt"),
                OsStr::new(";"),
                OsStr::new("'quoted'"),
                OsStr::new("line one\nline two")
            ]
        );
        for variable in [
            "WAYLAND_SOCKET",
            "LISTEN_FDS",
            "LISTEN_PID",
            "LISTEN_FDNAMES",
            "SWIRL_FONT",
            GTK_LAUNCH_ENV,
            GIO_ENV,
        ] {
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| { key == OsStr::new(variable) && value.is_none() })
            );
        }
    }

    #[test]
    fn desktop_entry_command_uses_exact_id_after_option_terminator() {
        let tools = ActionTools::new("/custom/bin/gtk-launch", "/custom/bin/gio");
        let action = Action::desktop_entry("org.example.Two Words.desktop");

        let command = command_for_action(&action, &tools);

        assert_eq!(command.get_program(), OsStr::new("/custom/bin/gtk-launch"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("--"),
                OsStr::new("org.example.Two Words.desktop")
            ]
        );
    }

    #[test]
    fn open_command_uses_gio_subcommand_and_one_exact_target() {
        let tools = ActionTools::new("/custom/bin/gtk-launch", "/custom/bin/gio");
        let action = Action::open("https://example.invalid/a b?value=$HOME;*.txt");

        let command = command_for_action(&action, &tools);

        assert_eq!(command.get_program(), OsStr::new("/custom/bin/gio"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("open"),
                OsStr::new("--"),
                OsStr::new("https://example.invalid/a b?value=$HOME;*.txt")
            ]
        );
    }

    #[test]
    fn integration_actions_scrub_internal_environment() {
        for action in [
            Action::desktop_entry("org.example.App.desktop"),
            Action::open("https://example.invalid"),
        ] {
            let command = command_for_action(&action, &test_tools());
            for variable in [
                "WAYLAND_SOCKET",
                "LISTEN_FDS",
                "LISTEN_PID",
                "LISTEN_FDNAMES",
                "SWIRL_FONT",
                GTK_LAUNCH_ENV,
                GIO_ENV,
            ] {
                assert!(
                    command
                        .get_envs()
                        .any(|(key, value)| { key == OsStr::new(variable) && value.is_none() })
                );
            }
        }
    }

    #[test]
    fn executable_names_follow_the_selected_action_tool() {
        let tools = ActionTools::new("/one/gtk-launch-custom", "/two/gio-custom");

        assert_eq!(
            action_executable_name_with_tools(
                &Action::desktop_entry("org.example.App.desktop"),
                &tools
            ),
            "gtk-launch-custom"
        );
        assert_eq!(
            action_executable_name_with_tools(&Action::open("file:///tmp/example"), &tools),
            "gio-custom"
        );
    }

    #[test]
    fn action_tools_lookup_uses_overrides_and_independent_fallbacks() {
        let defaults = ActionTools::from_lookup(|_| None);
        assert_eq!(defaults.gtk_launch(), DEFAULT_GTK_LAUNCH);
        assert_eq!(defaults.gio(), DEFAULT_GIO);

        let overridden = ActionTools::from_lookup(|variable| match variable {
            GTK_LAUNCH_ENV => Some("desktop-override".to_owned()),
            GIO_ENV => Some("open-override".to_owned()),
            _ => None,
        });
        assert_eq!(overridden.gtk_launch(), "desktop-override");
        assert_eq!(overridden.gio(), "open-override");

        let one_fallback = ActionTools::from_lookup(|variable| {
            (variable == GIO_ENV).then(|| "open-only".to_owned())
        });
        assert_eq!(one_fallback.gtk_launch(), DEFAULT_GTK_LAUNCH);
        assert_eq!(one_fallback.gio(), "open-only");
    }

    #[test]
    fn proc_self_alias_reports_the_real_executable_name() {
        assert_eq!(
            executable_name(Some("/proc/self/exe")),
            current_executable_name()
        );
    }

    #[test]
    fn hostile_shell_tokens_are_passed_to_false_as_plain_arguments() {
        let mut runner = ActionRunner::new();
        let action = Action::exec(["false", ";", "true"]);
        runner
            .spawn(context(1, "hostile"), &action)
            .expect("false executable should spawn");

        let report = wait_for_report(&mut runner);

        assert_eq!(report.executable, "false");
        assert_eq!(report.outcome, ActionOutcome::ExitCode { code: 1 });
    }

    #[test]
    fn successful_child_is_reaped_and_correlated() {
        let mut runner = ActionRunner::new();
        let ticket = runner
            .spawn(context(41, "east"), &helper_action("child_succeeds"))
            .expect("helper should spawn");

        let report = wait_for_report(&mut runner);

        assert_eq!(report.ticket, ticket);
        assert_eq!(report.context, context(41, "east"));
        assert_eq!(report.outcome, ActionOutcome::Success);
        assert_eq!(report.executable, current_executable_name());
        assert!(report.duration > Duration::ZERO);
        assert!(!runner.has_running());
    }

    #[test]
    fn numeric_failure_is_reported_as_an_exit_code() {
        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "failure"), &helper_action("child_exits_23"))
            .expect("helper should spawn");

        let report = wait_for_report(&mut runner);

        assert_eq!(report.outcome, ActionOutcome::ExitCode { code: 23 });
    }

    #[test]
    fn signal_termination_is_reported_and_reaped() {
        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "signal"), &helper_action("child_waits"))
            .expect("helper should spawn");
        let pid = Pid::from_child(&runner.running[0].child);
        kill_process(pid, Signal::TERM).expect("helper should accept SIGTERM");

        let report = wait_for_report(&mut runner);

        assert_eq!(
            report.outcome,
            ActionOutcome::Signaled {
                signal: Signal::TERM.as_raw()
            }
        );
    }

    #[test]
    fn polling_a_running_child_returns_immediately_and_keeps_tracking_it() {
        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "wait"), &helper_action("child_waits"))
            .expect("helper should spawn");
        let started_at = Instant::now();

        let batch = runner.reap_finished();

        assert!(started_at.elapsed() < Duration::from_millis(250));
        assert!(batch.is_empty());
        assert_eq!(runner.running_count(), 1);
        assert!(runner.has_running());

        let pid = Pid::from_child(&runner.running[0].child);
        kill_process(pid, Signal::KILL).expect("helper should accept SIGKILL");
        let _ = wait_for_report(&mut runner);
    }

    #[test]
    fn child_receives_null_standard_streams() {
        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "stdio"), &helper_action("child_checks_stdio"))
            .expect("helper should spawn");

        let report = wait_for_report(&mut runner);

        assert_eq!(report.outcome, ActionOutcome::Success);
    }

    #[test]
    fn inherited_internal_descriptors_are_marked_close_on_exec() {
        let sentinel = File::open("/dev/null").expect("sentinel fd should open");
        fcntl_setfd(&sentinel, FdFlags::empty()).expect("sentinel should be inheritable");
        assert!(!fcntl_getfd(&sentinel).unwrap().contains(FdFlags::CLOEXEC));

        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "fd-hygiene"), &helper_action("child_succeeds"))
            .expect("helper should spawn");

        assert!(fcntl_getfd(&sentinel).unwrap().contains(FdFlags::CLOEXEC));
        assert_eq!(wait_for_report(&mut runner).outcome, ActionOutcome::Success);
    }

    #[test]
    fn operating_system_spawn_error_is_returned_immediately() {
        let mut runner = ActionRunner::new();
        let action = Action::exec(["swirl-test-executable-that-does-not-exist"]);

        let report = runner
            .spawn(context(9, "missing"), &action)
            .expect_err("missing executable must fail to spawn");

        assert_eq!(report.context, context(9, "missing"));
        assert_eq!(
            report.outcome,
            ActionOutcome::SpawnError(SpawnError::Os {
                kind: io::ErrorKind::NotFound,
                raw_os_error: Some(2),
            })
        );
        assert!(!runner.has_running());
    }

    #[test]
    fn invalid_actions_return_private_spawn_reports() {
        let mut runner = ActionRunner::new();
        let empty = runner
            .spawn(context(1, "empty"), &Action::exec(Vec::<String>::new()))
            .expect_err("empty argv must be rejected");
        let blank = runner
            .spawn(context(2, "blank"), &Action::exec([" \t\n"]))
            .expect_err("blank executable must be rejected");

        assert_eq!(empty.executable, MISSING_EXECUTABLE);
        assert_eq!(
            empty.outcome,
            ActionOutcome::SpawnError(SpawnError::EmptyArgv)
        );
        assert_eq!(blank.executable, BLANK_EXECUTABLE);
        assert_eq!(
            blank.outcome,
            ActionOutcome::SpawnError(SpawnError::BlankExecutable)
        );
        assert!(!runner.has_running());
    }

    #[test]
    fn every_invalid_desktop_entry_class_maps_to_a_content_free_reason() {
        let cases = [
            (" \t".to_owned(), DesktopEntryValidationError::Blank),
            (
                " org.example.Private.desktop ".to_owned(),
                DesktopEntryValidationError::SurroundingWhitespace,
            ),
            (
                format!("{}.desktop", "private".repeat(40)),
                DesktopEntryValidationError::TooLong,
            ),
            (
                "org.example.Private".to_owned(),
                DesktopEntryValidationError::MissingDesktopSuffix,
            ),
            (
                "-private-application.desktop".to_owned(),
                DesktopEntryValidationError::StartsWithOption,
            ),
            (
                "private/application.desktop".to_owned(),
                DesktopEntryValidationError::ContainsPathSeparator,
            ),
            (
                "org.example.Private\n.desktop".to_owned(),
                DesktopEntryValidationError::ContainsControl,
            ),
        ];
        let mut runner = ActionRunner::with_tools(test_tools());

        for (private_id, reason) in cases {
            let report = runner
                .spawn(context(3, "desktop"), &Action::desktop_entry(&private_id))
                .expect_err("invalid desktop ID must be rejected");

            assert_eq!(report.executable, "true");
            assert_eq!(
                report.outcome,
                ActionOutcome::SpawnError(SpawnError::InvalidDesktopEntry { reason })
            );
            assert!(!format!("{report:?}").contains(&private_id));
        }
        assert!(!runner.has_running());
    }

    #[test]
    fn every_invalid_open_class_maps_to_a_content_free_reason() {
        let cases = [
            (" \t".to_owned(), OpenValidationError::Blank),
            (
                " https://example.invalid/private ".to_owned(),
                OpenValidationError::SurroundingWhitespace,
            ),
            (
                format!("/{}", "private".repeat(700)),
                OpenValidationError::TooLong,
            ),
            (
                "/tmp/private\ntarget".to_owned(),
                OpenValidationError::ContainsControl,
            ),
            (
                "relative/private-target".to_owned(),
                OpenValidationError::RelativePathWithoutUriScheme,
            ),
        ];
        let mut runner = ActionRunner::with_tools(test_tools());

        for (private_target, reason) in cases {
            let report = runner
                .spawn(context(4, "open"), &Action::open(&private_target))
                .expect_err("invalid open target must be rejected");

            assert_eq!(report.executable, "true");
            assert_eq!(
                report.outcome,
                ActionOutcome::SpawnError(SpawnError::InvalidOpen { reason })
            );
            assert!(!format!("{report:?}").contains(&private_target));
        }
        assert!(!runner.has_running());
    }

    #[test]
    fn blank_integration_tool_is_rejected_without_spawning() {
        let mut desktop_runner = ActionRunner::with_tools(ActionTools::new(" \t", "true"));
        let mut open_runner = ActionRunner::with_tools(ActionTools::new("true", "\n"));

        let desktop = desktop_runner
            .spawn(
                context(5, "desktop"),
                &Action::desktop_entry("org.example.App.desktop"),
            )
            .expect_err("blank desktop tool must be rejected");
        let open = open_runner
            .spawn(context(6, "open"), &Action::open("https://example.invalid"))
            .expect_err("blank opener must be rejected");

        assert_eq!(desktop.executable, BLANK_EXECUTABLE);
        assert_eq!(open.executable, BLANK_EXECUTABLE);
        assert_eq!(
            desktop.outcome,
            ActionOutcome::SpawnError(SpawnError::BlankExecutable)
        );
        assert_eq!(
            open.outcome,
            ActionOutcome::SpawnError(SpawnError::BlankExecutable)
        );
        assert!(!desktop_runner.has_running());
        assert!(!open_runner.has_running());
    }

    #[test]
    fn embedded_nul_executable_is_an_os_spawn_error_not_a_panic() {
        let mut runner = ActionRunner::new();

        let report = runner
            .spawn(context(3, "nul"), &Action::exec(["bad\0executable"]))
            .expect_err("embedded NUL must fail to spawn");

        assert!(matches!(
            report.outcome,
            ActionOutcome::SpawnError(SpawnError::Os {
                kind: io::ErrorKind::InvalidInput,
                ..
            })
        ));
        assert!(!runner.has_running());
    }

    #[test]
    fn configured_capacity_is_enforced_before_spawning() {
        let mut runner = ActionRunner::with_limit(0);

        let report = runner
            .spawn(context(1, "full"), &helper_action("child_succeeds"))
            .expect_err("zero-capacity runner must reject every action");

        assert_eq!(
            report.outcome,
            ActionOutcome::SpawnError(SpawnError::AtCapacity { limit: 0 })
        );
        assert!(!runner.has_running());
    }

    #[test]
    fn capacity_rejection_does_not_displace_a_running_child() {
        let mut runner = ActionRunner::with_limit(1);
        let first_ticket = runner
            .spawn(context(1, "first"), &helper_action("child_waits"))
            .expect("first helper should spawn");

        let rejected = runner
            .spawn(context(2, "second"), &helper_action("child_succeeds"))
            .expect_err("second helper must be rejected at capacity");

        assert!(rejected.ticket.get() > first_ticket.get());
        assert_eq!(
            rejected.outcome,
            ActionOutcome::SpawnError(SpawnError::AtCapacity { limit: 1 })
        );
        assert_eq!(runner.running_count(), 1);

        let pid = Pid::from_child(&runner.running[0].child);
        kill_process(pid, Signal::KILL).expect("helper should accept SIGKILL");
        let _ = wait_for_report(&mut runner);

        runner
            .spawn(context(3, "third"), &helper_action("child_succeeds"))
            .expect("capacity should return after reaping");
        assert_eq!(wait_for_report(&mut runner).outcome, ActionOutcome::Success);
    }

    #[test]
    fn reports_never_retain_action_arguments() {
        let secret_argument = "argument-that-must-not-appear-in-reports";
        let executable = current_executable();
        let action = Action::exec([executable, secret_argument.to_owned()]);
        let mut runner = ActionRunner::new();
        runner
            .spawn(context(1, "private"), &action)
            .expect("test binary should spawn");

        let report = wait_for_report(&mut runner);
        let debug_report = format!("{report:?}");

        assert!(!debug_report.contains(secret_argument));
        assert_eq!(report.executable, current_executable_name());
    }

    #[test]
    fn integration_action_reports_never_retain_ids_or_targets() {
        let private_id = "org.example.Private-Application.desktop";
        let private_target = "https://example.invalid/private-target?token=secret";
        let mut runner = ActionRunner::with_tools(test_tools());

        runner
            .spawn(context(7, "desktop"), &Action::desktop_entry(private_id))
            .expect("desktop helper should spawn");
        runner
            .spawn(context(8, "open"), &Action::open(private_target))
            .expect("open helper should spawn");

        let reports = wait_for_reports(&mut runner, 2);
        assert!(reports.iter().all(|report| {
            let debug_report = format!("{report:?}");
            !debug_report.contains(private_id) && !debug_report.contains(private_target)
        }));
        assert!(reports.iter().all(|report| report.executable == "true"));
        assert!(
            reports
                .iter()
                .all(|report| report.outcome == ActionOutcome::Success)
        );
    }

    #[test]
    fn new_runner_uses_the_bounded_default() {
        let runner = ActionRunner::new();

        assert_eq!(runner.max_running, DEFAULT_MAX_RUNNING_ACTIONS);
        assert!(!runner.has_running());
    }

    #[test]
    fn explicit_tools_and_limit_are_retained() {
        let tools = ActionTools::new("desktop-helper", "open-helper");
        let runner = ActionRunner::with_limit_and_tools(7, tools.clone());

        assert_eq!(runner.max_running, 7);
        assert_eq!(runner.tools, tools);
        assert_eq!(runner.tools.gtk_launch(), "desktop-helper");
        assert_eq!(runner.tools.gio(), "open-helper");
    }

    fn wait_for_report(runner: &mut ActionRunner) -> ActionReport {
        let deadline = Instant::now() + HELPER_TIMEOUT;
        loop {
            let mut batch = runner.reap_finished();
            assert!(batch.errors.is_empty(), "unexpected wait error");
            if let Some(report) = batch.completed.pop() {
                assert!(batch.completed.is_empty(), "expected one child report");
                return report;
            }
            assert!(Instant::now() < deadline, "child did not finish in time");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_reports(runner: &mut ActionRunner, expected: usize) -> Vec<ActionReport> {
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let mut reports = Vec::with_capacity(expected);
        while reports.len() < expected {
            let batch = runner.reap_finished();
            assert!(batch.errors.is_empty(), "unexpected wait error");
            reports.extend(batch.completed);
            assert!(Instant::now() < deadline, "children did not finish in time");
            if reports.len() < expected {
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(reports.len(), expected);
        reports
    }

    fn context(invocation_id: InvocationId, leaf_id: &str) -> ActionContext {
        ActionContext::new(invocation_id, leaf_id)
    }

    fn helper_action(test_name: &str) -> Action {
        Action::exec([
            current_executable(),
            "--exact".to_owned(),
            format!("action_runner::tests::{test_name}"),
            "--nocapture".to_owned(),
        ])
    }

    fn test_tools() -> ActionTools {
        ActionTools::new("true", "true")
    }

    fn current_executable() -> String {
        env::current_exe()
            .expect("test executable path should be available")
            .into_os_string()
            .into_string()
            .expect("test executable path should be UTF-8")
    }

    fn current_executable_name() -> String {
        executable_name(Some(&current_executable()))
    }

    fn launched_as_exact_helper() -> bool {
        env::args_os().any(|argument| argument == "--exact")
    }

    #[test]
    fn child_succeeds() {}

    #[test]
    fn child_exits_23() {
        if launched_as_exact_helper() {
            process::exit(23);
        }
    }

    #[test]
    fn child_waits() {
        if launched_as_exact_helper() {
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn child_checks_stdio() {
        if !launched_as_exact_helper() {
            return;
        }

        let mut input = Vec::new();
        io::stdin()
            .read_to_end(&mut input)
            .expect("null stdin should be readable");
        assert!(input.is_empty());
        assert_eq!(
            std::fs::read_link("/proc/self/fd/0").expect("stdin link should be readable"),
            Path::new("/dev/null")
        );
        assert_eq!(
            std::fs::read_link("/proc/self/fd/1").expect("stdout link should be readable"),
            Path::new("/dev/null")
        );
        assert_eq!(
            std::fs::read_link("/proc/self/fd/2").expect("stderr link should be readable"),
            Path::new("/dev/null")
        );
    }
}
