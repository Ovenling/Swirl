//! Bounded local control protocol shared by `swirld` and `swirl`.
//!
//! Each connection carries one UTF-8 request and one UTF-8 response. Frames
//! are terminated by a single line feed. Ordinary frames have a
//! [`MAX_FRAME_BYTES`] bound, and file requests have a separate URI-list bound.

use std::env;
use std::error::Error;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(windows)]
use uds_windows::UnixStream;

pub mod file_uris;

/// Maximum number of payload bytes in a request or response frame.
pub const MAX_FRAME_BYTES: usize = 512;

/// Maximum size of a temporary menu JSON document.
pub const MAX_DMENU_BYTES: usize = 65_536;

/// Submit compact JSON and wait until a temporary menu is selected or cancelled.
///
/// # Errors
/// Returns transport or protocol errors; there is no timeout while choosing.
pub fn send_dmenu(json: &[u8]) -> Result<Response, ControlError> {
    if json.len() > MAX_DMENU_BYTES || json.contains(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid dmenu frame size or newline",
        )
        .into());
    }
    let path = control_socket_path()?.with_file_name("dmenu.sock");
    let mut stream = UnixStream::connect(path).map_err(ControlError::Connect)?;
    stream.set_write_timeout(Some(DEFAULT_CLIENT_TIMEOUT))?;
    stream.write_all(json)?;
    stream.write_all(b"\n")?;
    read_response(&mut stream)
}

/// Maximum number of bytes in a menu identifier.
pub const MAX_MENU_ID_BYTES: usize = 64;

/// Timeout used by [`send_request`] for request and response I/O.
pub const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Name of the application-owned directory below `XDG_RUNTIME_DIR`.
pub const RUNTIME_SUBDIRECTORY: &str = "ing.ovenl.swirl";

/// Filename of the daemon control socket.
pub const CONTROL_SOCKET_FILENAME: &str = "control.sock";

/// A command sent from `swirl` to the resident daemon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    /// Open the default wheel or handle an active file drag.
    ShowDefault,
    /// Open a named regular menu or target a named file menu during a drag.
    Show { menu_id: String },
    /// Open a wheel for an active file drag.
    Drag,
    /// Open a wheel for explicit, local file paths.
    Files { paths: Vec<PathBuf> },
    /// Release one exact invocation.
    Release { id: u64 },
    /// Release whichever invocation is currently active.
    ReleaseCurrent,
    /// Cancel an exact invocation, or the current one when `id` is `None`.
    Cancel { id: Option<u64> },
    /// Return a compact daemon status.
    Status,
    /// Ask the daemon to shut down cleanly.
    Quit,
}

/// A reply sent from the daemon to one control client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Response {
    /// A menu was opened with the returned invocation identifier.
    Shown { id: u64 },
    /// A status query succeeded.
    Status { text: String },
    /// A non-status operation succeeded.
    Ok { text: String },
    /// The daemon rejected or could not perform the request.
    Error { code: String, message: String },
}

/// A malformed or oversized protocol payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    /// The payload exceeded [`MAX_FRAME_BYTES`].
    FrameTooLarge { limit: usize },
    /// EOF arrived before a line-feed terminator.
    MissingTerminator,
    /// The frame was not valid UTF-8.
    InvalidUtf8,
    /// The frame contained no command.
    EmptyFrame,
    /// The command is not part of this protocol version.
    UnknownCommand { command: String },
    /// The command had missing, extra, or malformed arguments.
    InvalidArguments { command: String },
    /// A menu ID was outside the safe identifier grammar.
    InvalidMenuId,
    /// An invocation ID was not a canonical non-zero decimal `u64`.
    InvalidInvocationId,
    /// A response field was empty, padded, or contained a control character.
    InvalidText { field: &'static str },
    /// An error code was outside the safe identifier grammar.
    InvalidErrorCode,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { limit } => {
                write!(formatter, "control frame exceeds {limit} bytes")
            }
            Self::MissingTerminator => formatter.write_str("control frame is missing its newline"),
            Self::InvalidUtf8 => formatter.write_str("control frame is not valid UTF-8"),
            Self::EmptyFrame => formatter.write_str("control frame is empty"),
            Self::UnknownCommand { command } => {
                write!(formatter, "unknown control command `{command}`")
            }
            Self::InvalidArguments { command } => {
                write!(
                    formatter,
                    "invalid arguments for control command `{command}`"
                )
            }
            Self::InvalidMenuId => formatter.write_str("invalid menu ID"),
            Self::InvalidInvocationId => formatter.write_str("invalid invocation ID"),
            Self::InvalidText { field } => write!(formatter, "invalid `{field}` response text"),
            Self::InvalidErrorCode => formatter.write_str("invalid response error code"),
        }
    }
}

