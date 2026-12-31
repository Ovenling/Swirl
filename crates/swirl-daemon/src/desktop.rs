//! One-shot desktop context for native Wayland menus.

use crate::hyprland::{ActiveWindow, HyprlandIpc, PointerSnapshot};
use std::{
    future::Future,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

mod foreign;
mod kwin;
mod mango;
mod native;
mod probe;

const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);

fn bounded<T>(future: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    futures_lite::future::block_on(futures_lite::future::or(future, async {
        async_io::Timer::after(REQUEST_TIMEOUT).await;
        Err("Desktop context request timed out".into())
    }))
}

#[derive(Debug, PartialEq, Eq)]
enum Backend {
    Hyprland,
    Sway,
    Niri,
    KWin,
    Mango,
    Other,
}

fn select_backend(
    wayland_pid: u32,
    sway_pid: Option<u32>,
    niri_pid: Option<u32>,
    hyprland_pid: Option<u32>,
    mango_pid: Option<u32>,
    desktop: &str,
    server_process: &str,
) -> Backend {
    if niri_pid == Some(wayland_pid) {
        return Backend::Niri;
    }
    if sway_pid == Some(wayland_pid) {
        return Backend::Sway;
    }
    if hyprland_pid == Some(wayland_pid) {
        return Backend::Hyprland;
    }
    if mango_pid == Some(wayland_pid) {
        return Backend::Mango;
    }
    // These compositors can inherit KDE's desktop hint when nested. Only the
    // authenticated Wayland peer's process name can select this override.
    let process = server_process.trim().to_ascii_lowercase();
    if process == "mango" {
        return Backend::Mango;
    }
    if matches!(process.as_str(), "labwc" | "wayfire") {
        return Backend::Other;
    }
    if process == "kwin_wayland"
        || desktop.split(':').any(|name| {
            matches!(
                name.trim().to_ascii_lowercase().as_str(),
                "kde" | "plasma" | "kwin_wayland"
            )
        })
    {
        Backend::KWin
    } else {
        Backend::Other
    }
}

fn connect_socket(path: &Path) -> Result<UnixStream, String> {
    bounded(async {
        async_io::Async::<UnixStream>::connect(path)
            .await
            .and_then(async_io::Async::into_inner)
            .map_err(|error| {
                format!(
                    "Cannot connect to desktop socket {}: {error}",
                    path.display()
                )
            })
    })
}

fn peer_pid(stream: &UnixStream) -> Result<u32, String> {
    rustix::net::sockopt::socket_peercred(stream)
        .map(|credentials| credentials.pid.as_raw_nonzero().get().unsigned_abs())
        .map_err(|error| format!("Cannot authenticate desktop socket: {error}"))
}

fn socket_pid(path: Option<&Path>) -> Option<u32> {
    let path = path.filter(|path| path.is_absolute())?;
    peer_pid(&connect_socket(path).ok()?).ok()
}

fn wayland_socket() -> Result<PathBuf, String> {
    let display = std::env::var_os("WAYLAND_DISPLAY")
        .ok_or("A separate Wayland connection requires a named WAYLAND_DISPLAY")?;
    let path = PathBuf::from(display);
    if path.is_absolute() {
        return Ok(path);
    }
    let runtime =
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is unset")?);
    if !runtime.is_absolute() {
        return Err("XDG_RUNTIME_DIR must be absolute".into());
    }
    Ok(runtime.join(path))
}

/// Always open a fresh socket. `WAYLAND_SOCKET` belongs to the overlay connection.
pub(crate) fn input_socket() -> Result<UnixStream, String> {
    connect_socket(&wayland_socket()?)
}

