//! Integration smoke tests for `ferrowl run` (headless/CI mode). Drives the actual compiled
//! binary as a subprocess since `ferrowl` is bin-only (no lib target to call `headless::run`
//! from directly), asserting the exit-code contract documented in the README and the stdout/
//! stderr split of the output contract, including teardown reporting.

use ferrowl_test_support::{reserve_tcp_port, reserve_temp_dir};
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ferrowl"))
}

#[test]
/// CL-R-032 — a headless run reaching its --duration deadline exits 0.
fn it_runs_a_modbus_server_and_exits_clean() {
    let device = concat!(env!("CARGO_MANIFEST_DIR"), "/../../configs/evse.toml");
    let module = format!(
        "name=it-headless-1,device={device},transport=tcp,ip=127.0.0.1,port=15920,role=server"
    );
    let output = bin()
        .args(["run", "--module", &module, "--duration", "1"])
        .output()
        .expect("failed to run ferrowl binary");

    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("it-headless-1"),
        "expected drained log line naming the module, got: {stdout}"
    );
}

#[test]
/// CL-R-030, CL-R-049 — a module whose device config fails to load makes the headless run exit 1 with an `Error:`-prefixed diagnostic on stderr.
fn it_fails_hard_on_a_missing_device_config() {
    let module = "name=it-headless-bad,device=/no/such/device.toml,transport=tcp,ip=127.0.0.1,port=15921,role=server";
    let output = bin()
        .args(["run", "--module", module, "--duration", "1"])
        .output()
        .expect("failed to run ferrowl binary");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("Error:") && line.contains("failed to load")),
        "expected an `Error:`-prefixed load-failure line, got: {stderr}"
    );
}

#[test]
/// CL-E-016, CS-E-031 — a session instance's `device` failing to load names the resolved
/// (session-directory-relative) path in the `Error:` line, exactly as the TUI's skip warning
/// does (CS-R-053), except headless exits 1 instead of skipping.
fn it_headless_missing_device_error_names_resolved_path() {
    let dir = reserve_temp_dir("ferrowl_headless_missing_device");
    let session_path = dir.join("session.toml");
    std::fs::write(
        &session_path,
        r#"
[[modules]]
name = "broken"
device = "missing.toml"
role = "server"

[modules.endpoint]
transport = "tcp"
ip = "127.0.0.1"
port = 0
"#,
    )
    .unwrap();

    // An unrelated working directory: if resolution fell back to the CWD instead of the
    // session file's own directory, the warning would name a path under here, not under `dir`.
    let unrelated_cwd = reserve_temp_dir("ferrowl_headless_missing_device_cwd");

    let output = bin()
        .current_dir(unrelated_cwd.path())
        .args([
            "run",
            "--session",
            session_path.to_str().unwrap(),
            "--duration",
            "1",
        ])
        .output()
        .expect("failed to run ferrowl binary");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let resolved = dir.join("missing.toml");
    assert!(
        stderr.lines().any(|line| line.starts_with("Error:")
            && line.contains(&resolved.to_string_lossy().to_string())),
        "expected an `Error:` line naming the resolved path {resolved:?}, got: {stderr}"
    );
}

#[test]
/// CL-R-050, CL-R-056 — a setup failure on the `build_modules_into` arm (a later module's device
/// config fails to load) still stops every already-started module and reports it on stderr,
/// the same as the other setup-failure arms.
fn it_setup_failure_reports_teardown_on_stderr() {
    let device = concat!(env!("CARGO_MANIFEST_DIR"), "/../../configs/evse.toml");
    let port = reserve_tcp_port().release();
    let good = format!(
        "name=it-teardown-3,device={device},transport=tcp,ip=127.0.0.1,port={port},role=server"
    );
    let bad = "name=bad,device=/no/such/device.toml,transport=tcp,ip=127.0.0.1,port=0,role=server";

    let output = bin()
        .args(["run", "--module", &good, "--module", bad, "--duration", "1"])
        .output()
        .expect("failed to run ferrowl binary");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Error:"),
        "expected an `Error:`-prefixed load-failure line, got: {stderr}"
    );
    assert!(
        stderr.contains("Stopped 'it-teardown-3'"),
        "expected the already-started module's teardown line on stderr, got: {stderr}"
    );
}

