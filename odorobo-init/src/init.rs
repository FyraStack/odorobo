use std::convert::Infallible;
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs;
use std::io::{self, Read as _};
use std::os::fd::RawFd;
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::image::{ImageConfig, ImageConfigDocument};
use crate::net;
use tracing::{error, info, warn};

const ROOTFS_TAG: &CStr = c"rootfs";
const ROOT_MOUNT: &str = "/newroot";
const UPPER_MOUNT: &str = "/upper";
const UPPER_DIR: &str = "/upper/rootfs.upper";
const WORK_DIR: &str = "/upper/rootfs.work";
const OVERLAY_MOUNT: &str = "/overlay";
const CONFIG_FILE: &str = "/newroot/.odorobo-config.json";
const MAX_CONFIG_BYTES: usize = 1 << 20;
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const FALLBACK_INIT: [&str; 4] = ["/sbin/init", "/etc/init", "/bin/init", "/bin/sh"];

const HANDLED_SIGNALS: [libc::c_int; 5] = [
    libc::SIGCHLD,
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGHUP,
];

const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .compact()
        .init();
}

pub fn run() -> ExitCode {
    init_logging();
    // SAFETY: getpid takes no arguments and cannot fail.
    let pid = unsafe { libc::getpid() };
    if pid != 1 {
        error!(pid, "must run as PID 1");
        return ExitCode::FAILURE;
    }
    restore_console();
    match run_pid1() {
        Ok(code) => power_off(code),
        Err(err) => {
            error!(error = %err, "fatal");
            power_off(1)
        }
    }
}

fn restore_console() {
    fs::create_dir_all("/dev").ok();
    // SAFETY: mknod takes a fixed path and a plain device number.
    let result = unsafe {
        libc::mknod(
            c"/dev/console".as_ptr(),
            libc::S_IFCHR | 0o600,
            libc::makedev(5, 1),
        )
    };
    if result < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        return;
    }
    // SAFETY: the node exists at this point, so open returns a console fd.
    let fd = unsafe { libc::open(c"/dev/console".as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        return;
    }
    for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: dup2 duplicates fd onto each standard descriptor.
        unsafe { libc::dup2(fd, target) };
    }
    if fd > libc::STDERR_FILENO {
        // SAFETY: fd is no longer needed after the dup2 calls.
        unsafe { libc::close(fd) };
    }
}

fn run_pid1() -> io::Result<i32> {
    mount_early_filesystems()?;
    if kernel_console_is_virtio() {
        dump_kernel_log();
    }
    let workload = mount_image()?;
    if let Err(err) = net::configure(&workload.network) {
        warn!(%err, "static network configuration failed; continuing without it");
    } else if !workload.network.is_empty() {
        info!(
            interfaces = workload.network.len(),
            "applied static network configuration"
        );
    }
    if let Some(hostname) = &workload.hostname {
        match set_hostname(hostname) {
            Ok(()) => info!(hostname, "hostname set"),
            Err(err) => warn!(%err, hostname, "cannot set the hostname"),
        }
    }
    let read_fd = signal_pipe()?;
    install_signal_handlers()?;

    // Workload gets its own PID namespace; SAFETY: single-threaded, plain flags.
    if unsafe { libc::unshare(libc::CLONE_NEWPID) } < 0 {
        return Err(with_context(
            io::Error::last_os_error(),
            "creating the workload PID namespace",
        ));
    }

    // SAFETY: the process is single-threaded here, so fork is safe.
    let child = unsafe { libc::fork() };
    match child {
        0 => child_main(&workload),
        pid if pid > 0 => {
            // Session-leader child must not be preset as process-group leader (race).
            if !workload_uses_virtio_console() {
                // SAFETY: pid is a live child.
                unsafe { libc::setpgid(pid, pid) };
            }
            info!(pid, args = ?workload.process.args(), "workload started");
            let info = supervise(pid, read_fd)?;
            info!(
                description = %info.description,
                status = info.code,
                "workload exited"
            );
            Ok(info.code)
        }
        _ => Err(io::Error::last_os_error()),
    }
}

fn kernel_cmdline() -> String {
    fs::read_to_string("/proc/cmdline").unwrap_or_default()
}

