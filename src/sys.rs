#![expect(
    unsafe_code,
    reason = "this module is the one place that calls the C library"
)]

use std::{
    ffi::CString,
    fs::File,
    io, mem,
    net::UdpSocket,
    os::{
        fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd},
        unix::{ffi::OsStrExt as _, process::CommandExt as _},
    },
    path::Path,
    process::{Child, Command, Stdio},
    ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    time::Duration,
};

use libc::c_int;

use crate::message::Size;

const FIFO_MODE: libc::mode_t = 0o600;

#[cfg(target_os = "linux")]
const SET_CONTROLLING_TERMINAL: libc::Ioctl = libc::TIOCSCTTY;
/// The libc crate gives it a narrower type than ioctl takes.
#[cfg(target_vendor = "apple")]
const SET_CONTROLLING_TERMINAL: libc::c_ulong = libc::TIOCSCTTY as libc::c_ulong;
const NO_FD: c_int = -1;

static TERMINATED: AtomicBool = AtomicBool::new(false);
static HUNG_UP: AtomicBool = AtomicBool::new(false);
static RESIZE_WAKE_FD: AtomicI32 = AtomicI32::new(NO_FD);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    HangUp,
    Kill,
}

pub struct Pty {
    pub master: OwnedFd,
    pub slave: OwnedFd,
}

/// Puts a terminal in raw mode until dropped.
pub struct RawMode {
    fd: c_int,
    original: libc::termios,
}

/// Writes a byte to a pipe whenever this terminal is resized, until dropped.
pub struct ResizeNotices;

#[must_use]
pub fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Takes the lock that marks the one running server. It is held until the
/// file is closed.
#[must_use]
pub fn lock(file: &File) -> bool {
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// From now on SIGTERM and SIGINT only set what [`terminated`] returns.
pub fn catch_termination() {
    let note = (note_termination as extern "C" fn(c_int) as *const ()).addr();
    set_signal_action(libc::SIGTERM, note);
    set_signal_action(libc::SIGINT, note);
}

#[must_use]
pub fn terminated() -> bool {
    TERMINATED.load(Ordering::Relaxed)
}

/// From now on SIGHUP only sets what [`hung_up`] returns, so that a terminal
/// that closes shows as the end of its input. Programs started later get
/// the default back.
pub fn catch_hang_up() {
    let note = (note_hang_up as extern "C" fn(c_int) as *const ()).addr();
    set_signal_action(libc::SIGHUP, note);
}

#[must_use]
pub fn hung_up() -> bool {
    HUNG_UP.load(Ordering::Relaxed)
}

pub fn open_pty(size: Size) -> io::Result<Pty> {
    let mut winsize = winsize(size);
    let (mut master, mut slave) = (NO_FD, NO_FD);
    // SAFETY: the two descriptors and the size are live locals; a null name
    // and null settings are allowed.
    let result = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut winsize,
        )
    };
    check(result)?;
    let pty = Pty {
        // SAFETY: openpty succeeded, so both descriptors are open and ours.
        master: unsafe { OwnedFd::from_raw_fd(master) },
        // SAFETY: as above.
        slave: unsafe { OwnedFd::from_raw_fd(slave) },
    };
    close_on_exec(pty.master.as_fd())?;
    close_on_exec(pty.slave.as_fd())?;

    Ok(pty)
}

/// Starts `command` with `slave` as its controlling terminal and its
/// standard input, output and error, leading a session of its own.
pub fn spawn_in_pty(command: &mut Command, slave: &OwnedFd) -> io::Result<Child> {
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave.try_clone()?));
    // SAFETY: what runs in the child is async-signal-safe.
    unsafe { command.pre_exec(lead_session_on_stdin) };

    command.spawn()
}

/// Makes `command` start apart from this terminal's session and its signals.
pub fn start_detached(command: &mut Command) -> io::Result<Child> {
    // SAFETY: what runs in the child is async-signal-safe.
    unsafe { command.pre_exec(lead_session) };

    command.spawn()
}

