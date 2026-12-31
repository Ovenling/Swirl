//! One-shot adapter for Hyprland's request socket.

#[cfg(unix)]
use std::env;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
#[cfg(unix)]
use serde::de::DeserializeOwned;
use swirl_core::geometry::Point;
#[cfg(unix)]
use thiserror::Error;

#[cfg(unix)]
const CURSOR_REQUEST: &str = "j/cursorpos";
#[cfg(unix)]
const MONITORS_REQUEST: &str = "j/monitors all";
#[cfg(unix)]
const ACTIVE_WINDOW_REQUEST: &str = "j/activewindow";
#[cfg(unix)]
const ACTIVE_WORKSPACE_REQUEST: &str = "j/activeworkspace";

/// Default timeout for each connect, write, and read operation.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(750);

/// Maximum accepted response size for a single Hyprland request.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// A point in Hyprland's global logical coordinate space.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct CursorPosition {
    /// Horizontal logical coordinate.
    pub x: f64,
    /// Vertical logical coordinate.
    pub y: f64,
}

/// An output's physical pixel dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalSize {
    /// Physical pixel width before applying the output transform.
    pub width: u32,
    /// Physical pixel height before applying the output transform.
    pub height: u32,
}

/// An output's dimensions in the compositor's logical coordinate space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogicalSize {
    /// Logical width after transform and scale.
    pub width: f64,
    /// Logical height after transform and scale.
    pub height: f64,
}

/// A Wayland output transform as reported by Hyprland.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputTransform {
    /// No rotation or reflection.
    Normal,
    /// 90-degree rotation.
    Rotate90,
    /// 180-degree rotation.
    Rotate180,
    /// 270-degree rotation.
    Rotate270,
    /// Reflection without rotation.
    Flipped,
    /// Reflection followed by a 90-degree rotation.
    Flipped90,
    /// Reflection followed by a 180-degree rotation.
    Flipped180,
    /// Reflection followed by a 270-degree rotation.
    Flipped270,
}

#[cfg(unix)]
impl OutputTransform {
    const fn swaps_axes(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::Flipped90 | Self::Flipped270
        )
    }
}

/// A normalized Hyprland monitor description.
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    /// Hyprland's numeric monitor identifier.
    pub id: i64,
    /// Connector name, such as `DP-1`.
    pub name: String,
    /// Top-left position in global logical coordinates.
    pub position: CursorPosition,
    /// Unscaled physical dimensions reported by Hyprland.
    pub physical_size: PhysicalSize,
    /// Transform- and scale-adjusted logical dimensions.
    pub logical_size: LogicalSize,
    /// Wayland output transform.
    pub transform: OutputTransform,
    /// Fractional output scale.
    pub scale: f64,
    /// Whether Hyprland considers this the focused monitor.
    pub focused: bool,
    /// Whether this output is disabled.
    pub disabled: bool,
}

impl Monitor {
    /// Returns whether a point lies within this monitor's inclusive bounds.
    ///
    /// Inclusive edges intentionally allow two adjacent outputs to match an
    /// exact boundary. [`select_monitor_index`] then resolves that ambiguity
    /// in favor of the focused output.
    #[must_use]
    pub fn contains(&self, point: &CursorPosition) -> bool {
        let right = self.position.x + self.logical_size.width;
        let bottom = self.position.y + self.logical_size.height;

        point.x >= self.position.x
            && point.x <= right
            && point.y >= self.position.y
            && point.y <= bottom
    }
}

/// Cursor and output data captured through bounded one-shot requests.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopSnapshot {
    /// Cursor position captured before querying outputs.
    pub cursor: CursorPosition,
    /// All monitor records returned by `monitors all`.
    pub monitors: Vec<Monitor>,
    selected_monitor_index: usize,
}

impl DesktopSnapshot {
    /// Returns the output selected for the captured cursor position.
    #[must_use]
    pub fn selected_monitor(&self) -> &Monitor {
        &self.monitors[self.selected_monitor_index]
    }

    /// Returns the selected output's index in [`Self::monitors`].
    #[must_use]
    pub const fn selected_monitor_index(&self) -> usize {
        self.selected_monitor_index
    }
}

/// Pointer coordinates mapped to the selected Hyprland output.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerSnapshot {
    /// Pointer position in Hyprland's global logical coordinate space.
    pub global: Point,
    /// Pointer position relative to the selected output's top-left corner.
    pub local: Point,
    /// Enabled output containing the pointer.
    pub monitor: Monitor,
}

