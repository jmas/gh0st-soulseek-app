//! The link between the app and its network helper.
//!
//! One message per packet, fields split by tabs, exactly like the Gh0st
//! shell link. A field that may hold a tab, a newline or `%` is passed
//! through [`esc`] and read back with [`unesc`]. The SDK's `Sidecar` gives
//! both ends a `SOCK_SEQPACKET` pair on Linux and a datagram pair on hosts,
//! so a message keeps its boundaries.
//!
//! No dependencies: the helper links the Soulseek library, the app links the
//! SDK, and this module is the only code they share.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// The longest message either side sends. Linux carries 8 KiB; a host
/// caps a datagram at 2 KiB, and every message here is far shorter.
#[cfg(target_os = "linux")]
pub const MAX: usize = 8192;
#[cfg(not(target_os = "linux"))]
pub const MAX: usize = 2048;

/// What one read found on the link.
pub enum Recv {
    /// One whole message, its fields split.
    Message(Vec<String>),
    /// Nothing waits right now.
    Empty,
    /// The other end hung up.
    Closed,
}

/// Sends one message, never blocking and never raising SIGPIPE.
///
/// False when it did not go: the other end is gone or not reading, or the
/// message is longer than [`MAX`]. A long message is never cut.
#[must_use]
pub fn send(fd: RawFd, fields: &[&str]) -> bool {
    let msg = fields.join("\t");
    if msg.len() > MAX {
        return false;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    // SAFETY: `msg` is a live buffer of the length given; `fd` is the
    // caller's link end, open for the call.
    unsafe { libc::send(fd, msg.as_ptr().cast(), msg.len(), flags) >= 0 }
}

/// Reads one message, if one waits.
pub fn recv(fd: RawFd) -> Recv {
    let mut buf = [0u8; MAX];
    // SAFETY: receives into a stack buffer of its own length from the
    // caller's link end.
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
    if n == 0 {
        return Recv::Closed;
    }
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Recv::Empty,
            _ => Recv::Closed,
        };
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]);
    Recv::Message(text.split('\t').map(str::to_string).collect())
}

/// A field as one line: `%` and control bytes are `%XX`, so a tab or a
/// newline inside a path or a query survives. UTF-8 is kept as it is.
#[must_use]
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("%{:02X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// The text an [`esc`] field holds. Bytes that are not UTF-8 are replaced.
#[must_use]
pub fn unesc(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A fresh pair of link ends, for tests and for anything that wants the
/// framing without the SDK's sidecar. Both close on exec.
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    let mut made = false;
    // As the SDK's sidecar does: SEQPACKET where the system has it, so a
    // peer close reads as a close; a datagram pair where it does not.
    for ty in [libc::SOCK_SEQPACKET, libc::SOCK_DGRAM] {
        // SAFETY: socketpair fills a two-int array.
        if unsafe { libc::socketpair(libc::AF_UNIX, ty, 0, fds.as_mut_ptr()) } == 0 {
            made = true;
            break;
        }
    }
    if !made {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both fds are fresh and owned from here.
    let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&a, &b] {
        // SAFETY: fcntl on an fd we own.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_survives_tabs_newlines_and_percent() {
        let odd = "a\tb\nc%2F\rd";
        assert_eq!(unesc(&esc(odd)), odd);
        assert!(!esc(odd).contains('\t'));
        assert!(!esc(odd).contains('\n'));
    }

    #[test]
    fn a_message_keeps_its_fields() {
        let (a, b) = pair().unwrap();
        assert!(send(a.as_raw_fd(), &["hit", "user", "512", "a b"]));
        match recv(b.as_raw_fd()) {
            Recv::Message(m) => assert_eq!(m, ["hit", "user", "512", "a b"]),
            _ => panic!("no message"),
        }
    }

    #[test]
    fn empty_is_not_closed() {
        let (a, b) = pair().unwrap();
        assert!(matches!(recv(a.as_raw_fd()), Recv::Empty));
        drop(b);
        // The close reaches the other end asynchronously: on Linux a
        // datagram socket can answer EAGAIN once before it reads as hung
        // up. Poll the link the way the helper's loop does.
        for _ in 0..100 {
            if matches!(recv(a.as_raw_fd()), Recv::Closed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the peer closed but the link never read as closed");
    }
}
