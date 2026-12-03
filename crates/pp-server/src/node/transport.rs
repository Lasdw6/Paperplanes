use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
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
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.connect(&socket2::SockAddr::unix(&self.path)?)?;
        let stream = UnixStream::from(OwnedFd::from(socket));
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
            return Err(io::Error::last_os_error().into());
        }
        if len as usize != std::mem::size_of::<libc::ucred>()
            || unsafe { credentials.assume_init() }.uid != self.uid
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected node socket UID",
            )
            .into());
        }
        stream.set_nonblocking(false)?;
        Ok(Some(VerifiedSocket {
            stream,
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
        }))
    }
}

#[derive(Debug)]
pub(super) struct VerifiedSocket {
    stream: UnixStream,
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
        // A pooled socket retains the peer verified at connect. Reuse it only
        // while idle and open. A new socket always verifies the peer again.
        let mut byte = 0u8;
        let read = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read == -1 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    }
}
