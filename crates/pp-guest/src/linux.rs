use pp_api::{ExecRequest, ExecResult};
use pp_guest::{
    CloneInitStage, ExecReply, ExecTimings, ExecVmCounters, FileData, MAX_EXEC_OUTPUT,
    MAX_FILE_BYTES, PORT, READY_PORT, Reply, Request, exec_timeout,
};
use std::{
    ffi::{CString, OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    mem,
    net::IpAddr,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown, symlink},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct CloneIdentity {
    machine_id: String,
    nonce: Option<String>,
}

impl CloneIdentity {
    fn reply(&self) -> Reply {
        match &self.nonce {
            Some(nonce) => Reply::CloneInitConfirmed {
                machine_id: self.machine_id.clone(),
                nonce: nonce.clone(),
            },
            None => Reply::CloneInitialized,
        }
    }
}

struct CloneBootstrap {
    machine_id: String,
    listener: OwnedFd,
    ack: UnixStream,
    nonce: Option<UnixStream>,
}

impl CloneBootstrap {
    fn from_args(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let machine_id = args
            .next()
            .and_then(|id| id.into_string().ok())
            .filter(|id| valid_clone_id(id))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut fds = args.map(|arg| {
            arg.to_str()
                .and_then(|fd| fd.parse::<RawFd>().ok())
                .filter(|&fd| fd > 2)
                .ok_or(io::ErrorKind::InvalidInput)
        });
        let listener = fds.next().ok_or(io::ErrorKind::InvalidInput)??;
        let ack = fds.next().ok_or(io::ErrorKind::InvalidInput)??;
        let nonce = fds.next().transpose()?;
        if listener == ack || nonce == Some(listener) || nonce == Some(ack) || fds.next().is_some()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for fd in [Some(listener), Some(ack), nonce].into_iter().flatten() {
            syscall_result(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
        }
        // The launcher supplies three distinct owned descriptors.
        Ok(unsafe {
            Self {
                machine_id,
                listener: OwnedFd::from_raw_fd(listener),
                ack: UnixStream::from_raw_fd(ack),
                nonce: nonce.map(|fd| UnixStream::from_raw_fd(fd)),
            }
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new("/sbin/pp-guest");
        command
            .arg("--clone-initialized")
            .arg(&self.machine_id)
            .arg(self.listener.as_raw_fd().to_string())
            .arg(self.ack.as_raw_fd().to_string());
        if let Some(nonce) = &self.nonce {
            command.arg(nonce.as_raw_fd().to_string());
        }
        command
    }

    fn prepare(identity: &CloneIdentity, listener: &OwnedFd, ack: &UnixStream) -> io::Result<Self> {
        // Keep the original port bound through both execs. Pass the nonce in
        // a private socket, outside argv and the environment.
        let nonce = identity
            .nonce
            .as_ref()
            .map(|nonce| {
                let (reader, mut writer) = UnixStream::pair()?;
                writer.write_all(nonce.as_bytes())?;
                Ok::<_, io::Error>(reader)
            })
            .transpose()?;
        let bootstrap = Self {
            machine_id: identity.machine_id.clone(),
            listener: listener.try_clone()?,
            ack: ack.try_clone()?,
            nonce,
        };
        bootstrap.set_fd_flags(0)?;
        Ok(bootstrap)
    }

    fn set_fd_flags(&self, flags: libc::c_int) -> io::Result<()> {
        for fd in [
            Some(self.listener.as_raw_fd()),
            Some(self.ack.as_raw_fd()),
            self.nonce.as_ref().map(AsRawFd::as_raw_fd),
        ]
        .into_iter()
        .flatten()
        {
            syscall_result(unsafe { libc::fcntl(fd, libc::F_SETFD, flags) })?;
        }
        Ok(())
    }
}

pub fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let bootstrap = (args.next().as_deref() == Some(std::ffi::OsStr::new("--clone-initialized")))
        .then(|| CloneBootstrap::from_args(args))
        .transpose()?;
    if std::process::id() != 1 {
        return listen(false, bootstrap);
    }
    if bootstrap.is_none() {
        mount_filesystems()?;
        if std::env::var("PP_INTERNET_DNS").as_deref() == Ok("1") {
            // Replace the image's resolver file, including a dangling stub resolver link.
            let mut resolver = tempfile::NamedTempFile::new_in("/etc")?;
            resolver.write_all(pp_guest::INTERNET_RESOLV_CONF.as_bytes())?;
            resolver
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))?;
            resolver
                .persist("/etc/resolv.conf")
                .map_err(|error| error.error)?;
        }
        register_hostname(Path::new("/etc/hosts"), &kernel_hostname()?, None)?;
        if std::env::var("PP_CLONE_TEMPLATE").as_deref() == Ok("1") {
            return listen(true, None);
        }
    }
    supervise(bootstrap)
}

fn mount_filesystems() -> io::Result<()> {
    if std::env::var("PP_SHARED_ROOTFS").as_deref() == Ok("1") {
        mount_shared_root()?;
    }
    let shm_bytes = std::env::var("PP_SHM_MB")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .map_or(64 * 1024 * 1024, |mib| {
            (u64::from(mib) * 1024 * 1024).max(4096)
        });
    let shm_options = CString::new(format!("size={shm_bytes}")).expect("numeric mount option");
    for (target, kind, flags, options) in [
        (c"/proc", c"proc", 0, ptr::null()),
        (c"/sys", c"sysfs", 0, ptr::null()),
        (
            c"/dev/shm",
            c"tmpfs",
            libc::MS_NODEV | libc::MS_NOSUID,
            shm_options.as_ptr().cast(),
        ),
    ] {
        fs::create_dir_all(std::ffi::OsStr::from_bytes(target.to_bytes()))?;
        // The boot image provides these directories and the flags are Linux mount flags.
        if unsafe {
            libc::mount(
                kind.as_ptr(),
                target.as_ptr(),
                kind.as_ptr(),
                flags,
                options,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if let Err(error) = enable_guest_gro() {
        eprintln!("could not enable software GRO on eth0: {error}");
    }
    Ok(())
}

fn supervise(mut bootstrap: Option<CloneBootstrap>) -> io::Result<()> {
    let mut agent = bootstrap
        .as_ref()
        .map_or_else(|| Command::new("/sbin/pp-guest"), CloneBootstrap::command);
    let mut child = agent.spawn().inspect_err(|error| {
        if let Some(bootstrap) = &mut bootstrap {
            let reply = clone_failure(bootstrap.nonce.is_some(), CloneInitStage::AgentSpawn, error);
            let _ = pp_guest::write_frame(&mut bootstrap.ack, &reply);
        }
    })?;
    drop(bootstrap);
    loop {
        let agent_pid = child.id() as i32;
        loop {
            // PID 1 adopts and reaps guest descendants, including the agent itself.
            let pid = unsafe { libc::waitpid(-1, ptr::null_mut(), 0) };
            if pid == agent_pid {
                break;
            }
            if pid < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::last_os_error());
            }
        }
        thread::sleep(Duration::from_millis(250));
        child = Command::new("/sbin/pp-guest").spawn()?;
    }
}

fn mount_shared_root() -> io::Result<()> {
    // The kernel booted from the read-only vda. Only vdb can receive writes.
    syscall_result(unsafe {
        libc::mount(
            ptr::null(),
            c"/".as_ptr(),
            ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            ptr::null(),
        )
    })?;
    syscall_result(unsafe {
        libc::mount(
            c"/dev/vdb".as_ptr(),
            c"/mnt".as_ptr(),
            c"ext4".as_ptr(),
            libc::MS_NOATIME,
            ptr::null(),
        )
    })?;
    for path in ["/mnt/upper", "/mnt/work", "/mnt/root"] {
        fs::create_dir_all(path)?;
    }
    syscall_result(unsafe {
        libc::mount(
            c"overlay".as_ptr(),
            c"/mnt/root".as_ptr(),
            c"overlay".as_ptr(),
            libc::MS_NOATIME,
            c"lowerdir=/,upperdir=/mnt/upper,workdir=/mnt/work"
                .as_ptr()
                .cast(),
        )
    })?;
    std::env::set_current_dir("/mnt/root")?;
    // Stack the old root under the new one and detach its mount tree. OverlayFS
    // keeps references to the immutable lower and the private writable layer.
    if unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    syscall_result(unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) })?;
    std::env::set_current_dir("/")?;
    syscall_result(unsafe {
        libc::mount(
            c"devtmpfs".as_ptr(),
            c"/dev".as_ptr(),
            c"devtmpfs".as_ptr(),
            0,
            ptr::null(),
        )
    })
}