impl Error for ProtocolError {}

/// An environment, transport, or protocol failure in the control client.
#[derive(Debug)]
pub enum ControlError {
    /// `XDG_RUNTIME_DIR` was absent or was not an absolute path.
    InvalidRuntimeDirectory(&'static str),
    /// Connecting to the Unix socket failed before any request was sent.
    Connect(io::Error),
    /// A Unix-socket I/O operation failed.
    Io(io::Error),
    /// The peer sent or the caller constructed an invalid protocol frame.
    Protocol(ProtocolError),
}

impl fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRuntimeDirectory(reason) => {
                let key = if cfg!(windows) {
                    "LOCALAPPDATA"
                } else {
                    "XDG_RUNTIME_DIR"
                };
                write!(formatter, "invalid {key}: {reason}")
            }
            Self::Connect(error) | Self::Io(error) => {
                write!(formatter, "control socket I/O failed: {error}")
            }
            Self::Protocol(error) => error.fmt(formatter),
        }
    }
}

impl Error for ControlError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connect(error) | Self::Io(error) => Some(error),
            Self::Protocol(error) => Some(error),
            Self::InvalidRuntimeDirectory(_) => None,
        }
    }
}

impl From<io::Error> for ControlError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ProtocolError> for ControlError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl Request {
    /// Parse one request payload without its newline terminator.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] for an unknown command, non-canonical
    /// argument, unsafe menu ID, control character, or oversized payload.
    pub fn parse(payload: &str) -> Result<Self, ProtocolError> {
        validate_payload_with_limit(payload, request_frame_limit(payload.as_bytes()))?;
        let (command, argument) = split_command(payload);

        match (command, argument) {
            ("show", None) => Ok(Self::ShowDefault),
            ("show", Some(menu_id)) if !menu_id.contains(' ') => {
                if !is_valid_menu_id(menu_id) {
                    return Err(ProtocolError::InvalidMenuId);
                }
                Ok(Self::Show {
                    menu_id: menu_id.to_owned(),
                })
            }
            ("drag", None) => Ok(Self::Drag),
            ("files", Some(uris)) => {
                if uris
                    .split(' ')
                    .any(|uri| uri.is_empty() || uri.starts_with('#'))
                {
                    return Err(ProtocolError::InvalidArguments {
                        command: "files".into(),
                    });
                }
                let list = uris.replace(' ', "\n");
                let paths = file_uris::decode_uri_list(list.as_bytes()).ok_or_else(|| {
                    ProtocolError::InvalidArguments {
                        command: "files".into(),
                    }
                })?;
                Ok(Self::Files { paths })
            }
            ("release", Some("current")) => Ok(Self::ReleaseCurrent),
            ("release", Some(id)) if !id.contains(' ') => Ok(Self::Release {
                id: parse_invocation_id(id)?,
            }),
            ("cancel", Some("current")) => Ok(Self::Cancel { id: None }),
            ("cancel", Some(id)) if !id.contains(' ') => Ok(Self::Cancel {
                id: Some(parse_invocation_id(id)?),
            }),
            ("status", None) => Ok(Self::Status),
            ("quit", None) => Ok(Self::Quit),
            ("show" | "drag" | "files" | "release" | "cancel" | "status" | "quit", _) => {
                Err(ProtocolError::InvalidArguments {
                    command: command.to_owned(),
                })
            }
            _ => Err(ProtocolError::UnknownCommand {
                command: command.to_owned(),
            }),
        }
    }

