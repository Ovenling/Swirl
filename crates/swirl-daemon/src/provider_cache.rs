//! Event-driven provider snapshot cache owned by the scripting worker.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::{StreamExt, future};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::context_providers::ContextSnapshot;
use crate::hyprland::HyprlandIpc;

const EVENT_CAPACITY: usize = 1;
const WATCH_TICK: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_millis(500);
const FALLBACK_REFRESH: Duration = Duration::from_secs(30);
const PIPEWIRE_TOOL_ENV: &str = "SWIRL_PW_DUMP";

const SESSION_RULES: &[(&str, &str)] = &[
    (
        "mpris-properties",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.mpris.MediaPlayer2.Player'",
    ),
    (
        "mpris-owners",
        "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'",
    ),
];

const SYSTEM_RULES: &[(&str, &str)] = &[
    (
        "bluez-properties",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0namespace='org.bluez'",
    ),
    (
        "bluez-objects",
        "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.ObjectManager'",
    ),
    (
        "network-manager",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0namespace='org.freedesktop.NetworkManager'",
    ),
    (
        "upower",
        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0namespace='org.freedesktop.UPower'",
    ),
];

/// One immutable warmed snapshot and its monotonic local revision.
#[derive(Clone)]
pub(crate) struct CachedContextSnapshot {
    pub(crate) revision: u64,
    pub(crate) snapshot: Arc<ContextSnapshot>,
}

struct CacheState {
    revision: u64,
    snapshot: Arc<ContextSnapshot>,
}

impl CacheState {
    fn replace(&mut self, snapshot: ContextSnapshot) {
        self.revision = self.revision.saturating_add(1);
        self.snapshot = Arc::new(snapshot);
    }

    fn read(&self) -> CachedContextSnapshot {
        CachedContextSnapshot {
            revision: self.revision,
            snapshot: Arc::clone(&self.snapshot),
        }
    }
}

/// Keeps provider data warm without querying desktop services during menu open.
pub(crate) struct ProviderCache {
    state: Arc<RwLock<CacheState>>,
    collect_lock: Arc<Mutex<()>>,
    dirty: SyncSender<()>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl ProviderCache {
    pub(crate) fn spawn() -> io::Result<Self> {
        let state = Arc::new(RwLock::new(CacheState {
            revision: 1,
            snapshot: Arc::new(ContextSnapshot::collect()),
        }));
        let collect_lock = Arc::new(Mutex::new(()));
        let stop = Arc::new(AtomicBool::new(false));
        let (dirty, changes) = mpsc::sync_channel(EVENT_CAPACITY);

        let refresh_state = Arc::clone(&state);
        let refresh_lock = Arc::clone(&collect_lock);
        let refresh_stop = Arc::clone(&stop);
        let refresh = thread::Builder::new()
            .name("swirl-provider-refresh".to_owned())
            .spawn(move || refresh_loop(&changes, &refresh_state, &refresh_lock, &refresh_stop))?;
        let mut threads = vec![refresh];

        for &(name, rule) in SESSION_RULES {
            if let Some(thread) = spawn_dbus_watcher(
                name,
                BusKind::Session,
                rule,
                dirty.clone(),
                Arc::clone(&stop),
            ) {
                threads.push(thread);
            }
        }
        for &(name, rule) in SYSTEM_RULES {
            if let Some(thread) = spawn_dbus_watcher(
                name,
                BusKind::System,
                rule,
                dirty.clone(),
                Arc::clone(&stop),
            ) {
                threads.push(thread);
            }
        }
        if let Some(thread) = spawn_hyprland_watcher(dirty.clone(), Arc::clone(&stop)) {
            threads.push(thread);
        }
        if let Some(thread) = spawn_pipewire_watcher(dirty.clone(), Arc::clone(&stop)) {
            threads.push(thread);
        }

        Ok(Self {
            state,
            collect_lock,
            dirty,
            stop,
            threads,
        })
    }

    pub(crate) fn snapshot(&self) -> CachedContextSnapshot {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read()
    }

    /// Refreshes synchronously after a typed command whose state transition may
    /// have completed before its signal reaches a watcher.
    pub(crate) fn refresh_now(&self) {
        refresh_state(&self.state, &self.collect_lock);
    }
}

impl Drop for ProviderCache {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.dirty.try_send(());
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn refresh_loop(
    changes: &Receiver<()>,
    state: &RwLock<CacheState>,
    collect_lock: &Mutex<()>,
    stop: &AtomicBool,
) {
    let mut last_refresh = Instant::now();
    while !stop.load(Ordering::Acquire) {
        match changes.recv_timeout(FALLBACK_REFRESH.saturating_sub(last_refresh.elapsed())) {
            Ok(()) => {
                while changes.try_recv().is_ok() {}
                if !stop.load(Ordering::Acquire) {
                    refresh_state(state, collect_lock);
                    last_refresh = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) if last_refresh.elapsed() >= FALLBACK_REFRESH => {
                refresh_state(state, collect_lock);
                last_refresh = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn refresh_state(state: &RwLock<CacheState>, collect_lock: &Mutex<()>) {
    let _guard = collect_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let snapshot = ContextSnapshot::collect();
    state
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(snapshot);
}

fn notify(sender: &SyncSender<()>) {
    match sender.try_send(()) {
        Ok(()) | Err(TrySendError::Full(()) | TrySendError::Disconnected(())) => {}
    }
}

#[derive(Clone, Copy)]
enum BusKind {
    Session,
    System,
}

fn spawn_dbus_watcher(
    name: &'static str,
    bus: BusKind,
    rule: &'static str,
    dirty: SyncSender<()>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("swirl-watch-{name}"))
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let _ = future::block_on(watch_dbus_once(bus, rule, &dirty, &stop));
                wait_retry(&stop);
            }
        })
        .ok()
}

async fn watch_dbus_once(
    bus: BusKind,
    rule: &'static str,
    dirty: &SyncSender<()>,
    stop: &AtomicBool,
) -> Result<(), ()> {
    let connection = match bus {
        BusKind::Session => zbus::Connection::session().await,
        BusKind::System => zbus::Connection::system().await,
    }
    .map_err(|_| ())?;
    let rule = zbus::MatchRule::try_from(rule).map_err(|_| ())?;
    let mut stream = zbus::MessageStream::for_match_rule(rule, &connection, Some(8))
        .await
        .map_err(|_| ())?;
    while !stop.load(Ordering::Acquire) {
        match future::race(
            async {
                match stream.next().await {
                    Some(Ok(_)) => DbusWait::Changed,
                    Some(Err(_)) | None => DbusWait::Closed,
                }
            },
            async {
                Timer::after(WATCH_TICK).await;
                DbusWait::Tick
            },
        )
        .await
        {
            DbusWait::Changed => notify(dirty),
            DbusWait::Closed => return Err(()),
            DbusWait::Tick => {}
        }
    }
    Ok(())
}

enum DbusWait {
    Changed,
    Closed,
    Tick,
}

fn spawn_hyprland_watcher(dirty: SyncSender<()>, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("swirl-watch-hyprland".to_owned())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if let Ok(ipc) = HyprlandIpc::discover() {
                    let _ = watch_hyprland_once(&ipc, &dirty, &stop);
                }
                wait_retry(&stop);
            }
        })
        .ok()
}

