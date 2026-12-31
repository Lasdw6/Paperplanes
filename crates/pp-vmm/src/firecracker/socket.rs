use crate::{CreateCheck, CreatePhase, VmmError, create_clock_us, record_exec_phase};
use pp_guest::{Reply, Request};
use serde_json::Value;
use std::{
    ffi::{CStr, CString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    mem,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    ptr,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub struct GuestReady {
    listener: UnixListener,
    directory: File,
    name: CString,
}

impl GuestReady {
    pub fn bind(root: &Path, uid: u32) -> io::Result<Self> {
        let name = CString::new(format!("guest.sock_{}", pp_guest::READY_PORT))?;
        let dir = open_directory(root)?;
        let metadata = dir.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "readiness socket staging directory is writable by the jail",
            ));
        }
        let run = open_child_directory(&dir, c"run")?;
        let staging = fd_path(&dir).join(".guest-ready");
        unlink_at(&dir, c".guest-ready")?;
        // Use the trusted directory for metadata changes, then publish the socket
        // by renaming it. A jail-owned entry at the destination is replaced as-is.
        let listener = UnixListener::bind(&staging)?;
        let publish = (|| -> io::Result<()> {
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o600))?;
            chown(&staging, Some(uid), None)?;
            listener.set_nonblocking(true)?;
            if unsafe {
                libc::renameat(
                    dir.as_raw_fd(),
                    c".guest-ready".as_ptr(),
                    run.as_raw_fd(),
                    name.as_ptr(),
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        if let Err(error) = publish {
            let _ = unlink_at(&dir, c".guest-ready");
            return Err(error);
        }
        Ok(Self {
            listener,
            directory: run,
            name,
        })
    }

    pub fn wait(&self, pidfd: &OwnedFd, uid: u32, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut fds = [
            libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "guest ready notification timed out",
                ));
            }
            let ms = remaining.as_millis().max(1).try_into().unwrap_or(i32::MAX);
            let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
                continue;
            }
            if fds[1].revents != 0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            if fds[0].revents != 0 {
                let (stream, _) = self.listener.accept()?;
                return ensure_peer(&stream, uid);
            }
        }
    }
}

impl Drop for GuestReady {
    fn drop(&mut self) {
        let _ = unlink_at(&self.directory, &self.name);
    }
}

fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

