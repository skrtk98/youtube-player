//! Minimal client for mpv's JSON IPC (`--input-ipc-server`).
//!
//! A background thread connects to the socket (retrying while mpv starts up),
//! subscribes to a few properties and keeps [`MpvState`] up to date. Commands
//! sent before the connection is up are queued and flushed on connect.
//! Writes use a short timeout so a stalled mpv can never block the caller
//! (the UI thread) for long.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MpvState {
    pub connected: bool,
    /// Playback position in seconds.
    pub time_pos: Option<f64>,
    /// Total length in seconds (None for live streams or before loading).
    pub duration: Option<f64>,
    pub paused: bool,
    pub volume: Option<f64>,
    /// True while mpv is still loading/buffering the stream.
    pub buffering: bool,
    /// `reason` of the last `end-file` event: "eof", "quit", "stop", "error", ...
    pub end_reason: Option<String>,
    /// `file_error` of the last `end-file` event, if any.
    pub end_error: Option<String>,
}

const PROPS: [&str; 4] = ["time-pos", "duration", "pause", "volume"];
const SOCKET_PREFIX: &str = "youtube-player-";
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_PENDING: usize = 64;

/// Directory for our sockets: `$XDG_RUNTIME_DIR/youtube-player-<uid>` (or
/// under the temp dir), created 0700. Returns the directory and whether it is
/// verified private to us (only then is stale cleanup allowed).
fn socket_dir() -> (PathBuf, bool) {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    // SAFETY: getuid has no failure modes.
    let uid = unsafe { libc::getuid() };
    let dir = base.join(format!("youtube-player-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    // symlink_metadata: refuse a symlink planted in a shared temp dir.
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() && m.uid() == uid && m.permissions().mode() & 0o077 == 0 => (dir, true),
        _ => (base, false),
    }
}

/// Unique, unguessable socket path for one mpv instance.
pub fn socket_path() -> PathBuf {
    let mut h = RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    socket_dir()
        .0
        .join(format!("{SOCKET_PREFIX}{:016x}.sock", h.finish()))
}

/// Non-blocking liveness probe. `Some(false)` only when nobody listens
/// (ECONNREFUSED); a full backlog (EAGAIN) or any other result counts as alive
/// or unknown, so the socket is kept.
fn socket_is_dead(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed sockaddr_un is valid; we bounds-check the path below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return false;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = *src as libc::c_char;
    }
    // SAFETY: plain syscalls on a fd we own and close.
    unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        );
        if fd < 0 {
            return false;
        }
        let rc = libc::connect(
            fd,
            (&raw const addr).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        let err = std::io::Error::last_os_error().raw_os_error();
        libc::close(fd);
        rc != 0 && err == Some(libc::ECONNREFUSED)
    }
}

