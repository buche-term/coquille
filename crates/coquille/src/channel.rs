//! buche's channel, as the shell and its companion tools speak on it: JSON lines, both ways, on
//! the fd $BUCHE_FD names (3: a socket). The first line a process writes is its ack (see
//! `ack`); what follows is the protocol (see router.rs, and buche's docs/protocol.md).

use std::os::fd::RawFd;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::util::merged;

/// The protocol version spoken on the channel.
pub const PROTOCOL: i64 = 1;

/// This process's channel, if it has one: the fd $BUCHE_FD names, if open; or fd 3 if $BUCHE_FD is
/// unset and fd 3 is a socket (outside of buche, the variable may be inherited without the fd).
pub fn buche_fd() -> Option<RawFd> {
    let open = |fd: RawFd| {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
    };
    match std::env::var("BUCHE_FD") {
        Ok(v) => {
            let fd = v.parse().ok()?;
            open(fd).map(|_| fd)
        }
        Err(_) => open(3)
            .filter(|st| st.st_mode & libc::S_IFMT == libc::S_IFSOCK)
            .map(|_| 3),
    }
}

/// A process's ack (the first line it writes on its channel): the protocol, its pid, and how it
/// takes part (`fields`: `feedback_down`, `reads`...; null for the defaults).
pub fn ack(fields: Value) -> Value {
    merged(json!({ "protocol": PROTOCOL, "pid": std::process::id() }), fields)
}

/// This process's channel, its ack (with `fields`: see `ack`) written; None outside of buche.
pub fn claim(fields: Value) -> Option<RawFd> {
    let fd = buche_fd()?;
    write_line(fd, &ack(fields).to_string());
    Some(fd)
}

/// Wait until `fd` is ready for `events` (POLLIN, POLLOUT...).
pub fn wait_fd(fd: RawFd, events: libc::c_short) {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    unsafe { libc::poll(&mut pfd, 1, -1) };
}

/// Write all of `data` on a file descriptor (which may be non-blocking). A
/// write that fails (but for EAGAIN or EINTR) drops what is left.
pub fn write_all(fd: RawFd, data: &[u8]) {
    let mut written = 0;
    while written < data.len() {
        let n = unsafe { libc::write(fd, data[written..].as_ptr().cast(), data.len() - written) };
        if n > 0 {
            written += n as usize;
            continue;
        }
        if n == 0 {
            return;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::EINTR) => wait_fd(fd, libc::POLLOUT),
            _ => return,
        }
    }
}

/// Write one line on a file descriptor (see write_all): `line`, without its
/// trailing newlines, then one.
pub fn write_line(fd: RawFd, line: &str) {
    let mut data = line.trim_end_matches('\n').as_bytes().to_vec();
    data.push(b'\n');
    write_all(fd, &data);
}

/// Hand each JSON line of `input` to `handle`, in order, until its end, or
/// until `handle` says to stop (false). Lines that aren't JSON are skipped.
pub async fn json_lines<F, Fut>(input: impl AsyncRead + Unpin, mut handle: F)
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = bool>,
{
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if let Ok(value) = serde_json::from_slice::<Value>(&line)
                    && !handle(value).await
                {
                    return;
                }
            }
        }
    }
}
