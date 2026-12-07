use crate::{engine::set_local_pty_nonblocking, model::TerminalSize};
use anyhow::{Context, Result, ensure};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::{
    io::Read,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
};

/// Launch specification for a local tmux client on the dedicated service socket.
pub struct AttachmentSpec {
    grid: PtySize,
    command: CommandBuilder,
}

pub struct LaunchedAttachment {
    pub master: Box<dyn MasterPty + Send>,
    pub reader: Box<dyn Read + Send>,
    pub child: Box<dyn Child + Send + Sync>,
    pub tty: PathBuf,
}

impl AttachmentSpec {
    pub fn new(tmux: &Path, socket: &Path, session: &str, size: TerminalSize) -> Result<Self> {
        ensure!(size.supported(), "Unsupported attachment PTY grid");
        let mut command = CommandBuilder::new(tmux);
        command.args(["-N", "-S"]);
        command.arg(socket);
        command.args(["attach-session", "-f", "ignore-size", "-E", "-t", session]);
        command.env("TERM", "xterm-256color");
        command.env_remove("TMUX");
        Ok(Self {
            grid: pty_size(size),
            command,
        })
    }

    pub fn launch(self) -> Result<LaunchedAttachment> {
        self.launch_with(|grid, command| {
            let pair = native_pty_system().openpty(grid)?;
            let actual = pair.master.get_size()?;
            ensure!(
                (actual.cols, actual.rows) == (grid.cols, grid.rows),
                "Unexpected attachment PTY grid"
            );
            let tty = pair
                .master
                .tty_name()
                .context("Attachment TTY unavailable")?;
            let fd = pair
                .master
                .as_raw_fd()
                .context("Attachment PTY descriptor unavailable")?;
            // The master owns the descriptor for the duration of this call.
            set_local_pty_nonblocking(unsafe { BorrowedFd::borrow_raw(fd) })?;
            let reader = pair.master.try_clone_reader()?;
            let child = pair.slave.spawn_command(command)?;
            Ok(LaunchedAttachment {
                master: pair.master,
                reader,
                child,
                tty,
            })
        })
    }

    fn launch_with<T>(self, launch: impl FnOnce(PtySize, CommandBuilder) -> T) -> T {
        launch(self.grid, self.command)
    }
}

pub fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        cols: size.cols,
        rows: size.rows,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Signal an attachment client once, and report when it has been reaped.
pub fn poll_child(child: &mut dyn Child, signalled: &mut bool) -> bool {
    match child.try_wait() {
        Ok(Some(_)) => return true,
        Ok(None) if !*signalled => {
            *signalled = true;
            let _ = child.kill();
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn w4_observer_attach_contract() {
        let tmux = Path::new("/fixture/bin/tmux");
        let socket = Path::new("/fixture/private/tmux.sock");
        let size = TerminalSize {
            cols: 120,
            rows: 36,
        };
        AttachmentSpec::new(tmux, socket, "$42", size)
            .unwrap()
            .launch_with(|grid, command| {
                assert_eq!(grid, pty_size(size));
                assert_eq!(
                    command.get_argv(),
                    &[
                        "/fixture/bin/tmux",
                        "-N",
                        "-S",
                        "/fixture/private/tmux.sock",
                        "attach-session",
                        "-f",
                        "ignore-size",
                        "-E",
                        "-t",
                        "$42",
                    ]
                    .map(OsStr::new)
                );
                assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
                assert_eq!(command.get_env("TMUX"), None);
            });
        assert!(
            AttachmentSpec::new(tmux, socket, "$42", TerminalSize { cols: 1, rows: 201 }).is_err()
        );
    }
}
