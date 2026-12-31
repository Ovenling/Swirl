//! Bounded, authenticated, read-only Mango IPC.

use crate::hyprland::{
    CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize, PointerSnapshot,
};
use futures_lite::{AsyncReadExt, AsyncWriteExt};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};
use swirl_core::geometry::Point;

const MAX_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Query {
    Cursor,
    Monitors,
}

pub(super) struct Client {
    socket: PathBuf,
    server_pid: u32,
}

impl Client {
    pub(super) fn discover(server_pid: u32) -> Option<Self> {
        let signature = std::env::var_os("MANGO_INSTANCE_SIGNATURE").map(PathBuf::from);
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        Self::discover_at(server_pid, signature.as_deref(), runtime.as_deref())
    }

    fn discover_at(
        server_pid: u32,
        signature: Option<&Path>,
        runtime: Option<&Path>,
    ) -> Option<Self> {
        let mut candidates = Vec::new();
        if let Some(path) = signature.filter(|path| path.is_absolute()) {
            candidates.push(path.to_owned());
        }
        if let Some(runtime) = runtime.filter(|path| path.is_absolute()) {
            let socket = runtime.join(format!("mango-{server_pid}.sock"));
            if !candidates.contains(&socket) {
                candidates.push(socket);
            }
        }
        for socket in candidates {
            // Inherited host signatures are only connection candidates. Send
            // no protocol bytes until this exact peer matches Wayland's PID.
            if super::connect_socket(&socket)
                .and_then(|stream| super::peer_pid(&stream))
                .is_ok_and(|pid| pid == server_pid)
            {
                return Some(Self { socket, server_pid });
            }
        }
        None
    }

    fn request(&self, query: Query) -> Result<Value, String> {
        if !self.socket.is_absolute() {
            return Err("Mango IPC socket must be absolute".into());
        }
        super::bounded(async {
            let mut stream = async_io::Async::<UnixStream>::connect(&self.socket)
                .await
                .map_err(|error| format!("Cannot connect to Mango: {error}"))?;
            if super::peer_pid(stream.get_ref())? != self.server_pid {
                return Err("Mango IPC belongs to a different Wayland session".into());
            }
            // Mango closes each one-shot connection after its newline-framed
            // JSON response. Every new connection must be authenticated again.
            let command: &[u8] = match query {
                Query::Cursor => b"get cursorpos\n",
                Query::Monitors => b"get all-monitors\n",
            };
            stream
                .write_all(command)
                .await
                .map_err(|error| format!("Mango request failed: {error}"))?;
            let mut response = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let count = stream
                    .read(&mut chunk)
                    .await
                    .map_err(|error| format!("Mango reply failed: {error}"))?;
                if count == 0 {
                    return Err("Mango closed without a complete reply line".into());
                }
                let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
                let length = newline.unwrap_or(count);
                if response.len() + length > MAX_RESPONSE {
                    return Err("Mango response exceeds the capture limit".into());
                }
                response.extend_from_slice(&chunk[..length]);
                if newline.is_some() {
                    break;
                }
            }
            serde_json::from_slice(&response).map_err(|_| "Invalid Mango JSON response".into())
        })
    }

    pub(super) fn capture(&self) -> Result<PointerSnapshot, String> {
        let cursor = self.request(Query::Cursor)?;
        let monitors = self.request(Query::Monitors)?;
        pointer_snapshot(cursor, monitors)
    }
}

#[derive(Deserialize)]
struct CursorReply {
    x: f64,
    y: f64,
    monitor: String,
}

#[derive(Deserialize)]
struct MonitorReply {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    active: bool,
}

#[derive(Deserialize)]
struct MonitorsReply {
    monitors: Vec<MonitorReply>,
}