    /// Encode one request payload without its newline terminator.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] when a programmatically constructed request
    /// contains an invalid ID or would exceed the frame bound.
    pub fn encode(&self) -> Result<String, ProtocolError> {
        let payload = match self {
            Self::ShowDefault => "show".to_owned(),
            Self::Show { menu_id } => {
                if !is_valid_menu_id(menu_id) {
                    return Err(ProtocolError::InvalidMenuId);
                }
                format!("show {menu_id}")
            }
            Self::Drag => "drag".to_owned(),
            Self::Files { paths } => {
                let list = file_uris::encode_uri_list(paths)
                    .and_then(|list| String::from_utf8(list).ok())
                    .ok_or_else(|| ProtocolError::InvalidArguments {
                        command: "files".into(),
                    })?;
                let uris = list.replace('\n', " ");
                format!("files {uris}")
            }
            Self::Release { id } => {
                validate_invocation_id(*id)?;
                format!("release {id}")
            }
            Self::ReleaseCurrent => "release current".to_owned(),
            Self::Cancel { id: Some(id) } => {
                validate_invocation_id(*id)?;
                format!("cancel {id}")
            }
            Self::Cancel { id: None } => "cancel current".to_owned(),
            Self::Status => "status".to_owned(),
            Self::Quit => "quit".to_owned(),
        };
        validate_payload_with_limit(&payload, request_frame_limit(payload.as_bytes()))?;
        Ok(payload)
    }
}

impl Response {
    /// Parse one response payload without its newline terminator.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] for malformed IDs, codes, one-line text, or
    /// an unknown response kind.
    pub fn parse(payload: &str) -> Result<Self, ProtocolError> {
        validate_payload(payload)?;
        let (command, argument) = split_command(payload);

        match (command, argument) {
            ("shown", Some(id)) if !id.contains(' ') => Ok(Self::Shown {
                id: parse_invocation_id(id)?,
            }),
            ("status", Some(text)) => {
                validate_text("status", text)?;
                Ok(Self::Status {
                    text: text.to_owned(),
                })
            }
            ("ok", Some(text)) => {
                validate_text("ok", text)?;
                Ok(Self::Ok {
                    text: text.to_owned(),
                })
            }
            ("error", Some(fields)) => {
                let Some((code, message)) = fields.split_once(' ') else {
                    return Err(ProtocolError::InvalidArguments {
                        command: command.to_owned(),
                    });
                };
                validate_error_code(code)?;
                validate_text("error", message)?;
                Ok(Self::Error {
                    code: code.to_owned(),
                    message: message.to_owned(),
                })
            }
            ("shown" | "status" | "ok" | "error", _) => Err(ProtocolError::InvalidArguments {
                command: command.to_owned(),
            }),
            _ => Err(ProtocolError::UnknownCommand {
                command: command.to_owned(),
            }),
        }
    }

    /// Encode one response payload without its newline terminator.
    ///
    /// # Errors
    ///
    /// Returns a [`ProtocolError`] when a field is invalid or the encoded
    /// response would exceed the frame bound.
    pub fn encode(&self) -> Result<String, ProtocolError> {
        let payload = match self {
            Self::Shown { id } => {
                validate_invocation_id(*id)?;
                format!("shown {id}")
            }
            Self::Status { text } => {
                validate_text("status", text)?;
                format!("status {text}")
            }
            Self::Ok { text } => {
                validate_text("ok", text)?;
                format!("ok {text}")
            }
            Self::Error { code, message } => {
                validate_error_code(code)?;
                validate_text("error", message)?;
                format!("error {code} {message}")
            }
        };
        validate_payload(&payload)?;
        Ok(payload)
    }
}