/// Read-only Hyprland state exposed to a Lua invocation context.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveWindow {
    /// Application class reported by Hyprland.
    #[serde(default)]
    pub class: String,
    /// Current window title.
    #[serde(default)]
    pub title: String,
    /// Process identifier when available.
    #[serde(default)]
    pub pid: i64,
    /// Workspace containing the active window.
    #[serde(default)]
    pub workspace: WorkspaceReference,
}

/// Stable workspace identity nested in active-window responses.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct WorkspaceReference {
    /// Hyprland workspace number.
    #[serde(default)]
    pub id: i64,
    /// Human-readable workspace name.
    #[serde(default)]
    pub name: String,
}

/// Read-only active-workspace state.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveWorkspace {
    /// Hyprland workspace number.
    #[serde(default)]
    pub id: i64,
    /// Human-readable workspace name.
    #[serde(default)]
    pub name: String,
    /// Output currently showing the workspace.
    #[serde(default)]
    pub monitor: String,
}

impl From<DesktopSnapshot> for PointerSnapshot {
    fn from(snapshot: DesktopSnapshot) -> Self {
        let monitor = snapshot.monitors[snapshot.selected_monitor_index].clone();
        let global = Point::new(snapshot.cursor.x, snapshot.cursor.y);
        let local = Point::new(
            snapshot.cursor.x - monitor.position.x,
            snapshot.cursor.y - monitor.position.y,
        );

        Self {
            global,
            local,
            monitor,
        }
    }
}

/// Discovers Hyprland and captures a pointer snapshot for the active instance.
///
/// # Errors
///
/// Returns an error when the request socket cannot be discovered or queried,
/// its responses are invalid, or the pointer is outside every enabled output.
#[cfg(unix)]
pub fn pointer_snapshot() -> Result<PointerSnapshot, HyprlandError> {
    HyprlandIpc::discover()?.pointer_snapshot()
}

/// A bounded client for Hyprland's synchronous request socket.
///
/// The client stores only a path and limits. Every method opens a fresh socket,
/// shuts down its write half after one request, reads one response, and drops
/// the connection.
#[derive(Clone, Debug)]
#[cfg(unix)]
pub struct HyprlandIpc {
    socket_path: PathBuf,
    timeout: Duration,
    max_response_bytes: usize,
}

#[cfg(unix)]
impl HyprlandIpc {
    /// Discovers the active instance's request socket.
    ///
    /// The XDG runtime location is preferred. The legacy `/tmp/hypr` location
    /// remains a fallback for older Hyprland installations.
    ///
    /// # Errors
    ///
    /// Returns an error when the instance signature is missing or unsafe, a
    /// candidate cannot be inspected, or neither candidate is a Unix socket.
    pub fn discover() -> Result<Self, HyprlandError> {
        let signature = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
            .ok_or(HyprlandError::MissingInstanceSignature)?;
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR");
        let candidates = socket_candidates(runtime_dir.as_deref(), &signature)?;

        for candidate in &candidates {
            match fs::metadata(candidate) {
                Ok(metadata) if metadata.file_type().is_socket() => {
                    return Ok(Self::from_socket_path(candidate));
                }
                Ok(_) => {}
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(HyprlandError::InspectSocket {
                        path: candidate.clone(),
                        source,
                    });
                }
            }
        }

