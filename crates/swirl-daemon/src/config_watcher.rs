//! Debounced Linux configuration watching outside the Wayland event loop.

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::{Errno, fcntl_dupfd_cloexec, write};
use smithay_client_toolkit::reexports::calloop::channel::{Channel, Sender, channel};
use thiserror::Error;

const RELOAD_DEBOUNCE: Duration = Duration::from_millis(120);
const INOTIFY_BUFFER_BYTES: usize = 4096;

/// A debounced filesystem event delivered to the daemon event loop.
#[derive(Debug)]
pub(crate) enum ConfigWatchEvent {
    Changed,
    Unavailable(String),
}

/// Owns the directory-watch worker and its explicit shutdown signal.
pub(crate) struct ConfigWatcher {
    stop: Option<std::os::fd::OwnedFd>,
    worker: Option<JoinHandle<()>>,
}

impl ConfigWatcher {
    /// Watches the configuration's containing directory on a dedicated thread.
    pub(crate) fn spawn(
        config_path: &Path,
    ) -> Result<(Self, Channel<ConfigWatchEvent>), ConfigWatcherError> {
        let parent = config_path
            .parent()
            .ok_or_else(|| ConfigWatcherError::MissingParent(config_path.to_owned()))?;
        let file_name = config_path
            .file_name()
            .ok_or_else(|| ConfigWatcherError::MissingFileName(config_path.to_owned()))?
            .as_bytes()
            .to_vec();

        let library = file_name == b"config.toml";
        if library {
            std::fs::create_dir_all(parent.join("menus"))
                .map_err(ConfigWatcherError::CreateDirectory)?;
        }
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
            .map_err(ConfigWatcherError::Initialize)?;
        inotify::add_watch(
            &inotify,
            parent,
            WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVED_TO
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::ATTRIB
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR,
        )
        .map_err(|source| ConfigWatcherError::Watch {
            path: parent.to_owned(),
            source,
        })?;

        if library {
            inotify::add_watch(
                &inotify,
                parent.join("menus"),
                WatchFlags::CLOSE_WRITE
                    | WatchFlags::MOVED_TO
                    | WatchFlags::MOVED_FROM
                    | WatchFlags::CREATE
                    | WatchFlags::DELETE
                    | WatchFlags::ATTRIB
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF
                    | WatchFlags::ONLYDIR,
            )
            .map_err(|source| ConfigWatcherError::Watch {
                path: parent.join("menus"),
                source,
            })?;
        }
        let stop = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(ConfigWatcherError::InitializeStop)?;
        let worker_stop =
            fcntl_dupfd_cloexec(&stop, 3).map_err(ConfigWatcherError::InitializeStop)?;
        let (sender, receiver) = channel();
        let worker_state = WatcherState {
            expected_file_name: file_name,
            inotify,
            stop: worker_stop,
            sender,
        };
        let worker = thread::Builder::new()
            .name("swirl-config-watcher".to_owned())
            .spawn(move || worker_state.run())
            .map_err(ConfigWatcherError::Spawn)?;

        Ok((
            Self {
                stop: Some(stop),
                worker: Some(worker),
            },
            receiver,
        ))
    }

    /// Stops and joins the worker.
    pub(crate) fn shutdown(&mut self) -> Result<(), ConfigWatcherError> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        if let Some(stop) = self.stop.take() {
            write(&stop, &1_u64.to_ne_bytes()).map_err(ConfigWatcherError::Wake)?;
        }
        worker
            .join()
            .map_err(|_| ConfigWatcherError::WorkerPanicked)
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct WatcherState {
    expected_file_name: Vec<u8>,
    inotify: std::os::fd::OwnedFd,
    stop: std::os::fd::OwnedFd,
    sender: Sender<ConfigWatchEvent>,
}

impl WatcherState {
    fn run(self) {
        let Self {
            expected_file_name,
            inotify,
            stop,
            sender,
        } = self;
        let mut reload_deadline = None;
        loop {
            let timeout = reload_deadline.map(timeout_until);
            let (watch_ready, stop_ready, poll_failed) = {
                let mut descriptors = [
                    PollFd::new(&inotify, PollFlags::IN),
                    PollFd::new(&stop, PollFlags::IN),
                ];
                match poll(&mut descriptors, timeout.as_ref()) {
                    Ok(_) => (
                        descriptors[0]
                            .revents()
                            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
                        descriptors[1]
                            .revents()
                            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP),
                        None,
                    ),
                    Err(Errno::INTR) => (false, false, None),
                    Err(error) => (false, false, Some(error)),
                }
            };

            if stop_ready {
                return;
            }
            if let Some(error) = poll_failed {
                let _ = sender.send(ConfigWatchEvent::Unavailable(format!(
                    "directory watch poll failed: {error}"
                )));
                return;
            }
            if watch_ready {
                match drain_events(&inotify, &expected_file_name) {
                    Ok(DrainOutcome::Changed) => {
                        reload_deadline = Instant::now().checked_add(RELOAD_DEBOUNCE);
                    }
                    Ok(DrainOutcome::Unchanged) => {}
                    Ok(DrainOutcome::WatchLost) => {
                        let _ = sender.send(ConfigWatchEvent::Unavailable(
                            "configuration directory watch was removed".to_owned(),
                        ));
                        return;
                    }
                    Err(error) => {
                        let _ = sender.send(ConfigWatchEvent::Unavailable(format!(
                            "failed to read configuration directory events: {error}"
                        )));
                        return;
                    }
                }
            }

            if reload_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                reload_deadline = None;
                if sender.send(ConfigWatchEvent::Changed).is_err() {
                    return;
                }
            }
        }
    }
}

