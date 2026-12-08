use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;

use anyhow::{Context, Result};
use clap::Parser;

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
    fn add(&mut self, mut next: &std::process::ChildStdin, x: &[u8]) -> Result<()> {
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
        next.write_all(&out)
            .context("failed to write to child stdin")
    }
}

fn forward_input(childin: &std::process::ChildStdin) -> Result<()> {
    let mut dec = Decapper::new();
    let mut stdin = std::io::stdin().lock();
    let mut buffer = [0; 4096];
    loop {
        let n = stdin
            .read(&mut buffer)
            .context("failed to read from stdin")?;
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

    command: String,

    #[arg(trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 1..,
    )]
    args: Vec<String>,
}

fn main() -> Result<()> {
    let opt = Opt::parse();

    // TODO: move all but flag parsing to lib.
    let mut prep = Command::new(&opt.command);
    if opt.output {
        prep.stdout(Stdio::piped());
    }
    if opt.input {
        prep.stdin(Stdio::piped());
    }

    let mut child = prep.args(&opt.args).spawn().context(format!(
        "Running command {:?} with flags {:?}",
        opt.command, opt.args
    ))?;

    let (ok_out_tx, ok_out_rx) = mpsc::channel();

    let othread: std::thread::JoinHandle<anyhow::Result<bool>> = {
        if opt.output {
            let mut childout = child
                .stdout
                .take()
                .context("wp: failed to take ownership of child stdout")?;
            thread::spawn(move || {
                loop {
                    let mut buffer = vec![0; 4096_usize];
                    let n = match childout.read(&mut buffer) {
                        Ok(n) => n,
                        Err(e) => {
                            eprintln!("wp: failed to read from child stdout: {}", e);
                            return Ok(false);
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    if let Err(e) = std::io::stdout().write_all(&encap(&buffer[0..n])) {
                        eprintln!("wp: Error writing to stdout: {e}");
                        return Ok(false);
                    }
                }
                match ok_out_rx.recv() {
                    Ok(send_eof) => {
                        if send_eof && let Err(e) = std::io::stdout().write_all(&[EOF]) {
                            eprintln!("wp: Error writing EOF to stdout: {e}");
                            Ok(false)
                        } else {
                            Ok(true)
                        }
                    }
                    Err(e) => {
                        eprintln!("wp: Did not get EOF success status. Assuming not: {e}");
                        Ok(false)
                    }
                }
            })
        } else {
            thread::spawn(move || Ok(true))
        }
    };

    let (ctx, crx) = mpsc::channel();

    let ithread: std::thread::JoinHandle<anyhow::Result<bool>> = {
        if opt.input {
            let childin = child
                .stdin
                .take()
                .context("failed to take ownership of child stdin")?;
            thread::spawn(move || {
                let result = forward_input(&childin);
                if let Err(e) = &result {
                    // Keep stdin open until the child is killed, so it cannot commit on EOF.
                    if let Err(kill_err) = child.kill() {
                        eprintln!("wp: failed to kill child: {kill_err}");
                    }
                    eprintln!("wp: {e:#}");
                }
                drop(childin);
                ctx.send(child.wait())
                    .context("failed to send wait status from ithread")?;
                Ok(result.is_ok())
            })
        } else {
            thread::spawn(move || {
                ctx.send(child.wait())
                    .context("failed to send wait status from fake ithread")?;
                Ok(true)
            })
        }
    };

    let ecode = crx
        .recv()
        .context("main thread getting back client object")?
        .context("waiting for child process")?;
    let child_exit_code = if ecode.success() {
        None
    } else if let Some(code) = ecode.code() {
        eprintln!("wp: Subprocess died with exit code {}", code);
        Some(code)
    } else if let Some(sig) = ecode.signal() {
        eprintln!("wp: died due to signal {}", sig);
        Some(1)
    } else {
        eprintln!("wp: with no exit code and no signal");
        Some(1)
    };

    let ithread_ok = ithread.join().expect("failed to join input reading")?;
    if opt.output {
        let _ = ok_out_tx.send(child_exit_code.is_none() && ithread_ok);
    }
    let othread_ok = othread.join().expect("failed to join output writing")?;
    if let Some(code) = child_exit_code {
        std::process::exit(code);
    }
    if !ithread_ok {
        std::process::exit(1);
    }
    if !othread_ok {
        std::process::exit(1);
    }
    Ok(())
}
