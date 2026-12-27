//! One window per desktop, whichever way it was opened: a launcher activation and a clicked link
//! both run the binary, and nothing in this app survives the process, so a second start hands its
//! arguments to the process already listening and exits. The transport is a unix socket in the state
//! directory core owns — no session bus to depend on, nothing installed, and a directory no other
//! account writes. `terabox-ui-module`, "Opened by a link, and only once", owns the why and the
//! limits, including why Windows is left alone.
//!
//! One constraint lives here because misediting it breaks silently: the sending end is a blocking
//! `std` socket, not tokio. A forward runs before the window exists, on the thread about to become
//! the event loop, and `block_on` inside a runtime the caller already entered is the one thing tokio
//! refuses.

use tokio::sync::mpsc::UnboundedReceiver;

use terabox_core::config::Paths;

/// The arguments of each later activation, in argv order. Not unix-only even though the socket is:
/// a queue is the same shape on every platform, and the stub has to name it too.
pub type Incoming = UnboundedReceiver<Vec<String>>;

/// What claiming the hand-off left this process holding.
pub enum Claim {
    /// This process is the window, and it holds the socket.
    Primary(Incoming),
    /// Another window had the socket and took the arguments. There is nothing for this process to
    /// draw, and exiting quietly is the whole point: the launcher asked for a window and got one.
    Forwarded,
    /// No hand-off is possible: no unix sockets, no state directory, or a socket this process may
    /// neither use nor disown. Launch as if single-instance did not exist — a convenience has no
    /// business refusing to start a window.
    Unsupported,
}

/// The queue this process holds when it is the window, staged for the component that owns the
/// state. A process-wide slot rather than an argument because `launch_cfg` takes a component and
/// nothing else — and because the process has exactly one window, which is this module's premise.
static STAGED: std::sync::Mutex<Option<Incoming>> = std::sync::Mutex::new(None);

/// Hand the queue to the window about to be built. Called from `main`, once, before the event loop
/// starts.
pub fn stage(incoming: Incoming) {
    *STAGED.lock().unwrap() = Some(incoming);
}

/// The staged queue, if this process is the one that holds the socket. Taken by the root component
/// exactly once, in the hook that builds the state.
pub fn take_incoming() -> Option<Incoming> {
    STAGED.lock().unwrap().take()
}

/// Take the socket, or hand this start's arguments to whoever holds it.
///
/// Called from `main` after the runtime is entered and before the window is built: the listener
/// binds on that runtime, and the task that reads it lives as long as the process does.
pub fn claim(paths: &Paths, args: &[String]) -> Claim {
    socket::claim(paths, args)
}

#[cfg(unix)]
mod socket {
    use std::io::Write;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc::unbounded_channel;

    use terabox_core::config::Paths;

    use super::{Claim, Incoming};

    /// The name inside the state directory, suffixed `-ui` because the CLI never takes part: a
    /// `terabox get` must not find itself "forwarded" to a window it did not open, so the two faces
    /// do not share a socket name.
    const SOCKET: &str = "terabox-ui.sock";

    /// Whether a write to the socket path reached a running window.
    enum Forwarded {
        /// Reached a running window and wrote the arguments.
        Done,
        /// No socket file at all.
        Nobody,
        /// A socket file that answers nothing.
        Stale,
    }

    pub fn claim(paths: &Paths, args: &[String]) -> Claim {
        let path = paths.state_dir.join(SOCKET);
        match forward(&path, args) {
            Forwarded::Done => return Claim::Forwarded,
            // Nothing listening and nothing in the way: become the window.
            Forwarded::Nobody => {}
            // A file that answers nothing — the socket a killed window left behind — or a start
            // that beat us here. Take it over; if the race went the other way, the retry finds a
            // live listener and this process forwards after all.
            Forwarded::Stale => {
                if let Some(listener) = take_over(&path) {
                    return Claim::Primary(accept(listener));
                }
                return match forward(&path, args) {
                    Forwarded::Done => Claim::Forwarded,
                    _ => Claim::Unsupported,
                };
            }
        }
        match bind(&path) {
            Ok(listener) => Claim::Primary(accept(listener)),
            Err(e) => {
                tracing::debug!("hand-off socket unavailable: {e}");
                Claim::Unsupported
            }
        }
    }