/// Return the daemon socket at
/// `$XDG_RUNTIME_DIR/ing.ovenl.swirl/control.sock`.
///
/// # Errors
///
/// Returns [`ControlError::InvalidRuntimeDirectory`] when `XDG_RUNTIME_DIR` is
/// unset, empty, or relative.
pub fn control_socket_path() -> Result<PathBuf, ControlError> {
    #[cfg(unix)]
    {
        control_socket_path_from(env::var_os("XDG_RUNTIME_DIR").as_deref())
    }
    #[cfg(windows)]
    {
        let base = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|base| base.is_absolute())
            .ok_or(ControlError::InvalidRuntimeDirectory(
                "expected an absolute path",
            ))?;
        let id = swirl_windows::session_id()?;
        Ok(base
            .join(RUNTIME_SUBDIRECTORY)
            .join(id.to_string())
            .join(CONTROL_SOCKET_FILENAME))
    }
}

/// Read and parse one newline-terminated request.
///
/// # Errors
///
/// Returns an I/O error or a [`ProtocolError`] for an invalid frame.
pub fn read_request(reader: &mut impl Read) -> Result<Request, ControlError> {
    let payload = read_frame(reader, request_frame_limit)?;
    Ok(Request::parse(&payload)?)
}

/// Read and parse one newline-terminated response.
///
/// # Errors
///
/// Returns an I/O error or a [`ProtocolError`] for an invalid frame.
pub fn read_response(reader: &mut impl Read) -> Result<Response, ControlError> {
    let payload = read_frame(reader, |_| MAX_FRAME_BYTES)?;
    Ok(Response::parse(&payload)?)
}

/// Encode and write one newline-terminated request.
///
/// # Errors
///
/// Returns an I/O error or a [`ProtocolError`] for an invalid request.
pub fn write_request(writer: &mut impl Write, request: &Request) -> Result<(), ControlError> {
    let payload = request.encode()?;
    writer.write_all(payload.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// Encode and write one newline-terminated response.
///
/// # Errors
///
/// Returns an I/O error or a [`ProtocolError`] for an invalid response.
pub fn write_response(writer: &mut impl Write, response: &Response) -> Result<(), ControlError> {
    write_frame(writer, &response.encode()?)
}

/// Send one request to the default control socket and wait for one response.
///
/// # Errors
///
/// Returns an environment, connection, timeout, I/O, or protocol error.
pub fn send_request(request: &Request) -> Result<Response, ControlError> {
    let path = control_socket_path()?;
    send_request_to(&path, request, DEFAULT_CLIENT_TIMEOUT)
}

/// Send one request to `path` using bounded read and write waits.
///
/// Connecting to a local Unix socket completes synchronously; the supplied
/// timeout applies to request writes and response reads after connection.
///
/// # Errors
///
/// Returns a connection, timeout, I/O, or protocol error.
pub fn send_request_to(
    path: &Path,
    request: &Request,
    timeout: Duration,
) -> Result<Response, ControlError> {
    if timeout.is_zero() {
        return Err(ControlError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control timeout must be greater than zero",
        )));
    }

    let mut stream = UnixStream::connect(path).map_err(ControlError::Connect)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_request(&mut stream, request)?;
    stream.shutdown(Shutdown::Write)?;
    read_response(&mut stream)
}

/// Return whether `menu_id` is safe to place directly in the wire protocol.
///
/// IDs are 1–64 ASCII bytes, begin with an alphanumeric character, and then
/// contain only alphanumerics, `.`, `_`, or `-`.
#[must_use]
pub fn is_valid_menu_id(menu_id: &str) -> bool {
    if menu_id.is_empty() || menu_id.len() > MAX_MENU_ID_BYTES {
        return false;
    }

    let mut bytes = menu_id.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(unix)]
fn control_socket_path_from(runtime_directory: Option<&OsStr>) -> Result<PathBuf, ControlError> {
    let Some(runtime_directory) = runtime_directory else {
        return Err(ControlError::InvalidRuntimeDirectory("variable is unset"));
    };
    if runtime_directory.is_empty() {
        return Err(ControlError::InvalidRuntimeDirectory("path is empty"));
    }

    let runtime_directory = PathBuf::from(runtime_directory);
    if !runtime_directory.is_absolute() {
        return Err(ControlError::InvalidRuntimeDirectory(
            "path is not absolute",
        ));
    }

    Ok(runtime_directory
        .join(RUNTIME_SUBDIRECTORY)
        .join(CONTROL_SOCKET_FILENAME))
}