fn kernel_console_is_virtio() -> bool {
    kernel_cmdline()
        .split_ascii_whitespace()
        .any(|argument| argument == "console=hvc0")
}

fn workload_uses_virtio_console() -> bool {
    !kernel_console_is_virtio()
}

fn attach_workload_console(attach_stdin: bool) {
    // SAFETY: opening a fixed device path read-write.
    let fd = unsafe { libc::open(c"/dev/hvc0".as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        warn!(
            error = %io::Error::last_os_error(),
            "cannot open /dev/hvc0; the workload keeps the init console"
        );
        return;
    }
    for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: dup2 duplicates fd onto each standard descriptor.
        unsafe { libc::dup2(fd, target) };
    }
    if attach_stdin {
        // SAFETY: dup2 duplicates fd onto the standard input descriptor.
        unsafe { libc::dup2(fd, libc::STDIN_FILENO) };
    } else {
        // SAFETY: opening a fixed device path read-only.
        let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        if null >= 0 {
            // SAFETY: dup2 duplicates null onto the standard input descriptor.
            unsafe { libc::dup2(null, libc::STDIN_FILENO) };
            if null > libc::STDERR_FILENO {
                // SAFETY: null is no longer needed after the dup2 call.
                unsafe { libc::close(null) };
            }
        } else {
            warn!(
                error = %io::Error::last_os_error(),
                "cannot open /dev/null; closing the workload's stdin"
            );
            // SAFETY: closing an inherited descriptor.
            unsafe { libc::close(libc::STDIN_FILENO) };
        }
    }
    // SAFETY: child has no controlling terminal yet.
    if unsafe { libc::setsid() } >= 0 {
        // SAFETY: fd is an open tty and the process is now a session leader.
        unsafe { libc::ioctl(fd, libc::TIOCSCTTY, 0) };
    } else {
        warn!(
            error = %io::Error::last_os_error(),
            "workload console cannot become the controlling terminal"
        );
    }
    if fd > libc::STDERR_FILENO {
        // SAFETY: fd is no longer needed after the dup2 calls.
        unsafe { libc::close(fd) };
    }
}

/// Print pre-virtio-console kernel log from the ring buffer.
fn dump_kernel_log() {
    use std::io::Write as _;

    const SYSLOG_ACTION_READ_ALL: libc::c_int = 3;
    const SYSLOG_ACTION_SIZE_BUFFER: libc::c_int = 10;
    const MAX_KERNEL_LOG_BYTES: usize = 1 << 20;
    // SAFETY: a size query passes no buffer.
    let size = unsafe { libc::klogctl(SYSLOG_ACTION_SIZE_BUFFER, std::ptr::null_mut(), 0) };
    let Ok(len) = usize::try_from(size) else {
        return;
    };
    let len = len.min(MAX_KERNEL_LOG_BYTES);
    if len == 0 {
        return;
    }
    let mut buffer = vec![0_u8; len];
    // SAFETY: buffer is a writable region of the length given to klogctl.
    let read = unsafe {
        libc::klogctl(
            SYSLOG_ACTION_READ_ALL,
            buffer.as_mut_ptr().cast::<libc::c_char>(),
            libc::c_int::try_from(len).unwrap_or(libc::c_int::MAX),
        )
    };
    let Ok(read) = usize::try_from(read) else {
        return;
    };
    // Drop syslog prefixes: console output has none.
    let mut text = Vec::with_capacity(read);
    for line in buffer[..read].split_inclusive(|byte| *byte == b'\n') {
        text.extend_from_slice(strip_level_prefix(line));
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "a missing console must not stop the init"
    )]
    let _: io::Result<()> = std::io::stdout().write_all(&text);
}

fn strip_level_prefix(line: &[u8]) -> &[u8] {
    let Some(rest) = line.strip_prefix(b"<") else {
        return line;
    };
    let Some(end) = rest.iter().position(|byte| *byte == b'>') else {
        return line;
    };
    if end == 0 || end > 3 || !rest[..end].iter().all(u8::is_ascii_digit) {
        return line;
    }
    rest.get(end..)
        .and_then(|tail| tail.get(1..))
        .unwrap_or(line)
}