pub(crate) fn capture(
    expected_server_pid: u32,
    needs_window: bool,
) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
    // Compare server credentials rather than trusting inherited socket variables:
    // a nested compositor often keeps its host's HYPRLAND_INSTANCE_SIGNATURE.
    let (stream, pid) = connect_wayland(&wayland_socket()?, expected_server_pid)?;
    let sway = std::env::var_os("SWAYSOCK").map(PathBuf::from);
    let niri = std::env::var_os("NIRI_SOCKET").map(PathBuf::from);
    let hyprland = HyprlandIpc::discover().ok();
    let mango = mango::Client::discover(pid);
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let process = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let backend = select_backend(
        pid,
        socket_pid(sway.as_deref()),
        socket_pid(niri.as_deref()),
        socket_pid(hyprland.as_ref().map(HyprlandIpc::socket_path)),
        mango.as_ref().map(|_| pid),
        &desktop,
        process.trim(),
    );
    if backend == Backend::Hyprland {
        let ipc = hyprland.ok_or("Hyprland socket disappeared")?;
        let window = needs_window
            .then(|| ipc.active_window())
            .transpose()
            .map_err(|error| error.to_string())?;
        return ipc
            .pointer_snapshot()
            .map(|pointer| (pointer, window))
            .map_err(|error| error.to_string());
    }
    if backend == Backend::Mango {
        let ipc = mango.ok_or("No Mango IPC socket belongs to this Wayland session")?;
        // Mango does not rebase pointer focus onto temporary layer surfaces.
        // Read its pointer IPC, retaining foreign-toplevel activation as the
        // authoritative window context without mapping any probe surfaces.
        let window = needs_window
            .then(|| probe::capture_window(stream))
            .transpose()?
            .flatten();
        return ipc.capture().map(|pointer| (pointer, window));
    }
    // Capture the focused application BEFORE mapping pointer surfaces. Even with
    // keyboard interactivity disabled, pointer focus follows the probe briefly.
    let window = if needs_window {
        match backend {
            Backend::Sway => native::sway(sway.as_deref().ok_or("SWAYSOCK is unset")?)?,
            Backend::Niri => native::niri(niri.as_deref().ok_or("NIRI_SOCKET is unset")?)?,
            Backend::KWin => kwin::capture(pid)?,
            Backend::Hyprland | Backend::Mango => unreachable!(),
            Backend::Other => {
                return probe::capture(stream, true);
            }
        }
    } else {
        None
    };
    probe::capture(stream, false).map(|(pointer, _)| (pointer, window))
}

fn connect_wayland(path: &Path, expected_server_pid: u32) -> Result<(UnixStream, u32), String> {
    let stream = connect_socket(path)?;
    let pid = peer_pid(&stream)?;
    if pid != expected_server_pid {
        return Err(
            "WAYLAND_DISPLAY belongs to a different session than the daemon's Wayland connection"
                .into(),
        );
    }
    Ok((stream, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_named_display_is_closed_before_any_wayland_request() {
        use std::{io::Read, os::unix::net::UnixListener};
        let path = std::env::temp_dir().join(format!("swirl-peer-{}", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.read(&mut [0; 1]).unwrap()
        });
        let result = connect_wayland(&path, std::process::id() + 1);
        let rejected = result.is_err();
        drop(result);
        let bytes = server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(
            rejected,
            "an inherited display from a different server was accepted"
        );
        assert_eq!(bytes, 0, "the wrong desktop received a protocol request");
    }

    #[test]
    fn nested_native_socket_wins_over_inherited_host_environment() {
        assert_eq!(
            select_backend(42, Some(42), None, Some(17), None, "Hyprland", "sway"),
            Backend::Sway
        );
        assert_eq!(
            select_backend(42, Some(17), Some(42), Some(17), None, "Hyprland", "niri"),
            Backend::Niri
        );
        assert_eq!(
            select_backend(42, None, None, Some(17), None, "KDE", "kwin_wayland"),
            Backend::KWin
        );
        assert_eq!(
            select_backend(42, None, None, Some(17), None, "Hyprland", "other"),
            Backend::Other
        );
        assert_eq!(
            select_backend(42, None, None, Some(42), None, "", "Hyprland"),
            Backend::Hyprland
        );
    }

    #[test]
    fn authenticated_wlr_server_process_wins_over_inherited_kde_environment() {
        for process in ["labwc", "wayfire"] {
            assert_eq!(
                select_backend(42, None, None, Some(17), None, "KDE:Plasma", process),
                Backend::Other,
                "the authenticated {process} server was mistaken for inherited KDE"
            );
        }
    }

    #[test]
    fn desktop_tokens_cannot_impersonate_the_authenticated_server_process() {
        assert_eq!(
            select_backend(42, None, None, None, None, "KDE:labwc", "kwin_wayland"),
            Backend::KWin
        );
        assert_eq!(
            select_backend(42, None, None, None, None, "mango", "kwin_wayland"),
            Backend::KWin
        );
    }

    #[test]
    fn authenticated_mango_socket_wins_over_inherited_desktop_hints() {
        assert_eq!(
            select_backend(42, None, None, Some(17), Some(42), "KDE", "renamed"),
            Backend::Mango
        );
        assert_eq!(
            select_backend(42, None, None, None, Some(17), "KDE", "labwc"),
            Backend::Other
        );
        assert_eq!(
            select_backend(42, None, None, None, None, "KDE", "mango"),
            Backend::Mango
        );
    }

    #[test]
    fn stalled_desktop_future_is_cancelled_at_the_deadline() {
        let start = std::time::Instant::now();
        assert!(bounded(std::future::pending::<Result<(), String>>()).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
