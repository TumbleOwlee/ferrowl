//! `ferrowl bridge`: relays Modbus requests between two configured interfaces. BR-R-001..015.
//!
//! Exit codes: `0` ran to completion (`--duration` elapsed or Ctrl-C), `1` `--upstream`/
//! `--downstream` missing or malformed, or the bridge failed to start (upstream bind/listen/
//! serial-open failure, BR-R-013) or the relay ended on an upstream error after a
//! `[bridge] upstream ended` line (BR-R-035, BR-R-036), `3` `--exit-on-error` was set and either
//! the bridge itself logged an Error-level line (BR-R-026), or the relay ended on an
//! upstream error.

use std::io::Write as _;
use std::time::{Duration, Instant};

use crate::cli::{BridgeArgs, parse_bridge_descriptor};
use crate::config::ClientOrServer;
use crate::view::log::format_timestamp;

const SOURCE: &str = "bridge";
/// BR-R-035 — the prefix of the bridge's own error lines, which starts the `upstream ended` line.
const ERROR_PREFIX: &str = ferrowl_modbus::bridge::ERROR_PREFIX;

/// One drained log line, tagged with the leg that produced it (BR-R-026).
#[derive(Debug)]
enum BridgeLine {
    /// The bridge's own line, the downstream link included.
    Relay(ferrowl_modbus::Level, String),
    /// A line of the upstream-leg server, which never decides the exit code.
    Upstream(String),
}

fn log_into(
    tx: tokio::sync::mpsc::UnboundedSender<BridgeLine>,
    tag: fn(ferrowl_modbus::Level, String) -> BridgeLine,
) -> impl ferrowl_modbus::LogFn + Clone {
    move |level: ferrowl_modbus::Level, msg: String| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(tag(level, msg));
        }
    }
}

/// BR-R-026, CL-R-060 — a drained line trips `--exit-on-error` when the bridge itself produced it
/// at level Error. Upstream-leg server lines share the channel but never exit.
fn is_exit_trigger(line: &BridgeLine) -> bool {
    matches!(line, BridgeLine::Relay(ferrowl_modbus::Level::Error, _))
}