fn child_main(workload: &Workload) -> ! {
    if workload_uses_virtio_console() {
        attach_workload_console(workload.stdin);
    }
    // SAFETY: pid 0 means the calling process.
    unsafe { libc::setpgid(0, 0) };
    for signal in HANDLED_SIGNALS {
        // SAFETY: restoring the default disposition is always valid.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
    mount_workload_proc();
    match exec_workload(&workload.process) {
        Ok(never) => match never {},
        Err(err) => {
            error!(error = %err, "cannot start workload");
            // SAFETY: _exit terminates the child without running destructors.
            unsafe { libc::_exit(127) }
        }
    }
}

fn mount_workload_proc() {
    let mounted = mount_fs(
        Some(c"proc"),
        "/proc",
        Some(c"proc"),
        libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
        None,
    );
    if let Err(err) = mounted {
        // A boot without /proc is degraded but still better than not starting the workload at all.
        warn!(error = %err, "cannot mount the workload's /proc");
    }
}

fn mount_early_filesystems() -> io::Result<()> {
    for directory in ["/proc", "/sys", "/dev", ROOT_MOUNT] {
        fs::create_dir_all(directory)
            .map_err(|err| with_context(err, format!("creating {directory}")))?;
    }
    // The initramfs root must not propagate mounts into the image root.
    mount_fs(None, "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    mount_or_busy(c"devtmpfs", "/dev", c"devtmpfs", libc::MS_NOSUID, None)?;
    mount_or_busy(
        c"proc",
        "/proc",
        c"proc",
        libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
        None,
    )?;
    mount_or_busy(
        c"sysfs",
        "/sys",
        c"sysfs",
        libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
        None,
    )?;
    Ok(())
}

struct Workload {
    process: ImageConfig,
    stdin: bool,
    network: Vec<net::InterfaceConfig>,
    hostname: Option<String>,
}

fn set_hostname(name: &str) -> io::Result<()> {
    // SAFETY: the name is a valid byte slice and its length is passed.
    let result = unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn interface_configs(document: &ImageConfigDocument) -> io::Result<Vec<net::InterfaceConfig>> {
    document
        .network()
        .iter()
        .map(|nic| {
            let addresses = nic
                .addresses
                .iter()
                .map(|address| {
                    address.parse().map_err(|err| {
                        with_context(err, format!("address {address:?} on {}", nic.mac))
                    })
                })
                .collect::<io::Result<Vec<_>>>()?;
            let gateway = nic
                .gateway
                .as_deref()
                .map(|gateway| {
                    gateway.parse::<std::net::IpAddr>().map_err(|err| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid gateway {gateway:?} on {}: {err}", nic.mac),
                        )
                    })
                })
                .transpose()?;
            Ok(net::InterfaceConfig {
                mac: nic.mac.clone(),
                addresses,
                gateway,
                mtu: nic.mtu,
            })
        })
        .collect()
}

fn mount_image() -> io::Result<Workload> {
    mount_fs(Some(ROOTFS_TAG), ROOT_MOUNT, Some(c"virtiofs"), 0, None)
        .map_err(|err| with_context(err, format!("mounting the image at {ROOT_MOUNT}")))?;
    // Read config now: switch_root makes the share unreachable.
    let document =
        read_config().map_err(|err| with_context(err, format!("reading {CONFIG_FILE}")))?;
    let stdin = document.stdin();
    let upper_bytes = document.tmpfs_upper_bytes();
    let network = interface_configs(&document).map_err(|err| {
        with_context(
            err,
            format!("reading the static network configuration from {CONFIG_FILE}"),
        )
    })?;
    let hostname = document.hostname().map(str::to_owned);
    let config = document.config;

    let root = match upper_bytes {
        Some(bytes) => mount_ephemeral_root(bytes)?,
        None => ROOT_MOUNT.to_owned(),
    };

    for mount in ["/proc", "/sys", "/dev"] {
        early_mount(&root, mount)?;
    }

    switch_root(&root)?;
    let args = config.args();
    let program = args
        .first()
        .cloned()
        .unwrap_or_else(|| FALLBACK_INIT.join(" or "));
    info!(
        %program,
        environment = config.env().len(),
        "image mounted; running workload"
    );
    Ok(Workload {
        process: config,
        stdin,
        network,
        hostname,
    })
}

fn early_mount(root: &str, mount: &str) -> io::Result<()> {
    let target = format!("{root}{mount}");
    if let Err(err) = fs::create_dir_all(&target) {
        // Warn and continue: a read-only image may lack mount points.
        warn!(%target, mount = %mount, %err, "cannot create mount target; skipping the mount");
        return Ok(());
    }
    let source = cstring(mount, "mount source")?;
    mount_fs(Some(&source), &target, None, libc::MS_MOVE, None)
        .map_err(|err| with_context(err, format!("moving {mount} into the image")))
}

/// Ephemeral root: tmpfs upper, image as read-only lower.
fn mount_ephemeral_root(upper_bytes: u64) -> io::Result<String> {
    create_directories([UPPER_MOUNT, OVERLAY_MOUNT])?;

    let tmpfs_options = cstring(&format!("size={upper_bytes},mode=0700"), "tmpfs options")?;
    mount_fs(
        Some(c"tmpfs"),
        UPPER_MOUNT,
        Some(c"tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(&tmpfs_options),
    )
    .map_err(|err| with_context(err, format!("mounting the {upper_bytes}-byte tmpfs upper")))?;

    create_directories([UPPER_DIR, WORK_DIR])?;

    let overlay_options = cstring(
        &format!("lowerdir={ROOT_MOUNT},upperdir={UPPER_DIR},workdir={WORK_DIR},redirect_dir=on"),
        "overlay options",
    )?;
    mount_fs(
        Some(c"overlay"),
        OVERLAY_MOUNT,
        Some(c"overlay"),
        0,
        Some(&overlay_options),
    )
    .map_err(|err| with_context(err, format!("mounting the overlay at {OVERLAY_MOUNT}")))?;

    info!(upper_bytes, root = %ROOT_MOUNT, "ephemeral root merged");
    Ok(OVERLAY_MOUNT.to_owned())
}

fn create_directories<const N: usize>(directories: [&str; N]) -> io::Result<()> {
    for directory in directories {
        fs::create_dir_all(directory)
            .map_err(|err| with_context(err, format!("creating {directory}")))?;
    }
    Ok(())
}

fn read_config() -> io::Result<ImageConfigDocument> {
    let mut file = fs::File::open(CONFIG_FILE)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_CONFIG_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{CONFIG_FILE} is larger than {MAX_CONFIG_BYTES} bytes"),
        ));
    }
    ImageConfigDocument::parse(&bytes)
}

