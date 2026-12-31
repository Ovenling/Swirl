//! Bounded, read-only desktop context gathered away from the Wayland loop.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::future::Future;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_io::Timer;
use futures_lite::future;
use zbus::names::OwnedInterfaceName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::hyprland::{ActiveWindow, ActiveWorkspace, HyprlandIpc};

const PROVIDER_TIMEOUT: Duration = Duration::from_millis(400);
const PROCESS_POLL: Duration = Duration::from_millis(10);
const MAX_LIST_ENTRIES: usize = 32;
const MAX_TEXT_BYTES: usize = 256;
type ManagedObjects =
    HashMap<OwnedObjectPath, HashMap<OwnedInterfaceName, HashMap<String, OwnedValue>>>;

/// Complete read-only context snapshot for one factory or callback job.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ContextSnapshot {
    pub(crate) time: TimeContext,
    pub(crate) desktop: DesktopContext,
    pub(crate) media: MediaContext,
    pub(crate) bluetooth: BluetoothContext,
    pub(crate) audio: AudioContext,
    pub(crate) network: NetworkContext,
    pub(crate) battery: BatteryContext,
}

/// A capability-scoped operation returned by a post-hide Lua callback.
///
/// Values are kept private to the scripting worker and are never rendered in
/// diagnostics. Each target is checked against the provider snapshot supplied
/// to the callback before any D-Bus method or helper is invoked.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ProviderCommand {
    Media(MediaCommand),
    Bluetooth(BluetoothCommand),
    Audio(AudioCommand),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MediaCommand {
    PlayPause { player: Option<String> },
    Next { player: Option<String> },
    Previous { player: Option<String> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BluetoothCommand {
    Connect { device: String },
    Disconnect { device: String },
    Toggle { device: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AudioCommand {
    SetVolume { volume: f64 },
    ToggleMute,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProviderCommandKind {
    MediaPlayPause,
    MediaNext,
    MediaPrevious,
    BluetoothConnect,
    BluetoothDisconnect,
    BluetoothToggle,
    AudioSetVolume,
    AudioToggleMute,
}

impl ProviderCommandKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MediaPlayPause => "media_play_pause",
            Self::MediaNext => "media_next",
            Self::MediaPrevious => "media_previous",
            Self::BluetoothConnect => "bluetooth_connect",
            Self::BluetoothDisconnect => "bluetooth_disconnect",
            Self::BluetoothToggle => "bluetooth_toggle",
            Self::AudioSetVolume => "audio_set_volume",
            Self::AudioToggleMute => "audio_toggle_mute",
        }
    }
}

impl ProviderCommand {
    pub(crate) const fn kind(&self) -> ProviderCommandKind {
        match self {
            Self::Media(MediaCommand::PlayPause { .. }) => ProviderCommandKind::MediaPlayPause,
            Self::Media(MediaCommand::Next { .. }) => ProviderCommandKind::MediaNext,
            Self::Media(MediaCommand::Previous { .. }) => ProviderCommandKind::MediaPrevious,
            Self::Bluetooth(BluetoothCommand::Connect { .. }) => {
                ProviderCommandKind::BluetoothConnect
            }
            Self::Bluetooth(BluetoothCommand::Disconnect { .. }) => {
                ProviderCommandKind::BluetoothDisconnect
            }
            Self::Bluetooth(BluetoothCommand::Toggle { .. }) => {
                ProviderCommandKind::BluetoothToggle
            }
            Self::Audio(AudioCommand::SetVolume { .. }) => ProviderCommandKind::AudioSetVolume,
            Self::Audio(AudioCommand::ToggleMute) => ProviderCommandKind::AudioToggleMute,
        }
    }

    pub(crate) fn execute(&self, snapshot: &ContextSnapshot) -> Result<(), ProviderCommandError> {
        match self {
            Self::Media(command) => execute_media(command, snapshot),
            Self::Bluetooth(command) => execute_bluetooth(command, snapshot),
            Self::Audio(command) => execute_audio(*command, snapshot),
        }
    }
}

/// Content-free provider command failure suitable for structured logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProviderCommandError {
    Unavailable,
    InvalidTarget,
    InvalidValue,
    Timeout,
    Transport,
    Rejected,
}

impl ProviderCommandError {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::InvalidTarget => "invalid_target",
            Self::InvalidValue => "invalid_value",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Rejected => "rejected",
        }
    }
}