        Err(HyprlandError::SocketNotFound { candidates })
    }

    /// Creates an adapter for a known request-socket path.
    #[must_use]
    pub fn from_socket_path(path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: path.into(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    /// Replaces the request timeout and maximum response size.
    ///
    /// # Errors
    ///
    /// Returns an error when either limit is zero.
    pub fn with_limits(
        mut self,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, HyprlandError> {
        if timeout.is_zero() || max_response_bytes == 0 {
            return Err(HyprlandError::InvalidLimits {
                timeout,
                max_response_bytes,
            });
        }

        self.timeout = timeout;
        self.max_response_bytes = max_response_bytes;
        Ok(self)
    }

    /// Returns the discovered or explicitly configured request-socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns the event socket paired with this instance's request socket.
    ///
    /// Both sockets are created in the same instance directory by Hyprland;
    /// deriving the sibling path preserves the discovery and traversal checks
    /// already applied by [`Self::discover`].
    #[must_use]
    pub(crate) fn event_socket_path(&self) -> PathBuf {
        self.socket_path.parent().map_or_else(
            || PathBuf::from(".socket2.sock"),
            |parent| parent.join(".socket2.sock"),
        )
    }

    /// Captures the current cursor position through a one-shot request.
    ///
    /// # Errors
    ///
    /// Returns an error for socket failures, oversized responses, malformed
    /// JSON, or non-finite coordinates.
    pub fn cursor_position(&self) -> Result<CursorPosition, HyprlandError> {
        let cursor: CursorPosition = self.request_json(CURSOR_REQUEST)?;
        if cursor.x.is_finite() && cursor.y.is_finite() {
            Ok(cursor)
        } else {
            Err(HyprlandError::NonFiniteCursor { cursor })
        }
    }

    /// Captures and normalizes monitor data through a one-shot request.
    ///
    /// # Errors
    ///
    /// Returns an error for socket failures, oversized responses, malformed
    /// JSON, invalid dimensions or scales, and unsupported transforms.
    pub fn monitors(&self) -> Result<Vec<Monitor>, HyprlandError> {
        let response: Vec<MonitorResponse> = self.request_json(MONITORS_REQUEST)?;
        normalize_monitors(response)
    }

    /// Captures active-window metadata for scripting context providers.
    ///
    /// # Errors
    ///
    /// Returns a bounded socket or JSON decoding error.
    pub fn active_window(&self) -> Result<ActiveWindow, HyprlandError> {
        self.request_json(ACTIVE_WINDOW_REQUEST)
    }

    /// Captures the active workspace for scripting context providers.
    ///
    /// # Errors
    ///
    /// Returns a bounded socket or JSON decoding error.
    pub fn active_workspace(&self) -> Result<ActiveWorkspace, HyprlandError> {
        self.request_json(ACTIVE_WORKSPACE_REQUEST)
    }

    /// Captures cursor and monitor data and selects the cursor's output.
    ///
    /// Cursor position is queried first so it remains the gesture origin even
    /// if the pointer moves while the monitor request is in flight.
    ///
    /// # Errors
    ///
    /// Returns any cursor or monitor request error, or an error when no enabled
    /// output contains the captured cursor.
    pub fn desktop_snapshot(&self) -> Result<DesktopSnapshot, HyprlandError> {
        let cursor = self.cursor_position()?;
        let monitors = self.monitors()?;
        let selected_monitor_index = select_monitor_index(&cursor, &monitors)
            .ok_or(HyprlandError::CursorOutsideOutputs { cursor })?;

        Ok(DesktopSnapshot {
            cursor,
            monitors,
            selected_monitor_index,
        })
    }

    /// Captures global and output-local pointer coordinates.
    ///
    /// # Errors
    ///
    /// Returns any cursor, monitor, or output-selection error.
    pub fn pointer_snapshot(&self) -> Result<PointerSnapshot, HyprlandError> {
        self.desktop_snapshot().map(PointerSnapshot::from)
    }

    fn request_json<T: DeserializeOwned>(&self, request: &'static str) -> Result<T, HyprlandError> {
        let response = self.request(request)?;
        serde_json::from_slice(&response)
            .map_err(|source| HyprlandError::DecodeResponse { request, source })
    }

    fn request(&self, request: &'static str) -> Result<Vec<u8>, HyprlandError> {
        let mut stream =
            UnixStream::connect(&self.socket_path).map_err(|source| HyprlandError::Connect {
                path: self.socket_path.clone(),
                source,
            })?;

        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|source| HyprlandError::ConfigureSocket {
                path: self.socket_path.clone(),
                operation: "read timeout",
                source,
            })?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|source| HyprlandError::ConfigureSocket {
                path: self.socket_path.clone(),
                operation: "write timeout",
                source,
            })?;

        stream
            .write_all(request.as_bytes())
            .map_err(|source| HyprlandError::WriteRequest {
                path: self.socket_path.clone(),
                request,
                source,
            })?;
        stream
            .shutdown(Shutdown::Write)
            .map_err(|source| HyprlandError::ShutdownWrite {
                path: self.socket_path.clone(),
                request,
                source,
            })?;

        read_bounded_response(
            &mut stream,
            &self.socket_path,
            request,
            self.max_response_bytes,
        )
    }
}

