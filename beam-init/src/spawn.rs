use std::cmp;
use std::ffi::{CStr, CString, NulError, c_char, c_int, c_uint};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::ExitStatusExt;
use std::ptr;

use libc::{
    POLLERR, POLLHUP, POLLIN, SIGCHLD, SIGCONT, SIGKILL, SIGTTOU, WNOHANG, WUNTRACED, pid_t, poll,
    pollfd, tcsetpgrp,
};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::sync::mpsc;

use crate::api_impl::Credentials;
use crate::services::ServiceConfig;
use crate::signal_stream::OldSigmask;
use beam_init::MonitorEvent;
use beam_init::system::fork::unsafe_fork;
use beam_init::system::ipc_barrier::{IpcBarrierNotify, IpcBarrierWaiter};
use beam_init::system::pty::PtyClient;
use beam_init::system::signal_set::SignalSet;
use beam_init::system::signalfd::SignalFd;
use beam_init::system::{
    _exit, cerr, close_range, exit_with_signal, getpid, getrlimit, ipc_barrier, kill_process_group,
    set_blocking, set_nonblocking, setpgid, setrlimit, setsid, waitpid,
};

unsafe extern "C" {
    static mut environ: *mut *mut libc::c_char;
}

#[derive(Debug)]
pub(crate) struct MonitorCommandSender(PipeWriter, PipeReader);

