use std::ffi::OsString;
use std::fs::File;
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::process::{Child, ChildStdin, ChildStdout, Command};
use std::sync::mpsc;
use std::thread;

use anyhow::{Context, Result};
use clap::Parser;
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SigSet, Signal, killpg};
use nix::unistd::Pid;
use signal_hook::consts::SIGCHLD;
use signal_hook::iterator::Signals;

mod termination;

const ESC: u8 = b'_';
const EESC: u8 = b'-';

const EOF: u8 = b'Z';
const SOB: u8 = b'<';
const EOB: u8 = b'>';

const ESOB: u8 = b'[';
const EEOB: u8 = b']';

#[derive(Debug)]
enum State {
    Idle,
    Data,
    DataEsc,
    Eof,
}

#[derive(Debug)]
struct Decapper {
    state: State,
    count: u64,
}

impl Decapper {
    fn new() -> Decapper {
        Decapper {
            state: State::Idle,
            count: 0,
        }
    }

    // Decap and write all the data. Stateful, but does not return until all is
    // written.
    fn add(&mut self, mut downstream: &std::process::ChildStdin, x: &[u8]) -> Result<()> {
        let mut out = Vec::new();
        for ch in x {
            self.count += 1;
            match self.state {
                State::Idle => match *ch {
                    EOF => self.state = State::Eof,
                    SOB => {
                        self.state = State::Data;
                    }
                    other => {
                        let u = &[other];
                        let s = std::str::from_utf8(u).unwrap_or("<binary>");
                        anyhow::bail!(
                            "got invalid command character in input at index {}: {} ({})",
                            self.count - 1,
                            other,
                            s
                        );
                    }
                },
                State::Data => match *ch {
                    EOB => {
                        self.state = State::Idle;
                    }
                    ESC => {
                        self.state = State::DataEsc;
                    }
                    _ => {
                        out.push(*ch);
                    }
                },
                State::DataEsc => match *ch {
                    EESC => {
                        out.push(ESC);
                        self.state = State::Data;
                    }
                    ESOB => {
                        out.push(SOB);
                        self.state = State::Data;
                    }
                    EEOB => {
                        out.push(EOB);
                        self.state = State::Data;
                    }
                    other => {
                        let u = &[other];
                        let s = std::str::from_utf8(u).unwrap_or("<binary>");
                        anyhow::bail!(
                            "invalid escape input at index {}: {} ({})",
                            self.count - 1,
                            other,
                            s
                        );
                    }
                },
                State::Eof => {
                    let u = &[*ch];
                    let s = std::str::from_utf8(u).unwrap_or("<binary>");
                    anyhow::bail!(
                        "got input after EOF at index {}: {ch} ({s})",
                        self.count - 1,
                    );
                }
            };
        }
        downstream
            .write_all(&out)
            .context("failed to write to child stdin")
    }
}

fn wait_readable(fd: BorrowedFd<'_>) -> Result<()> {
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    loop {
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => return Ok(()),
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

// Read from wp's stdin, decap it, and pass it to the child process.
//
// If `-i` is not given, child just reads directly from stdin.
fn forward_input(childin: &std::process::ChildStdin) -> Result<()> {
    let mut dec = Decapper::new();
    let mut stdin = std::io::stdin().lock();
    let mut buffer = [0; 4096];
    loop {
        let n = match stdin.read(&mut buffer) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                wait_readable(stdin.as_fd()).context("failed to wait for stdin")?;
                continue;
            }
            Err(e) => return Err(e).context("failed to read from stdin"),
        };
        if n == 0 {
            anyhow::ensure!(matches!(dec.state, State::Eof), "missing protocol EOF");
            return Ok(());
        }
        dec.add(childin, &buffer[..n])?;
    }
}

fn encap(inp: &[u8]) -> Vec<u8> {
    let mut out = vec![SOB];
    for ch in inp {
        match *ch {
            ESC => {
                out.push(ESC);
                out.push(EESC);
            }
            SOB => {
                out.push(ESC);
                out.push(ESOB);
            }
            EOB => {
                out.push(ESC);
                out.push(EEOB);
            }
            _ => {
                out.push(*ch);
            }
        }
    }
    out.push(EOB);
    out
}

#[derive(clap::Parser)]
#[clap(name = "wp", version)]
struct Opt {
    #[arg(short, long)]
    input: bool,

    #[arg(short, long)]
    output: bool,

    /// Keep the inherited process group and kill only the direct child on input failure.
    #[arg(long)]
    no_process_group: bool,

    #[arg(trailing_var_arg = true,
        required = true,
        value_name = "COMMAND",
        num_args = 1..,
    )]
    command: Vec<OsString>,
}