/// Remove our sockets that nobody listens on any more (left behind when an
/// instance was killed). Only sockets owned by us in our private directory are
/// considered; liveness is probed without blocking.
pub fn remove_stale_sockets() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let (dir, private) = socket_dir();
    if !private {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // SAFETY: getuid has no failure modes.
    let uid = unsafe { libc::getuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with(SOCKET_PREFIX) && name.ends_with(".sock")) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_socket() && meta.uid() == uid && socket_is_dead(&path) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Write side of the connection, shared between the caller and the IPC thread.
#[derive(Default)]
struct Conn {
    stream: Option<UnixStream>,
    /// Commands issued before the connection was established.
    pending: Vec<Value>,
    /// Set by `Drop`; the IPC thread must not publish a stream after this.
    closed: bool,
}

pub struct MpvIpc {
    path: PathBuf,
    state: Arc<Mutex<MpvState>>,
    conn: Arc<Mutex<Conn>>,
    reader_done: Arc<AtomicBool>,
}

impl MpvIpc {
    /// Start connecting to `path` in the background. `on_change` is called
    /// (from the IPC thread) whenever the state changes, e.g. to request a
    /// UI repaint.
    pub fn connect(path: &Path, on_change: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(MpvState::default()));
        let conn = Arc::new(Mutex::new(Conn::default()));
        let reader_done = Arc::new(AtomicBool::new(false));
        {
            let (path, state, conn, done) = (
                path.to_path_buf(),
                Arc::clone(&state),
                Arc::clone(&conn),
                Arc::clone(&reader_done),
            );
            thread::spawn(move || {
                run(&path, &state, &conn, &on_change);
                done.store(true, Ordering::Release);
                on_change();
            });
        }
        MpvIpc {
            path: path.to_path_buf(),
            state,
            conn,
            reader_done,
        }
    }

    pub fn state(&self) -> MpvState {
        lock(&self.state).clone()
    }

    /// True once the IPC thread has finished (mpv closed the connection, the
    /// connection never came up, or this handle was dropped). After that the
    /// state, including `end_reason`, is final.
    pub fn reader_done(&self) -> bool {
        self.reader_done.load(Ordering::Acquire)
    }

    fn send(&self, command: Value) {
        let mut conn = lock(&self.conn);
        if conn.closed {
            return;
        }
        let msg = json!({ "command": command });
        match conn.stream.as_mut() {
            Some(stream) => {
                // Bounded by WRITE_TIMEOUT. A failed write may have sent part of
                // the line, so the command stream can no longer be trusted:
                // stop sending (the read side keeps tracking events).
                if write_line(stream, &msg).is_err() {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    conn.stream = None;
                    conn.closed = true;
                }
            }
            None => {
                if conn.pending.len() >= MAX_PENDING {
                    conn.pending.remove(0);
                }
                conn.pending.push(msg);
            }
        }
    }

    pub fn set_pause(&self, paused: bool) {
        self.send(json!(["set_property", "pause", paused]));
    }

    pub fn seek_to(&self, seconds: f64) {
        self.send(json!(["seek", seconds.max(0.0), "absolute"]));
    }

    pub fn seek_by(&self, seconds: f64) {
        self.send(json!(["seek", seconds, "relative"]));
    }

    pub fn set_volume(&self, volume: f64) {
        self.send(json!(["set_property", "volume", volume.clamp(0.0, 100.0)]));
    }
}