impl MonitorCommandSender {
    fn send(&mut self, cmd: MonitorCommand) -> io::Result<()> {
        match self.0.write_all(&[cmd.ser()]) {
            Ok(()) => {}
            // Monitor process exited, we will get a SIGCHLD soon
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(err) => return Err(err),
        }
        // Wait for command completion
        match self.1.read_exact(&mut [0]) {
            Ok(()) => Ok(()),
            // Monitor process exited, we will get a SIGCHLD soon
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn signal(&mut self, sig: c_int) -> io::Result<()> {
        self.send(MonitorCommand::Signal(sig))
    }

    pub(crate) fn foreground(&mut self) -> io::Result<()> {
        self.send(MonitorCommand::Foreground)
    }
}

#[derive(Debug)]
enum MonitorCommand {
    Signal(c_int),
    Foreground,
}

impl MonitorCommand {
    fn ser(self) -> u8 {
        match self {
            MonitorCommand::Signal(sig) => {
                (sig.cast_unsigned()).try_into().expect("invalid signal")
            }
            MonitorCommand::Foreground => -1i8,
        }
        .cast_unsigned()
    }

    fn de(b: u8) -> MonitorCommand {
        match b.cast_signed() {
            -1 => MonitorCommand::Foreground,
            b if b >= 0 => MonitorCommand::Signal(b.into()),
            _ => unreachable!(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct MonitorEventChannel {
    tx_tx: mpsc::UnboundedSender<mpsc::UnboundedSender<MonitorEvent>>,
}

impl MonitorEventChannel {
    fn new(mut pipe: pipe::Receiver) -> Self {
        let (tx_tx, mut rx_tx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut maybe_tx: Option<mpsc::UnboundedSender<MonitorEvent>> = None;

            loop {
                let mut buf = [0];
                tokio::select! {
                    res = pipe.read_exact(&mut buf) => {
                        match res {
                            Ok(_) => {}
                            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return,
                            Err(e) => panic!("{e}"),
                        }

                        if let Some(tx) = &maybe_tx {
                            match tx.send(MonitorEvent::de(buf[0])) {
                                Ok(()) => {}
                                Err(_) => maybe_tx = None,
                            }
                        }
                    },
                    new_tx = rx_tx.recv() => {
                        let tx: Option<mpsc::UnboundedSender<MonitorEvent>> = new_tx;
                        let Some(tx) = tx else {
                            return;
                        };
                        maybe_tx = Some(tx);
                    }
                }
            }
        });
        Self { tx_tx }
    }

    pub(crate) fn new_receiver(&self) -> Option<mpsc::UnboundedReceiver<MonitorEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.tx_tx.send(tx).ok()?;
        Some(rx)
    }
}

fn expect_no_panic<T>(res: io::Result<T>, msg: &'static str) -> T {
    match res {
        Ok(x) => x,
        Err(err) => {
            eprintln!("{msg}: {err}");
            _exit(101);
        }
    }
}

pub(crate) fn spawn_service(
    old_sigmask: OldSigmask,
    config: &ServiceConfig,
    log_writer: OwnedFd,
    pty: Option<PtyClient>,
) -> io::Result<(pid_t, Option<(MonitorCommandSender, MonitorEventChannel)>)> {
    let cmd = CString::new(config.cmd.clone())?;

    let args = config
        .args
        .iter()
        .map(|arg| CString::new(arg.to_owned()))
        .collect::<Result<Vec<_>, NulError>>()?;
    let args = Some(cmd.as_ptr())
        .into_iter()
        .chain(args.iter().map(|arg| arg.as_ptr()))
        .chain(Some(ptr::null()))
        .collect::<Vec<_>>();

    let envp_store = config
        .env
        .iter()
        .map(|(k, v)| {
            let mut entry = k.clone().into_vec();
            entry.push(b'=');
            entry.extend_from_slice(v.as_bytes());
            CString::new(entry)
        })
        .collect::<Result<Vec<_>, NulError>>()?;
    let envp = envp_store
        .iter()
        .map(|p| p.as_ptr().cast_mut())
        .chain(Some(ptr::null_mut()))
        .collect::<Box<[_]>>();

    let has_pty = pty.is_some();

    let child = |log_writer: OwnedFd,
                 err_tx: PipeWriter,
                 mut pid_tx: PipeWriter,
                 mut cmd_rx: PipeReader,
                 mut event_tx: PipeWriter,
                 mut cmd_sync_tx: PipeWriter| {
        // Make sure we don't block when writing an error, even if the
        // log pipe is full. Otherwise the main process and the monitor
        // will deadlock until the monitor is killed. Not blocking may
        // cause us to lose part of the error message, but that is
        // better than a deadlock.
        expect_no_panic(
            set_nonblocking(&log_writer),
            "failed to set log pipe as non-blocking",
        );

        set_log_stdioe(log_writer);

        expect_no_panic(old_sigmask.restore_sigmask(), "failed to restore sigmask");

        // Create a new session and process group led by this process.
        // Uses the current PID as the PGID of the new process group.
        // Using only a new process group won't work as then bash will
        // hang if the container has a tty attached.
        expect_no_panic(setsid(), "failed to setsid");

        if let Some(pty) = pty {
            let pty_fd = expect_no_panic(
                pty.make_ctty(),
                "could not make the pty the controlling terminal",
            );

            let sigset = expect_no_panic(SignalSet::new(&[SIGCHLD]), "failed to create signal set");
            let old_sigset = expect_no_panic(sigset.block(), "failed to block SIGCHLD");
            let mut signals = expect_no_panic(SignalFd::new(&sigset), "failed to create signalfd");

            // SAFETY: args is a NULL terminated list of C strings.
            let (service_pid, pgid_sync_rx, tcsetpgrp_sync_tx) = unsafe {
                fork_and_exec_with_creds_and_err_pipe(
                    ExecOptions {
                        cmd: &cmd,
                        args: &args,
                        envp: &envp,
                        credentials: config.credentials,
                        stdioe: Some(pty_fd.as_fd()),
                        old_sigset: Some(old_sigset),
                    },
                    err_tx,
                    true,
                )
            };

            // FIXME user should probably see child pid
            let self_pid = getpid();
            expect_no_panic(
                pid_tx.write_all(&pid_t::to_ne_bytes(self_pid)),
                "failed to write pid",
            );

            expect_no_panic(pgid_sync_rx.wait(), "failed to read from pgid sync pipe");

            expect_no_panic(
                // SAFETY: A valid fd is passed
                cerr(unsafe { tcsetpgrp(pty_fd.as_raw_fd(), service_pid) }),
                "failed to `tcsetpgrp`",
            );

            drop(tcsetpgrp_sync_tx);

            // If we don't block SIGTTOU, tcsetpgrp while the service is in the foreground will
            // give ENOTTY.
            expect_no_panic(
                expect_no_panic(SignalSet::new(&[SIGTTOU]), "failed to create signal set").block(),
                "failed to block SIGTTOU",
            );

            loop {
                let mut fds = [
                    pollfd {
                        fd: cmd_rx.as_raw_fd(),
                        events: POLLIN,
                        revents: 0,
                    },
                    pollfd {
                        fd: signals.as_raw_fd(),
                        events: POLLIN,
                        revents: 0,
                    },
                ];
                expect_no_panic(
                    // SAFETY: A valid pointer to a mutable array of pollfds is passed
                    cerr(unsafe { poll(fds.as_mut_ptr(), 2, -1) }),
                    "failed to `poll`",
                );

                if fds[0].revents & POLLIN != 0 {
                    let mut cmd = [0];
                    expect_no_panic(cmd_rx.read_exact(&mut cmd), "failed to read cmd pipe");
                    let cmd = MonitorCommand::de(cmd[0]);
                    match cmd {
                        MonitorCommand::Signal(signal) => {
                            expect_no_panic(
                                kill_process_group(service_pid, signal),
                                "failed to `killpg`",
                            );
                        }
                        MonitorCommand::Foreground => {
                            expect_no_panic(
                                // SAFETY: A valid fd is passed
                                cerr(unsafe { tcsetpgrp(pty_fd.as_raw_fd(), service_pid) }),
                                "failed to `tcsetpgrp`",
                            );
                            expect_no_panic(
                                kill_process_group(service_pid, SIGCONT),
                                "failed to send SIGCONT",
                            );
                        }
                    }
                    expect_no_panic(cmd_sync_tx.write_all(&[0]), "failed to write to sync pipe");
                }

                if fds[0].revents & (POLLERR | POLLHUP) != 0 {
                    // beam-init probably got killed
                    let _ = kill_process_group(service_pid, SIGKILL);
                }

                if fds[1].revents & POLLIN != 0 {
                    expect_no_panic(
                        signals.read(),
                        "failed to read a signal from a readable signalfd",
                    );

                    #[allow(
                        clippy::disallowed_methods,
                        reason = "forked monitor doesn't have SIGCHLD handler"
                    )]
                    while let Some((pid, status)) =
                        expect_no_panic(waitpid(-1, WNOHANG | WUNTRACED), "failed to `waitpid")
                    {
                        if pid != service_pid {
                            // Nothing to do. Not the main process of the service.
                        } else if status.stopped_signal().is_some() {
                            let _ = event_tx.write_all(&[MonitorEvent::Stopped.ser()]);
                        } else if let Some(code) = status.code() {
                            _exit(code);
                        } else if let Some(signal) = status.signal() {
                            exit_with_signal(signal)
                        } else {
                            _exit(1);
                        }
                    }
                }
            }
        } else {
            // Double fork to ensure the service can't accidentally attach a
            // controlling tty to the session when opening a file that happens
            // to be a tty.

            // SAFETY: args is a NULL terminated list of C strings.
            let (service_pid, _pgid_sync_rx, _tcsetpgrp_sync_tx) = unsafe {
                fork_and_exec_with_creds_and_err_pipe(
                    ExecOptions {
                        cmd: &cmd,
                        args: &args,
                        envp: &envp,
                        credentials: config.credentials,
                        stdioe: None,
                        old_sigset: None,
                    },
                    err_tx,
                    false,
                )
            };

            expect_no_panic(
                pid_tx.write_all(&pid_t::to_ne_bytes(service_pid)),
                "failed to write pid",
            );

            _exit(0);
        }
    };

    let nil = ();
    let (mut err_rx, err_tx) = io::pipe()?;
    let (mut pid_rx, pid_tx) = io::pipe()?;
    let (cmd_rx, cmd_tx) = io::pipe()?;
    let (cmd_sync_rx, cmd_sync_tx) = io::pipe()?;
    let (event_rx, event_tx) = io::pipe()?;
    // SAFETY: We only run async-signal-safe functions inside the child process.
    unsafe {
        unsafe_fork!([
            nil => log_writer,
            err_rx => err_tx,
            pid_rx => pid_tx,
            cmd_tx => cmd_rx,
            event_rx => event_tx,
            cmd_sync_rx => cmd_sync_tx,
        ] child)?
    };

    let mut err = [0; size_of::<i32>()];
    match err_rx.read_exact(&mut err) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            let mut child_pid = [0; size_of::<pid_t>()];
            pid_rx.read_exact(&mut child_pid)?;
            Ok((
                pid_t::from_ne_bytes(child_pid),
                has_pty
                    .then(|| {
                        Ok::<_, io::Error>((
                            MonitorCommandSender(cmd_tx, cmd_sync_rx),
                            MonitorEventChannel::new(pipe::Receiver::from_owned_fd(
                                event_rx.into(),
                            )?),
                        ))
                    })
                    .transpose()?,
            ))
        }
        Ok(()) => Err(io::Error::from_raw_os_error(i32::from_ne_bytes(err))),
        Err(err) => Err(err),
    }
}