/// Overmount + chroot: pivot_root refuses the initramfs root.
fn switch_root(root: &str) -> io::Result<()> {
    std::env::set_current_dir(root).map_err(|err| with_context(err, format!("entering {root}")))?;
    let source = cstring(".", "switch root")?;
    let root_slash = cstring("/", "switch root target")?;
    // SAFETY: pointers are null or valid NUL-terminated strings.
    if unsafe {
        libc::mount(
            source.as_ptr(),
            root_slash.as_ptr(),
            std::ptr::null(),
            libc::MS_MOVE,
            std::ptr::null(),
        )
    } < 0
    {
        return Err(with_context(
            io::Error::last_os_error(),
            "moving the workload root over the initramfs root",
        ));
    }
    // SAFETY: "." resolves inside the new root, with a NUL terminator added.
    if unsafe { libc::chroot(c".".as_ptr()) } < 0 {
        return Err(with_context(
            io::Error::last_os_error(),
            "chrooting into the workload root",
        ));
    }
    std::env::set_current_dir("/").map_err(|err| with_context(err, "setting / as cwd"))?;
    info!("switched to the workload root; the initramfs mount is hidden underneath");
    Ok(())
}

fn mount_fs(
    source: Option<&CStr>,
    target: &str,
    fstype: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    let target = cstring(target, "mount point")?;
    // SAFETY: pointers are null or valid NUL-terminated strings.
    let result = unsafe {
        libc::mount(
            source.map_or(std::ptr::null(), CStr::as_ptr),
            target.as_ptr(),
            fstype.map_or(std::ptr::null(), CStr::as_ptr),
            flags,
            data.map_or(std::ptr::null(), |data| data.as_ptr().cast()),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mount_or_busy(
    source: &CStr,
    target: &str,
    fstype: &CStr,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    match mount_fs(Some(source), target, Some(fstype), flags, data) {
        Err(err) if err.raw_os_error() == Some(libc::EBUSY) => Ok(()),
        result => result,
    }
}

fn signal_pipe() -> io::Result<RawFd> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes exactly two file descriptors into fds.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    SIGNAL_FD.store(fds[1], Ordering::Relaxed);
    Ok(fds[0])
}

fn install_signal_handlers() -> io::Result<()> {
    // SAFETY: zeroed sigaction is valid before fields are set.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: action.sa_mask is a valid sigset owned by action.
    unsafe { libc::sigemptyset(std::ptr::from_mut(&mut action.sa_mask)) };
    for signal in HANDLED_SIGNALS {
        // SAFETY: action is fully initialized and lives for the call.
        if unsafe { libc::sigaction(signal, std::ptr::from_ref(&action), std::ptr::null_mut()) } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

extern "C" fn handle_signal(signal: libc::c_int) {
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = [u8::try_from(signal).unwrap_or(u8::MAX)];
    // SAFETY: write is async-signal-safe; fd stays open for process life.
    unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
}

fn supervise(child: libc::pid_t, read_fd: RawFd) -> io::Result<ExitInfo> {
    let mut status = None;
    let mut buffer = [0_u8; 64];
    let mut kill_at: Option<Instant> = None;
    loop {
        reap_children(child, &mut status)?;
        if let Some(info) = status {
            return Ok(info);
        }
        let timeout = kill_at.map_or(-1, |deadline| {
            i32::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(i32::MAX)
        });
        let mut poll_fd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll_fd is one initialized pollfd and poll writes only to it.
        let ready = unsafe { libc::poll(std::ptr::from_mut(&mut poll_fd), 1, timeout) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if ready == 0 {
            // SIGKILL can't be ignored by a namespace init.
            signal_workload(child, libc::SIGKILL);
            kill_at = None;
            continue;
        }
        // SAFETY: buffer is valid for buffer.len() bytes of writes.
        let count = unsafe { libc::read(read_fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                continue;
            }
            return Err(err);
        }
        let count = usize::try_from(count).unwrap_or(0);
        for &signal in &buffer[..count] {
            let signal = libc::c_int::from(signal);
            if matches!(signal, libc::SIGTERM | libc::SIGINT | libc::SIGQUIT) {
                kill_at = Instant::now().checked_add(SHUTDOWN_GRACE);
            }
            handle_pending_signal(signal, child);
        }
    }
}

fn handle_pending_signal(signal: libc::c_int, child: libc::pid_t) {
    if signal == libc::SIGCHLD {
        return;
    }
    signal_workload(child, signal);
}

fn signal_workload(child: libc::pid_t, signal: libc::c_int) {
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "a child pid always fits a negated pid_t"
    )]
    // SAFETY: negative pid = child's process group; may already be gone.
    let _sent = unsafe { libc::kill(-child, signal) };
}

fn reap_children(child: libc::pid_t, status: &mut Option<ExitInfo>) -> io::Result<()> {
    loop {
        let mut wait_status = 0;
        // SAFETY: wait_status is a valid out-parameter for waitpid.
        let pid = unsafe { libc::waitpid(-1, std::ptr::from_mut(&mut wait_status), libc::WNOHANG) };
        if pid == 0 {
            return Ok(());
        }
        if pid < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ECHILD) => return Ok(()),
                Some(libc::EINTR) => continue,
                _ => return Err(err),
            }
        }
        if pid == child {
            *status = Some(ExitInfo::from_wait_status(wait_status));
        }
    }
}