fn listen(template: bool, bootstrap: Option<CloneBootstrap>) -> io::Result<()> {
    let (socket, mut identity) = if let Some(mut bootstrap) = bootstrap {
        let recoverable = bootstrap.nonce.is_some();
        let nonce = (|| {
            bootstrap.set_fd_flags(libc::FD_CLOEXEC)?;
            bootstrap
                .nonce
                .take()
                .map(|reader| {
                    let mut nonce = String::new();
                    reader.take(33).read_to_string(&mut nonce)?;
                    if !valid_clone_id(&nonce) {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok::<_, io::Error>(nonce)
                })
                .transpose()
        })()
        .inspect_err(|error| {
            let reply = clone_failure(recoverable, CloneInitStage::AgentListen, error);
            let _ = pp_guest::write_frame(&mut bootstrap.ack, &reply);
        })?;
        let identity = CloneIdentity {
            machine_id: bootstrap.machine_id,
            nonce,
        };
        if let Err(error) = pp_guest::write_frame(&mut bootstrap.ack, &identity.reply()) {
            eprintln!("clone acknowledgement connection closed: {error}");
        }
        (bootstrap.listener, recoverable.then_some(identity))
    } else {
        let socket = listen_socket()?;
        if std::env::var_os("PP_NOTIFY_READY").is_some() {
            // A supervised restart can happen after the host listener has closed.
            let _ = notify_ready();
        }
        (socket, None)
    };
    let mut address = vsock_address(libc::VMADDR_CID_ANY, PORT);
    let address_len = mem::size_of_val(&address) as libc::socklen_t;
    let mut failed_clone = None;
    let guest_workers = Arc::new(AtomicUsize::new(0));
    loop {
        let mut length = address_len;
        let fd = unsafe {
            libc::accept4(
                socket.as_raw_fd(),
                ptr::from_mut(&mut address).cast(),
                &mut length,
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // UnixStream's I/O and timeout methods operate directly on SOCK_STREAM descriptors.
        let mut stream = unsafe { UnixStream::from_raw_fd(fd) };
        if address.svm_cid != libc::VMADDR_CID_HOST {
            continue;
        }
        let accepted = Instant::now();
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        if let Ok(request) = pp_guest::read_frame(&mut stream) {
            let reply = if template {
                match request {
                    Request::Health => Reply::Ok,
                    Request::PrepareClone {
                        prefetch_node,
                        recoverable_init,
                    } if failed_clone.is_none() => {
                        if prefetch_node {
                            // The executable belongs to the image and may be a
                            // custom program. Only warm its file cache.
                            let _ = prefetch_node_binary(Path::new("/usr/local/bin/node"));
                        }
                        match flush_clone_root() {
                            Ok(_) if recoverable_init => Reply::ClonePreparedWithRecovery,
                            result => result.unwrap_or(Reply::Failed),
                        }
                    }
                    Request::InitializeClone {
                        machine_id,
                        seed,
                        unix_ns,
                        nonce,
                    } => {
                        let identity = CloneIdentity { machine_id, nonce };
                        if let Some(stage) = failed_clone {
                            failed_clone_reply(identity.nonce.is_some(), stage)
                        } else {
                            let (stage, error) =
                                initialize_clone(&identity, seed, unix_ns, &socket, &stream);
                            // A failed attempt may have partially changed clone state.
                            failed_clone = Some(stage);
                            clone_failure(identity.nonce.is_some(), stage, &error)
                        }
                    }
                    Request::ConfirmClone { .. } => {
                        failed_clone.map_or(Reply::Invalid, Reply::CloneInitFailed)
                    }
                    _ => Reply::Invalid,
                }
            } else {
                match request {
                    Request::ConfirmClone { machine_id } => identity
                        .as_ref()
                        .filter(|identity| identity.machine_id == machine_id)
                        .map_or(Reply::Invalid, CloneIdentity::reply),
                    _ => {
                        // The host sends the next operation only after accepting a proof.
                        // Recovery state never survives tenant code or a supervised restart.
                        if matches!(request, Request::Exec { .. } | Request::PrepareClone { .. }) {
                            identity = None;
                        }
                        match request {
                            Request::Health => {
                                let _ = pp_guest::write_frame(
                                    &mut stream,
                                    &pp_guest::HealthReply::ready(),
                                );
                                continue;
                            }
                            // Sampling must not delay other requests.
                            Request::SleepActivity { .. }
                            | Request::Exec { .. }
                            | Request::Read { .. }
                            | Request::Write { .. }
                            | Request::WriteAtomic { .. }
                            | Request::ReadHostedFile { .. }
                            | Request::WriteHostedFile { .. } => {
                                let Some(worker) = GuestWorker::claim(&guest_workers) else {
                                    let _ = pp_guest::write_frame(&mut stream, &Reply::Failed);
                                    continue;
                                };
                                serve_guest_work(stream, worker, request, accepted, |work| {
                                    thread::Builder::new().spawn(work).map(drop)
                                });
                                continue;
                            }
                            _ => handle(request, accepted, &stream),
                        }
                    }
                }
            };
            let _ = pp_guest::write_frame(&mut stream, &reply);
        }
    }
}

fn serve_guest_work(
    stream: UnixStream,
    worker: GuestWorker,
    request: Request,
    accepted: Instant,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    // Retain ownership of the connection until the worker has started or
    // we have written a definite failure reply.
    let stream = Arc::new(stream);
    let worker_stream = Arc::clone(&stream);
    if let Err(error) = spawn(Box::new(move || {
        let _worker = worker;
        if disconnected(&worker_stream).unwrap_or(true) {
            return;
        }
        let reply = handle(request, accepted, &worker_stream);
        let _ = pp_guest::write_frame(&mut &*worker_stream, &reply);
    })) {
        eprintln!("pp-guest: could not start guest worker: {error}");
        let _ = pp_guest::write_frame(&mut &*stream, &Reply::Failed);
    }
}

#[test]
fn worker_spawn_failure_sends_a_reply_and_releases_the_slot() {
    let active = Arc::new(AtomicUsize::new(0));
    let (mut host, guest) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    serve_guest_work(
        guest,
        GuestWorker::claim(&active).unwrap(),
        Request::Health,
        Instant::now(),
        |_| Err(io::ErrorKind::WouldBlock.into()),
    );
    assert!(matches!(
        pp_guest::read_frame(&mut host).unwrap(),
        Reply::Failed
    ));
    assert_eq!(active.load(Ordering::Acquire), 0);
    assert_eq!(host.read(&mut [0]).unwrap(), 0);
}

struct GuestWorker(Arc<AtomicUsize>);

impl GuestWorker {
    fn claim(active: &Arc<AtomicUsize>) -> Option<Self> {
        if active.fetch_add(1, Ordering::AcqRel) >= pp_guest::MAX_CONCURRENT_GUEST_OPERATIONS {
            active.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(Arc::clone(active)))
    }
}

impl Drop for GuestWorker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn listen_socket() -> io::Result<OwnedFd> {
    // The listener owns the descriptor and accepts only the hypervisor's host CID.
    let socket = vsock()?;
    let address = vsock_address(libc::VMADDR_CID_ANY, PORT);
    let address_len = mem::size_of_val(&address) as libc::socklen_t;
    if unsafe {
        libc::bind(
            socket.as_raw_fd(),
            ptr::from_ref(&address).cast(),
            address_len,
        )
    } < 0
        || unsafe { libc::listen(socket.as_raw_fd(), 32) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

fn vsock() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn vsock_address(cid: u32, port: u32) -> libc::sockaddr_vm {
    let mut address: libc::sockaddr_vm = unsafe { mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    address.svm_cid = cid;
    address.svm_port = port;
    address
}

fn notify_ready() -> io::Result<()> {
    let socket = vsock()?;
    let address = vsock_address(libc::VMADDR_CID_HOST, READY_PORT);
    if unsafe {
        libc::connect(
            socket.as_raw_fd(),
            ptr::from_ref(&address).cast(),
            mem::size_of_val(&address) as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn enable_guest_gro() -> io::Result<()> {
    // Linux ethtool_value for ETHTOOL_SGRO. Virtio negotiates checksum and
    // segmentation offloads independently of the guest's software GRO setting.
    let mut gro = [0x2c_u32, 1];
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The socket is newly owned and ifreq is a zero-initializable C layout.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut request: libc::ifreq = unsafe { mem::zeroed() };
    for (slot, &byte) in request.ifr_name.iter_mut().zip(b"eth0") {
        *slot = byte as libc::c_char;
    }
    request.ifr_ifru.ifru_data = gro.as_mut_ptr().cast();
    // SAFETY: Both request and its data outlive the ioctl. The request fits in
    // both libc ioctl command types (c_int on musl, c_ulong on glibc).
    syscall_result(unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCETHTOOL as _, &mut request) })
}

fn flush_clone_root() -> io::Result<Reply> {
    let root = File::open("/")?;
    syscall_result(unsafe { libc::syncfs(root.as_raw_fd()) })?;
    Ok(Reply::ClonePrepared)
}

fn prefetch_node_binary(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_file() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .take(128 * 1024 * 1024);
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut buffer = [0; 64 * 1024];
    while Instant::now() < deadline && file.read(&mut buffer)? != 0 {}
    Ok(())
}

fn handle(request: Request, accepted: Instant, stream: &UnixStream) -> Reply {
    let result = match request {
        Request::Health => Ok(Reply::Ok),
        Request::SleepActivity { sync_disks } => {
            if sync_disks {
                // The host also fsyncs the writable drive once the vCPUs stop.
                unsafe { libc::sync() };
            }
            let background_processes =
                background_processes(Path::new("/proc"), std::process::id()).ok();
            let network_may_be_active = tcp_may_be_active().ok();
            let samples = activity_samples();
            Ok(Reply::SleepActivity {
                background_processes,
                network_may_be_active,
                vmgenid: vmgenid_available(Path::new("/sys/bus")),
                cpu_busy_percent: samples
                    .as_ref()
                    .ok()
                    .and_then(|samples| activity_percent(samples.first()?, samples.last()?).ok()),
                usage: samples.ok().and_then(|samples| activity_usage(&samples)),
            })
        }
        Request::Wake { unix_ns, seed } => reseed(seed)
            .and_then(|()| set_clock(unix_ns))
            .map(|()| Reply::WakeReady),
        Request::Exec {
            argv,
            timeout_ms,
            vm_stats,
        } => exec(
            ExecRequest { argv, timeout_ms },
            accepted,
            vm_stats,
            stream,
            Path::new("/root"),
        )
        .map(Reply::Exec),
        Request::Read { path } => read(&path).map(|bytes| Reply::File(FileData::encode(&bytes))),
        Request::Write { path, data } | Request::WriteAtomic { path, data } => data
            .decode()
            .and_then(|bytes| write(&path, stream, |file| file.write_all(&bytes)))
            .map(|()| Reply::Ok),
        Request::ReadHostedFile { path } => {
            hosted_read(&path).map(|bytes| Reply::File(FileData::encode(&bytes)))
        }
        Request::WriteHostedFile { path, data } => data
            .decode()
            .and_then(|bytes| hosted_write(&path, &bytes))
            .map(|()| Reply::Ok),
        Request::SetClock { unix_ns } => set_clock(unix_ns).map(|()| Reply::Ok),
        Request::PrepareClone { .. } => flush_clone_root(),
        Request::InitializeClone { .. } | Request::ConfirmClone { .. } => Ok(Reply::Invalid),
    };
    result.unwrap_or_else(|error| match error.kind() {
        io::ErrorKind::NotFound => Reply::NotFound,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => Reply::Invalid,
        _ => Reply::Failed,
    })
}

fn vmgenid_available(sys_bus: &Path) -> bool {
    // Older kernels bind the ACPI device directly. Kernels with the platform
    // driver bind its platform child instead. A firmware node alone is insufficient.
    ["acpi", "platform"].into_iter().any(|bus| {
        fs::read_dir(sys_bus.join(bus).join("drivers/vmgenid")).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                (name.starts_with("VMGENCTR:") || name.starts_with("FCVMGID:"))
                    && entry.file_type().is_ok_and(|kind| kind.is_symlink())
                    && entry.path().is_dir()
            })
        })
    })
}

#[test]
fn vmgenid_requires_a_bound_acpi_or_platform_device() {
    let sys_bus = tempfile::tempdir().unwrap();
    for bus in ["acpi", "platform"] {
        let driver = sys_bus.path().join(bus).join("drivers/vmgenid");
        let device = sys_bus.path().join(bus).join("devices/VMGENCTR:01");
        fs::create_dir_all(&driver).unwrap();
        fs::create_dir_all(&device).unwrap();
        assert!(!vmgenid_available(sys_bus.path()));
        let binding = driver.join("VMGENCTR:01");
        std::os::unix::fs::symlink(&device, &binding).unwrap();
        assert!(vmgenid_available(sys_bus.path()));
        fs::remove_file(binding).unwrap();
    }
}

/// Counts the customer's processes. A program that PID 1 adopted is one of them.
fn background_processes(proc: &Path, agent: u32) -> io::Result<usize> {
    // The kernel always starts pp-guest as PID 1. It only supervises the agent.
    const SUPERVISOR: u32 = 1;
    // The kernel also runs programs of its own, such as bpfilter_umh. They belong to
    // kthreadd. A customer's program never does, because PID 1 adopts orphans.
    const KTHREADD: &str = "2";
    let mut count = 0;
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == agent || pid == SUPERVISOR {
            continue;
        }
        let stat = match fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let stat = String::from_utf8_lossy(&stat);
        let (_, fields) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
        let mut fields = fields.split_ascii_whitespace();
        let state = fields.next().ok_or(io::ErrorKind::InvalidData)?;
        let parent = fields.next().ok_or(io::ErrorKind::InvalidData)?;
        let flags: u32 = fields
            .nth(4)
            .and_then(|flags| flags.parse().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        const PF_KTHREAD: u32 = 0x0020_0000;
        if state != "Z" && parent != KTHREADD && flags & PF_KTHREAD == 0 {
            count += 1;
        }
    }
    Ok(count)
}

#[test]
fn only_customer_processes_count_as_background_work() {
    let proc = tempfile::tempdir().unwrap();
    let add = |pid: u32, stat: &str| {
        let directory = proc.path().join(pid.to_string());
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("stat"), format!("{pid} {stat}")).unwrap();
    };
    let count = || background_processes(proc.path(), 180).unwrap();
    fs::create_dir(proc.path().join("sys")).unwrap();
    add(1, "(pp-guest) S 0 1 1 0 -1 4194560 0 0");
    add(2, "(kthreadd) S 0 0 0 0 -1 2129984 0 0");
    add(174, "(bpfilter_umh) S 2 0 0 0 -1 4194304 30 0");
    add(180, "(pp-guest) S 1 1 1 0 -1 4194560 0 0");
    add(190, "(sh) Z 1 190 190 0 -1 4194564 0 0");
    assert_eq!(count(), 0);
    // A daemon whose parent ended belongs to PID 1, and is still the customer's.
    add(200, "(my daemon) 1) S 1 200 200 0 -1 4194304 0 0");
    assert_eq!(count(), 1);
    // A customer can start a program with our name too.
    add(201, "(pp-guest) S 200 200 200 0 -1 4194304 0 0");
    assert_eq!(count(), 2);
}

struct ActivitySample {
    at: Instant,
    cpu: [u64; 8],
    disk: (u64, u64),
    disk_waiting: bool,
    runnable: bool,
}

impl ActivitySample {
    fn read() -> io::Result<Self> {
        let stat = fs::read_to_string("/proc/stat")?;
        let cpu = cpu_ticks(stat.lines().next().ok_or(io::ErrorKind::InvalidData)?)?;
        let runnable = stat
            .lines()
            .find_map(|line| line.strip_prefix("procs_running "))
            .and_then(|count| count.trim().parse::<u64>().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        let disks = fs::read_to_string("/proc/diskstats")?;
        Ok(Self {
            at: Instant::now(),
            cpu,
            disk: disk_bytes(&disks).ok_or(io::ErrorKind::InvalidData)?,
            disk_waiting: disk_waiting(&disks),
            runnable: runnable > 1,
        })
    }
}

const ACTIVITY_PARTS: u8 = 5;
const ACTIVITY_PART: Duration = Duration::from_millis(150);
// The unit of /proc/stat is fixed at 100 per second on all supported guests.
const CPU_TICK_MS: u64 = 10;

fn activity_samples() -> io::Result<Vec<ActivitySample>> {
    let mut samples = vec![ActivitySample::read()?];
    for _ in 0..ACTIVITY_PARTS {
        std::thread::sleep(ACTIVITY_PART);
        samples.push(ActivitySample::read()?);
    }
    Ok(samples)
}

fn activity_usage(samples: &[ActivitySample]) -> Option<pp_guest::ActivityUsage> {
    let (before, after) = (samples.first()?, samples.last()?);
    let mut ticks = after.cpu;
    for (tick, previous) in ticks.iter_mut().zip(before.cpu) {
        *tick = tick.checked_sub(previous)?;
    }
    let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks;
    // Waiting for a disk is not CPU time. The disk numbers cover it.
    let busy = user + nice + system + irq + softirq;
    let available = busy + iowait + idle;
    if available < 5 || available <= steal / 19 {
        return None;
    }
    // Each running-task count excludes this reader. An idle guest can see
    // stolen time too, so it counts only when work was waiting.
    let waited = before.runnable || after.runnable;
    let read = after.disk.0.checked_sub(before.disk.0)?;
    let written = after.disk.1.checked_sub(before.disk.1)?;
    let parts = samples.windows(2);
    Some(pp_guest::ActivityUsage {
        sample_ms: after
            .at
            .checked_duration_since(before.at)?
            .as_millis()
            .try_into()
            .ok()?,
        cpu_ms: ((busy + if waited { steal } else { 0 }) * CPU_TICK_MS)
            .try_into()
            .ok()?,
        always_runnable: samples.iter().all(|sample| sample.runnable),
        disk_kib: (read + written).div_ceil(1024).try_into().ok()?,
        parts: parts.len().try_into().ok()?,
        disk_parts: parts
            .filter(|part| part[0].disk != part[1].disk || part[1].disk_waiting)
            .count()
            .try_into()
            .ok()?,
    })
}

fn activity_percent(before: &ActivitySample, after: &ActivitySample) -> io::Result<u8> {
    let mut ticks = after.cpu;
    for (tick, previous) in ticks.iter_mut().zip(before.cpu) {
        *tick = tick
            .checked_sub(previous)
            .ok_or(io::ErrorKind::InvalidData)?;
    }
    // Linux already includes guest and guest_nice in user and nice.
    let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks;
    let busy = user + nice + system + iowait + irq + softirq;
    let available = busy + idle;
    if available < 5 || available <= steal / 19 || before.disk != after.disk {
        return Ok(100);
    }
    // Each running-task sample includes this reader. Count steal as demand
    // only when another task is runnable. Work that is runnable in both
    // samples can still be starved where the host reports no steal.
    if before.runnable || after.runnable {
        let demand = (busy + steal)
            .saturating_mul(100)
            .div_ceil(available + steal);
        let floor = if before.runnable && after.runnable {
            6
        } else {
            0
        };
        return Ok(demand.max(floor) as u8);
    }
    Ok(busy.saturating_mul(100).div_ceil(available) as u8)
}

fn cpu_ticks(line: &str) -> io::Result<[u64; 8]> {
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some("cpu") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut ticks = [0_u64; 8];
    for tick in &mut ticks {
        *tick = fields
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
    }
    Ok(ticks)
}

#[test]
fn cpu_sample_distinguishes_runnable_work_from_idle_steal() {
    let disk = (512, 1024);
    let before = ActivitySample {
        at: Instant::now(),
        disk_waiting: false,
        cpu: [0; 8],
        disk,
        runnable: false,
    };
    for share in [5, 10, 15, 18, 50] {
        // Four vCPUs and one spinning thread. Idle guests can be observed
        // with the same steal but have no runnable task or consumed work.
        let available = 100 + share;
        let steal = 400 - available;
        let spinning = ActivitySample {
            at: Instant::now(),
            disk_waiting: false,
            cpu: [share, 0, 0, 100, 0, 0, 0, steal],
            disk,
            runnable: true,
        };
        let idle = ActivitySample {
            at: Instant::now(),
            disk_waiting: false,
            cpu: [0, 0, 0, available, 0, 0, 0, steal],
            disk,
            runnable: false,
        };
        assert!(
            activity_percent(&before, &spinning).unwrap() > 5,
            "{share}% share"
        );
        assert_eq!(
            activity_percent(&before, &idle).unwrap(),
            0,
            "{share}% share"
        );
    }
    // Without steal accounting, only work waiting in both samples counts.
    let mut waiting = ActivitySample {
        at: Instant::now(),
        disk_waiting: false,
        cpu: [1, 0, 0, 299, 0, 0, 0, 0],
        disk,
        runnable: true,
    };
    assert_eq!(activity_percent(&before, &waiting).unwrap(), 1);
    waiting.cpu = [2, 0, 0, 598, 0, 0, 0, 0];
    let earlier = ActivitySample {
        at: Instant::now(),
        disk_waiting: false,
        cpu: [1, 0, 0, 299, 0, 0, 0, 0],
        disk,
        runnable: true,
    };
    assert_eq!(activity_percent(&earlier, &waiting).unwrap(), 6);
}

#[cfg(test)]
fn usage_of(readings: &[(&str, (u64, u64), bool, bool)]) -> Option<pp_guest::ActivityUsage> {
    let start = Instant::now();
    let samples: Vec<_> = readings
        .iter()
        .enumerate()
        .map(
            |(index, &(cpu, disk, disk_waiting, runnable))| ActivitySample {
                at: start + ACTIVITY_PART * index as u32,
                cpu: cpu_ticks(cpu).unwrap(),
                disk,
                disk_waiting,
                runnable,
            },
        )
        .collect();
    activity_usage(&samples)
}

#[test]
fn activity_usage_reports_raw_cpu_time_and_disk_use() {
    let zero = ("cpu 0 0 0 0 0 0 0 0", (0, 0), false, false);
    // One journal commit in the third part of an otherwise idle sample.
    let usage = usage_of(&[
        zero,
        ("cpu 0 0 0 30 0 0 0 0", (0, 0), false, false),
        ("cpu 1 0 0 59 0 0 0 0", (0, 0), false, false),
        ("cpu 1 0 1 87 1 0 0 0", (0, 110_592), false, false),
        ("cpu 1 0 1 117 1 0 0 0", (0, 110_592), false, false),
        ("cpu 1 0 1 147 1 0 0 0", (0, 110_592), false, false),
    ])
    .unwrap();
    assert_eq!(
        usage,
        pp_guest::ActivityUsage {
            sample_ms: 750,
            cpu_ms: 20,
            always_runnable: false,
            disk_kib: 108,
            parts: 5,
            disk_parts: 1,
        }
    );
    // A request that finishes nothing still counts for each part.
    let usage = usage_of(&[
        zero,
        ("cpu 0 0 0 30 0 0 0 0", (4096, 0), true, false),
        ("cpu 0 0 0 60 0 0 0 0", (4096, 0), true, false),
        ("cpu 0 0 0 90 0 0 0 0", (4096, 0), false, false),
    ])
    .unwrap();
    assert_eq!((usage.disk_kib, usage.disk_parts, usage.parts), (4, 2, 3));
}

#[test]
fn activity_usage_counts_stolen_time_only_for_waiting_work() {
    let end = "cpu 5 0 0 10 0 0 0 60";
    for (first, last, cpu_ms, always) in [
        (false, false, 50, false),
        (true, false, 650, false),
        (true, true, 650, true),
    ] {
        let usage = usage_of(&[
            ("cpu 0 0 0 0 0 0 0 0", (0, 0), false, first),
            (end, (0, 0), false, last),
        ])
        .unwrap();
        assert_eq!((usage.cpu_ms, usage.always_runnable), (cpu_ms, always));
    }
    // A pause between two readings is not work that always waits.
    let reading = |cpu, runnable| (cpu, (0, 0), false, runnable);
    let usage = usage_of(&[
        reading("cpu 0 0 0 0 0 0 0 0", true),
        reading("cpu 1 0 0 70 0 0 0 0", false),
        reading("cpu 2 0 0 140 0 0 0 0", true),
    ]);
    assert!(!usage.unwrap().always_runnable);
}

#[test]
fn activity_usage_is_absent_when_the_sample_says_nothing() {
    let reading = |cpu, disk| (cpu, disk, false, false);
    for (before, after) in [
        (
            reading("cpu 0 0 0 0 0 0 0 0", (0, 0)),
            reading("cpu 0 0 0 4 0 0 0 0", (0, 0)),
        ),
        (
            reading("cpu 0 0 0 0 0 0 0 0", (0, 0)),
            reading("cpu 0 0 0 6 0 0 0 120", (0, 0)),
        ),
        (
            reading("cpu 9 0 0 0 0 0 0 0", (0, 0)),
            reading("cpu 0 0 0 90 0 0 0 0", (0, 0)),
        ),
        (
            reading("cpu 0 0 0 0 0 0 0 0", (0, 512)),
            reading("cpu 0 0 0 90 0 0 0 0", (0, 0)),
        ),
    ] {
        assert_eq!(usage_of(&[before, after]), None);
    }
    assert_eq!(usage_of(&[]), None);
}

#[test]
fn cpu_sample_refuses_each_inconclusive_sample_and_disk_io() {
    let disk = (512, 1024);
    let before = ActivitySample {
        at: Instant::now(),
        disk_waiting: false,
        cpu: [0; 8],
        disk,
        runnable: false,
    };
    for (line, after_disk, percent) in [
        // These two cases each meet just one of the low-sample conditions.
        ("cpu 0 0 0 4 0 0 0 0", disk, 100),
        ("cpu 0 0 0 6 0 0 0 120", disk, 100),
        ("cpu 0 0 0 75 0 0 0 0", disk, 0),
        ("cpu 75 0 0 0 0 0 0 0", disk, 100),
        ("cpu 0 0 0 63 12 0 0 0", disk, 16),
        ("cpu 0 0 0 75 0 0 0 0", (512, 2048), 100),
        ("cpu 0 0 0 75 0 0 0 0", (1024, 1024), 100),
    ] {
        let after = ActivitySample {
            at: Instant::now(),
            disk_waiting: false,
            cpu: cpu_ticks(line).unwrap(),
            disk: after_disk,
            runnable: false,
        };
        assert_eq!(
            activity_percent(&before, &after).unwrap(),
            percent,
            "{line}"
        );
    }
    assert_eq!(
        cpu_ticks("cpu 5 1 3 100 200 2 4 300 5 1").unwrap(),
        [5, 1, 3, 100, 200, 2, 4, 300],
    );
    assert!(cpu_ticks("cpu 5 1 3 100").is_err());
    let later = ActivitySample {
        at: Instant::now(),
        disk_waiting: false,
        cpu: [1; 8],
        disk,
        runnable: false,
    };
    assert!(activity_percent(&later, &before).is_err());
}

fn tcp_may_be_active() -> io::Result<bool> {
    let mut active = false;
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let sockets = match fs::read_to_string(path) {
            Ok(sockets) => sockets,
            // An optional protocol may be absent from the guest kernel.
            Err(error) if path.ends_with('6') && error.kind() == io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut lines = sockets.lines();
        if !lines
            .next()
            .is_some_and(|header| header.split_ascii_whitespace().any(|label| label == "st"))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for line in lines {
            let state = line
                .split_ascii_whitespace()
                .nth(3)
                .and_then(|state| u8::from_str_radix(state, 16).ok())
                .filter(|state| (1..=12).contains(state))
                .ok_or(io::ErrorKind::InvalidData)?;
            active |= !matches!(state, 6 | 10);
        }
    }
    Ok(active)
}

fn initialize_clone(
    identity: &CloneIdentity,
    seed: [u8; 32],
    unix_ns: u64,
    listener: &OwnedFd,
    stream: &UnixStream,
) -> (CloneInitStage, io::Error) {
    let result = (|| {
        if identity
            .nonce
            .as_deref()
            .is_some_and(|nonce| !valid_clone_id(nonce))
        {
            return Err((CloneInitStage::Identity, io::ErrorKind::InvalidInput.into()));
        }
        reseed(seed).map_err(|error| (CloneInitStage::Reseed, error))?;
        set_clock(unix_ns).map_err(|error| (CloneInitStage::Clock, error))?;
        set_identity(&identity.machine_id).map_err(|error| (CloneInitStage::Identity, error))?;

        // Re-exec PID 1 so its AT_RANDOM and process state come from the reseeded kernel.
        let bootstrap = CloneBootstrap::prepare(identity, listener, stream)
            .map_err(|error| (CloneInitStage::Reexec, error))?;
        Err::<std::convert::Infallible, _>((CloneInitStage::Reexec, bootstrap.command().exec()))
    })();
    result.unwrap_err()
}

fn clone_failure(recoverable: bool, stage: CloneInitStage, error: &io::Error) -> Reply {
    eprintln!("clone initialization failed at {stage:?}: {error}");
    failed_clone_reply(recoverable, stage)
}

fn failed_clone_reply(recoverable: bool, stage: CloneInitStage) -> Reply {
    if recoverable {
        Reply::CloneInitFailed(stage)
    } else {
        Reply::Failed
    }
}

fn valid_clone_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn set_identity(machine_id: &str) -> io::Result<()> {
    if !valid_clone_id(machine_id) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let previous_hostname = kernel_hostname()?;
    let hostname = format!("pp-{machine_id}");
    register_hostname(Path::new("/etc/hosts"), &hostname, Some(&previous_hostname))?;
    syscall_result(unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) })?;
    fs::write("/etc/hostname", format!("{hostname}\n"))?;
    fs::write("/etc/machine-id", format!("{machine_id}\n"))?;
    fs::create_dir_all("/var/lib/dbus")?;
    match fs::remove_file("/var/lib/dbus/machine-id") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    symlink("/etc/machine-id", "/var/lib/dbus/machine-id")
}

fn kernel_hostname() -> io::Result<String> {
    let mut hostname = fs::read_to_string("/proc/sys/kernel/hostname")?;
    if hostname.ends_with('\n') {
        hostname.pop();
    }
    validate_hostname(&hostname)?;
    Ok(hostname)
}

fn validate_hostname(hostname: &str) -> io::Result<()> {
    let valid_label = |label: &str| {
        let bytes = label.as_bytes();
        bytes.len() <= 63
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    };
    if hostname.len() <= 64
        && hostname
            .strip_suffix('.')
            .unwrap_or(hostname)
            .split('.')
            .all(valid_label)
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid kernel hostname",
        ))
    }
}