fn set_log_stdioe(log_writer: OwnedFd) {
    let null_fd = expect_no_panic(
        // SAFETY: open is async-signal-safe. CStr is valid and nul-terminated.
        cerr(unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }),
        "failed to get /dev/null fd",
    );
    // SAFETY: fd is valid and we are the sole owner
    let null_fd = unsafe { OwnedFd::from_raw_fd(null_fd) };
    expect_no_panic(
        // SAFETY: dup2 is memory safe to call. This technically violates
        // IO-safety, but nothing accessed after this point depends on
        // stdout/stderr pointing to a particular fd.
        cerr(unsafe { libc::dup2(null_fd.as_raw_fd(), libc::STDIN_FILENO) }),
        "failed to redirect stdin",
    );
    // Set the log pipe as stdout and stderr
    expect_no_panic(
        // SAFETY: as above
        cerr(unsafe { libc::dup2(log_writer.as_raw_fd(), libc::STDOUT_FILENO) }),
        "failed to set stdout",
    );
    expect_no_panic(
        // SAFETY: as above
        cerr(unsafe { libc::dup2(log_writer.as_raw_fd(), libc::STDERR_FILENO) }),
        "failed to set stderr",
    );
}

struct ExecOptions<'a> {
    cmd: &'a CStr,
    args: &'a [*const c_char],
    envp: &'a [*mut c_char],
    credentials: Credentials,
    stdioe: Option<BorrowedFd<'a>>,
    old_sigset: Option<SignalSet>,
}