struct ExitInfo {
    code: i32,
    description: String,
}

impl ExitInfo {
    fn from_wait_status(status: libc::c_int) -> Self {
        if libc::WIFEXITED(status) {
            let code = libc::WEXITSTATUS(status);
            Self {
                code,
                description: format!("exited with code {code}"),
            }
        } else if libc::WIFSIGNALED(status) {
            let signal = libc::WTERMSIG(status);
            let name = signal_name(signal);
            Self {
                code: 128_i32.saturating_add(signal),
                description: format!("was killed by {name} ({signal})"),
            }
        } else {
            Self {
                code: 1,
                description: format!("ended with wait status {status}"),
            }
        }
    }
}

const fn signal_name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGHUP => "SIGHUP",
        _ => "a signal",
    }
}

fn exec_workload(config: &ImageConfig) -> io::Result<Infallible> {
    let env = build_env(config)?;
    let command = config.args();
    let command = if command.is_empty() {
        vec![find_fallback_init()?.to_owned()]
    } else {
        command
    };
    let program = resolve_program(&command[0], &env)?;

    std::env::set_current_dir(config.working_dir()).map_err(|err| {
        with_context(
            err,
            format!("entering working directory {:?}", config.working_dir()),
        )
    })?;
    if let Some(spec) = config.user_spec() {
        apply_identity(&resolve_identity(spec)?)?;
    }

    let arguments: Vec<CString> = command
        .iter()
        .map(|argument| cstring(argument, "argument"))
        .collect::<io::Result<_>>()?;

    let mut argument_ptrs: Vec<*const libc::c_char> =
        arguments.iter().map(|argument| argument.as_ptr()).collect();
    argument_ptrs.push(std::ptr::null());

    let env: Vec<CString> = env
        .iter()
        .map(|entry| cstring(entry, "environment entry"))
        .collect::<io::Result<_>>()?;

    let mut env_ptrs: Vec<*const libc::c_char> = env.iter().map(|entry| entry.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    // SAFETY: NUL-terminated args/env; program absolute or PATH-resolved.
    unsafe { libc::execve(program.as_ptr(), argument_ptrs.as_ptr(), env_ptrs.as_ptr()) };
    Err(io::Error::last_os_error())
}

fn build_env(config: &ImageConfig) -> io::Result<Vec<String>> {
    let mut env = Vec::with_capacity(config.env().len().saturating_add(1));
    for entry in config.env() {
        if !entry.contains('=') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("environment entry {entry:?} has no '='"),
            ));
        }
        env.push(entry.clone());
    }
    if !env.iter().any(|entry| entry.starts_with("PATH=")) {
        env.push(format!("PATH={DEFAULT_PATH}"));
    }
    Ok(env)
}

