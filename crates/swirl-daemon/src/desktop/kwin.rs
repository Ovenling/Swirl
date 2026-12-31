//! Read-only temporary `KWin` scripting with an authenticated reply callback.

use crate::hyprland::ActiveWindow;
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

const RESPONSE_LIMIT: usize = 1024 * 1024;
const REPLY_PATH: &str = "/ing/ovenl/Swirl/KWin";
const REPLY_INTERFACE: &str = "ing.ovenl.Swirl.KWin";
const SCRIPT: &str = include_str!("kwin.js");

fn parse_window(text: &str) -> Result<Option<ActiveWindow>, String> {
    if text.len() > RESPONSE_LIMIT {
        return Err("KWin context exceeds size limit".into());
    }
    let value: Value = serde_json::from_str(text).map_err(|_| "Invalid KWin window response")?;
    if value.is_null() {
        return Ok(None);
    }
    if value.get("class").and_then(Value::as_str).is_none()
        || value.get("title").and_then(Value::as_str).is_none()
        || value.get("pid").and_then(Value::as_i64).is_none()
    {
        return Err("Invalid KWin active window".into());
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|_| "Invalid KWin window fields".into())
}

fn accept_reply(
    owner: &str,
    expected: &str,
    sender: Option<&str>,
    token: &str,
    text: &str,
) -> bool {
    sender == Some(owner) && expected == token && text.len() <= RESPONSE_LIMIT
}

struct Pending {
    token: String,
    sender: mpsc::SyncSender<String>,
}
type Callback = Arc<Mutex<Option<Pending>>>;

struct Reply {
    owner: String,
    pending: Callback,
}

#[zbus::interface(name = "ing.ovenl.Swirl.KWin")]
impl Reply {
    // zbus injects the message header by value into interface methods.
    #[allow(clippy::needless_pass_by_value)]
    fn reply(
        &self,
        token: &str,
        text: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let guard = self
            .pending
            .lock()
            .map_err(|_| zbus::fdo::Error::Failed("KWin callback unavailable".into()))?;
        let pending = guard
            .as_ref()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("No pending KWin request".into()))?;
        if !accept_reply(
            &self.owner,
            &pending.token,
            header.sender().map(zbus::names::UniqueName::as_str),
            token,
            text,
        ) {
            return Err(zbus::fdo::Error::AccessDenied(
                "Invalid KWin callback".into(),
            ));
        }
        pending
            .sender
            .try_send(text.to_owned())
            .map_err(|_| zbus::fdo::Error::Failed("KWin callback already received".into()))
    }
}

struct TemporaryScript {
    directory: PathBuf,
    path: PathBuf,
}

impl TemporaryScript {
    fn new(source: &str) -> Result<Self, String> {
        let directory =
            std::env::temp_dir().join(format!("ing.ovenl.swirl-kwin-{}", uuid::Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| "Cannot create private KWin script directory")?;
        let temporary = Self {
            path: directory.join("request.js"),
            directory,
        };
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary.path)
            .and_then(|mut file| file.write_all(source.as_bytes()))
            .map_err(|_| "Cannot write private KWin script")?;
        Ok(temporary)
    }
}

impl Drop for TemporaryScript {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.directory);
    }
}

struct KWin {
    connection: zbus::Connection,
    owner: String,
    pending: Callback,
}