fn timeout_until(deadline: Instant) -> Timespec {
    let duration = deadline.saturating_duration_since(Instant::now());
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrainOutcome {
    Unchanged,
    Changed,
    WatchLost,
}

fn drain_events(
    inotify: &std::os::fd::OwnedFd,
    expected_file_name: &[u8],
) -> Result<DrainOutcome, Errno> {
    let mut buffer = [MaybeUninit::<u8>::uninit(); INOTIFY_BUFFER_BYTES];
    let mut reader = inotify::Reader::new(inotify, &mut buffer);
    let mut outcome = DrainOutcome::Unchanged;
    loop {
        let event = match reader.next() {
            Ok(event) => event,
            Err(Errno::AGAIN) => return Ok(outcome),
            Err(error) => return Err(error),
        };
        let events = event.events();
        if events.intersects(ReadFlags::IGNORED | ReadFlags::UNMOUNT) {
            outcome = DrainOutcome::WatchLost;
            continue;
        }
        if event_targets_config(events, event.file_name(), expected_file_name)
            && outcome != DrainOutcome::WatchLost
        {
            outcome = DrainOutcome::Changed;
        }
    }
}

fn event_targets_config(
    events: ReadFlags,
    file_name: Option<&CStr>,
    expected_file_name: &[u8],
) -> bool {
    events.contains(ReadFlags::QUEUE_OVERFLOW)
        || file_name.is_some_and(|name| {
            name.to_bytes() == expected_file_name
                || (expected_file_name == b"config.toml" && name.to_bytes().ends_with(b".toml"))
        })
}

/// Failure to start or stop the configuration watcher.
#[derive(Debug, Error)]
pub(crate) enum ConfigWatcherError {
    #[error("failed to create menu directory: {0}")]
    CreateDirectory(std::io::Error),
    #[error("configuration path {} has no containing directory", .0.display())]
    MissingParent(PathBuf),
    #[error("configuration path {} has no file name", .0.display())]
    MissingFileName(PathBuf),
    #[error("failed to initialize inotify: {0}")]
    Initialize(Errno),
    #[error("failed to watch configuration directory {}: {source}", path.display())]
    Watch { path: PathBuf, source: Errno },
    #[error("failed to initialize the watcher stop signal: {0}")]
    InitializeStop(Errno),
    #[error("failed to spawn configuration watcher: {0}")]
    Spawn(std::io::Error),
    #[error("failed to wake configuration watcher: {0}")]
    Wake(Errno),
    #[error("configuration watcher panicked")]
    WorkerPanicked,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::TryRecvError;

    use super::*;

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn create() -> Self {
            let suffix = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "swirl-config-watcher-{}-{suffix}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("unique test directory should be created");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(executable: &str) -> String {
        format!(
            r#"schemaVersion = 1
defaultMenu = "main"

[[menus]]
id = "main"
label = "Main"

[[menus.items]]
id = "east"
label = "East"
action = {{ type = "exec", argv = ["{executable}"] }}
"#
        )
    }

    fn receive_with_timeout(channel: &Channel<ConfigWatchEvent>) -> ConfigWatchEvent {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match channel.try_recv() {
                Ok(event) => return event,
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("watch event was not delivered: {error}"),
            }
        }
    }

    #[test]
    fn matches_only_the_config_basename_or_overflow() {
        let expected = b"config.lua";
        let matching = c"config.lua";
        let other = c"other.toml";

        assert!(event_targets_config(
            ReadFlags::CLOSE_WRITE,
            Some(matching),
            expected
        ));
        assert!(!event_targets_config(
            ReadFlags::CLOSE_WRITE,
            Some(other),
            expected
        ));
        assert!(!event_targets_config(
            ReadFlags::CLOSE_WRITE,
            None,
            expected
        ));
        assert!(event_targets_config(
            ReadFlags::QUEUE_OVERFLOW,
            None,
            expected
        ));
    }

    #[test]
    fn debounce_timeout_is_non_negative_and_normalized() {
        let timeout = timeout_until(Instant::now() + Duration::from_millis(120));
        assert!(timeout.tv_sec >= 0);
        assert!((0..1_000_000_000).contains(&timeout.tv_nsec));
    }

    #[test]
    fn menu_directory_creation_and_deletion_trigger_reload() {
        let directory = TestDirectory::create();
        let (mut watcher, channel) =
            ConfigWatcher::spawn(&directory.0.join("config.toml")).unwrap();
        let menu = directory.0.join("menus/new.toml");
        fs::write(&menu, "id = 'new'").unwrap();
        assert!(matches!(
            receive_with_timeout(&channel),
            ConfigWatchEvent::Changed
        ));
        fs::remove_file(&menu).unwrap();
        assert!(matches!(
            receive_with_timeout(&channel),
            ConfigWatchEvent::Changed
        ));
        watcher.shutdown().unwrap();
    }

    #[test]
    fn atomic_replacement_is_debounced_and_delivered() {
        let directory = TestDirectory::create();
        let config_path = directory.0.join("config.lua");
        fs::write(&config_path, fixture("old")).expect("initial config should be written");
        let (mut watcher, channel) =
            ConfigWatcher::spawn(&config_path).expect("watcher should start");

        let replacement = directory.0.join("config.lua.new");
        fs::write(&replacement, fixture("new")).expect("replacement should be written");
        fs::rename(replacement, config_path).expect("replacement should be atomic");

        assert!(matches!(
            receive_with_timeout(&channel),
            ConfigWatchEvent::Changed
        ));
        watcher.shutdown().expect("watcher should stop");
    }
}