#[test]
/// CL-R-056, CL-R-042, CL-E-029 — each stopped module is reported on stderr, one line per
/// module in start order, after that module's stop completes; the lines never reach stdout
/// nor the mirrored `--log-file`.
fn it_headless_reports_module_teardown_on_stderr() {
    let device = concat!(env!("CARGO_MANIFEST_DIR"), "/../../configs/evse.toml");
    let port1 = reserve_tcp_port().release();
    let port2 = reserve_tcp_port().release();
    let module1 = format!(
        "name=it-teardown-1,device={device},transport=tcp,ip=127.0.0.1,port={port1},role=server"
    );
    let module2 = format!(
        "name=it-teardown-2,device={device},transport=tcp,ip=127.0.0.1,port={port2},role=server"
    );
    let dir = reserve_temp_dir("ferrowl_cl_it");
    let log_file = dir.join("teardown.log");

    let output = bin()
        .args([
            "run",
            "--module",
            &module1,
            "--module",
            &module2,
            "--duration",
            "1",
            "--log-file",
            log_file.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run ferrowl binary");

    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let pos1 = stderr
        .find("Stopped 'it-teardown-1'")
        .expect("expected first module's teardown line on stderr");
    let pos2 = stderr
        .find("Stopped 'it-teardown-2'")
        .expect("expected second module's teardown line on stderr");
    assert!(
        pos1 < pos2,
        "expected teardown lines in module start order, got stderr: {stderr}"
    );
    assert!(
        !stdout.contains("Stopped '"),
        "teardown lines must not reach stdout, got: {stdout}"
    );
    let log_contents = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        !log_contents.contains("Stopped '"),
        "teardown lines must not be mirrored into --log-file, got: {log_contents}"
    );
}

#[test]
/// CL-R-058 — the session sim, when stopped during teardown, is reported under source name
/// `session` by the same lines as a module.
fn it_headless_reports_session_sim_teardown_on_stderr() {
    let dir = reserve_temp_dir("ferrowl_cl_it");
    let session_path = dir.join("session.toml");
    std::fs::write(
        &session_path,
        r#"
interval = 0.1

[[scripts]]
name = "noop"
code = "local _ = 1"
enabled = true
"#,
    )
    .expect("write session file");

    let output = bin()
        .args([
            "run",
            "--session",
            session_path.to_str().unwrap(),
            "--duration",
            "1",
        ])
        .output()
        .expect("failed to run ferrowl binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Stopped 'session'"),
        "expected the session sim's teardown line on stderr, got: {stderr}"
    );
}

/// MB-R-140, MB-R-145 — a monitor device-type config file's `definitions` list defaults to
/// empty when omitted; an explicit empty list is a legitimate "no interpretations yet" file.
fn write_monitor_device(path: &std::path::Path) {
    std::fs::write(path, "definitions = []\n").expect("write monitor device config");
}

#[test]
/// MB-R-140, MB-R-141 — `ferrowl run --session` with a `role = "monitor"` module builds and
/// starts a working monitor tab: `MonitorBuilder::spawn` always returns `Ok` (the actual
/// serial open, and its failure/retry, happen inside the spawned task), so a headless run
/// with a monitor module on a non-existent serial path still starts and reaches its
/// `--duration` deadline cleanly.
fn it_headless_run_starts_monitor_module() {
    let dir = reserve_temp_dir("ferrowl_it_headless_monitor");
    let device_path = dir.join("device.toml");
    write_monitor_device(&device_path);

    let session_path = dir.join("session.toml");
    std::fs::write(
        &session_path,
        format!(
            r#"
[[modules]]
type = "modbus"
name = "it-headless-monitor"
device = "{}"
role = "monitor"

[modules.endpoint]
transport = "rtu"
path = "/dev/ttyNONE-it-headless-monitor"
baud_rate = 9600
"#,
            device_path.to_str().unwrap().replace('\\', "\\\\")
        ),
    )
    .expect("write session file");

    let output = bin()
        .args([
            "run",
            "--session",
            session_path.to_str().unwrap(),
            "--duration",
            "1",
        ])
        .output()
        .expect("failed to run ferrowl binary");

    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("it-headless-monitor"),
        "expected drained log line naming the monitor module, got: {stdout}"
    );
}

