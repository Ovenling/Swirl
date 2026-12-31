use std::env;
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::fs::{FlockOperation, OFlags, flock};
#[cfg(unix)]
use rustix::io::Errno;
use swirl_control::{ControlError, Request, Response, control_socket_path, send_request};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(30);
#[cfg(unix)]
const SERVICE: &str = "ing.ovenl.swirl.service";

pub(super) fn send_opening_request(
    send: impl Fn() -> Result<Response, ControlError>,
) -> Result<Response, String> {
    match send() {
        Err(error) if daemon_absent(&error) => {
            ensure_daemon_running()?;
            send().map_err(|error| error.to_string())
        }
        result => result.map_err(|error| error.to_string()),
    }
}

fn daemon_absent(error: &ControlError) -> bool {
    matches!(error, ControlError::Connect(cause)
        if matches!(cause.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
        || cfg!(windows) && matches!(cause.raw_os_error(), Some(10050 | 10049 | 10061)))
}

fn daemon_ready() -> Result<bool, String> {
    match send_request(&Request::Status) {
        Ok(Response::Status { .. }) => Ok(true),
        Err(error) if daemon_absent(&error) => Ok(false),
        Err(error) => Err(error.to_string()),
        Ok(response) => Err(format!("unexpected daemon startup response: {response:?}")),
    }
}

fn ensure_daemon_running() -> Result<(), String> {
    let socket = control_socket_path().map_err(|error| error.to_string())?;
    #[cfg(unix)]
    let runtime = socket
        .parent()
        .and_then(Path::parent)
        .ok_or("could not locate the Swirl runtime directory")?;
    #[cfg(windows)]
    let runtime = socket.parent().ok_or("Missing socket directory")?;
    #[cfg(windows)]
    std::fs::create_dir_all(runtime).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let _lock = startup_lock(runtime, deadline)?;
    if daemon_ready()? {
        return Ok(());
    }

    #[cfg(unix)]
    if start_user_service()? {
        return wait_for_daemon(deadline, None)
            .map_err(|error| format!("{SERVICE}: {error}. See the user service journal."));
    }

    let log = runtime.join("swirl-daemon.log");
    let mut child = spawn_daemon(&log)?;
    let result = wait_for_daemon(deadline, Some(&mut child));
    if let Err(error) = result {
        // Only stop the unready child started by this invocation.
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("{error}. See {}", log.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn startup_lock(runtime: &Path, deadline: Instant) -> Result<File, String> {
    let path = runtime.join("swirl-startup.lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
        .open(&path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    loop {
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(lock),
            Err(Errno::WOULDBLOCK) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            Err(Errno::WOULDBLOCK) => return Err("timed out waiting for Swirl startup".to_owned()),
            Err(error) => return Err(format!("could not lock {}: {error}", path.display())),
        }
    }
}

#[cfg(unix)]
fn start_user_service() -> Result<bool, String> {
    let output = match Command::new("systemctl")
        .args(["--user", "show", "--property=LoadState", "--value", SERVICE])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("could not check {SERVICE}: {error}")),
    };
    let load_state = String::from_utf8_lossy(&output.stdout);
    match load_state.trim() {
        "loaded" => {}
        "not-found" => return Ok(false),
        "" if !output.status.success() => return Ok(false), // No user manager is reachable.
        state => return Err(format!("cannot start {SERVICE} with load state {state:?}")),
    }
    let output = Command::new("systemctl")
        .args(["--user", "start", "--no-block", SERVICE])
        .output()
        .map_err(|error| format!("could not start {SERVICE}: {error}"))?;
    if !output.status.success() {
        let details = String::from_utf8_lossy(&output.stderr);
        return Err(format!("could not start {SERVICE}: {}", details.trim()));
    }
    Ok(true)
}

#[cfg(unix)]
fn spawn_daemon(log: &Path) -> Result<Child, String> {
    if let Some(seeder) = env::var_os("SWIRL_SEED_STARTER_MENU") {
        let status = Command::new(seeder)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(|error| format!("could not prepare the starter menu: {error}"))?;
        if !status.success() {
            return Err(format!("could not prepare the starter menu: {status}"));
        }
    }

    let daemon = env::current_exe()
        .map_err(|error| format!("could not find the Swirl executable: {error}"))?
        .with_file_name("swirld");
    let stderr = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
        .open(log)
        .map_err(|error| format!("could not open {}: {error}", log.display()))?;
    Command::new(&daemon)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", daemon.display()))
}

fn wait_for_daemon(deadline: Instant, mut child: Option<&mut Child>) -> Result<(), String> {
    loop {
        if daemon_ready()? {
            return Ok(());
        }
        if let Some(child) = child.as_deref_mut()
            && let Some(status) = child
                .try_wait()
                .map_err(|error| format!("could not check swirld startup: {error}"))?
        {
            // A manual launch may have won the socket race.
            if daemon_ready()? {
                return Ok(());
            }
            return Err(format!("swirld exited before it was ready: {status}"));
        }
        if Instant::now() >= deadline {
            return Err("swirld did not become ready within ten seconds".to_owned());
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(windows)]
fn startup_lock(runtime: &Path, deadline: Instant) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    // A no-sharing handle is automatically released on process exit.
    loop {
        match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(runtime.join("startup.lock"))
        {
            Ok(file) => return Ok(file),
            Err(e) if e.raw_os_error() == Some(32) && Instant::now() < deadline => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(e) => return Err(format!("Swirl startup lock: {e}")),
        }
    }
}

#[cfg(windows)]
fn spawn_daemon(log: &Path) -> Result<Child, String> {
    use std::os::windows::process::CommandExt;
    let daemon = env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("swirld.exe");
    swirl_windows::isolate_cli_streams();
    let stderr = File::create(log).map_err(|e| e.to_string())?;
    Command::new(&daemon)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", daemon.display()))
}