impl Drop for MpvIpc {
    fn drop(&mut self) {
        let mut conn = lock(&self.conn);
        conn.closed = true;
        conn.pending.clear();
        if let Some(s) = conn.stream.take() {
            // Also unblocks the reader thread (it reads a clone of this socket).
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        drop(conn);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Serialize `msg` and write it as one line with a single `write_all`.
fn write_line(stream: &mut UnixStream, msg: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn run(path: &Path, state: &Mutex<MpvState>, conn: &Mutex<Conn>, on_change: &dyn Fn()) {
    // mpv creates the socket shortly after start; give it up to ~15 s.
    let mut stream = None;
    for _ in 0..150 {
        if lock(conn).closed {
            return;
        }
        if let Ok(s) = UnixStream::connect(path) {
            stream = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let Some(stream) = stream else { return };
    let Ok(mut w) = stream.try_clone() else {
        return;
    };
    let _ = w.set_write_timeout(Some(WRITE_TIMEOUT));
    {
        // Publish under the lock: either Drop already ran (then we shut the
        // socket down ourselves) or it will see and shut down this stream.
        let mut c = lock(conn);
        if c.closed {
            let _ = w.shutdown(std::net::Shutdown::Both);
            return;
        }
        let observe = PROPS
            .iter()
            .enumerate()
            .map(|(i, prop)| json!({ "command": ["observe_property", i + 1, prop] }));
        let pending = std::mem::take(&mut c.pending);
        for msg in observe.chain(pending) {
            if write_line(&mut w, &msg).is_err() {
                return;
            }
        }
        c.stream = Some(w);
    }
    {
        let mut s = lock(state);
        s.connected = true;
        s.buffering = true;
    }
    on_change();

    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if apply_event(&mut lock(state), &msg) {
            on_change();
        }
    }
    lock(state).connected = false;
}

/// Apply one IPC message to `state`. Returns true if it changed anything.
pub fn apply_event(state: &mut MpvState, msg: &Value) -> bool {
    let before = state.clone();
    match msg.get("event").and_then(Value::as_str) {
        Some("property-change") => {
            let data = msg.get("data");
            match msg.get("name").and_then(Value::as_str) {
                Some("time-pos") => {
                    state.time_pos = data.and_then(Value::as_f64);
                    if state.time_pos.is_some() {
                        state.buffering = false;
                    }
                }
                Some("duration") => state.duration = data.and_then(Value::as_f64),
                Some("pause") => state.paused = data.and_then(Value::as_bool).unwrap_or(false),
                Some("volume") => state.volume = data.and_then(Value::as_f64),
                _ => {}
            }
        }
        Some("start-file") => state.buffering = true,
        Some("playback-restart") => state.buffering = false,
        Some("end-file") => {
            state.end_reason = msg.get("reason").and_then(Value::as_str).map(String::from);
            state.end_error = msg
                .get("file_error")
                .and_then(Value::as_str)
                .map(String::from);
        }
        _ => {}
    }
    *state != before
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "condition not met in time");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn read_json(reader: &mut impl BufRead) -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn applies_events() {
        let mut s = MpvState::default();
        let ev = |name: &str, data: Value| json!({"event": "property-change", "id": 1, "name": name, "data": data});
        assert!(apply_event(&mut s, &ev("duration", json!(149.5))));
        assert!(apply_event(&mut s, &ev("time-pos", json!(12.25))));
        assert!(apply_event(&mut s, &ev("pause", json!(true))));
        assert!(apply_event(&mut s, &ev("volume", json!(80.0))));
        assert_eq!(s.duration, Some(149.5));
        assert_eq!(s.time_pos, Some(12.25));
        assert!(s.paused);
        assert_eq!(s.volume, Some(80.0));
        assert!(!apply_event(&mut s, &ev("pause", json!(true))));
        assert!(!apply_event(
            &mut s,
            &json!({"error": "success", "data": null})
        ));
        assert!(apply_event(&mut s, &ev("time-pos", Value::Null)));
        assert_eq!(s.time_pos, None);
        assert!(apply_event(
            &mut s,
            &json!({"event": "end-file", "reason": "error", "file_error": "loading failed"})
        ));
        assert_eq!(s.end_reason.as_deref(), Some("error"));
        assert_eq!(s.end_error.as_deref(), Some("loading failed"));
    }

    #[test]
    fn queues_commands_until_connected_then_tracks_end_file() {
        let path = socket_path();
        let ipc = MpvIpc::connect(&path, || {});
        // Issued before mpv (the listener) exists: must not be lost.
        ipc.set_volume(0.0);
        let listener = UnixListener::bind(&path).unwrap();
        let (mut conn, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        for _ in 0..PROPS.len() {
            let v = read_json(&mut reader);
            assert_eq!(v["command"][0], "observe_property");
        }
        assert_eq!(
            read_json(&mut reader),
            json!({"command": ["set_property", "volume", 0.0]})
        );
        wait_until(|| ipc.state().connected);
        ipc.set_pause(true);
        assert_eq!(
            read_json(&mut reader),
            json!({"command": ["set_property", "pause", true]})
        );
        writeln!(conn, r#"{{"event":"end-file","reason":"quit"}}"#).unwrap();
        drop(conn); // mpv exits
        drop(reader);
        wait_until(|| ipc.reader_done());
        assert_eq!(ipc.state().end_reason.as_deref(), Some("quit"));
        assert!(!ipc.state().connected);
        drop(ipc);
        assert!(!path.exists(), "socket file should be removed");
    }

    #[test]
    fn drop_unblocks_reader_when_peer_is_silent() {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let ipc = MpvIpc::connect(&path, || {});
        let (_conn, _) = listener.accept().unwrap(); // keep open, never write
        wait_until(|| ipc.state().connected);
        let done = Arc::clone(&ipc.reader_done);
        drop(ipc);
        wait_until(|| done.load(Ordering::Acquire));
    }

    #[test]
    fn drop_before_connect_stops_thread() {
        let path = socket_path();
        let ipc = MpvIpc::connect(&path, || {});
        let done = Arc::clone(&ipc.reader_done);
        drop(ipc);
        wait_until(|| done.load(Ordering::Acquire));
    }

    #[test]
    fn stale_socket_cleanup_keeps_live_ones() {
        let live = socket_path();
        let _listener = UnixListener::bind(&live).unwrap();
        let stale = socket_path();
        drop(UnixListener::bind(&stale).unwrap()); // file stays, nobody listens
        assert!(stale.exists());
        remove_stale_sockets();
        assert!(live.exists(), "live socket must be kept");
        assert!(!stale.exists(), "stale socket must be removed");
        let _ = std::fs::remove_file(&live);
    }

    #[test]
    fn cleanup_ignores_non_sockets_and_does_not_block() {
        let (dir, private) = socket_dir();
        assert!(private);
        // A regular file and a symlink with our naming must survive.
        let file = dir.join(format!("{SOCKET_PREFIX}regular-test.sock"));
        std::fs::write(&file, b"x").unwrap();
        let link = dir.join(format!("{SOCKET_PREFIX}link-test.sock"));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&file, &link).unwrap();
        // A live listener whose backlog is full must not block cleanup.
        let busy = socket_path();
        let listener = tiny_backlog_listener(&busy);
        let mut fillers = Vec::new();
        loop {
            let (fd, err) = nb_connect(&busy);
            if err.is_none() {
                fillers.push(fd);
                assert!(fillers.len() < 4096, "backlog never filled");
                continue;
            }
            // SAFETY: closing a fd we opened.
            unsafe { libc::close(fd) };
            assert_eq!(err, Some(libc::EAGAIN));
            break;
        }
        let start = Instant::now();
        remove_stale_sockets();
        assert!(start.elapsed() < Duration::from_secs(2), "cleanup blocked");
        assert!(file.exists() && link.exists() && busy.exists());
        // SAFETY: closing fds we opened.
        unsafe { libc::close(listener) };
        for fd in fillers {
            // SAFETY: closing fds we opened.
            unsafe { libc::close(fd) };
        }
        for p in [&file, &link, &busy] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// A listening socket with backlog 0 (std uses SOMAXCONN), never accepting.
    fn tiny_backlog_listener(path: &Path) -> libc::c_int {
        let (fd, addr) = unix_socket(path, 0);
        // SAFETY: test helper; plain syscalls on our fd.
        unsafe {
            assert_eq!(
                libc::bind(
                    fd,
                    (&raw const addr).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                ),
                0
            );
            assert_eq!(libc::listen(fd, 0), 0);
        }
        fd
    }

    fn unix_socket(path: &Path, flags: libc::c_int) -> (libc::c_int, libc::sockaddr_un) {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: test helper; zeroed sockaddr_un is valid, path fits.
        unsafe {
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (d, s) in addr.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
                *d = *s as libc::c_char;
            }
            (
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | flags, 0),
                addr,
            )
        }
    }

    /// Non-blocking connect; returns the fd and the errno if it failed.
    fn nb_connect(path: &Path) -> (libc::c_int, Option<i32>) {
        let (fd, addr) = unix_socket(path, libc::SOCK_NONBLOCK);
        // SAFETY: test helper; plain syscall on our fd.
        let rc = unsafe {
            libc::connect(
                fd,
                (&raw const addr).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        let err = (rc != 0).then(|| std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        (fd, err)
    }

    #[test]
    fn socket_paths_are_unique() {
        assert_ne!(socket_path(), socket_path());
    }
}