/// Asks for socket buffers of `bytes` each way. The system may grant less,
/// or refuse, and the socket still works.
pub fn enlarge_buffers(socket: &UdpSocket, bytes: usize) {
    let bytes = c_int::try_from(bytes).unwrap_or(c_int::MAX);
    for name in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
        // SAFETY: `bytes` is a live c_int and the length passed is its size.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                (&raw const bytes).cast(),
                size_of::<c_int>() as libc::socklen_t,
            );
        }
    }
}

pub fn signal_group(leader: u32, signal: Signal) -> io::Result<()> {
    let number = match signal {
        Signal::HangUp => libc::SIGHUP,
        Signal::Kill => libc::SIGKILL,
    };
    let group = libc::pid_t::try_from(leader).map_err(|_| invalid())?;
    // SAFETY: killpg only takes integers.
    let result = unsafe { libc::killpg(group, number) };

    check(result)
}

pub fn make_fifo(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid())?;
    // SAFETY: `path` is NUL-terminated and lives until mkfifo returns.
    let result = unsafe { libc::mkfifo(path.as_ptr(), FIFO_MODE) };

    check(result)
}

#[must_use]
pub fn terminal_size(fd: BorrowedFd<'_>) -> Option<Size> {
    let mut winsize = winsize(Size { cols: 0, rows: 0 });
    // SAFETY: TIOCGWINSZ writes one winsize, which `winsize` has room for.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &raw mut winsize) };

    (result == 0 && winsize.ws_col > 0 && winsize.ws_row > 0).then_some(Size {
        cols: winsize.ws_col,
        rows: winsize.ws_row,
    })
}

pub fn set_terminal_size(fd: BorrowedFd<'_>, size: Size) -> io::Result<()> {
    let winsize = winsize(size);
    // SAFETY: TIOCSWINSZ reads one winsize, which `winsize` is.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &raw const winsize) };

    check(result)
}

pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: F_GETFL only reads the flags of an open descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    check(flags)?;
    // SAFETY: F_SETFL only changes the flags of an open descriptor.
    let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };

    check(result)
}

/// Which of `fds` have something to read, or a hang-up, waiting at most
/// `timeout`. A signal ends the wait early with nothing ready.
pub fn wait_readable(fds: &[BorrowedFd<'_>], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout_ms = timeout.map_or(-1, |timeout| {
        c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX)
    });
    let count = libc::nfds_t::try_from(polled.len()).map_err(|_| invalid())?;
    // SAFETY: `polled` holds `count` initialised entries and lives until poll
    // returns.
    let result = unsafe { libc::poll(polled.as_mut_ptr(), count, timeout_ms) };
    if result == -1 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }

    Ok(polled.iter().map(|entry| entry.revents != 0).collect())
}

impl RawMode {
    pub fn enable(fd: BorrowedFd<'_>) -> io::Result<Self> {
        // SAFETY: termios holds only integers and arrays of them, so all zero
        // is a valid value; tcgetattr overwrites it.
        let mut original: libc::termios = unsafe { mem::zeroed() };
        // SAFETY: `original` is a live termios for tcgetattr to fill in.
        check(unsafe { libc::tcgetattr(fd.as_raw_fd(), &raw mut original) })?;
        let mut raw = original;
        // SAFETY: `raw` is a live, initialised termios.
        unsafe { libc::cfmakeraw(&raw mut raw) };
        // SAFETY: `raw` is a live, initialised termios.
        check(unsafe { libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &raw const raw) })?;

        Ok(Self {
            fd: fd.as_raw_fd(),
            original,
        })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: `original` is the live termios this terminal had before.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &raw const self.original) };
    }
}

impl ResizeNotices {
    /// `wake` must stay open while this lives, and should not block.
    pub fn start(wake: BorrowedFd<'_>) -> Self {
        RESIZE_WAKE_FD.store(wake.as_raw_fd(), Ordering::SeqCst);
        let note = (note_resize as extern "C" fn(c_int) as *const ()).addr();
        set_signal_action(libc::SIGWINCH, note);

        Self
    }
}

