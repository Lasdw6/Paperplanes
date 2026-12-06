use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    time::Instant,
};
use ureq::{
    Error,
    unversioned::transport::{
        Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, Transport,
    },
};

#[derive(Debug)]
pub(super) struct UnixConnector {
    pub(super) path: PathBuf,
    pub(super) uid: u32,
}

impl Connector for UnixConnector {
    type Out = VerifiedSocket;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        let identity = socket_identity(&self.path)?;
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.connect(&socket2::SockAddr::unix(&self.path)?)?;
        let stream = UnixStream::from(OwnedFd::from(socket));
        let peer = peer_credentials(&stream)?;
        if peer.uid != self.uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected node socket UID",
            )
            .into());
        }
        if socket_identity(&self.path)? != identity {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "node socket changed during connect",
            )
            .into());
        }
        stream.set_nonblocking(false)?;
        Ok(Some(VerifiedSocket {
            stream,
            path: self.path.clone(),
            identity,
            peer,
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
        }))
    }
}

pub(super) async fn connect_async(path: &Path, uid: u32) -> io::Result<tokio::net::UnixStream> {
    let identity = socket_identity(path)?;
    let stream = tokio::net::UnixStream::connect(path).await?;
    if stream.peer_cred()?.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected node socket UID",
        ));
    }
    if socket_identity(path)? != identity {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "node socket changed during connect",
        ));
    }
    Ok(stream)
}

fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[derive(Debug, PartialEq, Eq)]
struct PeerCredentials {
    pid: libc::pid_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
}

fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // The kernel supplies the peer's credentials before ureq writes the HTTP request.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut len,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid node socket credentials",
        ));
    }
    let libc::ucred { pid, uid, gid } = unsafe { credentials.assume_init() };
    Ok(PeerCredentials { pid, uid, gid })
}

#[derive(Debug)]
pub(super) struct VerifiedSocket {
    stream: UnixStream,
    path: PathBuf,
    identity: (u64, u64),
    peer: PeerCredentials,
    buffers: LazyBuffers,
}

impl Transport for VerifiedSocket {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        let deadline = timeout.not_zero().map(|left| Instant::now() + *left);
        let mut remaining = &self.buffers.output()[..amount];
        while !remaining.is_empty() {
            let left = deadline.map(|end| end.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Err(Error::Timeout(timeout.reason));
            }
            self.stream.set_write_timeout(left)?;
            let written = self.stream.write(remaining)?;
            if written == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero).into());
            }
            remaining = &remaining[written..];
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        self.stream
            .set_read_timeout(timeout.not_zero().map(|left| *left))?;
        let count = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(count);
        Ok(count != 0)
    }

    fn is_open(&mut self) -> bool {
        // Reject EOF and unexpected bytes still in the socket. ureq separately
        // rejects connections with unconsumed bytes in its receive buffer.
        let mut byte = 0u8;
        let read = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read == -1
            && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
            // A zero-byte send detects peer read shutdown without changing the stream.
            && unsafe {
                libc::send(
                    self.stream.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            } == 0
            && socket_identity(&self.path).is_ok_and(|identity| identity == self.identity)
            && peer_credentials(&self.stream).is_ok_and(|peer| peer == self.peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::Shutdown, os::unix::net::UnixListener};

    #[test]
    fn reuse_requires_current_endpoint_and_idle_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let connect = || {
            let stream = UnixStream::connect(&path).unwrap();
            let client = VerifiedSocket {
                identity: socket_identity(&path).unwrap(),
                peer: peer_credentials(&stream).unwrap(),
                stream,
                path: path.clone(),
                buffers: LazyBuffers::new(1, 1),
            };
            (client, listener.accept().unwrap().0)
        };

        let (mut client, mut server) = connect();
        assert!(client.is_open());
        server.write_all(&[0]).unwrap();
        assert!(!client.is_open());

        let (mut client, server) = connect();
        server.shutdown(Shutdown::Write).unwrap();
        assert!(!client.is_open());

        let (mut client, server) = connect();
        server.shutdown(Shutdown::Read).unwrap();
        assert!(!client.is_open());

        let (mut client, _server) = connect();
        fs::remove_file(&path).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();
        assert!(!client.is_open());
    }
}