// Take stdout from child, encap it, and send it to the real stdout.
//
// If `-o` is not given, the child just writes directly to the real stdout.
fn forward_output(mut childout: ChildStdout, send_eof: mpsc::Receiver<bool>) -> Result<()> {
    // Apparently the rust standard library will swallow the error if we try to
    // write the EOF and flush to `std::io::stdout`, so we need to create our
    // own duplicate.
    let fd = std::io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .context("failed to duplicate stdout")?;
    let mut stdout = BufWriter::new(File::from(fd));
    let flags = OFlag::from_bits_retain(fcntl(&childout, FcntlArg::F_GETFL)?);
    fcntl(&childout, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
        .context("failed to make child stdout nonblocking")?;
    let mut buffer = [0; 4096];
    loop {
        let n = match childout.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                stdout.flush().context("failed to flush stdout")?;
                wait_readable(childout.as_fd()).context("failed to wait for child stdout")?;
                continue;
            }
            Err(e) => return Err(e).context("failed to read from child stdout"),
        };
        stdout
            .write_all(&encap(&buffer[..n]))
            .context("failed to write to stdout")?;
    }
    // Deliver the child's remaining data even if it subsequently fails.
    stdout.flush().context("failed to flush stdout")?;
    if send_eof.recv()? {
        stdout
            .write_all(&[EOF])
            .context("failed to write EOF to stdout")?;
        stdout.flush().context("failed to flush stdout")?;
    }
    Ok(())
}

// Final status of input forwarding, output forwarding, and child exiting.
enum Event {
    Input(Result<()>, ChildStdin),
    Output(Result<()>),
    ChildStatusChanged,
}

// Inspect the exit status without reaping the process. Its PID must stay
// reserved until we have finished signaling the group and draining stdout.
fn child_success(child: &Child) -> std::io::Result<Option<bool>> {
    // SAFETY: zero is a valid empty siginfo_t. waitid initializes the child
    // status fields on an exit event; WNOHANG can also leave the struct empty.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let ret = libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if ret < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(match info.si_code {
            libc::CLD_EXITED => Some(info.si_status() == 0),
            libc::CLD_KILLED | libc::CLD_DUMPED => Some(false),
            _ => None,
        })
    }
}

fn abort_child(child: &mut Child, grouped: bool) -> Result<()> {
    if grouped {
        killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL)
            .context("failed to kill child process group")
    } else {
        child.kill().context("failed to kill child")
    }
}

fn main() -> Result<()> {
    let opt = Opt::parse();

    // TODO: move all but flag parsing to lib.
    let (command, args) = opt.command.split_first().expect("command is required");
    let mut prep = Command::new(command);
    if opt.output {
        prep.stdout(Stdio::piped());
    }
    if opt.input {
        prep.stdin(Stdio::piped());
    }

    let grouped = opt.input && !opt.no_process_group;
    let signals = if opt.input {
        Some(Signals::new([SIGCHLD])?)
    } else {
        None
    };

    prep.args(args);
    let mut child = if grouped {
        termination::spawn(&mut prep)
    } else {
        prep.spawn()
    }
    .context(format!(
        "Running command {:?} with flags {:?}",
        command, args
    ))?;

    let (tx, rx) = mpsc::channel();
    if let Some(mut signals) = signals {
        // Unblock after spawning so the command retains its inherited mask.
        let mut child_events = SigSet::empty();
        child_events.add(Signal::SIGCHLD);
        child_events.thread_unblock()?;
        let tx = tx.clone();
        thread::spawn(move || {
            for _ in signals.forever() {
                if tx.send(Event::ChildStatusChanged).is_err() {
                    break;
                }
            }
        });
    }

    if let Some(childin) = child.stdin.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            let result = forward_input(&childin);
            // The supervisor must abort the group before this pipe closes on error.
            let _ = tx.send(Event::Input(result, childin));
        });
    }
    let (eof_tx, eof_rx) = mpsc::channel();
    if let Some(childout) = child.stdout.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::Output(forward_output(childout, eof_rx)));
        });
    }
    drop(tx);

    let mut input_done = !opt.input;
    let mut output_done = !opt.output;
    let mut io_ok = true;
    let mut eof_tx = Some(eof_tx);
    let mut success = None;
    let status = loop {
        if input_done {
            if !grouped && success.is_none() {
                success = Some(child.wait()?.success());
            }
            if let Some(ok) = success {
                if let Some(tx) = eof_tx.take() {
                    let _ = tx.send(ok && io_ok);
                }
                if output_done {
                    if grouped {
                        termination::retire(&child);
                    }
                    break child.wait()?;
                }
            }
        }
        match rx.recv()? {
            Event::Input(result, childin) => {
                if let Err(e) = result {
                    abort_child(&mut child, grouped)?;
                    eprintln!("wp: {e:#}");
                    io_ok = false;
                }
                drop(childin);
                input_done = true;
            }
            Event::Output(result) => {
                if let Err(e) = result {
                    eprintln!("wp: {e:#}");
                    io_ok = false;
                }
                output_done = true;
            }
            Event::ChildStatusChanged => {
                if success.is_none() {
                    success = child_success(&child)?;
                }
                if !input_done && success == Some(false) {
                    if grouped {
                        abort_child(&mut child, true)?;
                    }
                    input_done = true;
                }
            }
        }
    };
    if !status.success() {
        if let Some(code) = status.code() {
            eprintln!("wp: Subprocess died with exit code {code}");
            std::process::exit(code);
        }
        eprintln!(
            "wp: died due to signal {}",
            status.signal().unwrap_or_default()
        );
        std::process::exit(1);
    }
    if !io_ok {
        std::process::exit(1);
    }
    Ok(())
}