/// Run the bridge described by `args`. Returns the process exit code; never panics on the
/// relay's own runtime errors (those surface as `[bridge]`-prefixed log lines), only on setup
/// failure (BR-R-013).
pub async fn run(args: &BridgeArgs) -> i32 {
    let (Some(upstream), Some(downstream)) = (args.upstream.as_deref(), args.downstream.as_deref())
    else {
        eprintln!("Error: --upstream and --downstream are both required");
        return 1;
    };
    let upstream = match parse_bridge_descriptor(upstream, ClientOrServer::Server) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("Error: invalid --upstream: {e}");
            return 1;
        }
    };
    let downstream = match parse_bridge_descriptor(downstream, ClientOrServer::Client) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("Error: invalid --downstream: {e}");
            return 1;
        }
    };

    let mut log_file = match crate::cli::open_log_file(args.log_file.as_deref()) {
        Ok(f) => f,
        Err((path, e)) => {
            eprintln!("Error: failed to open --log-file '{path}': {e}");
            return 1;
        }
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BridgeLine>();

    let mut handle = match ferrowl_modbus::bridge::run(
        ferrowl_modbus::bridge::BridgeConfig {
            upstream,
            downstream,
        },
        log_into(tx.clone(), BridgeLine::Relay),
        log_into(tx, |_, msg| BridgeLine::Upstream(msg)),
    )
    .await
    {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    drain(args, &mut rx, &mut handle, &mut log_file).await
}

/// Print `msg` as one drained bridge line and append it to `--log-file`.
fn emit(msg: &str, log_file: &mut Option<std::fs::File>) {
    let line = format!(
        "[{}] {SOURCE} | {msg}",
        format_timestamp(crate::time::now_unix_ms())
    );
    println!("{line}");
    if let Some(f) = log_file.as_mut() {
        let _ = writeln!(f, "{line}");
    }
}

/// BR-R-035, BR-R-036, BR-R-013 — the relay task finished. An error (or a panic/abort of the
/// task) emits the one `[bridge] upstream ended` line, after any lines still queued, and exits 1
/// (3 with `--exit-on-error`); a clean `Ok(())` keeps `exit_code`.
fn relay_ended(
    args: &BridgeArgs,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<BridgeLine>,
    result: Result<Result<(), ferrowl_modbus::Error>, tokio::task::JoinError>,
    log_file: &mut Option<std::fs::File>,
    exit_code: i32,
) -> i32 {
    let reason = match result {
        Ok(Ok(())) => return exit_code,
        Ok(Err(e)) => e.to_string(),
        Err(e) => e.to_string(),
    };
    while let Ok(line) = rx.try_recv() {
        let (BridgeLine::Relay(_, msg) | BridgeLine::Upstream(msg)) = &line;
        emit(msg, log_file);
    }
    emit(
        &format!("{ERROR_PREFIX} upstream ended: {reason}"),
        log_file,
    );
    if args.exit_on_error { 3 } else { 1 }
}

/// Drain the relay's log lines to stdout and `--log-file` until `--duration` elapses, Ctrl-C
/// arrives, `--exit-on-error` trips, or the relay ends. Returns the exit code.
async fn drain(
    args: &BridgeArgs,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<BridgeLine>,
    handle: &mut tokio::task::JoinHandle<Result<(), ferrowl_modbus::Error>>,
    log_file: &mut Option<std::fs::File>,
) -> i32 {
    let deadline = args
        .duration
        .map(|secs| Instant::now() + Duration::from_secs(secs));
    let mut exit_code = 0;
    loop {
        tokio::select! {
            line = rx.recv() => {
                let Some(line) = line else {
                    // Every sender is gone: the relay is ending, possibly with an error.
                    let result = (&mut *handle).await;
                    return relay_ended(args, rx, result, log_file, exit_code);
                };
                let (BridgeLine::Relay(_, msg) | BridgeLine::Upstream(msg)) = &line;
                emit(msg, log_file);
                if args.exit_on_error && is_exit_trigger(&line) {
                    exit_code = 3;
                    break;
                }
            }
            result = &mut *handle => {
                return relay_ended(args, rx, result, log_file, exit_code);
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                if let Some(d) = deadline {
                    tokio::time::sleep_until(d.into()).await
                } else {
                    std::future::pending().await
                }
            } => break,
        }
    }
    handle.abort();
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::BridgeArgs;
    use ferrowl_test_support::{reserve_tcp_port, reserve_temp_dir, wait_until, wait_until_async};

    fn base_args() -> BridgeArgs {
        BridgeArgs {
            upstream: None,
            downstream: None,
            duration: Some(0),
            log_file: None,
            exit_on_error: false,
        }
    }

    /// BR-R-003, BR-R-013 — missing `--upstream` returns exit code 1.
    #[tokio::test]
    async fn ut_bridge_run_missing_upstream_or_downstream_returns_one() {
        let mut args = base_args();
        args.downstream = Some("transport=tcp,ip=127.0.0.1,port=1".to_string());
        assert_eq!(run(&args).await, 1);
    }

    /// BR-R-003, BR-R-013 — missing `--downstream` returns exit code 1.
    #[tokio::test]
    async fn ut_bridge_run_missing_downstream_returns_one() {
        let mut args = base_args();
        args.upstream = Some("transport=tcp,ip=127.0.0.1,port=1".to_string());
        assert_eq!(run(&args).await, 1);
    }

    /// BR-R-013 — a malformed `--upstream` descriptor returns exit code 1.
    #[tokio::test]
    async fn ut_bridge_run_invalid_descriptor_returns_one() {
        let mut args = base_args();
        args.upstream = Some("not-a-valid-descriptor".to_string());
        args.downstream = Some("transport=tcp,ip=127.0.0.1,port=1".to_string());
        assert_eq!(run(&args).await, 1);
    }

    /// BR-R-013 — an `--upstream` descriptor naming `tls.verification.verify=root-store`
    /// (client-only, rejected on a server role) returns exit code 1.
    #[tokio::test]
    async fn ut_bridge_run_invalid_tls_key_returns_one() {
        let mut args = base_args();
        args.upstream = Some(
            "transport=tcp,ip=127.0.0.1,port=1,tls.mode=mutual,\
             tls.identity.source=self-signed,tls.verification.verify=root-store"
                .to_string(),
        );
        args.downstream = Some("transport=tcp,ip=127.0.0.1,port=1".to_string());
        assert_eq!(run(&args).await, 1);
    }

    // `ferrowl` is bin-only (no lib target `ferrowl/tests/` integration tests could call
    // `cli::bridge::run` from), same constraint `cli::headless::run` already lives under —
    // its own richer end-to-end/log-file/exit-on-error scenarios live here too, in-process,
    // rather than in `ferrowl/tests/it_bridge.rs` (which instead drives the compiled binary
    // as a subprocess, mirroring `tests/headless.rs`'s smoke tests).

    async fn seeded_downstream_server(
        port: u16,
        value: u16,
    ) -> (
        tokio::sync::mpsc::Sender<ferrowl_modbus::ServerCommand>,
        tokio::task::JoinHandle<Result<(), ferrowl_modbus::Error>>,
    ) {
        use ferrowl_codec::Kind as RegKind;
        use ferrowl_store::{CellKind, CellType, Memory, Range};
        use parking_lot::RwLock as MemLock;
        use std::sync::Arc;

        let key = ferrowl_modbus::Key::new(ferrowl_modbus::SlaveKey {
            slave_id: ferrowl_modbus::UnitId(1),
            kind: RegKind::HoldingRegister,
        });
        let mut mem = Memory::<ferrowl_modbus::Key<ferrowl_modbus::SlaveKey>>::default();
        mem.add_ranges(
            key.clone(),
            &CellKind::read_write(CellType::Register),
            &[Range::new(0, 4)],
        );
        mem.write(key, &CellType::Register, &Range::new(0, 1), &[value])
            .unwrap();
        let srv_mem = Arc::new(MemLock::new(mem));

        let config = ferrowl_modbus::tcp::Config {
            ip: "127.0.0.1".to_string(),
            port,
            timeout_ms: 1000,
            delay_ms: 0,
            interval_ms: 0,
            reconnect: true,
            tls: Default::default(),
        };
        // The sender must be returned alongside the handle and kept alive by the caller for as
        // long as the server should keep running: the shared server core treats the command
        // channel closing (every sender dropped) the same as an explicit `Terminate` (MB-R-133),
        // so a sender dropped immediately after `spawn()` would end this task before the test
        // gets to use it.
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let (handle, bound_addr) = ferrowl_modbus::tcp::ServerBuilder::new(
            Arc::new(tokio::sync::RwLock::new(config)),
            srv_mem,
            ferrowl_modbus::tcp::new_self_signed_cache(),
        )
        .spawn(
            receiver,
            |_level: ferrowl_modbus::Level, _s: String| async move {},
            |_level: ferrowl_modbus::Level, _s: String| async move {},
        )
        .await
        .expect("downstream server failed to start");
        wait_until(
            "downstream listener bind",
            Duration::from_millis(10),
            Duration::from_secs(10),
            || *bound_addr.lock(),
        )
        .await;
        (sender, handle)
    }

    fn descriptor(port: u16) -> String {
        format!("transport=tcp,ip=127.0.0.1,port={port}")
    }

    /// A `ClientBuilder` polling one holding-register read against `port`, writing results into
    /// `mem` — the same client-side pattern `ferrowl-modbus/tests/tcp_loopback.rs` uses to
    /// verify a server's answers, applied here against the bridge's upstream port.
    async fn poll_upstream(
        port: u16,
        mem: std::sync::Arc<
            parking_lot::RwLock<
                ferrowl_store::Memory<ferrowl_modbus::Key<ferrowl_modbus::SlaveKey>>,
            >,
        >,
    ) -> (
        tokio::sync::mpsc::Sender<ferrowl_modbus::Command>,
        tokio::task::JoinHandle<Result<(), ferrowl_modbus::Error>>,
    ) {
        use ferrowl_modbus::{Command, FunctionCode, Operation, UnitId, tcp};
        use ferrowl_store::Range;

        let config = tcp::Config {
            ip: "127.0.0.1".to_string(),
            port,
            timeout_ms: 1000,
            delay_ms: 0,
            interval_ms: 50,
            reconnect: true,
            tls: Default::default(),
        };
        let operations = std::sync::Arc::new(tokio::sync::RwLock::new(vec![Operation {
            slave_id: UnitId(1),
            fn_code: FunctionCode::ReadHoldingRegisters,
            range: Range::new(0, 1),
        }]));
        let (tx, rx) = tokio::sync::mpsc::channel::<Command>(4);
        let (handle, _connected) = tcp::ClientBuilder::new(
            std::sync::Arc::new(tokio::sync::RwLock::new(config)),
            operations,
            mem,
            ferrowl_modbus::tcp::new_self_signed_cache(),
        )
        .spawn(
            rx,
            |_level: ferrowl_modbus::Level, _s: String| async move {},
            |_level: ferrowl_modbus::Level, _s: String| async move {},
        )
        .await
        .expect("client failed to connect to upstream");
        (tx, handle)
    }

    fn client_key() -> ferrowl_modbus::Key<ferrowl_modbus::SlaveKey> {
        ferrowl_modbus::Key::new(ferrowl_modbus::SlaveKey {
            slave_id: ferrowl_modbus::UnitId(1),
            kind: ferrowl_codec::Kind::HoldingRegister,
        })
    }

    fn client_mem() -> std::sync::Arc<
        parking_lot::RwLock<ferrowl_store::Memory<ferrowl_modbus::Key<ferrowl_modbus::SlaveKey>>>,
    > {
        use ferrowl_store::{CellKind, CellType, Memory, Range};
        let mut mem = Memory::<ferrowl_modbus::Key<ferrowl_modbus::SlaveKey>>::default();
        mem.add_ranges(
            client_key(),
            &CellKind::read_write(CellType::Register),
            &[Range::new(0, 4)],
        );
        std::sync::Arc::new(parking_lot::RwLock::new(mem))
    }

    /// BR-R-001, BR-R-002, BR-R-003, BR-R-004, BR-R-005, BR-R-006, BR-R-007, BR-R-013, BR-R-025 — a real downstream server is relayed through to by a real
    /// upstream bridge connection; the test waits for the relayed `[77]`, and the run then exits 0
    /// at its `--duration` deadline (BR-R-025).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_bridge_end_to_end_relays_a_real_request() {
        let downstream_port = reserve_tcp_port().release();
        let (_downstream_tx, _downstream) = seeded_downstream_server(downstream_port, 77).await;

        let upstream_port = reserve_tcp_port().release();
        let args = BridgeArgs {
            upstream: Some(descriptor(upstream_port)),
            downstream: Some(descriptor(downstream_port)),
            duration: Some(3),
            log_file: None,
            exit_on_error: false,
        };

        let bridge = tokio::spawn(async move { run(&args).await });
        wait_until_async(
            "bridge upstream accepts",
            Duration::from_millis(10),
            Duration::from_secs(10),
            async || {
                tokio::net::TcpStream::connect(("127.0.0.1", upstream_port))
                    .await
                    .ok()
                    .map(|_| ())
            },
        )
        .await;
        let mem = client_mem();
        let (_client_tx, _client) = poll_upstream(upstream_port, mem.clone()).await;

        use ferrowl_store::{CellType, Range};
        wait_until(
            "relayed [77]",
            Duration::from_millis(20),
            Duration::from_secs(10),
            || {
                let got = mem
                    .read()
                    .read(client_key(), &CellType::Register, &Range::new(0, 1))
                    .unwrap();
                if got == vec![77] {
                    return Some(());
                }
                assert!(
                    !bridge.is_finished(),
                    "bridge run returned before [77] was relayed"
                );
                None
            },
        )
        .await;
        assert_eq!(
            mem.read()
                .read(client_key(), &CellType::Register, &Range::new(0, 1))
                .unwrap(),
            vec![77]
        );
        let exit_code = bridge.await.expect("bridge task panicked");
        assert_eq!(exit_code, 0);
    }

    /// BR-R-026, CL-R-060 — only the bridge's own Error line trips `--exit-on-error`, with or
    /// without the `[bridge]` prefix: its Warning and any upstream-leg line do not.
    #[test]
    fn ut_exit_trigger_tests_producer_and_level() {
        use ferrowl_modbus::Level;
        assert!(is_exit_trigger(&BridgeLine::Relay(
            Level::Error,
            "downstream gone".to_string()
        )));
        assert!(!is_exit_trigger(&BridgeLine::Relay(
            Level::Warning,
            format!("{ERROR_PREFIX} downstream connect failed: refused.")
        )));
        assert!(!is_exit_trigger(&BridgeLine::Upstream(format!(
            "{ERROR_PREFIX} looks like a bridge failure"
        ))));
    }

    /// BR-R-026, BR-R-012 — `drain` exits 3 at once on the bridge's own Error line and runs to
    /// its deadline on an upstream-leg line; both lines reach `--log-file`.
    #[tokio::test]
    async fn ut_bridge_drain_exits_by_producer() {
        let cases = [
            (
                BridgeLine::Relay(ferrowl_modbus::Level::Error, "downstream gone".to_string()),
                "downstream gone",
                60,
                3,
            ),
            (
                BridgeLine::Upstream("[bridge] upstream text".to_string()),
                "[bridge] upstream text",
                1,
                0,
            ),
        ];
        for (line, text, duration, expected) in cases {
            let dir = reserve_temp_dir("ferrowl_cl_bridge_producer");
            let log_path = dir.join("producer.log").to_str().unwrap().to_string();
            let mut args = base_args();
            args.duration = Some(duration);
            args.log_file = Some(log_path.clone());
            args.exit_on_error = true;
            let mut log_file = crate::cli::open_log_file(args.log_file.as_deref()).unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = tokio::spawn(std::future::pending());
            tx.send(line).unwrap();

            let started = Instant::now();
            let code = drain(&args, &mut rx, &mut handle, &mut log_file).await;

            assert_eq!(code, expected, "{text}");
            assert!(started.elapsed() < Duration::from_secs(10), "{text}");
            let contents = std::fs::read_to_string(&log_path).unwrap();
            assert!(contents.contains(text), "{contents}");
        }
    }

    /// BR-R-026, CL-R-060 — with `--exit-on-error` set and no downstream listening, a forwarded
    /// request answers `GatewayPathUnavailable`, and the bridge's own Error line makes the run
    /// exit 3.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ut_bridge_exit_on_error_trips_on_relay_failure() {
        // Nothing listens on this downstream port.
        let downstream_port = reserve_tcp_port().release();
        let upstream_port = reserve_tcp_port().release();
        let args = BridgeArgs {
            upstream: Some(descriptor(upstream_port)),
            downstream: Some(descriptor(downstream_port)),
            duration: Some(5),
            log_file: None,
            exit_on_error: true,
        };

        let mem = client_mem();
        let (_client, exit_code) = tokio::join!(
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                poll_upstream(upstream_port, mem).await
            },
            run(&args)
        );
        assert_eq!(exit_code, 3);
    }

    /// BR-R-012, CL-R-041 — `--log-file` is opened create-and-append: pre-existing content
    /// survives, new bridge log lines are appended.
    #[tokio::test]
    async fn ut_bridge_log_file_appended_not_truncated() {
        let dir = reserve_temp_dir("ferrowl_cl_bridge");
        let log_file = dir.join("append.log").to_str().unwrap().to_string();
        std::fs::write(&log_file, "PREEXISTING\n").unwrap();

        let downstream_port = reserve_tcp_port().release();
        let (_downstream_tx, _downstream) = seeded_downstream_server(downstream_port, 5).await;
        let upstream_port = reserve_tcp_port().release();
        let args = BridgeArgs {
            upstream: Some(descriptor(upstream_port)),
            downstream: Some(descriptor(downstream_port)),
            duration: Some(1),
            log_file: Some(log_file.clone()),
            exit_on_error: false,
        };
        assert_eq!(run(&args).await, 0);

        let contents = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            contents.starts_with("PREEXISTING\n"),
            "the pre-existing content must be preserved, got:\n{contents}"
        );
        assert!(
            contents.contains("bridge |"),
            "new drained lines must be appended, got:\n{contents}"
        );
    }

    #[tokio::test]
    /// NF-R-054 — `--log-file` expands a leading `~` to the home directory.
    async fn ut_bridge_log_file_expands_tilde() {
        let home = std::env::home_dir().expect("HOME must resolve in test environment");
        let filename = format!("ferrowl_cl_bridge_tilde_{}.log", std::process::id());
        let expected_path = home.join(&filename);
        let _ = std::fs::remove_file(&expected_path);

        let downstream_port = reserve_tcp_port().release();
        let (_downstream_tx, _downstream) = seeded_downstream_server(downstream_port, 5).await;
        let upstream_port = reserve_tcp_port().release();
        let args = BridgeArgs {
            upstream: Some(descriptor(upstream_port)),
            downstream: Some(descriptor(downstream_port)),
            duration: Some(1),
            log_file: Some(format!("~/{filename}")),
            exit_on_error: false,
        };
        assert_eq!(run(&args).await, 0);

        let contents = std::fs::read_to_string(&expected_path);
        let _ = std::fs::remove_file(&expected_path);
        assert!(
            contents.unwrap().contains("bridge |"),
            "expected the log to have been written under the expanded home path"
        );
    }

    fn relay_error() -> ferrowl_modbus::Error {
        ferrowl_modbus::Error::PathConflict {
            path: "/dev/ttyUSB0".to_string(),
            other: "other".to_string(),
        }
    }

    /// BR-R-035, BR-R-036, BR-R-013 — a relay ending with an error emits exactly one
    /// `[bridge] upstream ended: …` line, last in the `--log-file`, and exits 1 (3 with
    /// `--exit-on-error`) at once rather than waiting for `--duration`.
    #[tokio::test]
    async fn ut_bridge_relay_error_logs_and_exits() {
        for (exit_on_error, expected) in [(false, 1), (true, 3)] {
            let dir = reserve_temp_dir("ferrowl_cl_bridge_end");
            let log_path = dir.join("end.log").to_str().unwrap().to_string();
            let mut args = base_args();
            args.duration = Some(60);
            args.log_file = Some(log_path.clone());
            args.exit_on_error = exit_on_error;
            let mut log_file = crate::cli::open_log_file(args.log_file.as_deref()).unwrap();
            let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = tokio::spawn(async { Err(relay_error()) });

            let started = Instant::now();
            let code = drain(&args, &mut rx, &mut handle, &mut log_file).await;

            assert_eq!(code, expected, "exit_on_error={exit_on_error}");
            assert!(started.elapsed() < Duration::from_secs(10));
            let contents = std::fs::read_to_string(&log_path).unwrap();
            let lines: Vec<&str> = contents.lines().collect();
            assert_eq!(lines.len(), 1, "{contents}");
            assert!(
                lines[0].contains(&format!("{SOURCE} | {ERROR_PREFIX} upstream ended: ")),
                "{contents}"
            );
        }
    }

    /// BR-R-035, BR-R-036 — the relay ending can drop the last log sender first; the line is
    /// still emitted and the exit code is still 1, not 0.
    #[tokio::test]
    async fn ut_bridge_relay_end_after_channel_close_still_logs_and_exits() {
        let dir = reserve_temp_dir("ferrowl_cl_bridge_end");
        let log_path = dir.join("end.log").to_str().unwrap().to_string();
        let mut args = base_args();
        args.duration = Some(60);
        args.log_file = Some(log_path.clone());
        let mut log_file = crate::cli::open_log_file(args.log_file.as_deref()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handle = tokio::spawn(async move {
            drop(tx);
            Err(relay_error())
        });

        let code = drain(&args, &mut rx, &mut handle, &mut log_file).await;

        assert_eq!(code, 1);
        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(contents.matches("upstream ended").count(), 1, "{contents}");
    }
}
