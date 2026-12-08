//! Kill the input process group before a terminating signal closes its pipe.
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};

use nix::libc;
use nix::sys::signal::{SigSet, SigmaskHow, Signal};

// A positive PID belongs to an unreaped group leader. -1 means a signal
// handler has taken responsibility for killing the group and exiting.
static GROUP: AtomicI32 = AtomicI32::new(0);

extern "C" fn terminate(sig: libc::c_int) {
    let group = GROUP.swap(-1, Ordering::SeqCst);
    if group == -1 {
        return;
    }
    // SAFETY: these calls are async-signal-safe. No other thread can reap
    // this PID after the handler claims it.
    unsafe {
        if group > 0 {
            libc::kill(-group, libc::SIGKILL);
            libc::waitpid(group, std::ptr::null_mut(), 0);
        }
        libc::_exit(128 + sig);
    }
}

fn watch(sig: i32) -> std::io::Result<()> {
    // SAFETY: sigaction initializes old on success. Keep ignored signals
    // ignored, and mask signals during cleanup on the handling thread.
    unsafe {
        let mut old = std::mem::MaybeUninit::uninit();
        if libc::sigaction(sig, std::ptr::null(), old.as_mut_ptr()) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut action = old.assume_init();
        if action.sa_sigaction == libc::SIG_IGN {
            return Ok(());
        }
        action.sa_sigaction = terminate as *const () as _;
        action.sa_flags = libc::SA_ONSTACK;
        libc::sigfillset(&mut action.sa_mask);
        if libc::sigaction(sig, &action, std::ptr::null_mut()) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    // Called before any worker threads exist. Hold signals across spawn
    // until the parent knows which group owns the child's input pipe.
    let original = SigSet::all().thread_swap_mask(SigmaskHow::SIG_BLOCK)?;
    let result = (|| {
        for sig in Signal::iterator() {
            use Signal::*;
            match sig {
                SIGKILL | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU | SIGCONT | SIGCHLD | SIGURG
                | SIGWINCH => continue,
                #[cfg(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "freebsd",
                    target_os = "dragonfly",
                    target_os = "netbsd",
                    target_os = "openbsd"
                ))]
                SIGINFO | SIGIO => continue,
                _ => watch(sig as i32)?,
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        for sig in libc::SIGRTMIN()..=libc::SIGRTMAX() {
            watch(sig)?;
        }
        command.process_group(0);
        // SAFETY: pthread_sigmask is async-signal-safe. exec resets the
        // caught dispositions and preserves the caller's ignored signals.
        unsafe {
            command.pre_exec(move || original.thread_set_mask().map_err(Into::into));
        }
        let child = command.spawn()?;
        GROUP.store(child.id() as i32, Ordering::SeqCst);
        Ok(child)
    })();
    original.thread_set_mask()?;
    result
}

// Once I/O is finished, retire the group before wait() releases its PID.
// If a signal won the race, its handler will reap the child and exit.
pub fn retire(child: &Child) {
    if GROUP
        .compare_exchange(child.id() as i32, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        loop {
            std::thread::park();
        }
    }
}