/// Per-command allocation bound for an incrementally read request frame.
#[must_use]
pub fn request_frame_limit(prefix: &[u8]) -> usize {
    if prefix.starts_with(b"files ") {
        file_uris::MAX_URI_LIST_BYTES + b"files ".len()
    } else {
        MAX_FRAME_BYTES
    }
}

fn read_frame(
    reader: &mut impl Read,
    frame_limit: impl Fn(&[u8]) -> usize,
) -> Result<String, ControlError> {
    let mut payload = Vec::with_capacity(64);
    let mut byte = [0_u8; 1];

    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Err(ProtocolError::MissingTerminator.into()),
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if payload.len() == frame_limit(&payload) => {
                return Err(ProtocolError::FrameTooLarge {
                    limit: frame_limit(&payload),
                }
                .into());
            }
            Ok(_) => payload.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }

    String::from_utf8(payload).map_err(|_| ProtocolError::InvalidUtf8.into())
}

fn write_frame(writer: &mut impl Write, payload: &str) -> Result<(), ControlError> {
    validate_payload(payload)?;
    writer.write_all(payload.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn validate_payload(payload: &str) -> Result<(), ProtocolError> {
    validate_payload_with_limit(payload, MAX_FRAME_BYTES)
}

fn validate_payload_with_limit(payload: &str, limit: usize) -> Result<(), ProtocolError> {
    if payload.len() > limit {
        return Err(ProtocolError::FrameTooLarge { limit });
    }
    if payload.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    if payload.chars().any(char::is_control) {
        return Err(ProtocolError::InvalidArguments {
            command: payload.split(' ').next().unwrap_or_default().to_owned(),
        });
    }
    if payload.starts_with(' ') || payload.ends_with(' ') {
        return Err(ProtocolError::InvalidArguments {
            command: payload.split(' ').next().unwrap_or_default().to_owned(),
        });
    }
    Ok(())
}

fn split_command(payload: &str) -> (&str, Option<&str>) {
    payload
        .split_once(' ')
        .map_or((payload, None), |(command, rest)| (command, Some(rest)))
}

fn parse_invocation_id(value: &str) -> Result<u64, ProtocolError> {
    let Some(first) = value.as_bytes().first() else {
        return Err(ProtocolError::InvalidInvocationId);
    };
    if !matches!(first, b'1'..=b'9') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ProtocolError::InvalidInvocationId);
    }

    value
        .parse()
        .map_err(|_| ProtocolError::InvalidInvocationId)
}

fn validate_invocation_id(id: u64) -> Result<(), ProtocolError> {
    if id == 0 {
        Err(ProtocolError::InvalidInvocationId)
    } else {
        Ok(())
    }
}

fn validate_text(field: &'static str, text: &str) -> Result<(), ProtocolError> {
    if text.is_empty()
        || text.trim() != text
        || text.chars().any(char::is_control)
        || text.contains("  ")
    {
        Err(ProtocolError::InvalidText { field })
    } else {
        Ok(())
    }
}

