//! Bounded cross-thread handoffs. All menu and window state lives on the UI thread.
use super::Library;
use crate::{dmenu, gamepad};
use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use swirl_control::{Request, read_request, write_response};
use swirl_windows::window::Wake;
use uds_windows::{UnixListener, UnixStream};

pub(super) type Command = (Request, UnixStream);

pub(crate) struct Sender<T> {
    tx: mpsc::SyncSender<T>,
    wake: Wake,
}
impl<T> Sender<T> {
    fn new(wake: Wake) -> (Self, mpsc::Receiver<T>) {
        let (tx, rx) = mpsc::sync_channel(64);
        (Self { tx, wake }, rx)
    }
    pub(crate) fn send(&self, message: T) -> Result<(), mpsc::SendError<T>> {
        self.tx.send(message)?;
        self.wake.notify();
        Ok(())
    }
}

pub(super) struct Events {
    pub failures: mpsc::Receiver<io::Error>,
    pub control: mpsc::Receiver<Command>,
    pub temporary: mpsc::Receiver<dmenu::Message>,
    pub pad: mpsc::Receiver<gamepad::Event>,
    pub reload: mpsc::Receiver<Result<Library, String>>,
    sockets: [PathBuf; 2],
    _owner: File,
}

fn listener(path: &Path) -> io::Result<UnixListener> {
    // Only the process holding the session lock can clean up stale endpoints.
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    UnixListener::bind(path)
}

fn accept(socket: &UnixListener, failure: &Sender<io::Error>) -> Option<UnixStream> {
    loop {
        match socket.accept() {
            Ok((stream, _)) => return Some(stream),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(e) => {
                let _ = failure.send(e);
                return None;
            }
        }
    }
}

impl Events {
    pub fn start(wake: Wake, config: PathBuf) -> io::Result<Self> {
        let path = swirl_control::control_socket_path().map_err(io::Error::other)?;
        let runtime = path
            .parent()
            .ok_or_else(|| io::Error::other("No runtime directory"))?;
        fs::create_dir_all(runtime)?;
        let owner = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(runtime.join("owner.lock"))?;
        let sockets = [path.clone(), path.with_file_name("dmenu.sock")];
        let control_socket = listener(&sockets[0])?;
        let dmenu_socket = listener(&sockets[1])?;
        let (fail, failures) = Sender::new(wake);
        let failure = Arc::new(fail);
        let control_failure = Arc::clone(&failure);
        let (requests, control) = Sender::new(wake);
        thread::Builder::new()
            .name("swirl-control".into())
            .spawn(move || {
                while let Some(mut stream) = accept(&control_socket, &control_failure) {
                    let wait = Some(Duration::from_secs(2));
                    if stream.set_read_timeout(wait).is_err()
                        || stream.set_write_timeout(wait).is_err()
                    {
                        continue;
                    }
                    if let Ok(request) = read_request(&mut stream) {
                        if requests.send((request, stream)).is_err() {
                            break;
                        }
                    } else {
                        let _ = write_response(
                            &mut stream,
                            &super::error("invalid_request", "Invalid request"),
                        );
                    }
                }
            })?;
        let (menus, temporary) = Sender::new(wake);
        let menus = Arc::new(menus);
        thread::Builder::new()
            .name("swirl-dmenu".into())
            .spawn(move || {
                let count = Arc::new(AtomicUsize::new(0));
                while let Some(stream) = accept(&dmenu_socket, &failure) {
                    if count.load(Ordering::Acquire) >= 4 {
                        continue;
                    }
                    let menus = Arc::clone(&menus);
                    count.fetch_add(1, Ordering::AcqRel);
                    let slots = Arc::clone(&count);
                    if thread::Builder::new()
                        .name("swirl-choice".into())
                        .spawn(move || {
                            let _ = dmenu::serve(stream, &menus);
                            slots.fetch_sub(1, Ordering::AcqRel);
                        })
                        .is_err()
                    {
                        count.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            })?;
        let (pads, pad) = Sender::new(wake);
        if let Ok(controller) = gamepad::spawn() {
            thread::Builder::new()
                .name("swirl-buttons".into())
                .spawn(move || {
                    while let Ok(event) = controller.recv() {
                        if pads.send(event).is_err() {
                            break;
                        }
                    }
                })?;
        }
        let (updates, reload) = Sender::new(wake);
        thread::Builder::new()
            .name("swirl-config".into())
            .spawn(move || {
                if let Some(root) = config.parent()
                    && let Err(e) = swirl_windows::window::watch(root, || {
                        thread::sleep(Duration::from_millis(100));
                        let _ = updates.send(Library::load(&config));
                    })
                {
                    eprintln!("Swirl configuration watcher: {e}");
                }
            })?;
        Ok(Self {
            failures,
            control,
            temporary,
            pad,
            reload,
            sockets,
            _owner: owner,
        })
    }
}
impl Drop for Events {
    fn drop(&mut self) {
        for path in &self.sockets {
            let _ = fs::remove_file(path);
        }
    }
}