fn resolve_program(program: &str, env: &[String]) -> io::Result<CString> {
    if program.contains('/') {
        return cstring(program, "program");
    }
    let path = env
        .iter()
        .find_map(|entry| entry.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    for directory in path.split(':').filter(|directory| !directory.is_empty()) {
        let candidate = format!("{directory}/{program}");
        if is_executable(&candidate) {
            return cstring(&candidate, "program");
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("program {program:?} not found in PATH"),
    ))
}

fn find_fallback_init() -> io::Result<&'static str> {
    FALLBACK_INIT
        .into_iter()
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("none of {} exists in the image", FALLBACK_INIT.join(", ")),
            )
        })
}

fn is_executable(path: &str) -> bool {
    let Ok(path) = CString::new(path) else {
        return false;
    };
    // SAFETY: path is a valid NUL-terminated string.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

struct Identity {
    uid: libc::uid_t,
    gid: libc::gid_t,
}

fn resolve_identity(spec: &str) -> io::Result<Identity> {
    let (user, group) = spec
        .split_once(':')
        .map_or((spec, None), |(user, group)| (user, Some(group)));
    let (uid, primary_gid) = if let Ok(uid) = user.parse::<libc::uid_t>() {
        // SAFETY: static storage, valid until next lookup.
        let gid = unsafe { libc::getpwuid(uid).as_ref() }.map_or(0, |entry| entry.pw_gid);
        (uid, gid)
    } else {
        let name = c_name("user", user)?;
        // SAFETY: NUL-terminated name; entry valid until next lookup.
        let entry = unsafe { libc::getpwnam(name.as_ptr()).as_ref() }
            .ok_or_else(|| not_found(format!("user {user:?} is not in /etc/passwd")))?;
        (entry.pw_uid, entry.pw_gid)
    };
    let gid = match group.filter(|group| !group.is_empty()) {
        Some(group) => {
            if let Ok(gid) = group.parse::<libc::gid_t>() {
                gid
            } else {
                let name = c_name("group", group)?;
                // SAFETY: NUL-terminated name; entry valid until next lookup.
                let entry = unsafe { libc::getgrnam(name.as_ptr()).as_ref() }
                    .ok_or_else(|| not_found(format!("group {group:?} is not in /etc/group")))?;
                entry.gr_gid
            }
        }
        None => primary_gid,
    };
    Ok(Identity { uid, gid })
}

fn c_name(kind: &str, name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{kind} {name:?} contains a NUL byte"),
        )
    })
}