fn validate_error_code(code: &str) -> Result<(), ProtocolError> {
    const MAX_ERROR_CODE_BYTES: usize = 48;

    if code.is_empty() || code.len() > MAX_ERROR_CODE_BYTES {
        return Err(ProtocolError::InvalidErrorCode);
    }
    let mut bytes = code.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        || !bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(ProtocolError::InvalidErrorCode);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    #[cfg(windows)]
    use uds_windows::UnixListener;

    use super::*;

    static SOCKET_SEQUENCE: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn every_request_round_trips() {
        let requests = [
            Request::ShowDefault,
            Request::Show {
                menu_id: "main.tools-2".to_owned(),
            },
            Request::Drag,
            Request::Files {
                #[cfg(unix)]
                paths: vec!["/home/user/My photo.jpg".into(), "/tmp/line\nbreak".into()],
                #[cfg(windows)]
                paths: vec![
                    r"C:\Users\Demo\My photo.jpg".into(),
                    r"D:\Test\one file.png".into(),
                ],
            },
            Request::Release { id: 42 },
            Request::ReleaseCurrent,
            Request::Cancel { id: Some(7) },
            Request::Cancel { id: None },
            Request::Status,
            Request::Quit,
        ];

        for request in requests {
            let encoded = request.encode().expect("request should encode");
            assert_eq!(Request::parse(&encoded), Ok(request));
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_requests_keep_native_paths_and_allow_multiple_large_operands() {
        use std::os::unix::ffi::OsStringExt;

        let paths = (0..64)
            .map(|index| {
                let mut name = format!("/tmp/fixture {index:03}").into_bytes();
                name.push(0xff);
                PathBuf::from(std::ffi::OsString::from_vec(name))
            })
            .collect();
        let request = Request::Files { paths };
        let mut bytes = Vec::new();
        write_request(&mut bytes, &request).unwrap();
        assert!(bytes.len() > MAX_FRAME_BYTES);
        assert_eq!(read_request(&mut Cursor::new(bytes)).unwrap(), request);
        assert!(Request::parse("files file://elsewhere/photo.jpg").is_err());
        assert!(Request::parse("files file:///tmp/a #ignored").is_err());
        assert!(Request::parse("drag current").is_err());
    }

    #[test]
    fn every_response_round_trips() {
        let responses = [
            Response::Shown { id: 42 },
            Response::Status {
                text: "tracking invocation=42".to_owned(),
            },
            Response::Ok {
                text: "cancelled 42".to_owned(),
            },
            Response::Error {
                code: "stale_invocation".to_owned(),
                message: "invocation 42 is no longer active".to_owned(),
            },
        ];

        for response in responses {
            let encoded = response.encode().expect("response should encode");
            assert_eq!(Response::parse(&encoded), Ok(response));
        }
    }

    #[test]
    fn parser_rejects_unknown_missing_and_extra_request_fields() {
        for payload in [
            "launch main",
            "show ",
            "show main extra",
            "release",
            "release 1 extra",
            "cancel",
            "status now",
            "quit now",
            " status",
            "status ",
            "status\t",
        ] {
            assert!(Request::parse(payload).is_err(), "accepted `{payload}`");
        }
    }

    #[test]
    fn menu_id_grammar_is_narrow_and_bounded() {
        for valid in ["main", "Main2", "menu.tools_2", "a-b"] {
            assert!(is_valid_menu_id(valid), "rejected `{valid}`");
        }
        for invalid in [
            "",
            ".main",
            "_main",
            "-main",
            "main menu",
            "main/menu",
            "máin",
            "main\nother",
        ] {
            assert!(!is_valid_menu_id(invalid), "accepted `{invalid}`");
        }
        assert!(!is_valid_menu_id(&"a".repeat(MAX_MENU_ID_BYTES + 1)));
    }

    #[test]
    fn invocation_ids_are_canonical_and_nonzero() {
        for payload in [
            "release 0",
            "release 01",
            "release +1",
            "release -1",
            "release 18446744073709551616",
            "cancel 0",
        ] {
            assert_eq!(
                Request::parse(payload),
                Err(ProtocolError::InvalidInvocationId),
                "accepted `{payload}`"
            );
        }
        assert_eq!(
            Request::Release { id: 0 }.encode(),
            Err(ProtocolError::InvalidInvocationId)
        );
    }

    #[test]
    fn response_parser_rejects_unsafe_fields() {
        for payload in [
            "shown 0",
            "shown 1 extra",
            "status",
            "status  padded",
            "status padded ",
            "ok line\tbreak",
            "error BAD message",
            "error bad-code message",
            "error code",
            "unknown value",
        ] {
            assert!(Response::parse(payload).is_err(), "accepted `{payload}`");
        }
    }

    #[test]
    fn readers_require_a_single_bounded_newline_frame() {
        let mut request = Cursor::new(b"show main\n".as_slice());
        assert_eq!(
            read_request(&mut request).expect("request should parse"),
            Request::Show {
                menu_id: "main".to_owned()
            }
        );

        let mut response = Cursor::new(b"shown 9\n".as_slice());
        assert_eq!(
            read_response(&mut response).expect("response should parse"),
            Response::Shown { id: 9 }
        );

        let mut missing_newline = Cursor::new(b"status".as_slice());
        assert!(matches!(
            read_request(&mut missing_newline),
            Err(ControlError::Protocol(ProtocolError::MissingTerminator))
        ));

        let mut invalid_utf8 = Cursor::new([0xff, b'\n']);
        assert!(matches!(
            read_request(&mut invalid_utf8),
            Err(ControlError::Protocol(ProtocolError::InvalidUtf8))
        ));
    }

    #[test]
    fn reader_rejects_payload_above_limit() {
        let mut frame = vec![b'a'; MAX_FRAME_BYTES + 1];
        frame.push(b'\n');
        let mut cursor = Cursor::new(frame);
        assert!(matches!(
            read_request(&mut cursor),
            Err(ControlError::Protocol(ProtocolError::FrameTooLarge {
                limit: MAX_FRAME_BYTES
            }))
        ));
    }

    #[test]
    fn encoder_rejects_payload_above_limit() {
        let response = Response::Status {
            text: "a".repeat(MAX_FRAME_BYTES),
        };
        assert!(matches!(
            response.encode(),
            Err(ProtocolError::FrameTooLarge {
                limit: MAX_FRAME_BYTES
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_is_exact_and_requires_an_absolute_runtime_directory() {
        assert_eq!(
            control_socket_path_from(Some(OsStr::new("/run/user/1000")))
                .expect("absolute runtime directory should work"),
            PathBuf::from("/run/user/1000/ing.ovenl.swirl/control.sock")
        );
        assert!(matches!(
            control_socket_path_from(None),
            Err(ControlError::InvalidRuntimeDirectory("variable is unset"))
        ));
        assert!(matches!(
            control_socket_path_from(Some(OsStr::new("relative"))),
            Err(ControlError::InvalidRuntimeDirectory(
                "path is not absolute"
            ))
        ));
    }

    #[test]
    fn client_helper_exchanges_one_request_and_response() {
        let sequence = SOCKET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "swirl-control-test-{}-{sequence}.sock",
            std::process::id()
        ));
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                // Some build sandboxes prohibit creating AF_UNIX sockets. The
                // same test runs normally wherever the syscall is available.
                return;
            }
            Err(error) => panic!("test listener should bind: {error}"),
        };
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("client should connect");
            assert_eq!(
                read_request(&mut stream).expect("request should parse"),
                Request::Status
            );
            write_response(
                &mut stream,
                &Response::Status {
                    text: "idle".to_owned(),
                },
            )
            .expect("response should write");
        });

        let result = send_request_to(&path, &Request::Status, Duration::from_secs(1));
        server.join().expect("server thread should finish");
        std::fs::remove_file(&path).expect("test socket should be removable");

        assert_eq!(
            result.expect("client exchange should succeed"),
            Response::Status {
                text: "idle".to_owned()
            }
        );
    }

    #[test]
    fn client_classifies_missing_socket_as_connection_failure() {
        let sequence = SOCKET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "swirl-control-missing-{}-{sequence}/control.sock",
            std::process::id()
        ));
        let result = send_request_to(&path, &Request::Status, Duration::from_secs(1));
        if matches!(
            &result,
            Err(ControlError::Connect(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ) {
            // Some build sandboxes prohibit creating AF_UNIX sockets.
            return;
        }
        assert!(matches!(
            result,
            Err(ControlError::Connect(error)) if error.kind()==io::ErrorKind::NotFound
                || cfg!(windows) && matches!(error.raw_os_error(),Some(10050 | 10049 | 10061))
        ));
    }

    #[test]
    fn client_rejects_zero_timeout_before_connecting() {
        let result = send_request_to(
            Path::new("/does/not/matter"),
            &Request::Status,
            Duration::ZERO,
        );
        assert!(matches!(
            result,
            Err(ControlError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
    }
}
