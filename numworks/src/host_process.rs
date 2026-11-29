use std::{
    io::{self, Read},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) fn hide_console(command: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(target_os = "linux")]
    let _ = command;
}

pub(crate) fn bounded_output(
    command: &mut Command,
    timeout: Duration,
    stdout_limit: u64,
    stderr_limit: u64,
) -> io::Result<Output> {
    bounded_output_until(command, timeout, stdout_limit, stderr_limit, || false)
}

pub(crate) fn bounded_output_until(
    command: &mut Command,
    timeout: Duration,
    stdout_limit: u64,
    stderr_limit: u64,
    cancelled: impl Fn() -> bool,
) -> io::Result<Output> {
    let cancellation = || io::Error::new(io::ErrorKind::Interrupted, "command cancelled");
    if cancelled() {
        return Err(cancellation());
    }
    hide_console(command);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    // Drain both pipes while the child runs so a full pipe cannot stall it.
    let stdout = thread::spawn(move || read_output(out, stdout_limit));
    let stderr = thread::spawn(move || read_output(err, stderr_limit));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) if stdout.is_finished() && stderr.is_finished() => break status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            _ => {}
        }
        let stopping = cancelled();
        if stopping || Instant::now() >= deadline {
            // A polkit-launched process can switch users and refuse our signal.
            // Reap it off the calling thread while the desktop closes its socket.
            let _ = child.kill();
            thread::spawn(move || {
                let _ = child.wait();
            });
            if stopping {
                return Err(cancellation());
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
        }
        thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: stdout
            .join()
            .map_err(|_| io::Error::other("could not read command output"))??,
        stderr: stderr
            .join()
            .map_err(|_| io::Error::other("could not read command errors"))??,
    })
}

fn read_output(stream: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    stream.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::Error::other("command output exceeds its size limit"));
    }
    Ok(data)
}