impl KWin {
    fn connect(wayland_pid: u32) -> Result<Self, String> {
        super::bounded(async {
            let connection = zbus::connection::Builder::session()
                .map_err(|_| "Cannot connect to desktop bus")?
                .method_timeout(super::REQUEST_TIMEOUT)
                .build()
                .await
                .map_err(|_| "Cannot connect to desktop bus")?;
            let message = connection
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetNameOwner",
                    &("org.kde.KWin"),
                )
                .await
                .map_err(|_| "KWin scripting is unavailable")?;
            let owner: String = message
                .body()
                .deserialize()
                .map_err(|_| "Invalid KWin bus owner")?;
            let message = connection
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetConnectionUnixProcessID",
                    &(owner.as_str()),
                )
                .await
                .map_err(|_| "Cannot authenticate KWin session")?;
            let bus_pid: u32 = message
                .body()
                .deserialize()
                .map_err(|_| "Invalid KWin bus process")?;
            if bus_pid != wayland_pid {
                return Err("KWin bus owner does not match this Wayland session".into());
            }
            let pending = Callback::default();
            connection
                .object_server()
                .at(
                    REPLY_PATH,
                    Reply {
                        owner: owner.clone(),
                        pending: pending.clone(),
                    },
                )
                .await
                .map_err(|_| "Cannot register KWin context callback")?;
            Ok(Self {
                connection,
                owner,
                pending,
            })
        })
    }

    fn capture(&self) -> Result<Option<ActiveWindow>, String> {
        let token = uuid::Uuid::new_v4().to_string();
        let name = format!("swirl_{}", token.replace('-', "_"));
        let destination = self
            .connection
            .unique_name()
            .ok_or("KWin callback bus has no name")?;
        let callback = json!([
            destination.as_str(),
            REPLY_PATH,
            REPLY_INTERFACE,
            "Reply",
            token
        ]);
        let source = format!(
            "{SCRIPT}\n(function() {{ var result; try {{ result = {{ok:true,value:swirlContext()}}; }} catch(error) {{ result = {{ok:false}}; }} var args = {callback}; args.push(JSON.stringify(result)); callDBus.apply(null,args); }})();"
        );
        let temporary = TemporaryScript::new(&source)?;
        let path = temporary
            .path
            .to_str()
            .ok_or("Invalid temporary KWin script path")?;
        let (sender, receiver) = mpsc::sync_channel(1);
        *self
            .pending
            .lock()
            .map_err(|_| "KWin callback unavailable")? = Some(Pending { token, sender });
        let result = super::bounded(async {
            let message = self
                .connection
                .call_method(
                    Some(self.owner.as_str()),
                    "/Scripting",
                    Some("org.kde.kwin.Scripting"),
                    "loadScript",
                    &(path, name.as_str()),
                )
                .await
                .map_err(|_| "Cannot load temporary KWin context script")?;
            let id: i32 = message
                .body()
                .deserialize()
                .map_err(|_| "Invalid KWin script identifier")?;
            if id < 0 {
                return Err("KWin refused the temporary context script".into());
            }
            self.connection
                .call_method(
                    Some(self.owner.as_str()),
                    format!("/Scripting/Script{id}"),
                    Some("org.kde.kwin.Script"),
                    "run",
                    &(),
                )
                .await
                .map_err(|_| "Cannot run temporary KWin context script")?;
            loop {
                match receiver.try_recv() {
                    Ok(text) => return Ok(text),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err("KWin callback disconnected".into());
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        async_io::Timer::after(Duration::from_millis(2)).await;
                    }
                }
            }
        });
        // Unload our random script even if load/run timed out. Requests on this
        // same bus connection are ordered; user scripts and settings are untouched.
        let _ = super::bounded(async {
            self.connection
                .call_method(
                    Some(self.owner.as_str()),
                    "/Scripting",
                    Some("org.kde.kwin.Scripting"),
                    "unloadScript",
                    &(name.as_str()),
                )
                .await
                .map(|_| ())
                .map_err(|_| "Cannot unload KWin context script".into())
        });
        *self
            .pending
            .lock()
            .map_err(|_| "KWin callback unavailable")? = None;
        let reply: Value =
            serde_json::from_str(&result?).map_err(|_| "Invalid KWin context reply")?;
        if reply["ok"] != true {
            return Err("KWin context script failed".into());
        }
        let value = reply.get("value").ok_or("Missing KWin window context")?;
        parse_window(&value.to_string())
    }
}

pub(super) fn capture(wayland_pid: u32) -> Result<Option<ActiveWindow>, String> {
    KWin::connect(wayland_pid)?.capture()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kwin_active_window_preserves_application_and_workspace() {
        let window = parse_window(r#"{"class":"org.kde.kate","title":"Notes","pid":42,"workspace":{"id":3,"name":"Code"}}"#).unwrap().unwrap();
        assert_eq!(window.class, "org.kde.kate");
        assert_eq!(window.title, "Notes");
        assert_eq!(window.pid, 42);
        assert_eq!(window.workspace.name, "Code");
    }

    #[test]
    fn kwin_empty_focus_is_distinct_from_invalid_json() {
        assert!(parse_window("null").unwrap().is_none());
        assert!(parse_window("[]").is_err());
        assert!(parse_window("bad").is_err());
        assert!(parse_window(r#"{"class":123}"#).is_err());
    }

    #[test]
    fn callback_checks_both_bus_owner_and_per_request_token() {
        assert!(accept_reply(
            ":1.9",
            "request-a",
            Some(":1.9"),
            "request-a",
            "{}"
        ));
        assert!(!accept_reply(
            ":1.9",
            "request-a",
            Some(":1.8"),
            "request-a",
            "{}"
        ));
        assert!(!accept_reply(
            ":1.9",
            "request-a",
            Some(":1.9"),
            "request-b",
            "{}"
        ));
        assert!(!accept_reply(":1.9", "request-a", None, "request-a", "{}"));
        assert!(!accept_reply(
            ":1.9",
            "request-a",
            Some(":1.9"),
            "request-a",
            &" ".repeat(RESPONSE_LIMIT + 1)
        ));
    }

    #[test]
    fn temporary_kwin_script_is_private_and_removed_after_the_request() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, path);
        {
            let script = TemporaryScript::new("var readOnly = true;").unwrap();
            directory = script.directory.clone();
            path = script.path.clone();
            assert_eq!(
                fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "var readOnly = true;");
        }
        assert!(!path.exists());
        assert!(!directory.exists());
    }
}
