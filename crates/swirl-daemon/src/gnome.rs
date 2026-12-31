//! Bounded client for the optional, authenticated GNOME Shell companion.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use serde::Deserialize;
use swirl_core::geometry::Point;
use uuid::Uuid;

use crate::hyprland::{
    ActiveWindow, CursorPosition, LogicalSize, Monitor, OutputTransform, PhysicalSize,
    PointerSnapshot,
};

const BUS: &str = "org.ovenling.Swirl1";
const PATH: &str = "/org/ovenling/Swirl1";
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const HEARTBEAT: Duration = Duration::from_millis(500);
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
const LOCKED_ERROR: &str = "org.ovenling.Swirl1.Locked";
const LOCKED_MESSAGE: &str = "the GNOME session is locked";

#[derive(Debug)]
pub(crate) struct Bridge {
    connection: zbus::blocking::Connection,
    owner: String,
    token: String,
    error: RefCell<Option<String>>,
    last_ping: Cell<Instant>,
    locked: Cell<bool>,
}

impl Bridge {
    pub(crate) fn connect(expected_compositor_pid: u32) -> Result<Rc<Self>, String> {
        let builder = zbus::connection::Builder::session()
            .map_err(|error| format!("could not connect to the GNOME session bus: {error}"))?;
        let connection = Self::connect_bus(builder)?;
        Self::connect_on(connection, expected_compositor_pid)
    }