pub(super) fn open_directory(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

pub(super) fn open_child_directory(dir: &File, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn unlink_at(dir: &File, name: &CStr) -> io::Result<()> {
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    Ok(())
}

pub fn api(
    socket: &Path,
    uid: u32,
    method: &str,
    path: &str,
    body: Value,
    check: CreateCheck<'_>,
    timeout: Duration,
) -> io::Result<Value> {
    let mut socket = connect(socket, uid, check.io_timeout(timeout)?)?;
    let body = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(&body)?
    };
    let mut request = Vec::with_capacity(128 + body.len());
    write!(request, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n")?;
    if !body.is_empty() {
        write!(
            request,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        )?;
    }
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(&body);
    write_api_request(&mut socket, &request, check)?;
    read_api_response(&mut socket, method, path)
}

fn read_api_response(socket: &mut DeadlineStream, method: &str, path: &str) -> io::Result<Value> {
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
        // Firecracker represents snapshot write failures as a textual fault,
        // including the underlying Rust I/O error and its errno.
        if method == "PUT"
            && path == "/snapshot/create"
            && let Ok(fault) = serde_json::from_slice::<Value>(&bytes)
            && let Some(message) = fault["fault_message"].as_str()
        {
            for error in [libc::ENOSPC, libc::EDQUOT] {
                if message.contains(&io::Error::from_raw_os_error(error).to_string()) {
                    return Err(io::Error::from_raw_os_error(error));
                }
            }
        }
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

pub(super) fn vm_state(response: Value) -> io::Result<String> {
    response["state"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("Firecracker did not report its VM state"))
}

fn write_api_request(
    socket: &mut impl Write,
    request: &[u8],
    check: CreateCheck<'_>,
) -> io::Result<()> {
    check.check().map_err(io::Error::other)?;
    let written = socket.write_all(request);
    check.check().map_err(io::Error::other)?;
    written
}

pub(super) enum GuestTiming<'a> {
    Exec(Uuid),
    CloneInit(Uuid, &'a mut bool),
}

/// How many more start requests to stall before their first byte, by guest socket.
#[cfg(test)]
pub(super) static START_REQUEST_STALLS: std::sync::Mutex<Vec<(PathBuf, usize)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn stall_start_request(socket: &Path) {
    let stall = START_REQUEST_STALLS
        .lock()
        .unwrap()
        .iter_mut()
        .find(|(path, left)| path == socket && *left > 0)
        .map(|(_, left)| *left -= 1);
    if stall.is_some() {
        // One attempt has 250 ms.
        std::thread::sleep(Duration::from_millis(300));
    }
}

pub fn guest<T: serde::de::DeserializeOwned>(
    socket: &Path,
    uid: u32,
    request: Request,
    timeout: Duration,
    mut timing: Option<GuestTiming<'_>>,
) -> io::Result<T> {
    let started = Instant::now();
    let mut stage = "unix_connect";
    let reply = (|| {
        let mut stream = connect(socket, uid, timeout)?;
        stage = "vsock_handshake";
        // Firecracker parses the CONNECT line from a nonblocking socket as soon as it is readable.
        stream.write_all(format!("CONNECT {}\n", pp_guest::PORT).as_bytes())?;
        let mut reader = BufReader::new(stream);
        let response = line(&mut reader).map_err(|error| {
            io::Error::new(error.kind(), format!("Firecracker vsock CONNECT: {error}"))
        })?;
        if !response.starts_with("OK ") {
            return Err(io::Error::other(
                "Firecracker rejected the guest vsock connection",
            ));
        }
        match &mut timing {
            Some(GuestTiming::Exec(id)) => {
                record_exec_phase(*id, "vsock_connect", started.elapsed())
            }
            Some(GuestTiming::CloneInit(id, request_started)) => {
                CreatePhase::record(*id, "clone_vsock_connect", started.elapsed());
                **request_started = true;
                #[cfg(test)]
                stall_start_request(socket);
            }
            None => {}
        }
        stage = "request_write";
        pp_guest::write_frame(reader.get_mut(), &request)?;
        stage = "reply_read";
        pp_guest::read_frame(&mut reader)
    })();
    match timing {
        Some(GuestTiming::Exec(id)) => record_exec_phase(id, "rpc_total", started.elapsed()),
        Some(GuestTiming::CloneInit(id, _)) if let Err(error) = &reply => {
            tracing::debug!(
                target: "pp_create", sandbox = %id, stage, %error,
                elapsed_us = started.elapsed().as_micros(), "clone initialization transport failed"
            );
            return Err(io::Error::new(
                error.kind(),
                format!("clone vsock {stage}: {error}"),
            ));
        }
        _ => {}
    }
    reply
}

pub(super) async fn guest_async(
    socket: &Path,
    uid: u32,
    request: Request,
    timeout: Duration,
    deadline_us: u64,
    exec: Option<Uuid>,
) -> Result<io::Result<Reply>, VmmError> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let started = Instant::now();
    let remaining = Duration::from_micros(deadline_us.saturating_sub(create_clock_us()));
    if remaining.is_zero() {
        return Err(VmmError::GuestQueueTimeout);
    }
    let mut frame = Vec::new();
    if let Err(error) = pp_guest::write_frame(&mut frame, &request) {
        return Ok(Err(error));
    }
    let connection = tokio::time::timeout(remaining.min(Duration::from_secs(5)), async {
        let mut stream = tokio::net::UnixStream::connect(socket).await?;
        if stream.peer_cred()?.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected Firecracker socket owner",
            ));
        }
        stream
            .write_all(format!("CONNECT {}\n", pp_guest::PORT).as_bytes())
            .await?;
        let mut reader = BufReader::new(stream);
        let mut answer = Vec::new();
        (&mut reader)
            .take(8192)
            .read_until(b'\n', &mut answer)
            .await?;
        if !answer.starts_with(b"OK ") || !answer.ends_with(b"\n") {
            return Err(io::Error::other(
                "Firecracker rejected the guest vsock connection",
            ));
        }
        Ok(reader)
    })
    .await;
    if create_clock_us() >= deadline_us {
        return Err(VmmError::GuestQueueTimeout);
    }
    let mut reader = match connection {
        Ok(Ok(reader)) => reader,
        Ok(Err(error)) => return Ok(Err(error)),
        Err(_) => return Ok(Err(io::ErrorKind::TimedOut.into())),
    };
    if let Some(id) = exec {
        record_exec_phase(id, "vsock_connect", started.elapsed());
    }

    let sent = match start_guest_frame(
        reader.get_ref(),
        &frame,
        deadline_us,
        timeout.saturating_sub(started.elapsed()),
    )
    .await?
    {
        Ok(sent) => sent,
        Err(error) => return Ok(Err(error)),
    };
    // From the first byte onward a transport failure is ambiguous. Token
    // expiry does not constrain the response to an already dispatched frame.
    let reply = tokio::time::timeout(timeout.saturating_sub(started.elapsed()), async {
        reader.get_mut().write_all(&frame[sent..]).await?;
        drop(frame);
        let length = reader.read_u32().await? as usize;
        if length > pp_guest::MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "guest frame exceeds limit",
            ));
        }
        let mut response = vec![0; length];
        reader.read_exact(&mut response).await?;
        Ok(serde_json::from_slice(&response)?)
    })
    .await
    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
    if let Some(id) = exec {
        record_exec_phase(id, "rpc_total", started.elapsed());
    }
    Ok(reply)
}