fn register_hostname(path: &Path, hostname: &str, previous: Option<&str>) -> io::Result<()> {
    validate_hostname(hostname)?;
    let (metadata, hosts) = match fs::symlink_metadata(path) {
        Ok(_) => {
            let metadata = fs::metadata(path)?;
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "/etc/hosts must be a regular file",
                ));
            }
            (Some(metadata), fs::read(path)?)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (
            None,
            b"127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n".to_vec(),
        ),
        Err(error) => return Err(error),
    };
    let updated = hosts_with_hostname(&hosts, hostname, previous);
    if metadata.is_some() && updated == hosts {
        return Ok(());
    }
    let mut replacement =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    replacement.write_all(&updated)?;
    let mode = if let Some(metadata) = metadata {
        fchown(
            replacement.as_file(),
            Some(metadata.uid()),
            Some(metadata.gid()),
        )?;
        metadata.permissions().mode()
    } else {
        0o644
    };
    replacement
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    replacement.as_file().sync_all()?;
    replacement.persist(path)?;
    Ok(())
}

fn managed_hostname_entry(hostname: &str) -> String {
    format!("127.0.1.1 {hostname} # managed by pp-guest\n")
}

fn hosts_with_hostname(hosts: &[u8], hostname: &str, previous: Option<&str>) -> Vec<u8> {
    let previous_entry = previous.map(managed_hostname_entry);
    let entries = hosts.split_inclusive(|&byte| byte == b'\n').filter(|line| {
        previous_entry
            .as_ref()
            .is_none_or(|entry| *line != entry.as_bytes())
    });
    let has_hostname = entries.clone().any(|line| {
        let mut fields = line
            .split(|&byte| byte == b'#')
            .next()
            .unwrap_or_default()
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let has_address = fields
            .next()
            .and_then(|address| std::str::from_utf8(address).ok())
            .is_some_and(|address| address.parse::<IpAddr>().is_ok());
        has_address && fields.any(|alias| alias.eq_ignore_ascii_case(hostname.as_bytes()))
    });
    let mut updated = Vec::new();
    if !has_hostname {
        updated.extend(managed_hostname_entry(hostname).bytes());
    }
    updated.extend(entries.flatten().copied());
    updated
}

