use std::io;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

#[cfg(unix)]
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    keep_inherited_files_out_of_children();
    command.process_group(0).spawn()
}

/// Our caller may have leaked a pipe into us by starting several commands at once. A child that
/// outlives us would hold it open, and its reader would wait forever.
#[cfg(unix)]
fn keep_inherited_files_out_of_children() {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};
    use std::os::fd::BorrowedFd;

    let Ok(open_files) = std::fs::read_dir("/dev/fd") else {
        return;
    };
    for fd in open_files
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter(|fd| *fd > 2)
    {
        // SAFETY: borrowed only for this call, which just fails if the file is closed by now.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let _ = fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
    }
}

#[cfg(windows)]
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    // A hidden console rather than none, so the child's own children don't open windows.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    keep_stdio_out_of_children();
    command
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .spawn()
}

/// A child inherits every inheritable handle, not only the ones it is given. If it got our
/// stdout pipe, whoever reads our output would wait for the child to exit too.
#[cfg(windows)]
fn keep_stdio_out_of_children() {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    const HANDLE_FLAG_INHERIT: u32 = 1;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }

    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: changes one flag of a handle this process owns; an invalid handle only makes
        // the call fail.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

#[cfg(unix)]
pub fn terminate(pid: u32, force: bool) -> anyhow::Result<()> {
    use nix::sys::signal::{kill, Signal};

    let signal = if force {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    Ok(kill(nix::unistd::Pid::from_raw(pid as i32), signal)?)
}

/// Always forces: Windows can't ask another console's program to stop.
#[cfg(windows)]
pub fn terminate(pid: u32, _force: bool) -> anyhow::Result<()> {
    taskkill_tree(pid)
}

#[cfg(windows)]
pub fn taskkill_tree(pid: u32) -> anyhow::Result<()> {
    let output = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn wait_for<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