#[test]
/// CL-R-030, one role over — a monitor module referencing a device file that fails
/// `load_monitor_device` hard-fails the headless run (exit 1), same as today's
/// `load_device` failure for `Role::Client`/`Role::Server`. `role = "monitor"` is only
/// resolvable via `--session` (typed `ModuleSpec`) — the `--module key=val` flag's parser
/// deliberately only accepts `client`/`server`.
fn it_headless_fails_on_monitor_module_with_bad_device_path() {
    let dir = reserve_temp_dir("ferrowl_it_headless_monitor_bad");
    let session_path = dir.join("bad_device_session.toml");
    std::fs::write(
        &session_path,
        r#"
[[modules]]
type = "modbus"
name = "it-headless-monitor-bad"
device = "/no/such/monitor-device.toml"
role = "monitor"

[modules.endpoint]
transport = "rtu"
path = "/dev/ttyNONE-it-headless-monitor-bad"
baud_rate = 9600
"#,
    )
    .expect("write session file");

    let output = bin()
        .args([
            "run",
            "--session",
            session_path.to_str().unwrap(),
            "--duration",
            "1",
        ])
        .output()
        .expect("failed to run ferrowl binary");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("Error:") && line.contains("failed to load")),
        "expected an `Error:`-prefixed load-failure line, got: {stderr}"
    );
}

/// Runs `ferrowl run` on a Modbus server whose single script holds `code`, polled every 0.1 s.
fn run_scripted(code: &str, extra: &[&str]) -> (std::process::Output, std::time::Duration) {
    let dir = reserve_temp_dir("ferrowl_it_headless_script");
    let device = dir.join("device.toml");
    std::fs::write(
        &device,
        format!(
            "script_interval = 0.1\n[definitions.n]\nslave_id = 1\nkind = \"HoldingRegister\"\naddress = 0\ntype = \"U16\"\naccess = \"ReadWrite\"\ndefault = 3\n\n[[scripts]]\nname = \"s\"\ncode = \"{code}\"\nenabled = true\n"
        ),
    )
    .expect("write device");
    let port = reserve_tcp_port().release();
    let module = format!(
        "name=m,device={},transport=tcp,ip=127.0.0.1,port={port},role=server",
        device.display()
    );
    let started = std::time::Instant::now();
    let output = bin()
        .args(["run", "--module", &module])
        .args(extra)
        .output()
        .expect("failed to run ferrowl binary");
    (output, started.elapsed())
}

#[test]
/// CL-R-048, CL-R-040 — a module's script output streams under `<name>/script`, never under the
/// module's own name.
fn it_headless_prints_module_script_output_under_script_source() {
    let (output, _) = run_scripted("print('hello-script')", &["--duration", "2"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("m/script | hello-script")),
        "expected a script-source line, got: {stdout}"
    );
    assert!(
        !stdout.lines().any(|l| l.contains("m | hello-script")),
        "script output leaked under the module source: {stdout}"
    );
}

#[test]
/// CL-R-031 — a script error fails a strict run with exit 3, well before --duration.
fn it_script_error_fails_a_strict_run() {
    let (output, elapsed) = run_scripted("error('boom')", &["--exit-on-error", "--duration", "30"]);
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("m/script |") && l.contains("[sim]") && l.contains("boom")),
        "expected a script-source [sim] error line, got: {stdout}"
    );
    assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
}