// Readiness can stall after the handshake. Check the deadline in the same
// poll as the first write, after the socket reports it can accept data.
async fn start_guest_frame(
    stream: &tokio::net::UnixStream,
    frame: &[u8],
    deadline_us: u64,
    timeout: Duration,
) -> Result<io::Result<usize>, VmmError> {
    let remaining = Duration::from_micros(deadline_us.saturating_sub(create_clock_us()));
    let first_write = tokio::time::timeout(remaining.min(timeout), async {
        loop {
            stream.writable().await?;
            if create_clock_us() >= deadline_us {
                return Ok(None);
            }
            match stream.try_write(frame) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result.map(Some),
            }
        }
    })
    .await;
    match first_write {
        Ok(Ok(Some(0))) => Ok(Err(io::ErrorKind::WriteZero.into())),
        Ok(Ok(Some(sent))) => Ok(Ok(sent)),
        Ok(Err(error)) => Ok(Err(error)),
        Ok(Ok(None)) => Err(VmmError::GuestQueueTimeout),
        Err(_) if create_clock_us() >= deadline_us => Err(VmmError::GuestQueueTimeout),
        Err(_) => Ok(Err(io::ErrorKind::TimedOut.into())),
    }
}

fn connect(path: &Path, uid: u32, timeout: Duration) -> io::Result<DeadlineStream> {
    let deadline = Instant::now() + timeout;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    let stream = UnixStream::from(OwnedFd::from(socket));
    // A mutable socket directory in the jail must never redirect requests to a host service.
    ensure_peer(&stream, uid)?;
    stream.set_nonblocking(false)?;
    Ok(DeadlineStream { stream, deadline })
}

pub(super) fn peer_credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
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
    Ok(credentials)
}

fn ensure_peer(stream: &UnixStream, uid: u32) -> io::Result<()> {
    let credentials = peer_credentials(stream)?;
    if credentials.uid != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Firecracker socket owner",
        ));
    }
    Ok(())
}

struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
}

// A Firecracker that saves a snapshot accepts connections but answers later.
pub(super) const BUSY: &str = "Busy";

pub(super) struct FirecrackerPeer {
    pub pid: u32,
    pub pidfd: OwnedFd,
    pub state: String,
}

impl FirecrackerPeer {
    pub(super) fn network_namespace(&self) -> io::Result<File> {
        pinned_network_namespace(self.pid, &self.pidfd)
    }

    pub(super) fn into_pidfd(self) -> OwnedFd {
        self.pidfd
    }
}

#[cfg(target_os = "linux")]
const SO_PEERPIDFD: libc::c_int = 77;

fn peer_pidfd(stream: &UnixStream) -> Option<OwnedFd> {
    let mut pidfd: libc::c_int = -1;
    let mut length = mem::size_of_val(&pidfd) as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            ptr::from_mut(&mut pidfd).cast(),
            &mut length,
        )
    } < 0
        || pidfd < 0
    {
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(pidfd) })
}

