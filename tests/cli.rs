use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn wp() -> &'static str {
    env!("CARGO_BIN_EXE_wp")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn shell_quote_path(path: &Path) -> String {
    shell_quote(&path.to_string_lossy())
}

fn test_path(name: &str) -> PathBuf {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut path = std::env::current_dir().unwrap();
    path.push("target");
    fs::create_dir_all(&path).unwrap();
    path.push(format!(
        "wp-test-{}-{}-{}",
        name,
        std::process::id(),
        suffix
    ));
    path
}

#[test]
fn failed_child_drains_stdout_before_exit() {
    let wp = shell_quote(wp());
    let output = test_path("drain");
    let producer = shell_quote("dd if=/dev/zero bs=1048576 count=8 2>/dev/null; exit 7");
    let consumer = shell_quote(&format!("cat >{}", shell_quote_path(&output)));
    let command = format!("{wp} -o sh -c {producer} | {wp} -i sh -c {consumer}");

    let result = Command::new("sh").arg("-c").arg(command).output().unwrap();

    assert!(!result.status.success());
    assert_eq!(fs::metadata(&output).unwrap().len(), 8 * 1024 * 1024);
    fs::remove_file(output).unwrap();
}

#[test]
fn trailing_input_after_protocol_eof_is_rejected() {
    let data = test_path("trailing-data");
    let commit = test_path("trailing-commit");
    let script = format!(
        "cat >{}; touch {}",
        shell_quote_path(&data),
        shell_quote_path(&commit)
    );
    let mut child = Command::new(wp())
        .args(["-i", "sh", "-c", &script])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"<payload>Zgarbage")
        .unwrap();

    let status = child.wait().unwrap();
    assert!(!status.success());
    assert!(!commit.exists());

    let _ = fs::remove_file(data);
    let _ = fs::remove_file(commit);
}

#[test]
fn closed_stdout_pipe_does_not_panic() {
    let mut child = Command::new(wp())
        .args(["-o", "sh", "-c", "printf %010000d 0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut byte = [0];
    stdout.read_exact(&mut byte).unwrap();
    drop(stdout);

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!stderr.contains("panicked"));
    assert_ne!(output.status.code(), Some(101));
}

#[test]
fn stdin_read_error_kills_child_before_eof() {
    let output = Command::new(wp())
        .args(["-i", "sh", "-c", "read -r line || echo committed"])
        .stdin(fs::File::open(".").unwrap())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to read from stdin"));
}

fn nested_reader(extra_args: &[&str]) -> std::process::Child {
    // The trailing ':' keeps the outer shell alive as the direct child.
    let mut child = Command::new(wp())
        .arg("-i")
        .args(extra_args)
        .args([
            "sh",
            "-c",
            r#"sh -c 'printf R; read -r line || printf committed'; :"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(ready, *b"R");
    child
}

#[test]
fn truncated_input_aborts_nested_reader_unless_opted_out() {
    for (flags, expected) in [
        (&[][..], &b""[..]),
        (&["--no-process-group"][..], &b"committed"[..]),
    ] {
        let mut child = nested_reader(flags);
        child.stdin.take().unwrap().write_all(b"<partial>").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, expected);
    }
}

#[test]
fn interruption_aborts_nested_reader_with_input_still_open() {
    use nix::libc;

    let signals = [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGALRM,
        libc::SIGABRT,
        libc::SIGSEGV,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        libc::SIGRTMIN(),
    ];
    for signal in signals {
        let mut child = nested_reader(&[]);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"<partial>").unwrap();
        // SAFETY: positive PID of our unreaped child, valid signal number.
        assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(128 + signal));
        assert!(output.stdout.is_empty());
        drop(stdin);
    }
}

#[test]
fn buffered_eof_write_failure_is_reported() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (writer, reader) = UnixStream::pair().unwrap();
    drop(reader);
    let output = Command::new(wp())
        .args(["-o", "true"])
        .stdout(OwnedFd::from(writer))
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stdout"));
}

