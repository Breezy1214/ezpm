use std::collections::HashMap;
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::output;
#[cfg(windows)]
use crate::services::process;

#[derive(Debug)]
pub enum ProcessEvent {
    Exited { name: String, code: Option<i32> },
    SyncSession { open: bool },
}

pub struct ForwardedLine {
    pub event: Option<ProcessEvent>,
    pub show: bool,
}

type ReadLine = fn(&str) -> ForwardedLine;

struct ManagedProcess {
    pgid: u32,
    stop: oneshot::Sender<()>,
    monitor: JoinHandle<()>,
}

pub struct ProcessManager {
    processes: HashMap<String, ManagedProcess>,
    status_tx: mpsc::Sender<ProcessEvent>,
}

impl ProcessManager {
    pub fn new() -> (Self, mpsc::Receiver<ProcessEvent>) {
        let (status_tx, status_rx) = mpsc::channel::<ProcessEvent>(32);
        let manager = ProcessManager {
            processes: HashMap::new(),
            status_tx,
        };
        (manager, status_rx)
    }

    /// `read_line` is only called when output is forwarded, which is in JSON mode.
    pub async fn spawn(
        &mut self,
        name: &str,
        mut command: tokio::process::Command,
        read_line: ReadLine,
    ) -> Result<()> {
        self.kill(name).await;

        let forward = output::is_json();
        let (stdin, stdout, stderr) = if forward {
            (Stdio::null(), Stdio::piped(), Stdio::piped())
        } else {
            (Stdio::inherit(), Stdio::inherit(), Stdio::inherit())
        };
        command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .kill_on_drop(true);

        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn()?;
        if forward {
            if let Some(stdout) = child.stdout.take() {
                tokio::spawn(forward_lines(
                    name.to_string(),
                    "stdout",
                    stdout,
                    self.status_tx.clone(),
                    read_line,
                ));
            }
            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(forward_lines(
                    name.to_string(),
                    "stderr",
                    stderr,
                    self.status_tx.clone(),
                    read_line,
                ));
            }
        }
        let pgid = child
            .id()
            .ok_or_else(|| anyhow::anyhow!("{name} exited before its PID could be read"))?;

        output::verbose_line(&format!("Spawned {} (PID {})", name, pgid));

        let (stop, stop_rx) = oneshot::channel();
        let monitor = tokio::spawn(monitor(
            name.to_string(),
            pgid,
            child,
            stop_rx,
            self.status_tx.clone(),
        ));
        self.processes.insert(
            name.to_string(),
            ManagedProcess {
                pgid,
                stop,
                monitor,
            },
        );

        Ok(())
    }

    pub async fn kill_all(&mut self) {
        let names: Vec<String> = self.processes.keys().cloned().collect();

        for name in names {
            self.kill(&name).await;
        }
    }

    pub async fn kill(&mut self, name: &str) {
        if let Some(proc) = self.processes.remove(name) {
            output::verbose_line(&format!("Stopping {} (PGID {})...", name, proc.pgid));
            let _ = proc.stop.send(());
            let _ = proc.monitor.await;
        }
    }
}

async fn forward_lines(
    name: String,
    stream: &'static str,
    reader: impl tokio::io::AsyncRead + Unpin,
    status_tx: mpsc::Sender<ProcessEvent>,
    read_line: ReadLine,
) {
    use tokio::io::AsyncBufReadExt;
    // Not `lines()`: it stops at invalid UTF-8, and Rojo would then write to a closed pipe.
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                let line = line.trim_end_matches(['\n', '\r']);
                let ForwardedLine { event, show } = read_line(line);
                if let Some(event) = event {
                    let _ = status_tx.send(event).await;
                }
                if show {
                    output::event(&name, serde_json::json!({ "stream": stream, "line": line }));
                }
            }
        }
    }
}

async fn monitor(
    name: String,
    pgid: u32,
    mut child: tokio::process::Child,
    stop: oneshot::Receiver<()>,
    status_tx: mpsc::Sender<ProcessEvent>,
) {
    tokio::select! {
        status = child.wait() => {
            // Anything the leader left running in its group would hold the port.
            #[cfg(unix)]
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let code = status.ok().and_then(|status| status.code());
            let _ = status_tx.try_send(ProcessEvent::Exited { name, code });
        }
        _ = stop => shutdown(&name, pgid, &mut child).await,
    }
}

async fn shutdown(name: &str, pgid: u32, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{killpg, Signal};
        use nix::unistd::Pid;

        let group = Pid::from_raw(pgid as i32);
        let _ = killpg(group, Signal::SIGTERM);

        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            output::verbose_line(&format!(
                "{} did not exit within grace period — sending SIGKILL",
                name
            ));
            let _ = killpg(group, Signal::SIGKILL);
            let _ = child.wait().await;
        }
    }

    #[cfg(windows)]
    {
        let _ = name;
        if process::taskkill_tree(pgid).is_err() {
            let _ = child.start_kill();
        }
        let _ = child.wait().await;
    }
}

impl Default for ProcessManager {
    fn default() -> Self {
        ProcessManager::new().0
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        if self.processes.is_empty() {
            return;
        }
        output::verbose_line(
            "ProcessManager dropped with active processes — use kill_all() for clean shutdown",
        );
        for proc in self.processes.values() {
            #[cfg(unix)]
            {
                use nix::sys::signal::{killpg, Signal};
                let _ = killpg(
                    nix::unistd::Pid::from_raw(proc.pgid as i32),
                    Signal::SIGTERM,
                );
            }
            #[cfg(windows)]
            let _ = process::taskkill_tree(proc.pgid);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", script]);
        command
    }

    fn show(_: &str) -> ForwardedLine {
        ForwardedLine {
            event: None,
            show: true,
        }
    }

    #[tokio::test]
    async fn reports_unexpected_exit() {
        let (mut pm, mut rx) = ProcessManager::new();
        pm.spawn("short", sh("exit 3"), show).await.unwrap();

        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("exit must be reported")
            .expect("channel open");
        assert!(matches!(
            event,
            ProcessEvent::Exited { name, code: Some(3) } if name == "short"
        ));
    }

    #[tokio::test]
    async fn deliberate_kill_is_silent_and_reaps_the_child() {
        let (mut pm, mut rx) = ProcessManager::new();
        pm.spawn("long", sh("sleep 30"), show).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), pm.kill("long"))
            .await
            .expect("kill must finish within the grace period");

        assert!(
            rx.try_recv().is_err(),
            "a requested stop is not an exit event"
        );
        assert!(pm.processes.is_empty());
    }
}
