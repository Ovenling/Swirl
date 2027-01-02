//! Ephemeral, selection-only menus owned by a waiting local client.
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::time::Duration;
#[cfg(windows)]
use uds_windows::UnixStream;

#[cfg(windows)]
use crate::runtime::events::Sender;
use serde::Deserialize;
#[cfg(unix)]
use smithay_client_toolkit::reexports::calloop::channel::Sender;
use swirl_control::{MAX_DMENU_BYTES, Response, write_response};
use swirl_core::menu::HandlerId;

use crate::config::{self, RawAction, RawConfig, RawItem, RawMenu, ValidatedConfig};
use crate::icon_catalog::IconCatalog;

pub(crate) enum Message {
    Open {
        token: uuid::Uuid,
        config: Arc<ValidatedConfig>,
        icons: Arc<IconCatalog>,
        reply: mpsc::SyncSender<Response>,
    },
    Disconnected(uuid::Uuid),
}

pub(crate) struct Pending {
    pub token: uuid::Uuid,
    pub invocation_id: u64,
    pub reply: mpsc::SyncSender<Response>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MenuDefinition {
    #[serde(default = "default_label")]
    label: String,
    items: Vec<Item>,
}
fn default_label() -> String {
    "Choose an item".to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: String,
    label: String,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    angle: Option<f64>,
    #[serde(default)]
    shortcut: Option<String>,
    #[serde(default)]
    children: Option<Vec<Self>>,
}
impl Item {
    fn into_raw(self) -> RawItem {
        RawItem {
            center: None,
            id: self.id,
            label: self.label,
            icon: self.icon,
            angle: self.angle,
            shortcut: self.shortcut,
            // This placeholder is never dispatched: runtime returns the leaf ID
            // only after the normal hide/commit gate grants execution.
            action: self.children.is_none().then(|| RawAction::Callback {
                handler_id: HandlerId::new(1).expect("nonzero placeholder"),
            }),
            children: self
                .children
                .map(|children| children.into_iter().map(Self::into_raw).collect()),
        }
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<ValidatedConfig, String> {
    if bytes.len() > MAX_DMENU_BYTES {
        return Err("menu exceeds 64 KiB".into());
    }
    let definition: MenuDefinition =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid menu JSON: {error}"))?;
    let root_id = uuid::Uuid::new_v4().to_string();
    let raw = RawConfig {
        schema_version: config::CURRENT_SCHEMA_VERSION,
        default_menu: root_id.clone(),
        theme: config::RawTheme::default(),
        interaction: config::RawInteraction::default(),
        menus: vec![RawMenu {
            center: None,
            when: None,
            file_selection: None,
            id: root_id,
            label: definition.label,
            theme: config::RawTheme::default(),
            behavior: config::MenuBehavior {
                click_required: true,
                ..Default::default()
            },
            items: definition.items.into_iter().map(Item::into_raw).collect(),
        }],
    };
    config::validate_raw_config_with_dynamic_menus(raw, &std::collections::HashSet::new())
        .map_err(|error| error.to_string())
}

pub(crate) fn serve(mut stream: UnixStream, sender: &Sender<Message>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut bytes = Vec::new();
    BufReader::new((&mut stream).take((MAX_DMENU_BYTES + 2) as u64))
        .read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("unterminated menu request"));
    }
    bytes.pop();
    let config = match parse(&bytes) {
        Ok(config) => Arc::new(config),
        Err(message) => {
            let _ = write_response(
                &mut stream,
                &Response::Error {
                    code: "invalid_menu".into(),
                    message: message
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(350)
                        .collect(),
                },
            );
            return Ok(());
        }
    };
    let icons = Arc::new(IconCatalog::prepare(&config));
    let token = uuid::Uuid::new_v4();
    let (reply, receiver) = mpsc::sync_channel(1);
    stream.set_read_timeout(None)?;
    stream.set_nonblocking(true)?;
    sender
        .send(Message::Open {
            token,
            config,
            icons,
            reply,
        })
        .map_err(|_| io::Error::other("daemon stopped"))?;
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(response) => {
                stream.set_nonblocking(false)?;
                let _ = write_response(&mut stream, &response);
                return Ok(());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        match stream.read(&mut [0_u8; 1]) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::Interrupted => {}
            _ => {
                let _ = sender.send(Message::Disconnected(token));
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_selection_only_nested_menus() {
        let config = parse(br#"{"items":[{"id":"folder","label":"Folder","shortcut":"a","children":[{"id":"leaf","label":"Leaf","shortcut":"a"}]}]}"#).unwrap();
        assert!(config.default_menu().menu.items[0].children().unwrap()[0].is_leaf());
        let empty = parse(br#"{"items":[{"id":"x","label":"X","children":[]}]}"#).unwrap();
        assert!(
            empty.default_menu().menu.items[0]
                .children()
                .unwrap()
                .is_empty()
        );
        for json in [
            r#"{"items":[]}"#,
            r#"{"items":[{"id":"-1","label":"Bad"}]}"#,
            r#"{"items":[{"id":"x","label":"X","action":{"type":"exec","argv":["true"]}}]}"#,
            r#"{"items":[{"id":"x","label":"X","shortcut":"a"},{"id":"y","label":"Y","shortcut":"A"}]}"#,
        ] {
            assert!(parse(json.as_bytes()).is_err(), "accepted {json}");
        }
        assert!(parse(&vec![b' '; MAX_DMENU_BYTES + 1]).is_err());
    }
}