fn watch_hyprland_once(
    ipc: &HyprlandIpc,
    dirty: &SyncSender<()>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let stream = UnixStream::connect(ipc.event_socket_path())?;
    stream.set_read_timeout(Some(WATCH_TICK))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while !stop.load(Ordering::Acquire) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Ok(()),
            Ok(_) if relevant_hyprland_event(&line) => notify(dirty),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn relevant_hyprland_event(line: &str) -> bool {
    let name = line.split_once(">>").map_or(line, |(name, _)| name);
    matches!(
        name,
        "activewindow"
            | "activewindowv2"
            | "workspace"
            | "workspacev2"
            | "focusedmon"
            | "openwindow"
            | "closewindow"
            | "movewindow"
    )
}

fn spawn_pipewire_watcher(dirty: SyncSender<()>, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("swirl-watch-pipewire".to_owned())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let _ = watch_pipewire_once(&dirty, &stop);
                wait_retry(&stop);
            }
        })
        .ok()
}

// pw-dump reports every temporary client, including our own wpctl queries.
// Ignore those clients (and their deletion messages), otherwise each refresh
// starts another refresh indefinitely. Retain IDs because updates may omit type.
#[derive(Default)]
struct AudioChanges {
    pending: Vec<u8>,
    relevant_ids: HashSet<u64>,
}

impl AudioChanges {
    fn push(&mut self, bytes: &[u8]) -> io::Result<bool> {
        const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;
        if self.pending.len().saturating_add(bytes.len()) > MAX_BATCH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PipeWire batch exceeds size limit",
            ));
        }
        self.pending.extend_from_slice(bytes);
        let mut stream = serde_json::Deserializer::from_slice(&self.pending)
            .into_iter::<Vec<serde_json::Value>>();
        let mut changed = false;
        let mut consumed = 0;
        while let Some(batch) = stream.next() {
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) if error.is_eof() => break,
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            };
            for object in batch {
                let Some(id) = object.get("id").and_then(serde_json::Value::as_u64) else {
                    continue;
                };
                if let Some(kind) = object.get("type").and_then(serde_json::Value::as_str) {
                    if matches!(
                        kind,
                        "PipeWire:Interface:Node" | "PipeWire:Interface:Metadata"
                    ) {
                        self.relevant_ids.insert(id);
                    } else {
                        self.relevant_ids.remove(&id);
                    }
                }
                changed |= self.relevant_ids.contains(&id);
                if object.get("info").is_some_and(serde_json::Value::is_null) {
                    self.relevant_ids.remove(&id);
                }
            }
            consumed = stream.byte_offset();
        }
        self.pending.drain(..consumed);
        Ok(changed)
    }
}