fn wait_for_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("wp did not exit within five seconds");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn child_failure_exits_while_input_is_open() {
    for flags in [&[][..], &["--no-process-group"][..]] {
        let mut child = Command::new(wp())
            .arg("-io")
            .args(flags)
            .args(["sh", "-c", "printf payload; exit 7"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert_eq!(wait_for_exit(&mut child).code(), Some(7));
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert_eq!(output, "<payload>");
    }
}

#[test]
fn read_only_stdout_rejects_the_final_marker() {
    let output = Command::new(wp())
        .args(["-o", "true"])
        .stdout(fs::File::open("/dev/null").unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stdout"));
}

#[test]
fn termination_interrupts_a_blocked_final_flush() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (mut writer, _reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    loop {
        match writer.write(&[0; 1024]) {
            Ok(n) => assert_ne!(n, 0),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("failed to fill socket: {e}"),
        }
    }
    writer.set_nonblocking(false).unwrap();
    let mut child = Command::new(wp())
        .args(["-io", "sh", "-c", "cat >/dev/null; printf R >&2"])
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"Z").unwrap();
    let mut ready = [0];
    child
        .stderr
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(ready, *b"R");
    // Give the child time to exit and wp to reach the final write.
    std::thread::sleep(std::time::Duration::from_millis(100));
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    assert_eq!(wait_for_exit(&mut child).code(), Some(143));
}

#[test]
fn short_request_is_forwarded_before_the_child_waits_for_a_reply() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (writer, mut reader) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut child = Command::new(wp())
        .args([
            "-o",
            "sh",
            "-c",
            "printf x; read -r reply && test \"$reply\" = ack",
        ])
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(writer))
        .spawn()
        .unwrap();

    let mut frame = [0; 3];
    reader.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"<x>");
    child.stdin.take().unwrap().write_all(b"ack\n").unwrap();
    let mut tail = Vec::new();
    reader.read_to_end(&mut tail).unwrap();
    assert_eq!(tail, b"Z");
    assert!(child.wait().unwrap().success());
}

#[test]
fn non_utf8_command_and_argument_are_preserved() {
    use std::ffi::OsStr;
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    let command = test_path("command").with_extension(OsStr::from_bytes(b"\xff"));
    symlink("/bin/sh", &command).unwrap();
    let arg = OsStr::from_bytes(b"file-\xfe");
    let result = Command::new(wp())
        .arg(&command)
        .args(["-c", "printf '%s' \"$1\"", "sh"])
        .arg(arg)
        .output()
        .unwrap();
    fs::remove_file(command).unwrap();

    assert!(result.status.success());
    assert_eq!(result.stdout, arg.as_bytes());
}

#[test]
fn command_name_ends_wrapper_option_parsing() {
    for arg in ["--help", "--version", "-i", "--no-process-group", "--"] {
        let output = Command::new(wp()).args(["echo", arg]).output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            Command::new("echo").arg(arg).output().unwrap().stdout
        );
    }
}

#[test]
fn inherited_blocked_sigchld_allows_input_mode_to_finish() {
    use nix::sys::signal::{SigSet, Signal};
    use std::os::unix::process::CommandExt;

    for flags in [&[][..], &["--no-process-group"][..]] {
        let mut command = Command::new(wp());
        command
            .arg("-i")
            .args(flags)
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        let mut blocked = SigSet::empty();
        blocked.add(Signal::SIGCHLD);
        // SAFETY: the sole pre-exec operation sets this thread's signal mask.
        unsafe {
            command.pre_exec(move || blocked.thread_block().map_err(Into::into));
        }
        let mut child = command.spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"Z").unwrap();
        assert!(wait_for_exit(&mut child).success());
    }
}

#[test]
fn nonblocking_input_resumes_after_a_gap_in_a_frame() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (reader, mut writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    writer.write_all(b"<one\n_").unwrap();
    let mut child = Command::new(wp())
        .args(["-i", "cat"])
        .stdin(OwnedFd::from(reader))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut prefix = [0; 4];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut prefix)
        .unwrap();
    assert_eq!(&prefix, b"one\n");
    writer.write_all(b"]two>Z").unwrap();
    drop(writer);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b">two");
}