    fn connect_on(
        connection: zbus::blocking::Connection,
        expected_compositor_pid: u32,
    ) -> Result<Rc<Self>, String> {
        let owner: String = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(BUS,),
            )
            .and_then(|reply| reply.body().deserialize())
            .map_err(|error| {
                format!("enable the Swirl GNOME Shell extension (ing.ovenl.swirl): {error}")
            })?;
        let owner_pid: u32 = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(owner.as_str(),),
            )
            .and_then(|reply| reply.body().deserialize())
            .map_err(|error| format!("could not authenticate the GNOME compositor: {error}"))?;
        // Authenticate against the *actual* connected Wayland socket peer before
        // sharing a token or requesting any Shell state. A shared session bus may
        // otherwise point at a different desktop (for example a nested Shell).
        if expected_compositor_pid == 0 || owner_pid != expected_compositor_pid {
            return Err(format!(
                "the Swirl GNOME extension belongs to compositor PID {owner_pid}, \
                 but the connected Wayland compositor has PID {expected_compositor_pid}"
            ));
        }
        let bridge = Rc::new(Self {
            connection,
            owner,
            token: Uuid::new_v4().to_string(),
            error: RefCell::new(None),
            last_ping: Cell::new(Instant::now()),
            locked: Cell::new(false),
        });
        let version: u32 = bridge.call("Register", &(bridge.token.as_str(),))?;
        if version != 1 {
            return Err(format!(
                "unsupported Swirl GNOME bridge version {version}; expected 1"
            ));
        }
        bridge
            .locked
            .set(bridge.call("Ping", &(bridge.token.as_str(),))?);
        Ok(bridge)
    }

    fn connect_bus(
        builder: zbus::connection::Builder<'_>,
    ) -> Result<zbus::blocking::Connection, String> {
        // Method timeouts do not bound socket connection or SASL/Hello. Cancelling
        // the build future also closes the unfinished connection's socket.
        futures_lite::future::block_on(futures_lite::future::race(
            async {
                builder
                    .method_timeout(CALL_TIMEOUT)
                    .build()
                    .await
                    .map(Into::into)
                    .map_err(|error| format!("could not connect to the GNOME session bus: {error}"))
            },
            async {
                async_io::Timer::after(CALL_TIMEOUT).await;
                Err("connecting to the GNOME session bus timed out".to_owned())
            },
        ))
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    fn raw_call<B, R>(&self, method: &str, body: &B) -> zbus::Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type,
    {
        // Pin the unique owner, never silently transfer this session to a
        // replacement extension that acquired the same well-known bus name.
        self.connection
            .call_method(Some(self.owner.as_str()), PATH, Some(BUS), method, body)
            .and_then(|reply| reply.body().deserialize())
    }

    fn record<T>(&self, result: Result<T, String>) -> Result<T, String> {
        if let Err(error) = &result {
            self.error.borrow_mut().get_or_insert_with(|| error.clone());
        }
        result
    }

    fn call<B, R>(&self, method: &str, body: &B) -> Result<R, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'de> serde::Deserialize<'de> + zbus::zvariant::Type,
    {
        if let Some(error) = self.error.borrow().as_ref() {
            return Err(error.clone());
        }
        match self.raw_call(method, body) {
            Ok(value) => {
                if method == "Ping" {
                    self.last_ping.set(Instant::now());
                }
                Ok(value)
            }
            Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == LOCKED_ERROR => {
                // Locking is ordinary session state. Keep the authenticated
                // connection and let runtime tear down the current invocation.
                self.locked.set(true);
                Err(LOCKED_MESSAGE.to_owned())
            }
            Err(error) => self.record(Err(format!(
                "Swirl GNOME extension {method} failed: {error}"
            ))),
        }
    }

    pub(crate) fn snapshot(&self) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
        let json: String = self.call("Snapshot", &(self.token.as_str(),))?;
        self.locked.set(false);
        self.record(parse_snapshot(&json))
    }

    pub(crate) fn place(
        &self,
        id: &str,
        origin: (i32, i32),
        size: (u32, u32),
        keyboard: bool,
    ) -> Result<bool, String> {
        self.record(validate_placement(id, origin, size))?;
        let result = self.call(
            "Place",
            &(
                self.token.as_str(),
                id,
                origin.0,
                origin.1,
                size.0,
                size.1,
                keyboard,
            ),
        );
        match result {
            Ok(ready) => {
                self.locked.set(false);
                Ok(ready)
            }
            Err(error) if error == LOCKED_MESSAGE => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn release(&self, id: &str) {
        let _: Result<(), _> = self.call("Release", &(self.token.as_str(), id));
    }

    /// True requests withdrawal for a current or previously unobserved lock.
    pub(crate) fn check(&self) -> Result<bool, String> {
        if let Some(error) = self.error.borrow().as_ref() {
            return Err(error.clone());
        }
        if self.last_ping.get().elapsed() >= HEARTBEAT {
            self.locked.set(self.call("Ping", &(self.token.as_str(),))?);
        }
        Ok(self.locked.get())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _: Result<(), _> = self.raw_call("Unregister", &(self.token.as_str(),));
    }
}

fn validate_placement(id: &str, origin: (i32, i32), size: (u32, u32)) -> Result<(), String> {
    if !Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
        return Err("GNOME surface ID must be a canonical lowercase UUID".to_owned());
    }
    if !(-1_000_000..=1_000_000).contains(&origin.0)
        || !(-1_000_000..=1_000_000).contains(&origin.1)
        || !(1..=65535).contains(&size.0)
        || !(1..=65535).contains(&size.1)
    {
        return Err("GNOME surface geometry is outside the bridge limits".to_owned());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotReply {
    cursor: CursorPosition,
    monitor: MonitorReply,
    active_window: Option<ActiveWindow>,
}

#[derive(Deserialize)]
struct MonitorReply {
    id: u32,
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
}

fn parse_snapshot(json: &str) -> Result<(PointerSnapshot, Option<ActiveWindow>), String> {
    if json.len() > MAX_SNAPSHOT_BYTES {
        return Err("GNOME desktop snapshot exceeds the size limit".to_owned());
    }
    let reply: SnapshotReply = serde_json::from_str(json)
        .map_err(|error| format!("invalid GNOME desktop snapshot: {error}"))?;
    let output = reply.monitor;
    validate_placement(
        "00000000-0000-0000-0000-000000000000",
        (output.x, output.y),
        (output.width, output.height),
    )?;
    if output.name.is_empty()
        || output.name.len() > 256
        || output.name.chars().any(char::is_control)
        || !output.scale.is_finite()
        || output.scale <= 0.0
        || output.scale > 16.0
    {
        return Err("GNOME desktop snapshot has an invalid output name or scale".to_owned());
    }
    let local = Point::new(
        reply.cursor.x - f64::from(output.x),
        reply.cursor.y - f64::from(output.y),
    );
    if !local.x.is_finite()
        || !local.y.is_finite()
        || local.x < 0.0
        || local.y < 0.0
        || local.x >= f64::from(output.width)
        || local.y >= f64::from(output.height)
    {
        return Err("GNOME pointer is outside the selected output".to_owned());
    }
    let monitor = Monitor {
        id: i64::from(output.id),
        name: output.name,
        position: CursorPosition {
            x: f64::from(output.x),
            y: f64::from(output.y),
        },
        // Mutter already applied the output transform to logical geometry. The
        // physical dimensions below are in that same orientation; no second
        // rotation or scaling may be applied to logical_size.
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
        focused: true,
        disabled: false,
    };
    Ok((
        PointerSnapshot {
            global: Point::new(reply.cursor.x, reply.cursor.y),
            local,
            monitor,
        },
        reply.active_window,
    ))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled_dimension(dimension: u32, scale: f64) -> u32 {
    // Inputs have been checked: dimension is 1..65535, scale is finite 0..16.
    (f64::from(dimension) * scale).round().max(1.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        os::unix::net::UnixListener,
        process::{Child, Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    const SNAPSHOT: &str = r#"{"cursor":{"x":-1200.5,"y":100.25},"monitor":{"id":1,"name":"DP-2","x":-1280,"y":0,"width":1280,"height":720,"scale":1.5},"activeWindow":{"class":"org.gnome.Terminal","title":"Shell","pid":42}}"#;

    struct PrivateBus {
        process: Child,
        address: String,
    }

    impl PrivateBus {
        fn start() -> Self {
            let process = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("private dbus-daemon must be available in the development environment");
            let mut bus = Self {
                process,
                address: String::new(),
            };
            BufReader::new(bus.process.stdout.take().unwrap())
                .read_line(&mut bus.address)
                .expect("private bus address");
            assert!(
                !bus.address.is_empty(),
                "private bus exited without an address"
            );
            bus.address = bus.address.trim().to_owned();
            bus
        }

        fn client(&self) -> zbus::blocking::Connection {
            Bridge::connect_bus(zbus::connection::Builder::address(self.address.as_str()).unwrap())
                .unwrap()
        }

        fn extension(&self, extension: FakeExtension) -> zbus::blocking::Connection {
            zbus::blocking::connection::Builder::address(self.address.as_str())
                .unwrap()
                .name(BUS)
                .unwrap()
                .serve_at(PATH, extension)
                .unwrap()
                .build()
                .unwrap()
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.ovenling.Swirl1")]
    enum FakeError {
        Locked(String),
    }

    #[derive(Default)]
    struct FakeExtension {
        registrations: Arc<AtomicUsize>,
        locked: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.ovenling.Swirl1")]
    impl FakeExtension {
        fn register(&self, token: &str) -> u32 {
            assert!(Uuid::parse_str(token).is_ok());
            self.registrations.fetch_add(1, Ordering::SeqCst);
            1
        }

        fn ping(&self, token: &str) -> bool {
            let _ = token;
            self.locked.load(Ordering::SeqCst)
        }

        fn snapshot(&self, token: &str) -> Result<String, FakeError> {
            let _ = token;
            if self.locked.load(Ordering::SeqCst) {
                Err(FakeError::Locked("locked".to_owned()))
            } else {
                Ok(SNAPSHOT.to_owned())
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn place(
            &self,
            token: &str,
            surface: &str,
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            keyboard: bool,
        ) -> Result<bool, FakeError> {
            let _ = (token, surface, x, y, width, height, keyboard);
            if self.locked.load(Ordering::SeqCst) {
                Err(FakeError::Locked("locked".to_owned()))
            } else {
                Ok(true)
            }
        }

        #[allow(clippy::unused_self)]
        fn release(&self, token: &str, surface: &str) {
            let _ = (token, surface);
        }
        #[allow(clippy::unused_self)]
        fn unregister(&self, token: &str) {
            let _ = token;
        }
    }

    #[test]
    fn extension_on_another_wayland_session_is_rejected_before_registration() {
        let bus = PrivateBus::start();
        let extension = FakeExtension::default();
        let registrations = Arc::clone(&extension.registrations);
        let _server = bus.extension(extension);
        let error = Bridge::connect_on(bus.client(), std::process::id() + 1).unwrap_err();
        assert!(error.contains("connected Wayland compositor"));
        assert_eq!(registrations.load(Ordering::SeqCst), 0);
        let _bridge = Bridge::connect_on(bus.client(), std::process::id()).unwrap();
        assert_eq!(registrations.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn locking_withdraws_placement_without_poisoning_the_authenticated_client() {
        let bus = PrivateBus::start();
        let extension = FakeExtension::default();
        let locked = Arc::clone(&extension.locked);
        let registrations = Arc::clone(&extension.registrations);
        let _server = bus.extension(extension);
        let bridge = Bridge::connect_on(bus.client(), std::process::id()).unwrap();
        let surface = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        assert!(!bridge.check().unwrap());
        bridge
            .last_ping
            .set(Instant::now().checked_sub(HEARTBEAT).unwrap());
        assert!(bridge.place(surface, (0, 0), (100, 100), true).unwrap());
        locked.store(true, Ordering::SeqCst);
        // Successful placement polling must not postpone the lock heartbeat.
        assert!(bridge.check().unwrap());
        assert!(!bridge.place(surface, (0, 0), (100, 100), true).unwrap());
        assert!(bridge.check().unwrap());
        assert_eq!(bridge.snapshot().unwrap_err(), LOCKED_MESSAGE);
        bridge.release(surface);
        assert!(bridge.error.borrow().is_none());
        locked.store(false, Ordering::SeqCst);
        bridge
            .last_ping
            .set(Instant::now().checked_sub(HEARTBEAT).unwrap());
        assert!(!bridge.check().unwrap());
        assert!(bridge.place(surface, (0, 0), (100, 100), true).unwrap());
        assert!(bridge.snapshot().is_ok());
        assert_eq!(registrations.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn snapshot_preserves_negative_origins_fractional_scale_and_application_context() {
        let (pointer, active) = parse_snapshot(SNAPSHOT).unwrap();
        assert_eq!(pointer.local, Point::new(79.5, 100.25));
        assert_eq!(pointer.global, Point::new(-1200.5, 100.25));
        assert_eq!(pointer.monitor.name, "DP-2");
        assert!((pointer.monitor.logical_size.width - 1280.0).abs() < f64::EPSILON);
        assert_eq!(pointer.monitor.physical_size.width, 1920);
        assert!((pointer.monitor.scale - 1.5).abs() < f64::EPSILON);
        assert_eq!(active.unwrap().class, "org.gnome.Terminal");
    }

    #[test]
    fn snapshot_rejects_malformed_geometry_pointer_and_excessive_payloads() {
        for (from, to) in [
            ("\"width\":1280", "\"width\":0"),
            ("\"height\":720", "\"height\":65536"),
            ("\"scale\":1.5", "\"scale\":0"),
            ("\"scale\":1.5", "\"scale\":17"),
            ("\"name\":\"DP-2\"", "\"name\":\"\""),
            ("\"x\":-1200.5", "\"x\":0"),
            ("\"y\":100.25", "\"y\":720"),
            ("\"y\":100.25", "\"y\":1e999"),
        ] {
            assert!(parse_snapshot(&SNAPSHOT.replace(from, to)).is_err(), "{to}");
        }
        assert!(parse_snapshot(&" ".repeat(MAX_SNAPSHOT_BYTES + 1)).is_err());
    }

    #[test]
    fn placement_requires_canonical_ids_and_bounded_geometry() {
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        assert!(validate_placement(id, (-1_000_000, 1_000_000), (1, 65535)).is_ok());
        for candidate in [
            id.to_uppercase(),
            "not-a-uuid".to_owned(),
            id.replace('-', ""),
        ] {
            assert!(validate_placement(&candidate, (0, 0), (100, 100)).is_err());
        }
        assert!(validate_placement(id, (i32::MIN, 0), (100, 100)).is_err());
        assert!(validate_placement(id, (0, 0), (0, 100)).is_err());
        assert!(validate_placement(id, (0, 0), (100, 65536)).is_err());
    }

    #[test]
    fn stalled_bus_authentication_is_cancelled_and_closes_its_socket() {
        let path = std::env::temp_dir().join(format!("swirl-bus-{}", Uuid::new_v4()));
        let listener = UnixListener::bind(&path).expect("private bus listener");
        let (closed, received) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut peer, _) = listener.accept().expect("client connected");
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut auth = Vec::new();
            let clean_eof = peer.read_to_end(&mut auth).is_ok();
            let _ = closed.send(clean_eof && !auth.is_empty());
        });
        let builder =
            zbus::connection::Builder::address(format!("unix:path={}", path.display()).as_str())
                .unwrap();
        let started = Instant::now();
        let result = Bridge::connect_bus(builder);
        let elapsed = started.elapsed();
        let peer_closed = received.recv_timeout(Duration::from_secs(1)).unwrap();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(result.unwrap_err().contains("timed out"));
        assert!(
            elapsed < Duration::from_secs(1),
            "authentication took {elapsed:?}"
        );
        assert!(peer_closed, "cancelled authentication retained its socket");
    }
}
