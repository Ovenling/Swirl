//! Bounded, read-only Sway and Niri IPC.

use crate::hyprland::{ActiveWindow, WorkspaceReference};
use futures_lite::{AsyncReadExt, AsyncWriteExt};
use serde_json::Value;
use std::{os::unix::net::UnixStream, path::Path};

const MAX_RESPONSE: usize = 2 * 1024 * 1024;

pub(super) fn sway(socket: &Path) -> Result<Option<ActiveWindow>, String> {
    sway_window(&sway_request(socket)?)
}

pub(super) fn niri(socket: &Path) -> Result<Option<ActiveWindow>, String> {
    let reply = niri_request(socket, "FocusedWindow")?;
    let window = reply
        .get("FocusedWindow")
        .ok_or("Invalid Niri focused-window reply")?;
    if window.is_null() {
        return Ok(None);
    }
    let workspaces = niri_request(socket, "Workspaces")?;
    niri_window(
        window,
        workspaces
            .get("Workspaces")
            .ok_or("Invalid Niri workspaces reply")?,
    )
}

fn sway_window(tree: &Value) -> Result<Option<ActiveWindow>, String> {
    let mut pending = vec![(tree, WorkspaceReference::default())];
    while let Some((node, mut workspace)) = pending.pop() {
        let kind = node
            .get("type")
            .and_then(Value::as_str)
            .ok_or("Invalid Sway tree node")?;
        if kind == "workspace" {
            workspace = WorkspaceReference {
                id: node["num"].as_i64().unwrap_or_default(),
                name: node["name"].as_str().unwrap_or_default().to_owned(),
            };
        }
        if kind == "con"
            && node["focused"] == true
            && (node.get("app_id").is_some() || node.get("window_properties").is_some())
        {
            return Ok(Some(ActiveWindow {
                class: node["app_id"]
                    .as_str()
                    .or_else(|| node["window_properties"]["class"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
                title: node["name"].as_str().unwrap_or_default().to_owned(),
                pid: node["pid"].as_i64().unwrap_or_default(),
                workspace,
            }));
        }
        for key in ["nodes", "floating_nodes"] {
            if let Some(children) = node.get(key) {
                let children = children.as_array().ok_or("Invalid Sway child nodes")?;
                pending.extend(children.iter().map(|child| (child, workspace.clone())));
            }
        }
    }
    Ok(None)
}

fn niri_window(window: &Value, workspaces: &Value) -> Result<Option<ActiveWindow>, String> {
    if window.is_null() {
        return Ok(None);
    }
    if window.get("id").and_then(Value::as_u64).is_none() {
        return Err("Invalid Niri focused window".into());
    }
    let workspaces = workspaces.as_array().ok_or("Invalid Niri workspaces")?;
    let workspace_id = window["workspace_id"].as_i64();
    let workspace = workspaces
        .iter()
        .find(|workspace| workspace["id"].as_i64() == workspace_id);
    Ok(Some(ActiveWindow {
        class: window["app_id"].as_str().unwrap_or_default().to_owned(),
        title: window["title"].as_str().unwrap_or_default().to_owned(),
        pid: window["pid"].as_i64().unwrap_or_default(),
        workspace: WorkspaceReference {
            id: workspace_id.unwrap_or_default(),
            name: workspace
                .and_then(|workspace| workspace["name"].as_str())
                .unwrap_or_default()
                .to_owned(),
        },
    }))
}

fn sway_request(socket: &Path) -> Result<Value, String> {
    super::bounded(async {
        let mut stream = async_io::Async::<UnixStream>::connect(socket)
            .await
            .map_err(|error| format!("Cannot connect to Sway: {error}"))?;
        let mut request = Vec::from(&b"i3-ipc"[..]);
        request.extend_from_slice(&0_u32.to_ne_bytes());
        request.extend_from_slice(&4_u32.to_ne_bytes());
        stream
            .write_all(&request)
            .await
            .map_err(|error| format!("Sway request failed: {error}"))?;
        let mut header = [0; 14];
        stream
            .read_exact(&mut header)
            .await
            .map_err(|error| format!("Sway reply failed: {error}"))?;
        if &header[..6] != b"i3-ipc" || u32::from_ne_bytes(header[10..14].try_into().unwrap()) != 4
        {
            return Err("Invalid Sway reply header".into());
        }
        let length = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
        if length > MAX_RESPONSE {
            return Err("Sway reply exceeds limit".into());
        }
        let mut bytes = vec![0; length];
        stream
            .read_exact(&mut bytes)
            .await
            .map_err(|error| format!("Sway reply failed: {error}"))?;
        serde_json::from_slice(&bytes).map_err(|error| format!("Invalid Sway JSON: {error}"))
    })
}

fn niri_request(socket: &Path, request: &str) -> Result<Value, String> {
    super::bounded(async {
        let mut stream = async_io::Async::<UnixStream>::connect(socket)
            .await
            .map_err(|error| format!("Cannot connect to Niri: {error}"))?;
        let request = format!(
            "{}\n",
            serde_json::to_string(request).map_err(|error| error.to_string())?
        );
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| format!("Niri request failed: {error}"))?;
        let mut response = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = stream
                .read(&mut chunk)
                .await
                .map_err(|error| format!("Niri reply failed: {error}"))?;
            if count == 0 {
                return Err("Niri closed without a reply".into());
            }
            let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
            response.extend_from_slice(&chunk[..newline.unwrap_or(count)]);
            if response.len() > MAX_RESPONSE {
                return Err("Niri reply exceeds limit".into());
            }
            if newline.is_some() {
                break;
            }
        }
        let mut reply: Value = serde_json::from_slice(&response)
            .map_err(|error| format!("Invalid Niri JSON: {error}"))?;
        reply
            .as_object_mut()
            .and_then(|reply| reply.remove("Ok"))
            .ok_or_else(|| "Niri rejected the context request".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixListener,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    struct Socket(PathBuf);
    impl Drop for Socket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn server(
        handler: impl FnOnce(UnixStream) + Send + 'static,
    ) -> (Socket, thread::JoinHandle<()>) {
        let path =
            std::env::temp_dir().join(format!("swirl-context-{}.sock", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&path).unwrap();
        let thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            handler(stream);
        });
        (Socket(path), thread)
    }

    #[test]
    fn sway_get_tree_uses_native_framing_and_reads_fragmented_reply() {
        let (socket, server) = server(|mut stream| {
            let mut request = [0; 14];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(&request[..6], b"i3-ipc");
            assert_eq!(u32::from_ne_bytes(request[6..10].try_into().unwrap()), 0);
            assert_eq!(u32::from_ne_bytes(request[10..14].try_into().unwrap()), 4);
            let payload = br#"{"type":"root","nodes":[]}"#;
            let mut header = Vec::from(&b"i3-ipc"[..]);
            header.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_ne_bytes());
            header.extend_from_slice(&4_u32.to_ne_bytes());
            for chunk in header.chunks(3).chain(payload.chunks(3)) {
                stream.write_all(chunk).unwrap();
            }
        });
        assert_eq!(
            sway_request(&socket.0).unwrap(),
            json!({"type":"root","nodes":[]})
        );
        server.join().unwrap();
    }

    #[test]
    fn sway_rejects_wrong_response_kind_and_oversized_frames_before_allocating() {
        for (kind, length) in [
            (3_u32, 0_u32),
            (4, u32::try_from(MAX_RESPONSE + 1).unwrap()),
        ] {
            let (socket, server) = server(move |mut stream| {
                let mut request = [0; 14];
                stream.read_exact(&mut request).unwrap();
                let mut header = Vec::from(&b"i3-ipc"[..]);
                header.extend_from_slice(&length.to_ne_bytes());
                header.extend_from_slice(&kind.to_ne_bytes());
                stream.write_all(&header).unwrap();
            });
            assert!(sway_request(&socket.0).is_err());
            server.join().unwrap();
        }
    }

    #[test]
    fn niri_reads_only_one_reply_line_and_reports_protocol_rejections() {
        for (reply, succeeds) in [
            ("{\"Ok\":{\"FocusedWindow\":null}}\nignored", true),
            ("{\"Err\":\"unsupported\"}\n", false),
        ] {
            let (socket, server) = server(move |mut stream| {
                let mut request = [0; 16];
                stream.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"\"FocusedWindow\"\n");
                stream.write_all(reply.as_bytes()).unwrap();
            });
            let result = niri_request(&socket.0, "FocusedWindow");
            if succeeds {
                assert_eq!(result.unwrap(), json!({"FocusedWindow": null}));
            } else {
                assert!(result.is_err());
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn native_requests_close_stalled_peers_at_the_absolute_deadline() {
        for niri in [false, true] {
            let (socket, server) = server(move |mut stream| {
                let mut request = vec![0; if niri { 16 } else { 14 }];
                stream.read_exact(&mut request).unwrap();
                let mut unexpected = [0; 1];
                assert_eq!(
                    stream.read(&mut unexpected).unwrap(),
                    0,
                    "timed out client must close"
                );
            });
            let start = Instant::now();
            let result = if niri {
                niri_request(&socket.0, "FocusedWindow")
            } else {
                sway_request(&socket.0)
            };
            assert!(result.unwrap_err().contains("timed out"));
            assert!(start.elapsed() < Duration::from_secs(1));
            server.join().unwrap();
        }
    }

    #[test]
    fn sway_focused_floating_window_keeps_app_title_and_workspace() {
        let tree = json!({"type":"root", "nodes":[{"type":"output", "nodes":[
            {"type":"workspace", "num":2, "name":"2: Code", "nodes":[],
             "floating_nodes":[{"type":"con", "focused":true, "app_id":"dev.zed.Zed",
                "name":"Code — café", "pid":42, "nodes":[], "floating_nodes":[]}]}
        ]}], "floating_nodes":[]});
        let window = sway_window(&tree)
            .unwrap()
            .expect("focused floating client");
        assert_eq!(window.class, "dev.zed.Zed");
        assert_eq!(window.title, "Code — café");
        assert_eq!(window.pid, 42);
        assert_eq!(window.workspace.id, 2);
        assert_eq!(window.workspace.name, "2: Code");
    }

    #[test]
    fn sway_supports_xwayland_classes_and_rejects_malformed_trees() {
        let tree = json!({"type":"con", "focused":true, "app_id":null,
            "window_properties":{"class":"Firefox"}, "name":"Browser", "pid":73});
        assert_eq!(sway_window(&tree).unwrap().unwrap().class, "Firefox");
        assert!(sway_window(&json!(null)).is_err());
        assert!(
            sway_window(&json!({"type":"workspace","focused":true,"nodes":[]}))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn niri_focused_window_keeps_workspace_identity_without_inventing_a_process() {
        let window = json!({"id":42,"title":"Notes", "app_id":"org.notes", "pid":null,
            "workspace_id":91, "is_focused":true});
        let workspaces = json!([{"id":91,"idx":2,"name":"Work","output":"DP-2",
            "is_active":true,"is_focused":true,"active_window_id":42}]);
        let window = niri_window(&window, &workspaces).unwrap().unwrap();
        assert_eq!(window.class, "org.notes");
        assert_eq!(window.pid, 0);
        assert_eq!(window.workspace.id, 91);
        assert_eq!(window.workspace.name, "Work");
    }

    #[test]
    fn niri_no_focus_is_empty_but_malformed_payload_is_an_error() {
        assert!(niri_window(&Value::Null, &json!([])).unwrap().is_none());
        assert!(niri_window(&json!([]), &json!([])).is_err());
        assert!(niri_window(&json!({"id":"bad"}), &json!([])).is_err());
    }
}