pub(super) fn probe_firecracker_peer(
    path: &Path,
    uid: u32,
    timeout: Duration,
    may_be_busy: bool,
) -> io::Result<FirecrackerPeer> {
    let mut stream = connect(path, uid, timeout)?;
    let credentials = peer_credentials(&stream.stream)?;
    if credentials.uid != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Firecracker socket owner",
        ));
    }
    let pid = u32::try_from(credentials.pid).map_err(io::Error::other)?;
    let pidfd = if let Some(pidfd) = peer_pidfd(&stream.stream) {
        pidfd
    } else {
        open_pidfd(pid)?
    };
    if !pidfd_alive(&pidfd) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Firecracker process exited before reattach",
        ));
    }
    // Firecracker reports InstanceInfo.state at GET /. /vm is PATCH-only.
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let state = write_api_request(&mut stream, request, CreateCheck::default())
        .and_then(|()| read_api_response(&mut stream, "GET", "/"))
        .and_then(vm_state);
    let state = match state {
        Err(error)
            if may_be_busy
                && matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
        {
            BUSY.into()
        }
        state => state?,
    };
    if !pidfd_alive(&pidfd) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Firecracker process exited during reattach probe",
        ));
    }
    Ok(FirecrackerPeer { pid, pidfd, state })
}

// The caller restricts candidates to the root-owned VM cgroup. No API
// handshake is needed to verify the isolated namespace's early guard.
pub(super) fn startup_peer_namespace(pid: u32, uid: u32) -> io::Result<File> {
    let pidfd = open_pidfd(pid)?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let effective_uid = status.lines().find_map(|line| {
        line.strip_prefix("Uid:")?
            .split_whitespace()
            .nth(1)?
            .parse::<u32>()
            .ok()
    });
    if comm.trim() != "firecracker" || effective_uid != Some(uid) {
        return Err(io::Error::other("unexpected VM cgroup process"));
    }
    pinned_network_namespace(pid, &pidfd)
}

fn pinned_network_namespace(pid: u32, pidfd: &OwnedFd) -> io::Result<File> {
    let namespace = File::open(format!("/proc/{pid}/ns/net"))?;
    // A recycled numeric PID must never supply the namespace of a survivor.
    if !pidfd_alive(pidfd) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Firecracker exited while opening its network namespace",
        ));
    }
    Ok(namespace)
}