#[cfg(test)]
mod hostname_tests {
    use super::*;

    #[test]
    fn cold_boot_adds_the_hostname_without_changing_image_entries() {
        let image_hosts = b"127.0.0.1 localhost\n192.0.2.1 packages.example # image entry\n";
        let updated = hosts_with_hostname(image_hosts, "paperplanes", None);
        assert_eq!(
            updated,
            b"127.0.1.1 paperplanes # managed by pp-guest\n127.0.0.1 localhost\n192.0.2.1 packages.example # image entry\n"
        );
        assert_eq!(hosts_with_hostname(&updated, "paperplanes", None), updated);
    }

    #[test]
    fn each_clone_replaces_the_template_entry_with_its_own_hostname() {
        let image_hosts =
            b"127.0.1.1 image-alias # managed by pp-guest\n::1 localhost\n# keep this comment\xff";
        let template = hosts_with_hostname(image_hosts, "paperplanes", None);
        for machine_id in ["0".repeat(32), "1".repeat(32)] {
            let hostname = format!("pp-{machine_id}");
            let clone = hosts_with_hostname(&template, &hostname, Some("paperplanes"));
            assert_eq!(clone, hosts_with_hostname(image_hosts, &hostname, None));
        }
    }

    #[test]
    fn respects_existing_hostname_and_preserves_custom_aliases() {
        let image_hosts = b"192.0.2.1 short-name PAPERPLANES # image entry\n";
        assert_eq!(
            hosts_with_hostname(image_hosts, "paperplanes", None),
            image_hosts
        );
        let edited = b"127.0.1.1 paperplanes custom-alias # managed by pp-guest\n";
        assert!(hosts_with_hostname(edited, "pp-clone", Some("paperplanes")).ends_with(edited));
    }