impl ContextSnapshot {
    pub(crate) fn collect() -> Self {
        let time = TimeContext::now();
        let (desktop, dbus, audio) = thread::scope(|scope| {
            let desktop = scope.spawn(DesktopContext::collect);
            let dbus = scope.spawn(collect_dbus_context);
            let audio = scope.spawn(AudioContext::collect);
            (
                desktop.join().unwrap_or_default(),
                dbus.join().unwrap_or_default(),
                audio.join().unwrap_or_default(),
            )
        });
        let (media, network, bluetooth, battery) = dbus;
        Self {
            time,
            desktop,
            media,
            bluetooth,
            audio,
            network,
            battery,
        }
    }
}

/// Wall-clock values that do not require locale or filesystem access.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TimeContext {
    pub(crate) unix_ms: u64,
    pub(crate) unix_seconds: u64,
}

impl TimeContext {
    fn now() -> Self {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            unix_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            unix_seconds: elapsed.as_secs(),
        }
    }
}

/// Active Hyprland window and workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DesktopContext {
    pub(crate) available: bool,
    pub(crate) window: ActiveWindow,
    pub(crate) workspace: ActiveWorkspace,
}

impl DesktopContext {
    fn collect() -> Self {
        let Ok(ipc) = HyprlandIpc::discover() else {
            return Self::default();
        };
        let Ok(window) = ipc.active_window() else {
            return Self::default();
        };
        let Ok(workspace) = ipc.active_workspace() else {
            return Self::default();
        };
        Self {
            available: true,
            window,
            workspace,
        }
    }
}

/// First active MPRIS player, preferring one that is playing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MediaContext {
    pub(crate) available: bool,
    pub(crate) player: String,
    pub(crate) playback_status: String,
    pub(crate) title: String,
    pub(crate) artists: Vec<String>,
}

/// Bounded `BlueZ` device view.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BluetoothContext {
    pub(crate) available: bool,
    pub(crate) devices: Vec<BluetoothDevice>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BluetoothDevice {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) connected: bool,
    pub(crate) paired: bool,
}

/// Default `PipeWire` sink state reported by `wpctl`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct AudioContext {
    pub(crate) available: bool,
    pub(crate) volume: f64,
    pub(crate) muted: bool,
}

impl AudioContext {
    fn collect() -> Self {
        let tool = std::env::var_os("SWIRL_WPCTL").unwrap_or_else(|| "wpctl".into());
        let Some(output) = bounded_output(
            &tool,
            &["get-volume", "@DEFAULT_AUDIO_SINK@"],
            PROVIDER_TIMEOUT,
        ) else {
            return Self::default();
        };
        parse_wpctl_volume(&String::from_utf8_lossy(&output))
    }
}

/// `NetworkManager` summary.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct NetworkContext {
    pub(crate) available: bool,
    pub(crate) state: u32,
    pub(crate) connectivity: u32,
    pub(crate) primary_connection: String,
}

/// `UPower` display-device summary.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct BatteryContext {
    pub(crate) available: bool,
    pub(crate) percentage: f64,
    pub(crate) state: u32,
    pub(crate) seconds_remaining: i64,
}

fn collect_dbus_context() -> (
    MediaContext,
    NetworkContext,
    BluetoothContext,
    BatteryContext,
) {
    let (media, system) = thread::scope(|scope| {
        let media = scope.spawn(|| with_timeout(collect_media(), MediaContext::default()));
        let system = scope.spawn(|| with_timeout(collect_system_context(), None));
        (
            media.join().unwrap_or_default(),
            system.join().unwrap_or_default(),
        )
    });
    let (network, bluetooth, battery) = system.unwrap_or_default();
    (media, network, bluetooth, battery)
}