#[cfg(unix)]
fn read_bounded_response(
    reader: &mut impl Read,
    path: &Path,
    request: &'static str,
    max_response_bytes: usize,
) -> Result<Vec<u8>, HyprlandError> {
    let read_limit = u64::try_from(max_response_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut response = Vec::with_capacity(max_response_bytes.min(8192));
    reader
        .take(read_limit)
        .read_to_end(&mut response)
        .map_err(|source| HyprlandError::ReadResponse {
            path: path.to_path_buf(),
            request,
            source,
        })?;

    if response.len() > max_response_bytes {
        return Err(HyprlandError::ResponseTooLarge {
            request,
            limit: max_response_bytes,
        });
    }

    Ok(response)
}

/// Selects the enabled monitor containing `cursor`.
///
/// When inclusive monitor bounds overlap, the focused monitor wins. Otherwise,
/// the first matching monitor preserves the compositor's stable response order.
#[must_use]
pub fn select_monitor_index(cursor: &CursorPosition, monitors: &[Monitor]) -> Option<usize> {
    let mut selected: Option<usize> = None;

    for (index, monitor) in monitors.iter().enumerate() {
        if monitor.disabled || !monitor.contains(cursor) {
            continue;
        }

        match selected {
            None => selected = Some(index),
            Some(previous) if monitor.focused && !monitors[previous].focused => {
                selected = Some(index);
            }
            Some(_) => {}
        }
    }

    selected
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg(unix)]
struct MonitorResponse {
    id: i64,
    name: String,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale: f64,
    transform: u8,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    disabled: bool,
}

#[cfg(unix)]
fn normalize_monitors(response: Vec<MonitorResponse>) -> Result<Vec<Monitor>, HyprlandError> {
    response
        .into_iter()
        .filter(|monitor| !monitor.disabled)
        .map(Monitor::try_from)
        .collect()
}

#[cfg(unix)]
impl TryFrom<MonitorResponse> for Monitor {
    type Error = HyprlandError;

    fn try_from(response: MonitorResponse) -> Result<Self, Self::Error> {
        if response.width == 0 || response.height == 0 {
            return Err(HyprlandError::InvalidMonitorDimensions {
                name: response.name,
                width: response.width,
                height: response.height,
            });
        }
        if !response.scale.is_finite() || response.scale <= 0.0 {
            return Err(HyprlandError::InvalidMonitorScale {
                name: response.name,
                scale: response.scale,
            });
        }

        let transform = match response.transform {
            0 => OutputTransform::Normal,
            1 => OutputTransform::Rotate90,
            2 => OutputTransform::Rotate180,
            3 => OutputTransform::Rotate270,
            4 => OutputTransform::Flipped,
            5 => OutputTransform::Flipped90,
            6 => OutputTransform::Flipped180,
            7 => OutputTransform::Flipped270,
            transform => {
                return Err(HyprlandError::UnsupportedMonitorTransform {
                    name: response.name,
                    transform,
                });
            }
        };

        let physical_size = PhysicalSize {
            width: response.width,
            height: response.height,
        };
        let (transformed_width, transformed_height) = if transform.swaps_axes() {
            (response.height, response.width)
        } else {
            (response.width, response.height)
        };
        let logical_size = LogicalSize {
            width: f64::from(transformed_width) / response.scale,
            height: f64::from(transformed_height) / response.scale,
        };

        Ok(Self {
            id: response.id,
            name: response.name,
            position: CursorPosition {
                x: f64::from(response.x),
                y: f64::from(response.y),
            },
            physical_size,
            logical_size,
            transform,
            scale: response.scale,
            focused: response.focused,
            disabled: response.disabled,
        })
    }
}

#[cfg(unix)]
fn socket_candidates(
    runtime_dir: Option<&OsStr>,
    signature: &OsStr,
) -> Result<Vec<PathBuf>, HyprlandError> {
    validate_instance_signature(signature)?;

    let mut candidates = Vec::with_capacity(2);
    if let Some(runtime_dir) = runtime_dir {
        candidates.push(
            PathBuf::from(runtime_dir)
                .join("hypr")
                .join(signature)
                .join(".socket.sock"),
        );
    }
    candidates.push(
        Path::new("/tmp")
            .join("hypr")
            .join(signature)
            .join(".socket.sock"),
    );
    Ok(candidates)
}

#[cfg(unix)]
fn validate_instance_signature(signature: &OsStr) -> Result<(), HyprlandError> {
    let mut components = Path::new(signature).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(HyprlandError::InvalidInstanceSignature {
            signature: signature.to_os_string(),
        }),
    }
}

