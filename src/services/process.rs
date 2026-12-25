use std::io;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

#[cfg(unix)]
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    command.process_group(0).spawn()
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
    crate::services::process_manager::taskkill_tree(pid)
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
