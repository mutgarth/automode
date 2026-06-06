use automode::llama_process::{
    command_matches_llama_server, find_llama_server_pids_from_lsof_output,
    stop_tracked_or_matching_server_with_pid_path, LlamaProcess,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_case(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "automode-{}-{}-{}",
        name,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn make_fake_llama_server(dir: &Path) -> PathBuf {
    make_fake_script(
        dir,
        "#!/bin/sh\ntrap 'exit 0' TERM INT\nwhile true; do sleep 0.1; done\n",
    )
}

#[cfg(unix)]
fn make_term_ignoring_llama_server(dir: &Path) -> PathBuf {
    make_fake_script(dir, "#!/bin/sh\ntrap '' TERM\nwhile true; do :; done\n")
}

#[cfg(unix)]
fn make_fake_script(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin = dir.join("llama-server");
    fs::write(&bin, body).unwrap();
    let mut perms = fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&bin, perms).unwrap();
    bin
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn wait_for_exit(child: &mut Child) {
    for _ in 0..100 {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("process {} did not exit", child.id());
}

#[test]
fn command_matcher_requires_configured_binary_and_port() {
    assert!(command_matches_llama_server(
        "/Users/lucasmeneses/.automode/llama-server --model /tmp/model.gguf --port 8090 --ctx-size 2048",
        "/Users/lucasmeneses/.automode/llama-server",
        8090,
    ));
    assert!(command_matches_llama_server(
        "/Users/lucasmeneses/.automode/llama-server --model /tmp/model.gguf --port=8090 --ctx-size 2048",
        "/Users/lucasmeneses/.automode/llama-server",
        8090,
    ));
    assert!(!command_matches_llama_server(
        "/tmp/other-server --model /tmp/model.gguf --port 8090",
        "/Users/lucasmeneses/.automode/llama-server",
        8090,
    ));
    assert!(!command_matches_llama_server(
        "/Users/lucasmeneses/.automode/llama-server --model /tmp/model.gguf --port 8091",
        "/Users/lucasmeneses/.automode/llama-server",
        8090,
    ));
}

#[test]
fn lsof_parser_keeps_only_llama_server_records() {
    let output = "p39510\ncllama-server\nf3\np40000\ncnode\nf9\n";

    let pids = find_llama_server_pids_from_lsof_output(output, "llama-server");

    assert_eq!(pids, vec![39510]);
}

#[cfg(unix)]
#[test]
fn llama_process_start_writes_pid_and_stop_terminates_it() {
    let dir = temp_case("managed-child");
    let bin = make_fake_llama_server(&dir);
    let pid_path = dir.join("llama-server.pid");
    let port = 39081;

    let mut llama = LlamaProcess::with_pid_path(
        bin.to_str().unwrap(),
        "/tmp/model.gguf",
        port,
        pid_path.clone(),
    );

    llama.start().unwrap();
    let pid: u32 = fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(process_exists(pid));

    llama.stop();

    assert!(!pid_path.exists());
    assert!(!process_exists(pid));
}

#[cfg(unix)]
#[test]
fn stop_tracked_server_terminates_pid_file_process_without_child_handle() {
    let dir = temp_case("tracked-child");
    let bin = make_fake_llama_server(&dir);
    let pid_path = dir.join("llama-server.pid");
    let port = 39082;
    let mut child = Command::new(&bin)
        .args(["--model", "/tmp/model.gguf", "--port", &port.to_string()])
        .spawn()
        .unwrap();
    fs::write(&pid_path, child.id().to_string()).unwrap();

    let stopped =
        stop_tracked_or_matching_server_with_pid_path(bin.to_str().unwrap(), port, &pid_path)
            .unwrap();
    assert_eq!(stopped, vec![child.id()]);
    wait_for_exit(&mut child);

    assert!(!pid_path.exists());
}

#[cfg(unix)]
#[test]
fn stop_tracked_server_force_kills_process_that_ignores_sigterm() {
    let dir = temp_case("term-ignoring-child");
    let bin = make_term_ignoring_llama_server(&dir);
    let pid_path = dir.join("llama-server.pid");
    let port = 39083;
    let mut child = Command::new(&bin)
        .args(["--model", "/tmp/model.gguf", "--port", &port.to_string()])
        .spawn()
        .unwrap();
    fs::write(&pid_path, child.id().to_string()).unwrap();

    let stopped =
        stop_tracked_or_matching_server_with_pid_path(bin.to_str().unwrap(), port, &pid_path)
            .unwrap();
    assert_eq!(stopped, vec![child.id()]);
    wait_for_exit(&mut child);

    assert!(!pid_path.exists());
}