/// Failure while discovering, querying, or normalizing Hyprland IPC data.
#[derive(Debug, Error)]
#[cfg(unix)]
pub enum HyprlandError {
    /// Hyprland did not export its instance signature.
    #[error("HYPRLAND_INSTANCE_SIGNATURE is not set")]
    MissingInstanceSignature,
    /// The instance signature could escape the expected socket directory.
    #[error("invalid HYPRLAND_INSTANCE_SIGNATURE {signature:?}")]
    InvalidInstanceSignature {
        /// Rejected environment value.
        signature: OsString,
    },
    /// No candidate request socket exists.
    #[error("Hyprland request socket was not found; checked {candidates:?}")]
    SocketNotFound {
        /// Candidate paths in lookup order.
        candidates: Vec<PathBuf>,
    },
    /// A candidate path could not be inspected.
    #[error("failed to inspect Hyprland socket candidate {path}")]
    InspectSocket {
        /// Candidate path.
        path: PathBuf,
        /// Filesystem failure.
        #[source]
        source: io::Error,
    },
    /// Socket timeout or response limits were zero.
    #[error(
        "Hyprland IPC limits must be non-zero (timeout {timeout:?}, response {max_response_bytes} bytes)"
    )]
    InvalidLimits {
        /// Requested timeout.
        timeout: Duration,
        /// Requested maximum response size.
        max_response_bytes: usize,
    },
    /// The request socket could not be connected.
    #[error("failed to connect to Hyprland request socket {path}")]
    Connect {
        /// Request-socket path.
        path: PathBuf,
        /// Connection failure.
        #[source]
        source: io::Error,
    },
    /// A timeout could not be applied to the socket.
    #[error("failed to configure {operation} on Hyprland request socket {path}")]
    ConfigureSocket {
        /// Request-socket path.
        path: PathBuf,
        /// Configuration operation.
        operation: &'static str,
        /// Socket configuration failure.
        #[source]
        source: io::Error,
    },
    /// The bounded request could not be written.
    #[error("failed to write Hyprland request {request:?} to {path}")]
    WriteRequest {
        /// Request-socket path.
        path: PathBuf,
        /// Hyprland wire request.
        request: &'static str,
        /// Write failure.
        #[source]
        source: io::Error,
    },
    /// The request's write half could not be closed.
    #[error("failed to finish Hyprland request {request:?} on {path}")]
    ShutdownWrite {
        /// Request-socket path.
        path: PathBuf,
        /// Hyprland wire request.
        request: &'static str,
        /// Shutdown failure.
        #[source]
        source: io::Error,
    },
    /// A response could not be read to completion.
    #[error("failed to read Hyprland response for {request:?} from {path}")]
    ReadResponse {
        /// Request-socket path.
        path: PathBuf,
        /// Hyprland wire request.
        request: &'static str,
        /// Read failure, including timeout.
        #[source]
        source: io::Error,
    },
    /// A response exceeded the configured bound.
    #[error("Hyprland response for {request:?} exceeded the {limit}-byte limit")]
    ResponseTooLarge {
        /// Hyprland wire request.
        request: &'static str,
        /// Configured maximum response size.
        limit: usize,
    },
    /// A response was not valid JSON for the requested type.
    #[error("failed to decode Hyprland response for {request:?}")]
    DecodeResponse {
        /// Hyprland wire request.
        request: &'static str,
        /// JSON decoding failure.
        #[source]
        source: serde_json::Error,
    },
    /// Cursor coordinates were not finite.
    #[error("Hyprland returned non-finite cursor coordinates ({}, {})", cursor.x, cursor.y)]
    NonFiniteCursor {
        /// Rejected coordinates.
        cursor: CursorPosition,
    },
    /// A monitor had a zero physical dimension.
    #[error("Hyprland monitor {name:?} has invalid physical size {width}x{height}")]
    InvalidMonitorDimensions {
        /// Connector name.
        name: String,
        /// Rejected physical width.
        width: u32,
        /// Rejected physical height.
        height: u32,
    },
    /// A monitor's scale was zero, negative, or non-finite.
    #[error("Hyprland monitor {name:?} has invalid scale {scale}")]
    InvalidMonitorScale {
        /// Connector name.
        name: String,
        /// Rejected scale.
        scale: f64,
    },
    /// A monitor's transform was outside Wayland's defined range.
    #[error("Hyprland monitor {name:?} has unsupported transform {transform}")]
    UnsupportedMonitorTransform {
        /// Connector name.
        name: String,
        /// Rejected transform code.
        transform: u8,
    },
    /// No enabled output contains the cursor.
    #[error("no enabled Hyprland monitor contains cursor ({}, {})", cursor.x, cursor.y)]
    CursorOutsideOutputs {
        /// Captured cursor position.
        cursor: CursorPosition,
    },
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Cursor;

    use super::*;

    const MONITORS_FIXTURE: &str = r#"
    [
      {
        "id": 0,
        "name": "DP-1",
        "description": "Fixture panel",
        "width": 2560,
        "height": 1440,
        "refreshRate": 143.998,
        "x": 0,
        "y": 0,
        "scale": 1.25,
        "transform": 0,
        "focused": true,
        "disabled": false
      },
      {
        "id": 1,
        "name": "DP-2",
        "width": 1920,
        "height": 1080,
        "x": -720,
        "y": 0,
        "scale": 1.5,
        "transform": 1,
        "focused": false,
        "disabled": false
      }
    ]
    "#;

    fn parse_monitors_fixture(json: &str) -> Result<Vec<Monitor>, HyprlandError> {
        let response: Vec<MonitorResponse> =
            serde_json::from_str(json).map_err(|source| HyprlandError::DecodeResponse {
                request: MONITORS_REQUEST,
                source,
            })?;
        normalize_monitors(response)
    }

    #[test]
    fn parses_cursor_fixture() {
        let cursor: CursorPosition =
            serde_json::from_str(r#"{"x": -12, "y": 420.5}"#).expect("cursor fixture should parse");
        assert_eq!(cursor, CursorPosition { x: -12.0, y: 420.5 });
    }

    #[test]
    fn normalizes_scale_and_rotation() {
        let monitors = parse_monitors_fixture(MONITORS_FIXTURE).expect("fixture should parse");

        assert_eq!(
            monitors[0].logical_size,
            LogicalSize {
                width: 2048.0,
                height: 1152.0
            }
        );
        assert_eq!(monitors[0].transform, OutputTransform::Normal);
        assert_eq!(
            monitors[1].logical_size,
            LogicalSize {
                width: 720.0,
                height: 1280.0
            }
        );
        assert_eq!(monitors[1].transform, OutputTransform::Rotate90);
    }

    #[test]
    fn all_quarter_turn_transforms_swap_axes() {
        for transform in [1, 3, 5, 7] {
            let json = format!(
                r#"[{{"id":1,"name":"DP-1","width":1200,"height":800,"x":0,"y":0,"scale":2.0,"transform":{transform}}}]"#
            );
            let monitors = parse_monitors_fixture(&json).expect("transform should be supported");
            assert_eq!(
                monitors[0].logical_size,
                LogicalSize {
                    width: 400.0,
                    height: 600.0
                }
            );
        }
    }

    #[test]
    fn exact_shared_boundary_prefers_focused_monitor() {
        let left = monitor_at("left", 0.0, false);
        let right = monitor_at("right", 1920.0, true);
        let monitors = [left, right];
        let cursor = CursorPosition {
            x: 1920.0,
            y: 500.0,
        };

        assert!(monitors[0].contains(&cursor));
        assert!(monitors[1].contains(&cursor));
        assert_eq!(select_monitor_index(&cursor, &monitors), Some(1));
    }

    #[test]
    fn pointer_snapshot_contains_global_and_output_local_coordinates() {
        let monitor = monitor_at("offset", -1920.0, true);
        let desktop = DesktopSnapshot {
            cursor: CursorPosition {
                x: -1820.0,
                y: 250.0,
            },
            monitors: vec![monitor],
            selected_monitor_index: 0,
        };

        let snapshot = PointerSnapshot::from(desktop);
        assert_eq!(snapshot.global, Point::new(-1820.0, 250.0));
        assert_eq!(snapshot.local, Point::new(100.0, 250.0));
        assert_eq!(snapshot.monitor.name, "offset");
    }

    #[test]
    fn preserves_response_order_without_a_focused_tie() {
        let monitors = [
            monitor_at("left", 0.0, false),
            monitor_at("right", 1920.0, false),
        ];
        let cursor = CursorPosition {
            x: 1920.0,
            y: 500.0,
        };

        assert_eq!(select_monitor_index(&cursor, &monitors), Some(0));
    }

    #[test]
    fn disabled_monitor_is_not_selected() {
        let mut monitor = monitor_at("disabled", 0.0, true);
        monitor.disabled = true;

        assert_eq!(
            select_monitor_index(&CursorPosition { x: 100.0, y: 100.0 }, &[monitor]),
            None
        );
    }

    #[test]
    fn rejects_invalid_monitor_data() {
        let zero_scale = r#"[{"id":1,"name":"DP-1","width":1920,"height":1080,"x":0,"y":0,"scale":0,"transform":0}]"#;
        assert!(matches!(
            parse_monitors_fixture(zero_scale),
            Err(HyprlandError::InvalidMonitorScale { .. })
        ));

        let unknown_transform = r#"[{"id":1,"name":"DP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1,"transform":8}]"#;
        assert!(matches!(
            parse_monitors_fixture(unknown_transform),
            Err(HyprlandError::UnsupportedMonitorTransform { .. })
        ));
    }

    #[test]
    fn skips_disabled_monitors_before_validating_geometry() {
        let fixture = r#"
        [
          {
            "id": 7,
            "name": "DISABLED-1",
            "width": 0,
            "height": 0,
            "x": 0,
            "y": 0,
            "scale": 0,
            "transform": 255,
            "disabled": true
          },
          {
            "id": 8,
            "name": "DP-1",
            "width": 1920,
            "height": 1080,
            "x": 0,
            "y": 0,
            "scale": 1,
            "transform": 0,
            "disabled": false
          }
        ]
        "#;

        let monitors = parse_monitors_fixture(fixture)
            .expect("disabled monitor geometry should not fail the response");
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].name, "DP-1");
    }

    #[test]
    fn candidate_paths_prefer_xdg_runtime_and_include_legacy_fallback() {
        let candidates = socket_candidates(
            Some(OsStr::new("/run/user/1000")),
            OsStr::new("fixture-instance"),
        )
        .expect("signature should be valid");

        assert_eq!(
            candidates,
            [
                PathBuf::from("/run/user/1000/hypr/fixture-instance/.socket.sock"),
                PathBuf::from("/tmp/hypr/fixture-instance/.socket.sock")
            ]
        );
    }

    #[test]
    fn event_socket_is_the_checked_request_socket_sibling() {
        let ipc = HyprlandIpc::from_socket_path("/run/user/1000/hypr/signature/.socket.sock");
        assert_eq!(
            ipc.event_socket_path(),
            Path::new("/run/user/1000/hypr/signature/.socket2.sock")
        );
    }

    #[test]
    fn rejects_path_traversal_in_instance_signature() {
        assert!(matches!(
            socket_candidates(Some(OsStr::new("/run/user/1000")), OsStr::new("../escape")),
            Err(HyprlandError::InvalidInstanceSignature { .. })
        ));
    }

    #[test]
    fn response_size_is_bounded() {
        let mut response = Cursor::new(br#"{"x":42,"y":84}"#);
        assert!(matches!(
            read_bounded_response(
                &mut response,
                Path::new("/fixture/socket"),
                CURSOR_REQUEST,
                8,
            ),
            Err(HyprlandError::ResponseTooLarge {
                request: CURSOR_REQUEST,
                limit: 8
            })
        ));
    }

    #[test]
    fn exact_response_limit_is_accepted() {
        let mut response = Cursor::new(*b"12345678");
        assert_eq!(
            read_bounded_response(
                &mut response,
                Path::new("/fixture/socket"),
                CURSOR_REQUEST,
                8,
            )
            .expect("exact response limit should be accepted"),
            b"12345678"
        );
    }

    fn monitor_at(name: &str, x: f64, focused: bool) -> Monitor {
        Monitor {
            id: 0,
            name: name.to_owned(),
            position: CursorPosition { x, y: 0.0 },
            physical_size: PhysicalSize {
                width: 1920,
                height: 1080,
            },
            logical_size: LogicalSize {
                width: 1920.0,
                height: 1080.0,
            },
            transform: OutputTransform::Normal,
            scale: 1.0,
            focused,
            disabled: false,
        }
    }
}
