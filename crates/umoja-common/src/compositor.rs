//! Is the compositor still there?
//!
//! GTK exits with status 1 whenever it loses its Wayland connection. Mostly
//! that is the session ending, and a restart into a dying session does harm
//! (see data/systemd/umoja-panel.service). But the compositor can also drop
//! a single client over a protocol error and carry on: on 2026-12-28 the
//! panel went that way as a docked laptop resumed, wasn't restarted, and the
//! session stayed locked with no lock screen to type a password in. The exit
//! status can't tell the two apart, so the units ask here first
//! (`ExecCondition=umoja-panel --compositor-running`).

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a compositor that is there may take to answer. Setting up a
/// dock's monitors after a resume has kept umoja-mir busy for five seconds.
const PATIENCE: Duration = Duration::from_secs(20);

/// Marks that the session is being ended. The compositor still answers for a
/// moment after this, so without it a shell unit that exits as the connection
/// goes could start again in the dying session (the slow next login). Removed
/// by bin/umoja-session at login.
fn ending_marker() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("umoja-ending"))
}

/// Call when logging out, before anything exits.
pub fn mark_ending() {
    if let Some(m) = ending_marker() {
        let _ = std::fs::write(m, b"");
    }
}

/// Is there a compositor for this process to connect to, and is the session
/// not on its way out?
pub fn running() -> bool {
    !ending_marker().is_some_and(|m| m.exists()) && socket().is_some_and(|s| answers(&s, PATIENCE))
}

/// The Wayland socket, found as libwayland does.
fn socket() -> Option<PathBuf> {
    let name = std::env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    if Path::new(&name).is_absolute() {
        return Some(name.into());
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(name))
}

/// Does a compositor on this socket answer a `wl_display.sync`? One that is
/// shutting down can still have the socket open, but closes the connection
/// or is gone before it answers. One that is there and only slow counts as
/// running: a needless restart is better than no shell.
fn answers(socket: &Path, patience: Duration) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    // wl_display (object 1), request 0 (sync), 12 bytes, new callback id 2.
    let mut request = Vec::with_capacity(12);
    for word in [1u32, 12 << 16, 2] {
        request.extend_from_slice(&word.to_ne_bytes());
    }
    if stream.set_read_timeout(Some(patience)).is_err() || stream.write_all(&request).is_err() {
        return false;
    }
    let mut reply = [0u8; 8];
    match stream.read_exact(&mut reply) {
        Ok(()) => true,
        Err(e) => matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn listen(name: &str) -> (PathBuf, UnixListener) {
        let path = std::env::temp_dir().join(format!("umoja-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        (path, listener)
    }

    #[test]
    fn a_compositor_that_answers_is_running() {
        let (path, listener) = listen("answers");
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut request = [0u8; 12];
            s.read_exact(&mut request).unwrap();
            assert_eq!(request[..4], 1u32.to_ne_bytes());
            // wl_callback (object 2) done, 12 bytes.
            // The client stops reading after the header and hangs up, so a
            // late write may fail: send it in one piece and don't mind.
            let done: Vec<u8> = [2u32, 12 << 16, 0].iter().flat_map(|w| w.to_ne_bytes()).collect();
            let _ = s.write_all(&done);
        });
        assert!(answers(&path, Duration::from_secs(5)));
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_compositor_that_is_gone_is_not() {
        let (path, listener) = listen("gone");
        drop(listener);
        assert!(!answers(&path, Duration::from_secs(5)));
        let _ = std::fs::remove_file(&path);
        assert!(!answers(&path, Duration::from_secs(5)));
    }

    #[test]
    fn a_compositor_that_hangs_up_is_not() {
        let (path, listener) = listen("hangs-up");
        let server = std::thread::spawn(move || drop(listener.accept().unwrap()));
        assert!(!answers(&path, Duration::from_secs(5)));
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_busy_compositor_is_running() {
        let (path, _listener) = listen("busy");
        assert!(answers(&path, Duration::from_millis(50)));
        let _ = std::fs::remove_file(&path);
    }
}