/// # Safety
///
/// `options.args` must be a NULL terminated list of C strings.
/// `options.envp` must be a NULL terminated list of C strings.
unsafe fn fork_and_exec_with_creds_and_err_pipe(
    options: ExecOptions<'_>,
    mut err_tx: PipeWriter,
    tcsetpgrp_sync: bool,
) -> (pid_t, IpcBarrierWaiter, Option<IpcBarrierNotify>) {
    let child = move |pgid_sync_tx: IpcBarrierNotify,
                      tcsetpgrp_sync_rx: Option<IpcBarrierWaiter>| {
        if let Some(old_sigset) = options.old_sigset {
            expect_no_panic(old_sigset.set_mask(), "failed to unblock SIGCHLD");
        }

        // Set RLIMIT_NOFILE soft limit to 1024 for compatibility with apps that
        // use the legacy select libc call, while still allowing them to increase
        // the soft limit themself when they need to by keeping the hard limit
        // relatively high. This matches the behavior of systemd.
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        expect_no_panic(
            getrlimit(libc::RLIMIT_NOFILE, &mut limit),
            "failed to getrlimit",
        );
        limit.rlim_cur = cmp::min(limit.rlim_max, 1024);
        expect_no_panic(
            setrlimit(libc::RLIMIT_NOFILE, &limit),
            "failed to setrlimit",
        );

        // Create a new process group led by this process.
        // Uses the current PID as the PGID of the new process group.
        expect_no_panic(setpgid(0, 0), "failed to `setpgid`");

        drop(pgid_sync_tx);
        if let Some(tcsetpgrp_sync_rx) = tcsetpgrp_sync_rx {
            expect_no_panic(
                tcsetpgrp_sync_rx.wait(),
                "failed to wait for tcsetpgrp barrier",
            );
        }

        if let Some(stdioe) = options.stdioe {
            // Set the pseudoterminal as stdin, stdout and stderr
            expect_no_panic(
                [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
                    .into_iter()
                    .try_for_each(|fd| {
                        // SAFETY: dup2 is memory safe to call. This technically violates
                        // IO-safety, but nothing accessed after this point depends on
                        // stdout/stderr pointing to a particular fd.
                        cerr(unsafe { libc::dup2(stdioe.as_raw_fd(), fd) })?;
                        Ok(())
                    }),
                "failed to attach pty",
            );
        }

        expect_no_panic(
            close_range(3, c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC.cast_signed()),
            "failed to `close_range",
        );

        // Set the group and user ID (derived from socket) as well as an empty
        // supplementary group list.
        expect_no_panic(
            options.credentials.set_creds(),
            "failed to set process credentials",
        );

        // WARNING: touching stdioe and thus expect_no_panic is no longer allowed after this point
        // to prevent potential deadlocks.
        expect_no_panic(
            set_blocking(&std::io::stderr()),
            "failed to set log pipe as blocking",
        );

        // SAFETY: Per the safety requirements of this function, args and env is a NULL
        // terminated lists of C strings.
        unsafe {
            let old_environ = ptr::replace(&raw mut environ, options.envp.as_ptr().cast_mut());
            libc::execvp(options.cmd.as_ptr(), options.args.as_ptr());
            environ = old_environ;
        };

        // If we reach this point, the exec failed.
        // SAFETY: __errno_location() returns a pointer that can be dereferenced on the current
        // thread without causing data races.
        let err = unsafe { *libc::__errno_location() };

        let _ = err_tx.write_all(&i32::to_ne_bytes(err));
        _exit(1);
    };

    let (pgid_sync_rx, pgid_sync_tx) =
        expect_no_panic(ipc_barrier::barrier(), "failed to create barrier pipe");

    let (tcsetpgrp_sync_rx, tcsetpgrp_sync_tx) = tcsetpgrp_sync
        .then(|| expect_no_panic(ipc_barrier::barrier(), "failed to create barrier pipe"))
        .unzip();

    // SAFETY: We only run async-signal-safe functions inside the child process.
    (
        unsafe {
            expect_no_panic(
                unsafe_fork!([
                    pgid_sync_rx => pgid_sync_tx,
                    tcsetpgrp_sync_tx => tcsetpgrp_sync_rx,
                ] child),
                "failed to fork",
            )
        },
        pgid_sync_rx,
        tcsetpgrp_sync_tx,
    )
}