impl Drop for ResizeNotices {
    fn drop(&mut self) {
        set_signal_action(libc::SIGWINCH, libc::SIG_DFL);
        RESIZE_WAKE_FD.store(NO_FD, Ordering::SeqCst);
    }
}

extern "C" fn note_termination(_signal: c_int) {
    TERMINATED.store(true, Ordering::Relaxed);
}

extern "C" fn note_hang_up(_signal: c_int) {
    HUNG_UP.store(true, Ordering::Relaxed);
}

extern "C" fn note_resize(_signal: c_int) {
    let fd = RESIZE_WAKE_FD.load(Ordering::SeqCst);
    if fd != NO_FD {
        let byte = 0u8;
        // SAFETY: write is async-signal-safe and `byte` is a live local.
        unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
}

fn set_signal_action(signal: c_int, handler: libc::sighandler_t) {
    // SAFETY: sigaction holds only integers, a signal set and, on some
    // systems, an optional function pointer; all zero is valid for each.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `action.sa_mask` is a valid, writable signal set.
    unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    // SAFETY: `action` is fully initialised and its handler, if any, only
    // touches atomics and calls write, which are async-signal-safe.
    let result = unsafe { libc::sigaction(signal, &raw const action, ptr::null_mut()) };
    debug_assert_eq!(result, 0, "signal {signal} must accept a handler");
}

fn lead_session() -> io::Result<()> {
    // SAFETY: setsid only takes effect on this process.
    check(unsafe { libc::setsid() })
}

/// Standard input is the terminal by the time this runs in the child.
fn lead_session_on_stdin() -> io::Result<()> {
    lead_session()?;
    // SAFETY: TIOCSCTTY takes an integer argument.
    let result = unsafe { libc::ioctl(libc::STDIN_FILENO, SET_CONTROLLING_TERMINAL, 0) };

    check(result)
}

fn close_on_exec(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: F_SETFD only changes the flags of an open descriptor.
    let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

    check(result)
}

const fn winsize(size: Size) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

fn check(result: c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        fs::OpenOptions,
        io::{Read as _, Write as _},
        process,
    };

    use super::*;

    #[test]
    fn lock_is_held_until_its_file_closes() {
        let path = env::temp_dir().join(format!("wye-sys-lock-{}", process::id()));
        let open = || {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let first = open();
        assert!(lock(&first));
        assert!(!lock(&open()));
        drop(first);
        assert!(lock(&open()));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_pty_has_the_size_it_is_given_and_set() {
        let pty = open_pty(Size {
            cols: 100,
            rows: 30,
        })
        .unwrap();
        let size = |fd| terminal_size(fd).unwrap();
        assert_eq!(
            size(pty.slave.as_fd()),
            Size {
                cols: 100,
                rows: 30
            }
        );
        set_terminal_size(pty.master.as_fd(), Size { cols: 90, rows: 20 }).unwrap();
        assert_eq!(size(pty.slave.as_fd()), Size { cols: 90, rows: 20 });
    }

    #[test]
    fn what_is_written_to_the_slave_is_read_from_the_master() {
        let pty = open_pty(Size { cols: 80, rows: 24 }).unwrap();
        let mut master = File::from(pty.master);
        let mut slave = File::from(pty.slave);
        assert_eq!(
            wait_readable(&[master.as_fd()], Some(Duration::ZERO)).unwrap(),
            [false]
        );
        slave.write_all(b"hi").unwrap();
        assert_eq!(wait_readable(&[master.as_fd()], None).unwrap(), [true]);
        let mut read = [0u8; 2];
        master.read_exact(&mut read).unwrap();
        assert_eq!(&read, b"hi");
    }

    #[test]
    fn a_fifo_is_made_once() {
        let path = env::temp_dir().join(format!("wye-sys-fifo-{}", process::id()));
        make_fifo(&path).unwrap();
        assert!(make_fifo(&path).is_err());
        fs::remove_file(&path).unwrap();
    }
}