fn watch_pipewire_once(dirty: &SyncSender<()>, stop: &AtomicBool) -> io::Result<()> {
    let tool = std::env::var_os(PIPEWIRE_TOOL_ENV).unwrap_or_else(|| "pw-dump".into());
    let mut child = Command::new(tool)
        .args(["--monitor", "--no-colors"])
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(());
    };
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: i64::from(WATCH_TICK.subsec_nanos()),
    };
    let mut bytes = [0_u8; 4096];
    let mut changes = AudioChanges::default();
    let result = (|| {
        while !stop.load(Ordering::Acquire) {
            let mut fds = [PollFd::new(
                &stdout,
                PollFlags::IN | PollFlags::HUP | PollFlags::ERR,
            )];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => {}
                Ok(_) if fds[0].revents().contains(PollFlags::IN) => {
                    match stdout.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(count) => {
                            if changes.push(&bytes[..count])? {
                                notify(dirty);
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(_) => break,
                Err(error) if error == rustix::io::Errno::INTR => {}
                Err(error) => return Err(io::Error::from_raw_os_error(error.raw_os_error())),
            }
        }
        Ok(())
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn wait_retry(stop: &AtomicBool) {
    let mut elapsed = Duration::ZERO;
    while elapsed < RETRY_DELAY && !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(50));
        elapsed += Duration::from_millis(50);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_queries_do_not_trigger_another_refresh() {
        let mut changes = AudioChanges::default();
        for _ in 0..100 {
            assert!(
                !changes
                    .push(br#"[{"id":42,"type":"PipeWire:Interface:Client","info":{}}]"#)
                    .unwrap()
            );
            assert!(!changes.push(br#"[{"id":42,"info":null}]"#).unwrap());
        }
        assert!(changes.relevant_ids.is_empty());
    }

    #[test]
    fn audio_updates_survive_chunking_removal_and_id_reuse() {
        let mut changes = AudioChanges::default();
        assert!(
            !changes
                .push(br#"[{"id":7,"type":"PipeWire:Interface:"#)
                .unwrap()
        );
        assert!(
            changes
                .push(br#"Node","info":{}}] [{"id":8,"type":"PipeWire:Interface:Metadata"}]"#)
                .unwrap()
        );
        assert!(
            changes
                .push(br#"[{"id":7,"info":{"volume":0.5}}]"#)
                .unwrap()
        );
        assert!(changes.push(br#"[{"id":8,"metadata":[]}]"#).unwrap());
        assert!(changes.push(br#"[{"id":7,"info":null}]"#).unwrap());
        assert!(
            !changes
                .push(br#"[{"id":7,"type":"PipeWire:Interface:Client"}]"#)
                .unwrap()
        );
        assert!(!changes.push(br#"[{"id":7,"info":null}]"#).unwrap());
    }

    #[test]
    fn audio_batches_reject_malformed_and_unbounded_input() {
        assert!(AudioChanges::default().push(b"[invalid]").is_err());
        assert!(
            AudioChanges::default()
                .push(&vec![b' '; 4 * 1024 * 1024 + 1])
                .is_err()
        );
    }

    #[test]
    fn cache_revisions_are_monotonic_and_snapshots_are_immutable() {
        let first = ContextSnapshot::default();
        let mut state = CacheState {
            revision: 7,
            snapshot: Arc::new(first),
        };
        let retained = state.read();
        let mut replacement = ContextSnapshot::default();
        replacement.time.unix_seconds = 42;
        state.replace(replacement);

        assert_eq!(retained.revision, 7);
        assert_eq!(retained.snapshot.time.unix_seconds, 0);
        assert_eq!(state.read().revision, 8);
        assert_eq!(state.read().snapshot.time.unix_seconds, 42);
    }

    #[test]
    fn event_filters_cover_focus_and_ignore_unrelated_hyprland_events() {
        for line in [
            "activewindow>>kitty,Terminal\n",
            "workspacev2>>2,web\n",
            "focusedmon>>DP-1,2\n",
            "closewindow>>deadbeef\n",
        ] {
            assert!(relevant_hyprland_event(line));
        }
        assert!(!relevant_hyprland_event("urgent>>deadbeef\n"));
    }

    #[test]
    fn event_channel_coalesces_bursts_without_blocking_producers() {
        let (sender, receiver) = mpsc::sync_channel(EVENT_CAPACITY);
        notify(&sender);
        notify(&sender);
        assert_eq!(receiver.try_recv(), Ok(()));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn declared_rules_are_bounded_and_parseable() {
        for (_, rule) in SESSION_RULES.iter().chain(SYSTEM_RULES) {
            zbus::MatchRule::try_from(*rule).expect("valid D-Bus match rule");
        }
    }

    #[test]
    fn cache_refresh_and_shutdown_are_bounded_without_available_services() {
        let started = Instant::now();
        let cache = ProviderCache::spawn().expect("provider cache");
        let before = cache.snapshot().revision;
        cache.refresh_now();
        assert!(cache.snapshot().revision > before);
        drop(cache);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