fn pointer_snapshot(cursor: Value, monitors: Value) -> Result<PointerSnapshot, String> {
    let cursor: CursorReply =
        serde_json::from_value(cursor).map_err(|_| "Invalid Mango cursor response")?;
    let reply: MonitorsReply =
        serde_json::from_value(monitors).map_err(|_| "Invalid Mango monitor response")?;
    if !cursor.x.is_finite() || !cursor.y.is_finite() {
        return Err("Mango cursor coordinates are not finite".into());
    }
    if reply.monitors.is_empty() || reply.monitors.len() > 64 {
        return Err("Mango monitor count is empty or exceeds the capture limit".into());
    }
    let mut names = HashSet::new();
    for output in &reply.monitors {
        if output.name.is_empty()
            || output.name.len() > 256
            || output.name.chars().any(char::is_control)
            || !names.insert(&output.name)
        {
            return Err("Mango monitor identity, geometry, or scale is invalid".into());
        }
    }
    let output = reply
        .monitors
        .iter()
        .find(|output| output.name == cursor.monitor)
        .ok_or("Mango cursor output is absent from the monitor response")?;
    // all-monitors includes disabled outputs with zeroed geometry. Require
    // usable geometry for the pointer's named output, not unrelated outputs.
    if !(-1_000_000..=1_000_000).contains(&output.x)
        || !(-1_000_000..=1_000_000).contains(&output.y)
        || !(1..=65_535).contains(&output.width)
        || !(1..=65_535).contains(&output.height)
        || !output.scale.is_finite()
        || output.scale <= 0.0
        || output.scale > 16.0
    {
        return Err("Mango cursor output geometry or scale is invalid".into());
    }
    let local = Point::new(
        cursor.x - f64::from(output.x),
        cursor.y - f64::from(output.y),
    );
    if local.x < 0.0
        || local.y < 0.0
        || local.x >= f64::from(output.width)
        || local.y >= f64::from(output.height)
    {
        return Err("Mango cursor is outside its named output".into());
    }
    Ok(PointerSnapshot {
        global: Point::new(cursor.x, cursor.y),
        local,
        monitor: Monitor {
            // The connector name is the identity used for placement. Mango
            // does not expose a numeric monitor ID in this response.
            id: 0,
            name: output.name.clone(),
            position: CursorPosition {
                x: f64::from(output.x),
                y: f64::from(output.y),
            },
            // Mango's layout dimensions already include output transform and
            // scale. Normalize physical dimensions to that same orientation.
            physical_size: PhysicalSize {
                width: scaled_dimension(output.width, output.scale),
                height: scaled_dimension(output.height, output.scale),
            },
            logical_size: LogicalSize {
                width: f64::from(output.width),
                height: f64::from(output.height),
            },
            transform: OutputTransform::Normal,
            scale: output.scale,
            focused: output.active,
            disabled: false,
        },
    })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled_dimension(dimension: u32, scale: f64) -> u32 {
    // Validated dimensions are 1..65535 and scale is finite, positive, <= 16.
    (f64::from(dimension) * scale).round().max(1.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyprland::OutputTransform;
    use serde_json::json;
    use std::{
        io::{Read, Write},
        os::unix::{
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
        },
        process::{Child, Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };
    use swirl_core::geometry::Point;

    struct Runtime(PathBuf);
    impl Runtime {
        fn new() -> Self {
            let name = uuid::Uuid::new_v4().simple().to_string();
            let path = std::env::temp_dir().join(&name[..8]);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Server {
        socket: PathBuf,
        stopping: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<Vec<Vec<u8>>>>,
    }
    impl Server {
        fn start(
            runtime: &Runtime,
            name: &str,
            mut handler: impl FnMut(&[u8], &mut UnixStream) + Send + 'static,
        ) -> Self {
            let socket = runtime.0.join(name);
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stopping = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&stopping);
            let thread = thread::spawn(move || {
                let mut requests = Vec::new();
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            let mut request = Vec::new();
                            let mut byte = [0];
                            while stream.read(&mut byte).unwrap() != 0 {
                                request.push(byte[0]);
                                if byte[0] == b'\n' {
                                    break;
                                }
                            }
                            handler(&request, &mut stream);
                            requests.push(request);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if stop.load(Ordering::Acquire) {
                                return requests;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("Mango fixture accept failed: {error}"),
                    }
                }
            });
            Self {
                socket,
                stopping,
                thread: Some(thread),
            }
        }
        fn client(&self) -> Client {
            Client {
                socket: self.socket.clone(),
                server_pid: std::process::id(),
            }
        }
        fn finish(mut self) -> Vec<Vec<u8>> {
            self.stopping.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap()
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct ForeignServer(Child);
    impl Drop for ForeignServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "subprocess fixture for authenticating a foreign Mango socket"]
    fn foreign_server_helper() {
        let path = std::env::var_os("SWIRL_TEST_FOREIGN_MANGO").unwrap();
        let listener = UnixListener::bind(path).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(
            stream.read(&mut [0; 1]).unwrap(),
            0,
            "foreign server received a request"
        );
    }

    fn cursor() -> Value {
        json!({"x": -1076.25, "y": 299.5, "monitor": "DP-2"})
    }

    fn monitors() -> Value {
        json!({"monitors": [
            {"name": "DP-1", "x": 0, "y": 0, "width": 1920, "height": 1080,
             "scale": 1.0, "active": true},
            {"name": "DP-2", "x": -1200, "y": -300, "width": 1200, "height": 800,
             "scale": 1.5, "active": false}
        ]})
    }

    #[test]
    fn mango_pointer_uses_the_named_logical_output_without_rotating_or_scaling_it_twice() {
        let snapshot = pointer_snapshot(cursor(), monitors()).unwrap();
        assert_eq!(snapshot.global, Point::new(-1076.25, 299.5));
        assert_eq!(snapshot.local, Point::new(123.75, 599.5));
        assert_eq!(snapshot.monitor.name, "DP-2");
        assert_eq!(
            snapshot.monitor.logical_size,
            LogicalSize {
                width: 1200.0,
                height: 800.0
            }
        );
        assert_eq!(snapshot.monitor.physical_size.width, 1800);
        assert_eq!(snapshot.monitor.physical_size.height, 1200);
        assert_eq!(snapshot.monitor.transform, OutputTransform::Normal);
        assert!((snapshot.monitor.scale - 1.5).abs() < f64::EPSILON);
        assert!(!snapshot.monitor.focused);
    }

    #[test]
    fn mango_pointer_requires_a_unique_named_output_containing_the_pointer() {
        for bad_cursor in [
            json!({"x": -1076.25, "y": 299.5}),
            json!({"x": -1076.25, "y": 299.5, "monitor": null}),
            json!({"x": -1076.25, "y": 299.5, "monitor": "missing"}),
            json!({"x": -1076.25, "y": 299.5, "monitor": "DP-1"}),
            json!({"x": 0, "y": 0, "monitor": "DP-2"}),
            json!({"x": "NaN", "y": 0, "monitor": "DP-1"}),
        ] {
            assert!(pointer_snapshot(bad_cursor, monitors()).is_err());
        }
        let mut duplicate = monitors();
        duplicate["monitors"][0]["name"] = json!("DP-2");
        assert!(pointer_snapshot(cursor(), duplicate).is_err());
        assert!(pointer_snapshot(cursor(), json!({"monitors": []})).is_err());
    }

    #[test]
    fn mango_disabled_other_output_does_not_invalidate_the_named_output() {
        let mut values = monitors();
        values["monitors"][0]["width"] = json!(0);
        values["monitors"][0]["height"] = json!(0);
        values["monitors"][0]["active"] = json!(false);
        assert_eq!(
            pointer_snapshot(cursor(), values).unwrap().monitor.name,
            "DP-2"
        );
    }

    #[test]
    fn mango_monitor_geometry_scale_and_population_are_bounded() {
        for (field, value) in [
            ("name", json!("")),
            ("name", json!("DP-2\n")),
            ("name", json!("x".repeat(257))),
            ("x", json!(-1_000_001)),
            ("y", json!(1_000_001)),
            ("width", json!(0)),
            ("height", json!(65_536)),
            ("scale", json!(0)),
            ("scale", json!(17)),
            ("scale", json!(null)),
        ] {
            let mut invalid = monitors();
            invalid["monitors"][1][field] = value;
            assert!(
                pointer_snapshot(cursor(), invalid).is_err(),
                "accepted invalid {field}"
            );
        }
        let invalid = json!({"monitors": vec![monitors()["monitors"][1].clone(); 65]});
        assert!(pointer_snapshot(cursor(), invalid).is_err());
    }

    #[test]
    fn mango_request_is_newline_framed_and_accepts_a_fragmented_json_line_without_waiting_for_eof()
    {
        let runtime = Runtime::new();
        let server = Server::start(&runtime, "s", |_, stream| {
            for chunk in b"{\"x\":12,\"y\":34,\"monitor\":\"DP-1\"}\n".chunks(3) {
                stream.write_all(chunk).unwrap();
            }
            assert_eq!(
                stream.read(&mut [0; 1]).unwrap(),
                0,
                "client waited for EOF instead of the complete reply line"
            );
        });
        let result = server.client().request(Query::Cursor);
        let requests = server.finish();
        assert_eq!(
            result.unwrap(),
            json!({"x": 12, "y": 34, "monitor": "DP-1"})
        );
        assert_eq!(requests, vec![b"get cursorpos\n".to_vec()]);
    }

    #[test]
    fn mango_capture_uses_only_fixed_pointer_and_monitor_queries() {
        let runtime = Runtime::new();
        let server = Server::start(&runtime, "s", |request, stream| {
            let value = match request {
                b"get cursorpos\n" => cursor(),
                b"get all-monitors\n" => monitors(),
                _ => panic!("unexpected Mango request"),
            };
            writeln!(stream, "{value}").unwrap();
        });
        let result = server.client().capture();
        let requests = server.finish();
        let pointer = result.unwrap();
        assert_eq!(pointer.local, Point::new(123.75, 599.5));
        let expected = vec![b"get cursorpos\n".as_slice(), b"get all-monitors\n"];
        assert_eq!(requests, expected);
    }

    #[test]
    fn mango_mismatched_peer_receives_no_query_bytes() {
        let runtime = Runtime::new();
        let server = Server::start(&runtime, "s", |request, _| assert!(request.is_empty()));
        let mut client = server.client();
        client.server_pid += 1;
        let result = client.request(Query::Cursor);
        let requests = server.finish();
        assert!(result.unwrap_err().contains("different"));
        assert_eq!(requests, vec![Vec::<u8>::new()]);
    }

    #[test]
    fn mango_discovers_the_exact_pid_socket_without_environment_and_rejects_relative_paths() {
        let runtime = Runtime::new();
        let server = Server::start(
            &runtime,
            &format!("mango-{}.sock", std::process::id()),
            |request, _| assert!(request.is_empty()),
        );
        let client = Client::discover_at(std::process::id(), None, Some(&runtime.0));
        let requests = server.finish();
        assert_eq!(client.unwrap().socket, server_path(&runtime));
        assert_eq!(requests, vec![Vec::<u8>::new()]);
        assert!(
            Client::discover_at(
                std::process::id(),
                Some(Path::new("relative")),
                Some(Path::new("relative"))
            )
            .is_none()
        );
    }

    fn server_path(runtime: &Runtime) -> PathBuf {
        runtime.0.join(format!("mango-{}.sock", std::process::id()))
    }

    #[test]
    fn mango_foreign_environment_socket_is_closed_before_trying_the_authenticated_pid_socket() {
        let runtime = Runtime::new();
        let foreign_path = runtime.0.join("host");
        let mut foreign = ForeignServer(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "desktop::mango::tests::foreign_server_helper",
                    "--ignored",
                ])
                .env("SWIRL_TEST_FOREIGN_MANGO", &foreign_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !foreign_path.exists() && Instant::now() < deadline {
            assert!(foreign.0.try_wait().unwrap().is_none());
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            foreign_path.exists(),
            "foreign fixture did not become ready"
        );
        let server = Server::start(
            &runtime,
            &format!("mango-{}.sock", std::process::id()),
            |request, _| assert!(request.is_empty()),
        );
        let client = Client::discover_at(std::process::id(), Some(&foreign_path), Some(&runtime.0));
        let requests = server.finish();
        assert_eq!(client.unwrap().socket, server_path(&runtime));
        assert_eq!(requests, vec![Vec::<u8>::new()]);
        assert!(foreign.0.wait().unwrap().success());
    }

    #[test]
    fn mango_requests_reject_unterminated_malformed_and_oversized_responses() {
        let oversized = format!("{{\"payload\":\"{}\"}}\n", "x".repeat(MAX_RESPONSE));
        for (response, expected) in [
            (b"{}".to_vec(), "complete reply line"),
            (b"not-json\n".to_vec(), "Invalid Mango JSON"),
            (oversized.into_bytes(), "exceeds"),
        ] {
            let runtime = Runtime::new();
            let server = Server::start(&runtime, "s", move |_, stream| {
                let _ = stream.write_all(&response);
            });
            assert!(
                server
                    .client()
                    .request(Query::Cursor)
                    .unwrap_err()
                    .contains(expected)
            );
            server.finish();
        }
    }

    #[test]
    fn mango_stalled_reply_hits_the_absolute_deadline_and_closes_the_peer() {
        let runtime = Runtime::new();
        let server = Server::start(&runtime, "s", |_, stream| {
            assert_eq!(
                stream.read(&mut [0; 1]).unwrap(),
                0,
                "timed-out request stayed connected"
            );
        });
        let start = Instant::now();
        let result = server.client().request(Query::Cursor);
        let requests = server.finish();
        assert!(result.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(requests, vec![b"get cursorpos\n".to_vec()]);
    }
}