    /// Write the argument list to whoever holds the socket: one argument per line, then the write
    /// half closed so the reader learns the list is over. An argument holding a newline cannot
    /// cross a line protocol, and no share link does, so it is dropped rather than smuggled through
    /// in two pieces.
    fn forward(path: &Path, args: &[String]) -> Forwarded {
        let mut stream = match std::os::unix::net::UnixStream::connect(path) {
            Ok(stream) => stream,
            Err(e) => {
                return match e.kind() {
                    std::io::ErrorKind::NotFound => Forwarded::Nobody,
                    // ECONNREFUSED surfaces as `Other`, and the stable name of that kind varies
                    // with the platform, so anything that is not "there is no file" counts as a
                    // file that cannot answer.
                    _ => Forwarded::Stale,
                };
            }
        };
        for arg in args.iter().filter(|arg| !arg.contains('\n')) {
            if writeln!(stream, "{arg}").is_err() {
                return Forwarded::Stale;
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Write);
        Forwarded::Done
    }

    /// Bind on the runtime the caller is inside — `UnixListener::bind` registers with that
    /// runtime's reactor, which is why the claim runs between entering the runtime and launching
    /// the window.
    fn bind(path: &Path) -> std::io::Result<UnixListener> {
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                let meta = std::fs::symlink_metadata(path)?;
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "existing path is not a socket",
                    ));
                }
                std::fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            Err(e) => return Err(e),
        };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(listener)
    }

    /// The stale case, resolved in favour of the start that got there first: remove what the dead
    /// process left, then bind. `None` when either step fails, which is the race we lost.
    fn take_over(path: &Path) -> Option<UnixListener> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_socket() {
            return None;
        }
        std::fs::remove_file(path).ok()?;
        let listener = UnixListener::bind(path).ok()?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Some(listener)
    }

    /// One task per window: read a line-list, deliver it, wait for the next activation. When the
    /// window goes the receiver goes with it, `send` starts failing, and the loop ends by itself.
    fn accept(listener: UnixListener) -> Incoming {
        const READ_TIMEOUT: Duration = Duration::from_secs(2);
        const MAX_BYTES: u64 = 64 * 1024;
        const MAX_ARGS: usize = 64;

        let (tx, rx) = unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let args = tokio::time::timeout(READ_TIMEOUT, async move {
                    let mut lines = BufReader::new(stream.take(MAX_BYTES)).lines();
                    let mut args = Vec::new();
                    while args.len() < MAX_ARGS {
                        match lines.next_line().await {
                            Ok(Some(line)) => args.push(line),
                            _ => break,
                        }
                    }
                    args
                })
                .await;
                let Ok(args) = args else {
                    tracing::debug!("hand-off connection timed out");
                    continue;
                };
                // Counted, not quoted: the argument is a link someone clicked, and the debug log is
                // where a share code would end up when they paste the log into an issue.
                tracing::debug!("hand-off received {} argument(s)", args.len());
                if tx.send(args).is_err() {
                    break;
                }
            }
        });
        rx
    }

    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use terabox_core::config::Paths;

        use super::{Claim, SOCKET, claim};

        /// A state directory of its own, so no test hands arguments to the window on this machine
        /// or disowns its socket.
        fn paths(tag: &str) -> Paths {
            let root =
                std::env::temp_dir().join(format!("terabox-instance-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Paths {
                config_dir: root.clone(),
                state_dir: root.clone(),
                challenges_dir: root.join("challenges"),
                session_file: root.join("session.json"),
                config_file: root.join("config.toml"),
                defaults_file: root.join("defaults.toml"),
                system_config_file: root.join("system.toml"),
                no_keyring: true,
            }
        }

        /// A claim binds and spawns on the runtime it is entered into, so the runtime has to
        /// outlive the claim: dropping it cancels the listener the next start is meant to find.
        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        fn tag(claim: &Claim) -> &'static str {
            match claim {
                Claim::Primary(_) => "primary",
                Claim::Forwarded => "forwarded",
                Claim::Unsupported => "unsupported",
            }
        }

        #[test]
        fn the_first_start_holds_the_socket_and_the_next_one_hands_over() {
            let dir = paths("handoff");
            let rt = runtime();
            let _guard = rt.enter();

            let mut incoming = match claim(&dir, &[]) {
                Claim::Primary(incoming) => incoming,
                other => panic!(
                    "the first start should hold the socket, got {}",
                    tag(&other)
                ),
            };

            // Drain it on another runtime, on another thread: this thread has the second start to
            // make, and a blocked `recv` here would be indistinguishable from a listener that
            // never woke up.
            let (tx, rx) = std::sync::mpsc::channel();
            let drain = std::thread::spawn(move || {
                let rt = runtime();
                rt.block_on(async move {
                    let _ = tx.send(incoming.recv().await);
                });
            });

            // The forward needs no runtime at all, which is the point of its blocking `std` half.
            let second = claim(&dir, &["link-one".to_string(), "link-two".to_string()]);
            assert_eq!(
                tag(&second),
                "forwarded",
                "the second start should hand over"
            );

            assert_eq!(
                rx.recv_timeout(Duration::from_secs(5)),
                Ok(Some(vec!["link-one".to_string(), "link-two".to_string()])),
                "the running window should be handed both arguments"
            );
            let _ = drain.join();
        }

        #[test]
        fn a_socket_the_dead_window_left_is_taken_over() {
            let dir = paths("stale");
            // What a killed process leaves behind: a socket on disk whose listener is gone.
            let listener = std::os::unix::net::UnixListener::bind(dir.state_dir.join(SOCKET))
                .expect("bind stale socket");
            drop(listener);

            let rt = runtime();
            let _guard = rt.enter();
            match claim(&dir, &[]) {
                Claim::Primary(_) => {}
                other => panic!("a stale socket should be taken over, got {}", tag(&other)),
            }
        }

        #[test]
        fn a_non_socket_file_at_socket_path_is_not_unlinked() {
            let dir = paths("non-socket");
            let path = dir.state_dir.join(SOCKET);
            std::fs::write(&path, b"keep").unwrap();

            let rt = runtime();
            let _guard = rt.enter();
            assert_eq!(tag(&claim(&dir, &[])), "unsupported");
            assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        }

        #[test]
        fn a_socket_with_a_live_listener_is_handed_the_arguments_not_disowned() {
            let dir = paths("live");
            let rt = runtime();
            let _guard = rt.enter();
            let _primary = claim(&dir, &[]);

            let second = claim(&dir, &["x".to_string()]);
            assert_eq!(tag(&second), "forwarded");
            // The name is still the live socket's, not a hole where it used to be.
            assert!(dir.state_dir.join(SOCKET).exists());
        }
        #[test]
        fn a_start_with_nowhere_to_put_the_socket_launches_anyway() {
            let mut dir = paths("missing");
            dir.state_dir = dir.config_dir.join("nowhere");

            let rt = runtime();
            let _guard = rt.enter();
            assert_eq!(tag(&claim(&dir, &[])), "unsupported");
        }

        /// The hand-off is a line protocol, so an argument holding a newline is dropped rather
        /// than delivered as two arguments nobody typed.
        #[test]
        fn an_argument_that_cannot_cross_the_line_protocol_is_left_behind() {
            let dir = paths("newline");
            let rt = runtime();
            let _guard = rt.enter();
            let mut incoming = match claim(&dir, &[]) {
                Claim::Primary(incoming) => incoming,
                other => panic!("expected primary, got {}", tag(&other)),
            };

            let (tx, rx) = std::sync::mpsc::channel();
            let drain = std::thread::spawn(move || {
                let rt = runtime();
                rt.block_on(async move {
                    let _ = tx.send(incoming.recv().await);
                });
            });

            assert_eq!(
                tag(&claim(
                    &dir,
                    &["kept".to_string(), "two\nlines".to_string()]
                )),
                "forwarded"
            );
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(5)),
                Ok(Some(vec!["kept".to_string()])),
                "only the argument the protocol can carry should arrive"
            );
            let _ = drain.join();
        }
    }
}

#[cfg(not(unix))]
mod socket {
    use terabox_core::config::Paths;

    use super::Claim;

    /// No unix sockets, so no hand-off: every start becomes its own window. The desktop entry that
    /// would have started this lives only on Linux.
    pub fn claim(_paths: &Paths, _args: &[String]) -> Claim {
        Claim::Unsupported
    }
}