    #[test]
    fn replaces_hosts_without_truncating_open_readers_or_a_symlink_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("image-hosts");
        let path = directory.path().join("hosts");
        let resolver = directory.path().join("resolv.conf");
        let original = b"127.0.0.1 localhost\n";
        fs::write(&target, original).unwrap();
        fs::write(&resolver, b"nameserver 192.0.2.53\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, &path).unwrap();
        let mut reader = File::open(&path).unwrap();

        register_hostname(&path, "pp-clone", None).unwrap();

        let mut old_contents = Vec::new();
        reader.read_to_end(&mut old_contents).unwrap();
        assert_eq!(old_contents, original);
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), original);
        assert_eq!(
            fs::read(&path).unwrap(),
            hosts_with_hostname(original, "pp-clone", None)
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read(&resolver).unwrap(), b"nameserver 192.0.2.53\n");
    }

    #[test]
    fn rejects_invalid_hostname_and_non_regular_hosts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hosts");
        for hostname in [
            "",
            "hostname # comment",
            "hostname\n127.0.0.1 other",
            "a..b",
            "name\0alias",
        ] {
            assert_eq!(
                register_hostname(&path, hostname, None).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert!(!path.exists());
        fs::create_dir(&path).unwrap();
        assert_eq!(
            register_hostname(&path, "pp-clone", None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}

fn reseed(seed: [u8; 32]) -> io::Result<()> {
    // Linux's rand_pool_info has two integer fields followed by the entropy.
    #[repr(C)]
    struct Seed {
        entropy_bits: libc::c_int,
        length: libc::c_int,
        bytes: [u8; 32],
    }
    let random = File::open("/dev/random")?;
    let seed = Seed {
        entropy_bits: 256,
        length: 32,
        bytes: seed,
    };
    let add_entropy = libc::_IOW::<[libc::c_int; 2]>(u32::from(b'R'), 0x03);
    // RNDRESEEDCRNG moves the supplied entropy into the active generator.
    let reseed = libc::_IO(u32::from(b'R'), 0x07);
    syscall_result(unsafe { libc::ioctl(random.as_raw_fd(), add_entropy, ptr::from_ref(&seed)) })?;
    syscall_result(unsafe { libc::ioctl(random.as_raw_fd(), reseed) })
}

fn syscall_result(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_clock(unix_ns: u64) -> io::Result<()> {
    let time = libc::timespec {
        tv_sec: (unix_ns / 1_000_000_000)
            .try_into()
            .map_err(io::Error::other)?,
        tv_nsec: (unix_ns % 1_000_000_000) as libc::c_long,
    };
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn check_path(path: &str) -> io::Result<()> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn read(path: &str) -> io::Result<Vec<u8>> {
    check_path(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    read_regular(file)
}

fn read_regular(file: File) -> io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(bytes)
}

fn write(
    path: &str,
    stream: &UnixStream,
    write_bytes: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    check_path(path)?;
    let (parent, name, existing) = write_destination(PathBuf::from(path))?;
    let directory = fd_path(&parent);
    let destination = directory.join(name);
    let mut staging = tempfile::NamedTempFile::new_in(&directory)?;
    write_bytes(staging.as_file_mut())?;
    if let Some(existing) = &existing {
        let file = staging.as_file();
        let metadata = file.metadata()?;
        if (metadata.uid(), metadata.gid()) != (existing.uid(), existing.gid()) {
            fchown(file, Some(existing.uid()), Some(existing.gid()))?;
        }
        file.set_permissions(fs::Permissions::from_mode(existing.mode() & 0o7777))?;
    }
    staging.as_file().sync_all()?;
    if disconnected(stream)? {
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    // The rename is the commit point. A later directory fsync error is reported
    // to the caller even though the new contents are already visible.
    if existing.is_some() {
        staging.persist(destination)?;
    } else {
        staging.persist_noclobber(destination)?;
    }
    // Make the new directory entry durable. `parent` is an O_PATH handle, so
    // reopen the directory through it to get a descriptor that supports fsync.
    File::open(&directory)?.sync_all()
}

fn fd_path(file: &File) -> PathBuf {
    Path::new("/proc/self/fd").join(file.as_raw_fd().to_string())
}

fn write_destination(mut path: PathBuf) -> io::Result<(File, OsString, Option<Metadata>)> {
    let open_directory = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(path)
    };
    let mut parent = open_directory(Path::new("/"))?;
    // Follow final symlinks (including dangling ones), keeping each relative
    // target anchored to the directory that contains the link.
    for _ in 0..=40 {
        let name = path
            .as_os_str()
            .as_bytes()
            .rsplit(|&byte| byte == b'/')
            .next();
        if matches!(name, Some(b"" | b"." | b"..")) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        let resolved = fd_path(&parent).join(&path);
        parent = open_directory(resolved.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let name = OsStr::from_bytes(name.ok_or(io::ErrorKind::InvalidInput)?);
        let destination = fd_path(&parent).join(name);
        let existing = match destination.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => {
                path = destination.read_link()?;
                continue;
            }
            Ok(metadata) if metadata.is_dir() => return Err(io::ErrorKind::IsADirectory.into()),
            Ok(metadata) if !metadata.is_file() => return Err(io::ErrorKind::InvalidInput.into()),
            Ok(_) => Some(open_writable_regular(&destination)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        return Ok((parent, name.to_owned(), existing));
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

fn open_writable_regular(path: &Path) -> io::Result<Metadata> {
    // Check the same write permissions as the in-place writer without changing
    // the file or following a symlink swapped in since the metadata lookup.
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(metadata)
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    const ORIGINAL: &[u8] = b"original\0contents";

    fn assert_unchanged(path: &Path, before: &Metadata) {
        let after = path.metadata().unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.len(), before.len());
        assert_eq!(after.mode(), before.mode());
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        assert_eq!(after.accessed().unwrap(), before.accessed().unwrap());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(after.ctime(), before.ctime());
        assert_eq!(after.ctime_nsec(), before.ctime_nsec());
        assert_eq!(fs::read(path).unwrap(), ORIGINAL);
        assert_eq!(path.parent().unwrap().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn disk_write_failure_and_disconnect_discard_the_staged_upload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing");
        fs::write(&path, ORIGINAL).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        for failure in [libc::ENOSPC, libc::EPIPE] {
            let before = path.metadata().unwrap();
            let (host, guest) = UnixStream::pair().unwrap();
            let result = write(path.to_str().unwrap(), &guest, |staging| {
                staging.write_all(b"partial replacement")?;
                if failure == libc::ENOSPC {
                    return Err(io::Error::from_raw_os_error(failure));
                }
                host.shutdown(std::net::Shutdown::Both)?;
                Ok(())
            });
            let error = result.unwrap_err();
            if failure == libc::ENOSPC {
                assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
            } else {
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            }
            assert_unchanged(&path, &before);
        }
    }

    #[test]
    fn oversized_and_truncated_guest_requests_leave_the_file_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing");
        fs::write(&path, ORIGINAL).unwrap();
        let before = path.metadata().unwrap();
        let request = Request::WriteAtomic {
            path: path.to_str().unwrap().to_owned(),
            data: FileData::encode(&vec![0; MAX_FILE_BYTES + 1]),
        };
        let (mut host, mut guest) = UnixStream::pair().unwrap();
        let mut frame = Vec::new();
        pp_guest::write_frame(&mut frame, &request).unwrap();
        host.write_all(&frame[..128]).unwrap();
        drop(host);
        assert_eq!(
            pp_guest::read_frame::<Request>(&mut guest)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof,
        );
        assert!(matches!(
            handle(request, Instant::now(), &guest),
            Reply::Invalid
        ));
        assert_unchanged(&path, &before);
    }

    #[test]
    fn successful_upload_follows_links_and_preserves_existing_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let path = directory.path().join("existing");
        fs::write(&path, ORIGINAL).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            fchown(File::open(&path).unwrap(), Some(65534), Some(65534)).unwrap();
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let before = path.metadata().unwrap();
        let mut reader = File::open(&path).unwrap();
        let link = nested.join("link");
        symlink("../existing", &link).unwrap();
        let alias = directory.path().join("alias");
        symlink(&nested, &alias).unwrap();
        let (_host, guest) = UnixStream::pair().unwrap();
        let request = Request::WriteAtomic {
            path: alias.join("link").to_str().unwrap().to_owned(),
            data: FileData::encode(b"replacement"),
        };
        assert!(matches!(handle(request, Instant::now(), &guest), Reply::Ok));
        assert_eq!(fs::read(&link).unwrap(), b"replacement");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("../existing"));
        let after = path.metadata().unwrap();
        assert_eq!(after.mode(), before.mode());
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        let mut bytes = Vec::new();
        // The reader opened before the upload keeps the replaced inode, so it still sees the old bytes.
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, ORIGINAL);

        let new_file = directory.path().join("new");
        let dangling = nested.join("dangling");
        symlink(&new_file, &dangling).unwrap();
        let request = Request::Write {
            path: dangling.to_str().unwrap().to_owned(),
            data: FileData::encode(b"new contents"),
        };
        assert!(matches!(handle(request, Instant::now(), &guest), Reply::Ok));
        assert_eq!(fs::read_link(&dangling).unwrap(), new_file);
        assert_eq!(fs::read(&new_file).unwrap(), b"new contents");
        assert_eq!(new_file.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(directory.path().read_dir().unwrap().count(), 4);
        assert_eq!(nested.read_dir().unwrap().count(), 2);
    }
}

fn hosted_open(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let root = File::open("/")?;
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    let name = CString::new(relative.as_os_str().as_bytes())?;
    // SAFETY: An open_how contains integer fields only.
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: Both arguments live through the call, and a successful fd is owned.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            name.as_ptr(),
            &how,
            mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(
            if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::EXDEV)) {
                io::ErrorKind::InvalidInput.into()
            } else {
                error
            },
        );
    }
    Ok(unsafe { File::from_raw_fd(fd as RawFd) })
}

fn hosted_read(path: &str) -> io::Result<Vec<u8>> {
    if !pp_guest::valid_hosted_file_path(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    read_regular(hosted_open(
        Path::new(path),
        libc::O_RDONLY | libc::O_NONBLOCK,
    )?)
}

fn hosted_write(path: &str, bytes: &[u8]) -> io::Result<()> {
    if !pp_guest::valid_hosted_file_path(path) || bytes.len() > MAX_FILE_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = Path::new(path);
    let parent = hosted_open(
        path.parent().ok_or(io::ErrorKind::InvalidInput)?,
        libc::O_RDONLY | libc::O_DIRECTORY,
    )?;
    // Keep staging and publication in the directory we opened, even if its name
    // changes. Rename atomically replaces a directory entry without following it.
    let directory = fd_path(&parent);
    let destination = directory.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if !metadata.is_file() => return Err(io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut staging = tempfile::NamedTempFile::new_in(directory)?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    staging.persist(destination)?;
    parent.sync_all()
}

#[test]
fn hosted_upload_replaces_a_file_atomically_and_rejects_symlinks() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    fs::write(&file, b"original").unwrap();
    let mut open_reader = File::open(&file).unwrap();
    let path = file.to_str().unwrap();
    hosted_write(path, b"new").unwrap();
    assert_eq!(hosted_read(path).unwrap(), b"new");
    let mut original = Vec::new();
    open_reader.read_to_end(&mut original).unwrap();
    assert_eq!(original, b"original");

    let link = directory.path().join("link");
    symlink(&file, &link).unwrap();
    assert!(hosted_read(link.to_str().unwrap()).is_err());
    assert!(hosted_write(link.to_str().unwrap(), b"denied").is_err());
    let alias = directory.path().join("alias");
    symlink(directory.path(), &alias).unwrap();
    assert!(hosted_write(alias.join("file").to_str().unwrap(), b"denied").is_err());
    assert!(hosted_write(path, &vec![0; MAX_FILE_BYTES + 1]).is_err());
    assert_eq!(hosted_read(path).unwrap(), b"new");
}

fn disconnected(stream: &UnixStream) -> io::Result<bool> {
    // The host sends one request and then reads the reply. Readability here
    // means EOF or unexpected input. POLLHUP also covers a failed transport.
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        };
    }
    Ok(ready > 0)
}

fn exec(
    request: ExecRequest,
    accepted: Instant,
    vm_stats: bool,
    stream: &UnixStream,
    directory: &Path,
) -> io::Result<ExecReply> {
    if disconnected(stream)? {
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    let received = Instant::now();
    let io_before = GuestIo::sample();
    let (program, args) = request
        .argv
        .split_first()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let timeout = Duration::from_millis(exec_timeout(request.timeout_ms).into());
    let vm_before = vm_stats.then(GuestVm::sample).and_then(Result::ok);
    let mut child = match Command::new(program)
        .args(args)
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("HOME", "/root")
        .env("LANG", "C.UTF-8")
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.kind() == io::ErrorKind::PermissionDenied =>
        {
            return Ok(ExecReply {
                result: ExecResult {
                    exit_code: if error.kind() == io::ErrorKind::NotFound {
                        127
                    } else {
                        126
                    },
                    stdout: String::new(),
                    stderr: error.to_string(),
                    guest_oom_kills: None,
                    timed_out: None,
                },
                timings: None,
            });
        }
        Err(error) => return Err(error),
    };
    let spawned = Instant::now();
    let mut stdout = Output::new(child.stdout.take().expect("stdout is piped"));
    let mut stderr = Output::new(child.stderr.take().expect("stderr is piped"));
    let deadline = Instant::now() + timeout;
    let result = (|| -> io::Result<Option<i32>> {
        stdout.nonblocking()?;
        stderr.nonblocking()?;
        loop {
            if disconnected(stream)? {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            stdout.drain()?;
            stderr.drain()?;
            if let Some(status) = child.try_wait()? {
                stdout.drain()?;
                stderr.drain()?;
                return Ok(Some(
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                ));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(2));
        }
    })();
    if !matches!(result, Ok(Some(_))) {
        // The child is placed in its own group so command descendants receive the timeout signal.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    let exited = Instant::now();
    let io_after = GuestIo::sample();
    let vm = vm_before.and_then(|before| {
        let after = GuestVm::sample()
            .or_else(|_| GuestVm::sample())
            .inspect_err(|error| {
                eprintln!("pp-guest: could not read /proc/vmstat after exec: {error}")
            })
            .ok()?;
        Some((before, after))
    });
    let guest_oom_kills = vm
        .as_ref()
        .and_then(|(before, after)| delta(before.oom_kill, after.oom_kill))
        .filter(|&count| count > 0);
    let result = result?;
    let exit_code = result.unwrap_or(124);
    Ok(ExecReply {
        result: ExecResult {
            exit_code,
            timed_out: (exit_code == 124).then_some(result.is_none()),
            stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
            guest_oom_kills,
        },
        timings: Some(ExecTimings {
            receive_us: received.duration_since(accepted).as_micros() as u64,
            spawn_us: spawned.duration_since(received).as_micros() as u64,
            run_us: exited.duration_since(spawned).as_micros() as u64,
            read_bytes: delta(io_before.read_bytes, io_after.read_bytes),
            write_bytes: delta(io_before.write_bytes, io_after.write_bytes),
            rx_bytes: delta(io_before.rx_bytes, io_after.rx_bytes),
            tx_bytes: delta(io_before.tx_bytes, io_after.tx_bytes),
            vm: vm.map(|(before, after)| Box::new(before.delta(after))),
        }),
    })
}

fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    after?.checked_sub(before?)
}

#[derive(Default)]
struct GuestVm {
    oom_kill: Option<u64>,
    stats: ExecVmCounters,
}

impl GuestVm {
    fn sample() -> io::Result<Self> {
        let contents = fs::read_to_string("/proc/vmstat")?;
        Ok(Self::parse(&contents))
    }

    fn parse(contents: &str) -> Self {
        let mut vm = Self::default();
        for line in contents.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let counter = match key {
                "oom_kill" => &mut vm.oom_kill,
                "pgmajfault" => &mut vm.stats.major_faults,
                "pgscan_direct" => &mut vm.stats.scanned_direct,
                "pgscan_kswapd" => &mut vm.stats.scanned_kswapd,
                "pgsteal_direct" => &mut vm.stats.reclaimed_direct,
                "pgsteal_kswapd" => &mut vm.stats.reclaimed_kswapd,
                _ => continue,
            };
            *counter = value.trim().parse().ok();
        }
        vm
    }

    fn delta(self, after: Self) -> ExecVmCounters {
        ExecVmCounters {
            major_faults: delta(self.stats.major_faults, after.stats.major_faults),
            scanned_direct: delta(self.stats.scanned_direct, after.stats.scanned_direct),
            scanned_kswapd: delta(self.stats.scanned_kswapd, after.stats.scanned_kswapd),
            reclaimed_direct: delta(self.stats.reclaimed_direct, after.stats.reclaimed_direct),
            reclaimed_kswapd: delta(self.stats.reclaimed_kswapd, after.stats.reclaimed_kswapd),
        }
    }
}

#[test]
fn vmstat_preserves_unavailable_counters_and_distinguishes_oom_kills() {
    let before = GuestVm::parse(
        "oom_kill 2
pgmajfault 4
pgscan_direct 5
pgscan_direct_throttle 100
pgscan_kswapd 10
pgsteal_direct 12
",
    );
    let after = GuestVm::parse(
        "oom_kill 3
pgmajfault 4
pgscan_direct 16
pgscan_direct_throttle 200
pgscan_kswapd 7
pgsteal_direct invalid
pgsteal_kswapd 19
",
    );
    assert_eq!(delta(before.oom_kill, after.oom_kill), Some(1));
    assert_eq!(
        GuestVm::parse(
            "oom_kill 0
"
        )
        .oom_kill,
        Some(0)
    );
    assert_eq!(GuestVm::parse("").oom_kill, None);
    assert_eq!(
        before.delta(after),
        ExecVmCounters {
            major_faults: Some(0),
            scanned_direct: Some(11),
            ..ExecVmCounters::default()
        }
    );
}

struct GuestIo {
    read_bytes: Option<u64>,
    write_bytes: Option<u64>,
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
}

impl GuestIo {
    fn sample() -> Self {
        let disk = fs::read_to_string("/proc/diskstats")
            .ok()
            .and_then(|stats| disk_bytes(&stats));
        let net = fs::read_to_string("/proc/net/dev").ok();
        let eth0 = net.as_deref().and_then(|stats| {
            stats.lines().find_map(|line| {
                let (device, counters) = line.split_once(':')?;
                (device.trim() == "eth0").then_some(counters)
            })
        });
        let net_bytes = |column| eth0?.split_whitespace().nth(column)?.parse().ok();
        Self {
            read_bytes: disk.map(|(read, _)| read),
            write_bytes: disk.map(|(_, write)| write),
            rx_bytes: net_bytes(0),
            tx_bytes: net_bytes(8),
        }
    }
}

fn disk_bytes(stats: &str) -> Option<(u64, u64)> {
    let (mut read, mut write) = (0_u64, 0_u64);
    let mut found = false;
    for line in stats.lines() {
        let mut columns = line.split_whitespace().skip(2);
        if matches!(columns.next(), Some("vda" | "vdb")) {
            found = true;
            read = read.checked_add(columns.nth(2)?.parse().ok()?)?;
            write = write.checked_add(columns.nth(3)?.parse().ok()?)?;
        }
    }
    found.then_some((read.checked_mul(512)?, write.checked_mul(512)?))
}

// A slow disk can finish nothing for a while. Requests in progress show that.
fn disk_waiting(stats: &str) -> bool {
    stats.lines().any(|line| {
        let mut columns = line.split_whitespace().skip(2);
        matches!(columns.next(), Some("vda" | "vdb"))
            && columns.nth(8).is_some_and(|requests| requests != "0")
    })
}

#[test]
fn disk_requests_in_progress_count_for_the_guest_drives_only() {
    for (line, waiting) in [
        ("254 0 vda 1 2 3 4 5 6 7 8 0 10 11", false),
        ("254 0 vda 1 2 3 4 5 6 7 8 2 10 11", true),
        ("254 16 vdb 1 2 3 4 5 6 7 8 1 10 11", true),
        ("7 0 loop0 1 2 3 4 5 6 7 8 1 10 11", false),
        ("254 0 vda 1 2", false),
    ] {
        assert_eq!(disk_waiting(line), waiting, "{line}");
    }
}

#[test]
fn disk_counters_include_both_drives_without_counting_partitions() {
    let stats = "\
        254 0 vda 1 2 3 4 5 6 7 8\n\
        254 1 vda1 10 20 30 40 50 60 70 80\n\
        254 16 vdb 1 2 4 4 5 6 9 8\n";
    assert_eq!(disk_bytes(stats), Some((7 * 512, 16 * 512)));
    assert_eq!(disk_bytes(""), None);
    assert_eq!(disk_bytes("254 0 vda 1 2 bad 4 5 6 7 8"), None);
}

#[test]
fn exec_distinguishes_a_guest_timeout_from_an_explicit_exit_124() {
    let directory = tempfile::tempdir().unwrap();
    let (_host, guest) = UnixStream::pair().unwrap();
    for (command, timeout, timed_out) in [("exec sleep 30", 20, true), ("exit 124", 1000, false)] {
        let output = exec(
            ExecRequest {
                argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
                timeout_ms: Some(timeout),
            },
            Instant::now(),
            false,
            &guest,
            directory.path(),
        )
        .unwrap();
        assert_eq!(output.result.exit_code, 124);
        assert_eq!(output.result.timed_out, Some(timed_out));
        assert!(output.result.stdout.is_empty());
        assert!(output.result.stderr.is_empty());
    }
}

#[test]
#[ignore = "runs for the full five-minute command limit"]
fn exec_returns_a_timeout_at_the_maximum() {
    let directory = tempfile::tempdir().unwrap();
    let (_host, guest) = UnixStream::pair().unwrap();
    let started = Instant::now();
    let output = exec(
        ExecRequest {
            argv: vec!["/bin/sleep".into(), "600".into()],
            timeout_ms: Some(pp_guest::MAX_EXEC_TIMEOUT_MS),
        },
        started,
        false,
        &guest,
        directory.path(),
    )
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(pp_guest::MAX_EXEC_TIMEOUT_MS.into()));
    assert_eq!(output.result.exit_code, 124);
    assert_eq!(output.result.timed_out, Some(true));
}

#[test]
fn exec_disconnect_kills_the_command_while_another_exec_can_complete() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let (host, guest) = UnixStream::pair().unwrap();
    let long = thread::spawn(move || {
        exec(
            ExecRequest {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf ready > ready; exec sleep 30".into(),
                ],
                timeout_ms: Some(30_000),
            },
            Instant::now(),
            false,
            &guest,
            &path,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !directory.path().join("ready").exists() {
        assert!(Instant::now() < deadline, "long exec did not start");
        thread::sleep(Duration::from_millis(5));
    }
    let (_short_host, short_guest) = UnixStream::pair().unwrap();
    let output = exec(
        ExecRequest {
            argv: vec!["/bin/cat".into(), "ready".into()],
            timeout_ms: Some(1_000),
        },
        Instant::now(),
        false,
        &short_guest,
        directory.path(),
    )
    .unwrap();
    assert_eq!(output.result.stdout, "ready");
    assert!(!long.is_finished());
    drop(host);
    assert_eq!(
        long.join().unwrap().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

struct Output<T> {
    pipe: T,
    bytes: Vec<u8>,
}

impl<T: Read + AsRawFd> Output<T> {
    fn new(pipe: T) -> Self {
        Self {
            pipe,
            bytes: Vec::new(),
        }
    }

    fn nonblocking(&self) -> io::Result<()> {
        if unsafe { libc::fcntl(self.pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn drain(&mut self) -> io::Result<()> {
        let mut buffer = [0; 8192];
        for _ in 0..16 {
            match self.pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let retained = count.min(MAX_EXEC_OUTPUT - self.bytes.len());
                    self.bytes.extend_from_slice(&buffer[..retained]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