fn open_pidfd(pid: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn pidfd_alive(pidfd: &OwnedFd) -> bool {
    let mut descriptor = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    match unsafe { libc::poll(&mut descriptor, 1, 0) } {
        -1 => false,
        0 => true,
        _ => false,
    }
}

#[allow(dead_code)]
pub(super) fn firecracker_peer_pid(path: &Path, uid: u32, timeout: Duration) -> io::Result<u32> {
    Ok(probe_firecracker_peer(path, uid, timeout, false)?.pid)
}

impl DeadlineStream {
    fn remaining(&self) -> io::Result<Option<Duration>> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        Ok(Some(remaining))
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.remaining()?)?;
        self.stream.read(buffer).map_err(normalize_timeout)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.remaining()?)?;
        self.stream.write(buffer).map_err(normalize_timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn normalize_timeout(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        io::Error::from(io::ErrorKind::TimedOut)
    } else {
        error
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::{
            fs::{FileTypeExt, symlink},
            net::UnixListener,
        },
        thread,
    };

    #[test]
    fn snapshot_create_distinguishes_disk_full_from_a_truncated_response() {
        let parse = |path, wire: &[u8]| {
            let (client, mut server) = UnixStream::pair().unwrap();
            server.write_all(wire).unwrap();
            drop(server);
            let mut client = DeadlineStream {
                stream: client,
                deadline: Instant::now() + Duration::from_secs(1),
            };
            read_api_response(&mut client, "PUT", path).unwrap_err()
        };
        let payload = serde_json::json!({"fault_message":
            "Cannot create snapshot: No space left on device (os error 28)"});
        let wire = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.to_string().len(),
        );
        assert_eq!(
            parse("/snapshot/create", wire.as_bytes()).raw_os_error(),
            Some(libc::ENOSPC)
        );
        assert_eq!(
            parse("/snapshot/load", wire.as_bytes()).kind(),
            io::ErrorKind::Other
        );
        assert_eq!(
            parse("/snapshot/create", b"HTTP/1.1 204 No").kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn readiness_socket_replaces_a_symlink_without_touching_its_target() {
        let jail = tempfile::tempdir().unwrap();
        let run = jail.path().join("run");
        fs::create_dir(&run).unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let sentinel = outside.path();
        fs::set_permissions(sentinel, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::metadata(sentinel).unwrap();
        let socket = run.join(format!("guest.sock_{}", pp_guest::READY_PORT));
        symlink(sentinel, &socket).unwrap();

        let ready = GuestReady::bind(jail.path(), unsafe { libc::geteuid() }).unwrap();
        let peer = UnixStream::connect(&socket).unwrap();
        let (accepted, _) = ready.listener.accept().unwrap();
        ensure_peer(&accepted, unsafe { libc::geteuid() }).unwrap();
        drop(peer);
        assert!(
            fs::symlink_metadata(&socket)
                .unwrap()
                .file_type()
                .is_socket()
        );
        let after = fs::metadata(sentinel).unwrap();
        assert_eq!(
            (before.ino(), before.uid(), before.mode()),
            (after.ino(), after.uid(), after.mode())
        );
        drop(ready);
        assert!(!socket.exists());
        assert!(!jail.path().join(".guest-ready").exists());
    }

    #[test]
    fn readiness_socket_rejects_a_symlinked_socket_directory() {
        let jail = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), jail.path().join("run")).unwrap();
        assert!(GuestReady::bind(jail.path(), unsafe { libc::geteuid() }).is_err());
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn readiness_cleanup_uses_the_original_directory_even_if_its_path_changes() {
        let jail = tempfile::tempdir().unwrap();
        let run = jail.path().join("run");
        let moved = jail.path().join("moved");
        let name = format!("guest.sock_{}", pp_guest::READY_PORT);
        fs::create_dir(&run).unwrap();
        let ready = GuestReady::bind(jail.path(), unsafe { libc::geteuid() }).unwrap();
        fs::rename(&run, &moved).unwrap();
        fs::create_dir(&run).unwrap();
        fs::write(run.join(&name), b"replacement").unwrap();
        drop(ready);
        assert!(!moved.join(&name).exists());
        assert_eq!(fs::read(run.join(&name)).unwrap(), b"replacement");
    }

    #[test]
    fn expired_firecracker_launch_writes_no_request() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("api.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        for (method, endpoint, request) in [
            (
                "PUT",
                "/actions",
                serde_json::json!({"action_type": "InstanceStart"}),
            ),
            ("PATCH", "/vm", serde_json::json!({"state": "Resumed"})),
        ] {
            let error = api(
                &path,
                unsafe { libc::geteuid() },
                method,
                endpoint,
                request,
                CreateCheck::new(&cancelled, crate::create_clock_us()),
                Duration::from_secs(30),
            )
            .unwrap_err();
            assert!(error.to_string().contains("deadline expired"));
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn waits_for_the_firecracker_reply_only_until_the_create_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("api.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let deadline_us = crate::create_clock_us() + 500_000;
        let fixture = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            assert!(request.starts_with(b"PUT /actions HTTP/1.1"));
        });
        let error = api(
            &path,
            unsafe { libc::geteuid() },
            "PUT",
            "/actions",
            serde_json::json!({"action_type": "InstanceStart"}),
            CreateCheck::new(&cancelled, deadline_us),
            Duration::from_secs(30),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(crate::create_clock_us() - deadline_us < 2_000_000);
        fixture.join().unwrap();
    }
    #[test]
    fn checks_deadline_again_if_the_launch_write_crosses_it() {
        struct DelayedWrite {
            deadline_us: u64,
            bytes: Vec<u8>,
        }

        impl Write for DelayedWrite {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                while crate::create_clock_us() < self.deadline_us {
                    thread::sleep(Duration::from_millis(1));
                }
                self.bytes.write(data)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let deadline_us = crate::create_clock_us() + 500_000;
        let mut socket = DelayedWrite {
            deadline_us,
            bytes: Vec::new(),
        };
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let request = b"PUT /actions HTTP/1.1\r\n\r\n";
        let error = write_api_request(
            &mut socket,
            request,
            CreateCheck::new(&cancelled, deadline_us),
        )
        .unwrap_err();
        assert_eq!(socket.bytes, request);
        assert!(error.to_string().contains("deadline expired"));
    }

    #[tokio::test]
    async fn expiry_waiting_for_writable_vsock_sends_no_frame() {
        let (host, guest) = tokio::net::UnixStream::pair().unwrap();
        host.writable().await.unwrap();
        let fill = [0; 8192];
        let mut bytes_sent = 0;
        loop {
            match host.try_write(&fill) {
                Ok(sent) => bytes_sent += sent,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill the fixture socket: {error}"),
            }
        }
        let deadline = create_clock_us() + 50_000;
        let result =
            start_guest_frame(&host, b"guest frame", deadline, Duration::from_secs(2)).await;
        assert!(matches!(result, Err(VmmError::GuestQueueTimeout)));
        drop(host);
        let mut guest = guest;
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut guest, &mut bytes)
            .await
            .unwrap();
        assert_eq!(bytes.len(), bytes_sent);
        assert!(bytes.iter().all(|&byte| byte == 0));
    }

    #[tokio::test]
    async fn expiry_during_the_vsock_handshake_prevents_guest_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let fixture = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert!(
                line(&mut BufReader::new(&mut socket))
                    .unwrap()
                    .starts_with("CONNECT ")
            );
            thread::sleep(Duration::from_millis(150));
            let _ = socket.write_all(b"OK 123\n");
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        });
        let result = guest_async(
            &path,
            unsafe { libc::geteuid() },
            Request::Health,
            Duration::from_secs(2),
            create_clock_us() + 75_000,
            None,
        )
        .await;
        assert!(matches!(result, Err(VmmError::GuestQueueTimeout)));
        fixture.join().unwrap();
    }

    #[tokio::test]
    async fn dispatched_exec_keeps_the_response_after_its_dispatch_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let deadline = create_clock_us() + 500_000;
        let fixture = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert!(
                line(&mut BufReader::new(&mut socket))
                    .unwrap()
                    .starts_with("CONNECT ")
            );
            socket.write_all(b"OK 123\n").unwrap();
            let request: Request = pp_guest::read_frame(&mut socket).unwrap();
            assert!(matches!(
                request,
                Request::Exec {
                    timeout_ms: Some(300_000),
                    ..
                }
            ));
            while create_clock_us() <= deadline {
                thread::sleep(Duration::from_millis(2));
            }
            pp_guest::write_frame(
                &mut socket,
                &Reply::Exec(pp_guest::ExecReply {
                    result: pp_api::ExecResult {
                        exit_code: 124,
                        timed_out: Some(true),
                        stdout: String::new(),
                        stderr: String::new(),
                        guest_oom_kills: None,
                    },
                    timings: None,
                }),
            )
            .unwrap();
        });
        let response = guest_async(
            &path,
            unsafe { libc::geteuid() },
            Request::exec(pp_api::ExecRequest {
                argv: vec!["true".into()],
                timeout_ms: Some(300_000),
            }),
            Duration::from_secs(2),
            deadline,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(response, Reply::Exec(reply) if reply.result.exit_code == 124 && reply.result.timed_out == Some(true))
        );
        fixture.join().unwrap();
    }

    #[tokio::test]
    async fn guest_transport_timeout_after_dispatch_closes_the_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let fixture = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert!(
                line(&mut BufReader::new(&mut socket))
                    .unwrap()
                    .starts_with("CONNECT ")
            );
            socket.write_all(b"OK 123\n").unwrap();
            let _: Request = pp_guest::read_frame(&mut socket).unwrap();
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        });

        let result = guest_async(
            &path,
            unsafe { libc::geteuid() },
            Request::Health,
            Duration::from_millis(500),
            create_clock_us() + 2_000_000,
            None,
        )
        .await
        .unwrap();
        // Timeout after dispatch is an I/O error, with no retryable queue code.
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        fixture.join().unwrap();
    }

    #[test]
    fn guest_deadline_includes_handshake_and_partial_reply() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let fixture = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            assert!(line(&mut reader).unwrap().starts_with("CONNECT "));
            thread::sleep(Duration::from_millis(80));
            socket.write_all(b"OK 123\n").unwrap();
            let _: Request = pp_guest::read_frame(&mut socket).unwrap();
            let mut reply = Vec::new();
            pp_guest::write_frame(&mut reply, &Reply::Ok).unwrap();
            for byte in reply {
                if socket.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(35));
            }
        });
        let result: io::Result<Reply> = guest(
            &path,
            unsafe { libc::geteuid() },
            Request::Health,
            Duration::from_millis(220),
            None,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        fixture.join().unwrap();
    }
}