fn apply_identity(identity: &Identity) -> io::Result<()> {
    let groups = [identity.gid];
    // SAFETY: the array is valid for groups.len() entries.
    if unsafe { libc::setgroups(groups.len(), groups.as_ptr()) } < 0 {
        return Err(with_context(
            io::Error::last_os_error(),
            "setting supplementary groups",
        ));
    }
    // SAFETY: setgid/setuid take plain integers.
    if unsafe { libc::setgid(identity.gid) } < 0 {
        return Err(with_context(io::Error::last_os_error(), "setting gid"));
    }
    // SAFETY: setuid is called after setgid so the uid change is not lost.
    if unsafe { libc::setuid(identity.uid) } < 0 {
        return Err(with_context(io::Error::last_os_error(), "setting uid"));
    }
    Ok(())
}

fn power_off(code: i32) -> ! {
    info!(status = code, "powering off");
    // SAFETY: PID 1 with CAP_SYS_BOOT may reboot, and RB_POWER_OFF is valid.
    if unsafe { libc::reboot(libc::RB_POWER_OFF) } < 0 {
        error!(
            error = %io::Error::last_os_error(),
            "poweroff failed; rebooting"
        );
        // SAFETY: a restart is the next best way to end the VM.
        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    }
    // SAFETY: _exit terminates PID 1 without running destructors.
    unsafe { libc::_exit(code) }
}

fn cstring(value: &str, what: &str) -> io::Result<CString> {
    CString::new(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} contains a NUL byte: {value:?}"),
        )
    })
}

fn not_found(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers hand over the error they already built"
)]
fn with_context(err: io::Error, context: impl fmt::Display) -> io::Error {
    io::Error::new(err.kind(), format!("{context}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image_config(env: &[&str]) -> ImageConfig {
        ImageConfig {
            env: Some(env.iter().map(|entry| (*entry).to_owned()).collect()),
            ..ImageConfig::default()
        }
    }

    #[test]
    fn adds_default_path_when_missing() {
        let env = build_env(&image_config(&["HOME=/root"])).unwrap();
        assert_eq!(
            env,
            ["HOME=/root".to_owned(), format!("PATH={DEFAULT_PATH}")]
        );
    }

    #[test]
    fn keeps_image_path() {
        assert_eq!(
            build_env(&image_config(&["PATH=/bin"])).unwrap(),
            ["PATH=/bin"]
        );
    }

    #[test]
    fn rejects_env_without_equals() {
        build_env(&image_config(&["BROKEN"])).unwrap_err();
    }

    #[test]
    fn resolves_numeric_identity_with_explicit_group() {
        let identity = resolve_identity("0:1234").unwrap();
        assert_eq!(identity.uid, 0);
        assert_eq!(identity.gid, 1234);
    }

    #[test]
    fn maps_signal_exit_codes() {
        let info = ExitInfo::from_wait_status(libc::SIGTERM);
        assert_eq!(info.code, 128 + libc::SIGTERM);
        assert!(info.description.contains("SIGTERM"));
    }

    #[test]
    fn resolves_relative_programs_through_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("hello");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = [format!("PATH={}", dir.path().display())];
        let resolved = resolve_program("hello", &env).unwrap();
        assert_eq!(resolved.to_str().unwrap(), program.to_str().unwrap());
    }
}
