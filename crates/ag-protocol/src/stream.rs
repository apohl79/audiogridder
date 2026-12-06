//! Connection abstraction over TCP and (on unix) local domain sockets.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::{Error, ErrorKind, Result};

/// A connected stream. Local mode uses unix domain sockets where available,
/// which avoids the TCP stack when client and server run on the same machine.
#[derive(Debug)]
pub enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Stream {
    pub fn connect_tcp(addr: impl ToSocketAddrs, timeout: Duration) -> Result<Self> {
        let mut last = None;
        for a in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&a, timeout) {
                Ok(s) => {
                    s.set_nodelay(true)?;
                    return Ok(Stream::Tcp(s));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.map(Error::from).unwrap_or_else(|| Error::state("no address to connect to")))
    }

    #[cfg(unix)]
    pub fn connect_unix(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Stream::Unix(std::os::unix::net::UnixStream::connect(path)?))
    }

    pub fn try_clone(&self) -> Result<Self> {
        Ok(match self {
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
            #[cfg(unix)]
            Stream::Unix(s) => Stream::Unix(s.try_clone()?),
        })
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(t),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(t),
        }
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_write_timeout(t),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(t),
        }
    }

    pub fn shutdown(&self) {
        let _ = match self {
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }

    /// Human readable peer description (host:port or "local").
    pub fn peer(&self) -> String {
        match self {
            Stream::Tcp(s) => s.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "?".into()),
            #[cfg(unix)]
            Stream::Unix(_) => "local".into(),
        }
    }

    pub fn peer_host(&self) -> String {
        match self {
            Stream::Tcp(s) => s.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into()),
            #[cfg(unix)]
            Stream::Unix(_) => "localhost".into(),
        }
    }

    fn peek_byte(&self) -> io::Result<usize> {
        let mut b = [0u8; 1];
        match self {
            Stream::Tcp(s) => s.peek(&mut b),
            #[cfg(unix)]
            Stream::Unix(s) => {
                use std::os::unix::io::AsRawFd;
                // UnixStream::peek is unstable, use recv(MSG_PEEK) directly.
                let r = unsafe { libc_recv_peek(s.as_raw_fd(), b.as_mut_ptr()) };
                if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as usize) }
            }
        }
    }

    /// Waits until data is available for reading. Returns `Ok(false)` on
    /// timeout and an error if the peer closed the connection.
    pub fn wait_readable(&self, timeout: Duration) -> Result<bool> {
        self.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        match self.peek_byte() {
            Ok(0) => Err(Error::state("connection closed by peer")),
            Ok(_) => Ok(true),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Reads exactly `buf.len()` bytes. A `timeout` of `None` blocks forever.
    pub fn read_exact_timeout(&mut self, buf: &mut [u8], timeout: Option<Duration>) -> Result<()> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut off = 0;
        while off < buf.len() {
            let slice = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return Err(Error::timeout(format!("read {} of {} bytes", off, buf.len())));
                    }
                    Some((d - now).max(Duration::from_millis(1)))
                }
                None => None,
            };
            self.set_read_timeout(slice)?;
            match self.read(&mut buf[off..]) {
                Ok(0) => return Err(Error::new(ErrorKind::State, "connection closed by peer")),
                Ok(n) => off += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Writes the whole buffer, failing after `timeout`.
    pub fn write_all_timeout(&mut self, buf: &[u8], timeout: Duration) -> Result<()> {
        self.set_write_timeout(Some(timeout))?;
        self.write_all(buf).map_err(Error::from)
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
}

#[cfg(unix)]
unsafe fn libc_recv_peek(fd: i32, buf: *mut u8) -> isize {
    // MSG_PEEK has the same value on Linux, the BSDs and macOS.
    const MSG_PEEK: i32 = 0x2;
    unsafe { recv(fd, buf, 1, MSG_PEEK) }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

/// A listening socket, TCP or local.
pub enum Listener {
    Tcp(std::net::TcpListener),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener, std::path::PathBuf),
}

impl Listener {
    pub fn bind_tcp(host: &str, port: u16) -> io::Result<Self> {
        let host = if host.is_empty() { "0.0.0.0" } else { host };
        let l = std::net::TcpListener::bind((host, port))?;
        l.set_nonblocking(true)?;
        Ok(Listener::Tcp(l))
    }

    #[cfg(unix)]
    pub fn bind_unix(path: impl Into<std::path::PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let _ = std::fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let l = std::os::unix::net::UnixListener::bind(&path)?;
        l.set_nonblocking(true)?;
        Ok(Listener::Unix(l, path))
    }

    pub fn local_port(&self) -> Option<u16> {
        match self {
            Listener::Tcp(l) => l.local_addr().ok().map(|a| a.port()),
            #[cfg(unix)]
            Listener::Unix(..) => None,
        }
    }

    /// Accepts one connection, polling until `timeout` elapsed or `abort`
    /// returns true.
    pub fn accept(&self, timeout: Duration, abort: impl Fn() -> bool) -> Option<Stream> {
        let deadline = Instant::now() + timeout;
        loop {
            let res = match self {
                Listener::Tcp(l) => l.accept().map(|(s, _)| {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_nodelay(true);
                    Stream::Tcp(s)
                }),
                #[cfg(unix)]
                Listener::Unix(l, _) => l.accept().map(|(s, _)| {
                    let _ = s.set_nonblocking(false);
                    Stream::Unix(s)
                }),
            };
            match res {
                Ok(s) => return Some(s),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    log::warn!("accept failed: {e}");
                }
            }
            if abort() || Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Listener::Unix(_, p) = self {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_read_write_and_timeouts() {
        let l = Listener::bind_tcp("127.0.0.1", 0).unwrap();
        let port = l.local_port().unwrap();
        let t = std::thread::spawn(move || {
            let mut s = l.accept(Duration::from_secs(2), || false).unwrap();
            s.write_all_timeout(b"hello", Duration::from_secs(1)).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        let mut c = Stream::connect_tcp(("127.0.0.1", port), Duration::from_secs(1)).unwrap();
        assert!(c.wait_readable(Duration::from_secs(1)).unwrap());
        let mut buf = [0u8; 5];
        c.read_exact_timeout(&mut buf, Some(Duration::from_secs(1))).unwrap();
        assert_eq!(&buf, b"hello");
        let err = c.read_exact_timeout(&mut buf, Some(Duration::from_millis(50))).unwrap_err();
        assert!(err.is_timeout());
        t.join().unwrap();
        // peer is gone now
        let err = c.read_exact_timeout(&mut buf, Some(Duration::from_millis(500))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::State);
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ag-proto-test-{}", std::process::id()));
        let path = dir.join("s.sock");
        let l = Listener::bind_unix(&path).unwrap();
        let p2 = path.clone();
        let t = std::thread::spawn(move || {
            let mut c = Stream::connect_unix(&p2).unwrap();
            c.write_all_timeout(b"x", Duration::from_secs(1)).unwrap();
        });
        let mut s = l.accept(Duration::from_secs(2), || false).unwrap();
        assert!(s.wait_readable(Duration::from_secs(1)).unwrap());
        let mut b = [0u8; 1];
        s.read_exact_timeout(&mut b, Some(Duration::from_secs(1))).unwrap();
        assert_eq!(&b, b"x");
        t.join().unwrap();
        drop(l);
        let _ = std::fs::remove_dir_all(dir);
    }
}