fn with_timeout<T>(work: impl Future<Output = T>, fallback: T) -> T {
    future::block_on(future::race(work, async move {
        Timer::after(PROVIDER_TIMEOUT).await;
        fallback
    }))
}

fn execute_media(
    command: &MediaCommand,
    snapshot: &ContextSnapshot,
) -> Result<(), ProviderCommandError> {
    if !snapshot.media.available {
        return Err(ProviderCommandError::Unavailable);
    }
    let requested = match command {
        MediaCommand::PlayPause { player }
        | MediaCommand::Next { player }
        | MediaCommand::Previous { player } => player.as_deref(),
    };
    let player = requested.unwrap_or(&snapshot.media.player);
    if player.is_empty()
        || player != snapshot.media.player
        || !player.starts_with("org.mpris.MediaPlayer2.")
        || player.len() > MAX_TEXT_BYTES
        || player.chars().any(char::is_control)
    {
        return Err(ProviderCommandError::InvalidTarget);
    }
    let method = match command {
        MediaCommand::PlayPause { .. } => "PlayPause",
        MediaCommand::Next { .. } => "Next",
        MediaCommand::Previous { .. } => "Previous",
    };
    execute_async(async move {
        let connection = zbus::Connection::session()
            .await
            .map_err(|_| ProviderCommandError::Transport)?;
        let proxy = zbus::Proxy::new(
            &connection,
            player,
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        .map_err(|_| ProviderCommandError::Transport)?;
        proxy
            .call::<_, _, ()>(method, &())
            .await
            .map_err(|_| ProviderCommandError::Rejected)
    })
}

fn execute_bluetooth(
    command: &BluetoothCommand,
    snapshot: &ContextSnapshot,
) -> Result<(), ProviderCommandError> {
    if !snapshot.bluetooth.available {
        return Err(ProviderCommandError::Unavailable);
    }
    let requested = match command {
        BluetoothCommand::Connect { device }
        | BluetoothCommand::Disconnect { device }
        | BluetoothCommand::Toggle { device } => device,
    };
    let Some(device) = snapshot
        .bluetooth
        .devices
        .iter()
        .find(|device| device.id == *requested)
    else {
        return Err(ProviderCommandError::InvalidTarget);
    };
    let path = OwnedObjectPath::try_from(device.id.clone())
        .map_err(|_| ProviderCommandError::InvalidTarget)?;
    let method = match command {
        BluetoothCommand::Disconnect { .. } => "Disconnect",
        BluetoothCommand::Toggle { .. } if device.connected => "Disconnect",
        BluetoothCommand::Connect { .. } | BluetoothCommand::Toggle { .. } => "Connect",
    };
    execute_async(async move {
        let connection = zbus::Connection::system()
            .await
            .map_err(|_| ProviderCommandError::Transport)?;
        let proxy = zbus::Proxy::new(&connection, "org.bluez", path.as_str(), "org.bluez.Device1")
            .await
            .map_err(|_| ProviderCommandError::Transport)?;
        proxy
            .call::<_, _, ()>(method, &())
            .await
            .map_err(|_| ProviderCommandError::Rejected)
    })
}

fn execute_audio(
    command: AudioCommand,
    snapshot: &ContextSnapshot,
) -> Result<(), ProviderCommandError> {
    if !snapshot.audio.available {
        return Err(ProviderCommandError::Unavailable);
    }
    let tool = std::env::var_os("SWIRL_WPCTL").unwrap_or_else(|| "wpctl".into());
    let args = audio_command_args(command)?;
    let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
    bounded_status(&tool, &borrowed, PROVIDER_TIMEOUT)
}

fn audio_command_args(command: AudioCommand) -> Result<Vec<String>, ProviderCommandError> {
    match command {
        AudioCommand::SetVolume { volume } => {
            if !volume.is_finite() || !(0.0..=1.5).contains(&volume) {
                return Err(ProviderCommandError::InvalidValue);
            }
            Ok(vec![
                "set-volume".to_owned(),
                "@DEFAULT_AUDIO_SINK@".to_owned(),
                format!("{volume:.4}"),
            ])
        }
        AudioCommand::ToggleMute => Ok(vec![
            "set-mute".to_owned(),
            "@DEFAULT_AUDIO_SINK@".to_owned(),
            "toggle".to_owned(),
        ]),
    }
}

fn execute_async(
    work: impl Future<Output = Result<(), ProviderCommandError>>,
) -> Result<(), ProviderCommandError> {
    future::block_on(future::race(work, async {
        Timer::after(PROVIDER_TIMEOUT).await;
        Err(ProviderCommandError::Timeout)
    }))
}

async fn collect_media() -> MediaContext {
    let Ok(connection) = zbus::Connection::session().await else {
        return MediaContext::default();
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&connection).await else {
        return MediaContext::default();
    };
    let Ok(names) = dbus.list_names().await else {
        return MediaContext::default();
    };
    let mut candidates = Vec::new();
    for name in names {
        let name = name.as_str();
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        if let Some(context) = query_mpris(&connection, name).await {
            if context.playback_status == "Playing" {
                return context;
            }
            candidates.push(context);
        }
    }
    candidates.into_iter().next().unwrap_or(MediaContext {
        available: true,
        ..MediaContext::default()
    })
}

async fn query_mpris(connection: &zbus::Connection, name: &str) -> Option<MediaContext> {
    let proxy = zbus::Proxy::new(
        connection,
        name,
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .await
    .ok()?;
    let playback_status = bounded_text(proxy.get_property::<String>("PlaybackStatus").await.ok()?);
    let metadata = proxy
        .get_property::<HashMap<String, OwnedValue>>("Metadata")
        .await
        .unwrap_or_default();
    let title = metadata
        .get("xesam:title")
        .and_then(owned_string)
        .map(bounded_text)
        .unwrap_or_default();
    let artists = metadata
        .get("xesam:artist")
        .and_then(owned_strings)
        .unwrap_or_default()
        .into_iter()
        .take(MAX_LIST_ENTRIES)
        .map(bounded_text)
        .collect();
    Some(MediaContext {
        available: true,
        player: bounded_text(name.to_owned()),
        playback_status,
        title,
        artists,
    })
}

async fn collect_system_context() -> Option<(NetworkContext, BluetoothContext, BatteryContext)> {
    let connection = zbus::Connection::system().await.ok()?;
    let network = query_network(&connection).await;
    let bluetooth = query_bluetooth(&connection).await;
    let battery = query_battery(&connection).await;
    Some((network, bluetooth, battery))
}

async fn query_network(connection: &zbus::Connection) -> NetworkContext {
    let Ok(proxy) = zbus::Proxy::new(
        connection,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    else {
        return NetworkContext::default();
    };
    let Ok(state) = proxy.get_property::<u32>("State").await else {
        return NetworkContext::default();
    };
    let connectivity = proxy
        .get_property::<u32>("Connectivity")
        .await
        .unwrap_or_default();
    let primary_path = proxy
        .get_property::<OwnedObjectPath>("PrimaryConnection")
        .await
        .ok();
    let primary_connection = if let Some(path) = primary_path {
        primary_connection_id(connection, &path)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    NetworkContext {
        available: true,
        state,
        connectivity,
        primary_connection,
    }
}

async fn primary_connection_id(
    connection: &zbus::Connection,
    path: &OwnedObjectPath,
) -> Option<String> {
    let proxy = zbus::Proxy::new(
        connection,
        "org.freedesktop.NetworkManager",
        path.as_str(),
        "org.freedesktop.NetworkManager.Connection.Active",
    )
    .await
    .ok()?;
    proxy
        .get_property::<String>("Id")
        .await
        .ok()
        .map(bounded_text)
}

async fn query_bluetooth(connection: &zbus::Connection) -> BluetoothContext {
    let Ok(proxy) = zbus::Proxy::new(
        connection,
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
    )
    .await
    else {
        return BluetoothContext::default();
    };
    let Ok(objects) = proxy
        .call::<_, _, ManagedObjects>("GetManagedObjects", &())
        .await
    else {
        return BluetoothContext::default();
    };
    let mut devices = Vec::new();
    for (path, interfaces) in objects {
        let Some(properties) = interfaces
            .iter()
            .find(|(interface, _)| interface.as_str() == "org.bluez.Device1")
            .map(|(_, properties)| properties)
        else {
            continue;
        };
        let name = properties
            .get("Alias")
            .or_else(|| properties.get("Name"))
            .and_then(owned_string)
            .map(bounded_text)
            .unwrap_or_default();
        devices.push(BluetoothDevice {
            id: bounded_text(path.to_string()),
            name,
            connected: properties
                .get("Connected")
                .and_then(owned_bool)
                .unwrap_or(false),
            paired: properties
                .get("Paired")
                .and_then(owned_bool)
                .unwrap_or(false),
        });
        if devices.len() == MAX_LIST_ENTRIES {
            break;
        }
    }
    devices.sort_by(|left, right| left.id.cmp(&right.id));
    BluetoothContext {
        available: true,
        devices,
    }
}

async fn query_battery(connection: &zbus::Connection) -> BatteryContext {
    let Ok(proxy) = zbus::Proxy::new(
        connection,
        "org.freedesktop.UPower",
        "/org/freedesktop/UPower/devices/DisplayDevice",
        "org.freedesktop.UPower.Device",
    )
    .await
    else {
        return BatteryContext::default();
    };
    let Ok(percentage) = proxy.get_property::<f64>("Percentage").await else {
        return BatteryContext::default();
    };
    let state = proxy.get_property::<u32>("State").await.unwrap_or_default();
    let time_to_empty = proxy
        .get_property::<i64>("TimeToEmpty")
        .await
        .unwrap_or_default();
    let time_to_full = proxy
        .get_property::<i64>("TimeToFull")
        .await
        .unwrap_or_default();
    BatteryContext {
        available: true,
        percentage: percentage.clamp(0.0, 100.0),
        state,
        seconds_remaining: if time_to_empty > 0 {
            time_to_empty
        } else {
            time_to_full
        },
    }
}

fn owned_string(value: &OwnedValue) -> Option<String> {
    String::try_from(value.try_clone().ok()?).ok()
}

fn owned_strings(value: &OwnedValue) -> Option<Vec<String>> {
    Vec::<String>::try_from(value.try_clone().ok()?).ok()
}

fn owned_bool(value: &OwnedValue) -> Option<bool> {
    bool::try_from(value.try_clone().ok()?).ok()
}

fn bounded_text(mut value: String) -> String {
    value.retain(|character| !character.is_control());
    if value.len() <= MAX_TEXT_BYTES {
        return value;
    }
    let boundary = (0..=MAX_TEXT_BYTES)
        .rev()
        .find(|index| value.is_char_boundary(*index))
        .unwrap_or(0);
    value.truncate(boundary);
    value
}

fn bounded_status(
    program: &OsStr,
    args: &[&str],
    timeout: Duration,
) -> Result<(), ProviderCommandError> {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|_| ProviderCommandError::Transport)?;
    let started = Instant::now();
    loop {
        match child
            .try_wait()
            .map_err(|_| ProviderCommandError::Transport)?
        {
            Some(status) if status.success() => return Ok(()),
            Some(_) => return Err(ProviderCommandError::Rejected),
            None if started.elapsed() < timeout => thread::sleep(PROCESS_POLL),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProviderCommandError::Timeout);
            }
        }
    }
}

pub(crate) fn bounded_output(program: &OsStr, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LISTEN_FDS")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait().ok()? {
            Some(status) if status.success() => {
                return child.stdout.take().and_then(|output| {
                    use std::io::Read;
                    let mut bytes = Vec::new();
                    let mut bounded = output.take(4097);
                    bounded.read_to_end(&mut bytes).ok()?;
                    (bytes.len() <= 4096).then_some(bytes)
                });
            }
            Some(_) => return None,
            None if started.elapsed() < timeout => thread::sleep(PROCESS_POLL),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn parse_wpctl_volume(output: &str) -> AudioContext {
    let Some(value) = output
        .split_ascii_whitespace()
        .find_map(|token| token.parse::<f64>().ok())
    else {
        return AudioContext::default();
    };
    if !value.is_finite() || !(0.0..=10.0).contains(&value) {
        return AudioContext::default();
    }
    AudioContext {
        available: true,
        volume: value,
        muted: output.contains("[MUTED]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bounded_wpctl_volume() {
        assert_eq!(
            parse_wpctl_volume("Volume: 0.42 [MUTED]\n"),
            AudioContext {
                available: true,
                volume: 0.42,
                muted: true,
            }
        );
        assert_eq!(parse_wpctl_volume("garbage"), AudioContext::default());
        assert_eq!(parse_wpctl_volume("Volume: NaN"), AudioContext::default());
    }

    #[test]
    fn text_bounds_preserve_utf8_and_remove_controls() {
        let value = format!("{}\nsecret", "é".repeat(200));
        let bounded = bounded_text(value);
        assert!(bounded.len() <= MAX_TEXT_BYTES);
        assert!(!bounded.contains('\n'));
        assert!(bounded.is_char_boundary(bounded.len()));
    }

    #[test]
    fn typed_commands_fail_closed_before_provider_io() {
        let unavailable = ContextSnapshot::default();
        for command in [
            ProviderCommand::Media(MediaCommand::PlayPause { player: None }),
            ProviderCommand::Bluetooth(BluetoothCommand::Connect {
                device: "/org/bluez/hci0/dev_PRIVATE".to_owned(),
            }),
            ProviderCommand::Audio(AudioCommand::ToggleMute),
        ] {
            assert_eq!(
                command.execute(&unavailable),
                Err(ProviderCommandError::Unavailable)
            );
        }

        let mut available = unavailable;
        available.media.available = true;
        available.media.player = "org.mpris.MediaPlayer2.allowed".to_owned();
        assert_eq!(
            ProviderCommand::Media(MediaCommand::Next {
                player: Some("org.mpris.MediaPlayer2.private".to_owned()),
            })
            .execute(&available),
            Err(ProviderCommandError::InvalidTarget)
        );

        available.bluetooth.available = true;
        assert_eq!(
            ProviderCommand::Bluetooth(BluetoothCommand::Disconnect {
                device: "/org/bluez/hci0/dev_PRIVATE".to_owned(),
            })
            .execute(&available),
            Err(ProviderCommandError::InvalidTarget)
        );

        available.audio.available = true;
        assert_eq!(
            ProviderCommand::Audio(AudioCommand::SetVolume { volume: f64::NAN })
                .execute(&available),
            Err(ProviderCommandError::InvalidValue)
        );
    }

    #[test]
    fn audio_commands_have_fixed_shell_free_argument_shapes() {
        assert_eq!(
            audio_command_args(AudioCommand::SetVolume { volume: 0.425 }).expect("valid volume"),
            ["set-volume", "@DEFAULT_AUDIO_SINK@", "0.4250"]
        );
        assert_eq!(
            audio_command_args(AudioCommand::ToggleMute).expect("toggle"),
            ["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]
        );
        assert_eq!(
            audio_command_args(AudioCommand::SetVolume { volume: 1.51 }),
            Err(ProviderCommandError::InvalidValue)
        );
    }

    #[test]
    fn provider_command_diagnostics_are_content_free() {
        for error in [
            ProviderCommandError::Unavailable,
            ProviderCommandError::InvalidTarget,
            ProviderCommandError::InvalidValue,
            ProviderCommandError::Timeout,
            ProviderCommandError::Transport,
            ProviderCommandError::Rejected,
        ] {
            assert!(!error.as_str().contains("PRIVATE"));
        }
        assert_eq!(
            ProviderCommand::Bluetooth(BluetoothCommand::Toggle {
                device: "PRIVATE".to_owned(),
            })
            .kind()
            .as_str(),
            "bluetooth_toggle"
        );
    }

    #[test]
    #[ignore = "requires the live Hyprland and user/system D-Bus session"]
    fn live_context_collection_is_bounded_and_finds_hyprland() {
        let started = Instant::now();
        let snapshot = ContextSnapshot::collect();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(snapshot.time.unix_seconds > 0);
        assert!(snapshot.desktop.available);
        assert!(!snapshot.desktop.workspace.name.is_empty());
    }
}
