use anyhow::{anyhow, Result};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::config;

fn port_in_use(port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{}", port).parse().unwrap(),
        Duration::from_millis(200),
    )
    .is_ok()
}

pub fn command_matches_llama_server(command: &str, bin: &str, port: u16) -> bool {
    let port_string = port.to_string();
    let mut has_bin = false;
    let mut has_port = false;
    let args: Vec<&str> = command.split_whitespace().collect();

    for (idx, arg) in args.iter().enumerate() {
        if argument_matches_bin(arg, bin) {
            has_bin = true;
        }

        if *arg == "--port" && args.get(idx + 1).copied() == Some(port_string.as_str()) {
            has_port = true;
        }

        if *arg == format!("--port={}", port_string) {
            has_port = true;
        }
    }

    has_bin && has_port
}

fn argument_matches_bin(arg: &str, bin: &str) -> bool {
    if arg == bin {
        return true;
    }

    let Ok(arg_path) = std::fs::canonicalize(arg) else {
        return false;
    };
    let Ok(bin_path) = std::fs::canonicalize(bin) else {
        return false;
    };
    arg_path == bin_path
}

pub fn find_llama_server_pids_from_lsof_output(
    lsof_output: &str,
    command_name: &str,
) -> Vec<u32> {
    let mut current_pid = None;
    let mut pids = Vec::new();

    for line in lsof_output.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current_pid = pid.parse::<u32>().ok();
        } else if line.strip_prefix('c') == Some(command_name) {
            if let Some(pid) = current_pid {
                pids.push(pid);
            }
        }
    }

    pids
}

fn find_llama_server_pids(bin: &str, port: u16) -> Result<Vec<u32>> {
    let command_name = Path::new(bin)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("llama-server");
    let output = Command::new("lsof")
        .args([
            "-nP",
            "-F",
            "pc",
            &format!("-iTCP:{}", port),
            "-sTCP:LISTEN",
            "-c",
            command_name,
        ])
        .output()
        .map_err(|e| anyhow!("failed to inspect port {} listener: {}", port, e))?;

    if !output.status.success() {
        return Ok(Vec::new());
    }

    Ok(find_llama_server_pids_from_lsof_output(
        &String::from_utf8_lossy(&output.stdout),
        command_name,
    ))
}

fn pid_command(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;

    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|command| !command.is_empty())
}

#[cfg(unix)]
fn pid_is_running(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn pid_is_running(_pid: u32) -> bool {
    false
}

fn tracked_pid_is_safe_to_stop(pid: u32, bin: &str, port: u16) -> bool {
    if !pid_is_running(pid) {
        return false;
    }

    pid_command(pid)
        .map(|command| command_matches_llama_server(&command, bin, port))
        .unwrap_or(true)
}

fn read_pid_file(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_pid_file(path: &Path, pid: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, pid.to_string())?;
    Ok(())
}

#[cfg(unix)]
fn send_signal(pid: u32, signal: i32) -> Result<()> {
    let result = unsafe { libc::kill(pid as i32, signal) };
    if result == 0 {
        return Ok(());
    }

    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }

    Err(anyhow!(
        "failed to send signal {} to pid {}: {}",
        signal,
        pid,
        error
    ))
}

#[cfg(unix)]
fn terminate_pid(pid: u32) -> Result<()> {
    send_signal(pid, libc::SIGTERM)?;
    std::thread::sleep(Duration::from_millis(250));
    if pid_is_running(pid) {
        send_signal(pid, libc::SIGKILL)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn terminate_pid(_pid: u32) -> Result<()> {
    Ok(())
}

pub fn stop_tracked_or_matching_server(bin: &str, port: u16) -> Result<Vec<u32>> {
    stop_tracked_or_matching_server_with_pid_path(bin, port, &config::llama_pid_path())
}

pub fn stop_tracked_or_matching_server_with_pid_path(
    bin: &str,
    port: u16,
    pid_path: &Path,
) -> Result<Vec<u32>> {
    let mut stopped = Vec::new();

    if let Some(pid) = read_pid_file(pid_path) {
        if tracked_pid_is_safe_to_stop(pid, bin, port) {
            terminate_pid(pid)?;
            stopped.push(pid);
        }
    }

    for pid in find_llama_server_pids(bin, port)? {
        if !stopped.contains(&pid) {
            terminate_pid(pid)?;
            stopped.push(pid);
        }
    }

    std::fs::remove_file(pid_path).ok();
    Ok(stopped)
}

pub struct LlamaProcess {
    child: Option<Child>,
    bin: String,
    model: String,
    port: u16,
    pid_path: PathBuf,
}

impl LlamaProcess {
    pub fn new(bin: &str, model: &str, port: u16) -> Self {
        Self::with_pid_path(bin, model, port, config::llama_pid_path())
    }

    pub fn with_pid_path(bin: &str, model: &str, port: u16, pid_path: PathBuf) -> Self {
        Self {
            child: None,
            bin: bin.to_string(),
            model: model.to_string(),
            port,
            pid_path,
        }
    }

    pub fn start(&mut self) -> Result<()> {
        if self.child.is_some() {
            return Ok(());
        }

        // If something is already listening on the port, assume it's a healthy
        // llama-server (e.g., orphaned from a previous run) and adopt it
        // instead of spawning a duplicate.
        if port_in_use(self.port) {
            let pids = find_llama_server_pids(&self.bin, self.port)?;
            if let Some(pid) = pids.first() {
                info!(
                    "Port {} already in use — adopting existing llama-server pid {}",
                    self.port, pid
                );
                write_pid_file(&self.pid_path, *pid)?;
                return Ok(());
            }

            return Err(anyhow!(
                "port {} is already in use, but no matching llama-server process was found",
                self.port
            ));
        }

        info!("Starting llama-server on port {}", self.port);
        let child = Command::new(&self.bin)
            .args([
                "--model",
                &self.model,
                "--port",
                &self.port.to_string(),
                // Permission decisions are short and sequential; keep llama.cpp
                // memory bounded instead of allocating multiple 8K slot caches.
                "--ctx-size",
                "2048",
                "--parallel",
                "1",
                "--n-predict",
                "128",
                "--log-disable",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Pipe stderr to a log file so we can debug LLM errors after the fact.
            .stderr(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(format!(
                        "{}/logs/llama-server.log",
                        dirs::home_dir().unwrap().join(".automode").display()
                    ))
                    .map(Stdio::from)
                    .unwrap_or(Stdio::null()),
            )
            .spawn()
            .map_err(|e| anyhow!("failed to start llama-server '{}': {}", self.bin, e))?;
        write_pid_file(&self.pid_path, child.id())?;
        self.child = Some(child);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            info!("Stopping llama-server");
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = stop_tracked_or_matching_server_with_pid_path(&self.bin, self.port, &self.pid_path);
    }

    /// Check if the llama-server is responsive; restart up to 3 times if not.
    /// Uses port-in-use as the liveness signal so adopted processes work.
    pub async fn ensure_alive(&mut self) -> Result<()> {
        for attempt in 1..=3 {
            // Reap any exited child first
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    warn!("llama-server exited ({}), attempt {}/3", status, attempt);
                    self.child = None;
                }
            }

            if port_in_use(self.port) {
                return Ok(());
            }

            self.start()?;
            sleep(Duration::from_secs(2)).await;
        }
        Err(anyhow!(
            "llama-server failed to stay alive after 3 restart attempts"
        ))
    }
}

impl Drop for LlamaProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
