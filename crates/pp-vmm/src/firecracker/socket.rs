use pp_guest::{Reply, Request};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    mem,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    ptr,
    time::Duration,
};

pub fn api(socket: &Path, uid: u32, method: &str, path: &str, body: Value) -> io::Result<Value> {
    let mut socket = connect(socket, uid, Duration::from_secs(30))?;
    let body = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(&body)?
    };
    write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n")?;
    if !body.is_empty() {
        write!(
            socket,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        )?;
    }
    socket.write_all(b"\r\n")?;
    socket.write_all(&body)?;
    let mut reader = BufReader::new(socket);
    let status = line(&mut reader)?;
    let code = status
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other("invalid Firecracker HTTP response"))?;
    let mut length = 0;
    loop {
        let value = line(&mut reader)?;
        if value == "\r\n" {
            break;
        }
        if let Some((name, value)) = value.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|length| *length <= 64 * 1024)
                .ok_or_else(|| io::Error::other("invalid Firecracker response length"))?;
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    if !(200..300).contains(&code) {
        return Err(io::Error::other(format!(
            "Firecracker {method} {path} returned {code}: {}",
            String::from_utf8_lossy(&bytes)
        )));
    }
    if bytes.is_empty() {
        Ok(Value::Null)
    } else {
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub fn guest(socket: &Path, uid: u32, request: Request, timeout: Duration) -> io::Result<Reply> {
    let mut stream = connect(socket, uid, timeout)?;
    // Firecracker parses the CONNECT line from a nonblocking socket as soon as it is readable.
    stream.write_all(format!("CONNECT {}\n", pp_guest::PORT).as_bytes())?;
    let mut reader = BufReader::new(stream);
    if !line(&mut reader)?.starts_with("OK ") {
        return Err(io::Error::other(
            "Firecracker rejected the guest vsock connection",
        ));
    }
    pp_guest::write_frame(reader.get_mut(), &request)?;
    pp_guest::read_frame(&mut reader)
}

fn connect(path: &Path, uid: u32, timeout: Duration) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    // A mutable socket directory in the jail must never redirect requests to a host service.
    let mut credentials: libc::ucred = unsafe { mem::zeroed() };
    let mut length = mem::size_of_val(&credentials) as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            ptr::from_mut(&mut credentials).cast(),
            &mut length,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if credentials.uid != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Firecracker socket owner",
        ));
    }
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

fn line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    reader.take(8192).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated Firecracker socket response",
        ));
    }
    Ok(line)
}
