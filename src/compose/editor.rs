//! The editor and its wrapper form one foreground job, separate from lm's shell.
use std::{
    fs::File,
    io,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command},
    time::Duration,
};

use lm_core::{Cancellation, Error, Result};
use nix::sys::signal::{SigSet, SigmaskHow, Signal::SIGTTOU};
use rustix::{
    process::{Pid, Signal, WaitId, WaitIdOptions as W, getpgrp, kill_process_group, waitid},
    termios::{OptionalActions::Now, Termios, tcgetattr, tcgetpgrp, tcsetattr, tcsetpgrp},
};
use tokio::signal::unix::{SignalKind, signal};

// A background process needs SIGTTOU blocked to hand over or reclaim the tty.
// Restore this thread's mask before returning (in particular, before exec).
fn foreground(fd: impl AsFd, group: Pid) -> io::Result<()> {
    let mut signals = SigSet::empty();
    signals.add(SIGTTOU);
    let previous = signals.thread_swap_mask(SigmaskHow::SIG_BLOCK)?;
    let result = tcsetpgrp(fd, group);
    let unmask = previous.thread_set_mask();
    result?;
    Ok(unmask?)
}

struct Terminal<'a> {
    tty: &'a File,
    mode: Termios,
    needs_restore: bool,
}

impl Drop for Terminal<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

impl Terminal<'_> {
    fn restore(&mut self) -> io::Result<()> {
        if self.needs_restore {
            foreground(self.tty, getpgrp())?;
            tcsetattr(self.tty, Now, &self.mode)?;
            self.needs_restore = false;
        }
        Ok(())
    }

    // Ctrl-Z goes to the foreground editor. Give the shell its tty back and
    // stop lm too; `fg` must resume the editor in the mode it was using.
    async fn suspend(&mut self, group: Pid, cancellation: &Cancellation) -> io::Result<()> {
        let mode = tcgetattr(self.tty)?;
        self.restore()?;
        // Suspend the whole shell job, including any downstream pipe reader.
        // Unlike STOP, TSTP does not strand an orphaned process group.
        kill_process_group(getpgrp(), Signal::TSTP)?;
        // `kill %job` also continues a stopped job, but leaves the shell in
        // the foreground. Keep the editor stopped and the tty restored until
        // cancellation or `fg` (which need not signal an already running job).
        while tcgetpgrp(self.tty)? != getpgrp() {
            tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        self.needs_restore = true;
        tcsetattr(self.tty, Now, &mode)?;
        foreground(self.tty, group)?;
        Ok(kill_process_group(group, Signal::CONT)?)
    }
}

struct EditorJob {
    child: Child,
    success: bool,
}

impl Drop for EditorJob {
    fn drop(&mut self) {
        // waitid(NOWAIT) leaves the leader unreaped: its group ID cannot be
        // recycled before we finish signalling even if the wrapper exited.
        if !self.success {
            let _ = kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        }
        let _ = self.child.wait();
    }
}

impl EditorJob {
    async fn wait(
        mut self,
        terminal: &mut Terminal<'_>,
        cancellation: &Cancellation,
        mut changed: tokio::signal::unix::Signal,
    ) -> Result<()> {
        let pid = Pid::from_child(&self.child);
        loop {
            if cancellation.is_cancelled() {
                let _ = kill_process_group(pid, Signal::TERM);
                tokio::time::sleep(Duration::from_millis(300)).await;
                return Err(Error::Interrupted);
            }
            match waitid(
                WaitId::Pid(pid),
                W::EXITED | W::STOPPED | W::NOHANG | W::NOWAIT,
            ) {
                Ok(Some(status)) if status.stopped() => {
                    terminal
                        .suspend(pid, cancellation)
                        .await
                        .map_err(|e| Error::io("resume editor on", "/dev/tty", e))?;
                    continue;
                }
                Ok(Some(status)) => {
                    let code = status
                        .exit_status()
                        .unwrap_or_else(|| 128 + status.terminating_signal().unwrap_or(0));
                    self.success = code == 0;
                    return match code {
                        0 => Ok(()),
                        129 | 130 | 143 => Err(Error::Interrupted), // HUP, INT, TERM
                        _ => Err(Error::Message(format!(
                            "editor exited with status {code}; prompt not sent"
                        ))),
                    };
                }
                Ok(None) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(Error::Message(format!("wait for editor: {e}"))),
            }
            tokio::select! { _ = changed.recv() => {}, _ = cancellation.cancelled() => {} }
        }
    }
}

pub(super) async fn edit(path: &Path, tty: &File, cancellation: &Cancellation) -> Result<()> {
    let terminal_error = |e: rustix::io::Errno| Error::io("inspect", "/dev/tty", e.into());
    if tcgetpgrp(tty).map_err(terminal_error)? != getpgrp() {
        return Err(Error::Message(
            "prompt editing requires a foreground terminal".into(),
        ));
    }
    let mut cmd = command(path, tty)?;
    cmd.process_group(0);
    // SAFETY: fd 0 already refers to the tty. Only async-signal-safe POSIX
    // calls run between fork and exec, before the editor can read from stdin.
    unsafe {
        cmd.pre_exec(|| foreground(BorrowedFd::borrow_raw(0), getpgrp()));
    }
    if cancellation.is_cancelled() {
        return Err(Error::Interrupted);
    }
    // With inherited SIGCHLD=SIG_IGN, a child that exits before registration
    // is reaped by the kernel and its status cannot be recovered.
    let changed = signal(SignalKind::child())
        .map_err(|e| Error::Message(format!("listen for editor exit: {e}")))?;
    let mut terminal = Terminal {
        tty,
        mode: tcgetattr(tty).map_err(terminal_error)?,
        needs_restore: true,
    };
    let result = match cmd.spawn() {
        Ok(child) => {
            EditorJob {
                child,
                success: false,
            }
            .wait(&mut terminal, cancellation, changed)
            .await
        }
        Err(e) => Err(Error::Message(format!("launch $EDITOR: {e}"))),
    };
    // Even a failed exec may already have handed off the terminal.
    let restored = terminal.restore();
    result.and(restored.map_err(|e| Error::io("restore", "/dev/tty", e)))
}

fn command(path: &Path, tty: &File) -> Result<Command> {
    let value = match std::env::var("EDITOR") {
        Ok(value) if !value.trim().is_empty() => value,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::Message("$EDITOR is not UTF-8".into()));
        }
        _ => "vi".into(),
    };
    let args =
        shlex::split(&value).ok_or_else(|| Error::Message("invalid quoting in $EDITOR".into()))?;
    let (program, args) = args
        .split_first()
        .ok_or_else(|| Error::Message("empty $EDITOR command".into()))?;
    let duplicate = || {
        tty.try_clone()
            .map_err(|e| Error::io("duplicate", "/dev/tty", e))
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .arg(path)
        .stdin(duplicate()?)
        .stdout(duplicate()?)
        .stderr(duplicate()?);
    Ok(cmd)
}
