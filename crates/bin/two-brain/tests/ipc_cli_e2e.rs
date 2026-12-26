//! Wave 38 (`2brain v0.7.2`, Slice 38B) end-to-end integration tests (`T5–T8`) for transparent
//! read-only CLI-over-IPC with strict version/protocol/workspace/symlink fail-closed verification.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tb_app::AppDispatcher;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_2brain")
}

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn socket_path_in_home(home: &Path, canonical_ws: &Path) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in canonical_ws.to_string_lossy().as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    home.join("engine")
        .join("run")
        .join(format!("{hash:016x}.sock"))
}

fn build_fixture_workspace(root: &Path) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::write(root.join(".2brain/repo.yaml"), "name: vault\n").expect("write repo.yaml");
    fs::create_dir_all(root.join("notes")).expect("create notes dir");
    fs::create_dir_all(root.join("gov")).expect("create gov dir");

    fs::write(
        root.join("notes/hub.md"),
        "---\ntype: note\ndescription: Core hub note linking cluster alpha and beta\nstatus: current\n---\n\n# Core Hub\n\nCentral coordinator linking [[alpha]] and [[beta]] and [[claim-a]].\n",
    )
    .expect("write hub.md");
    fs::write(
        root.join("notes/alpha.md"),
        "---\ntype: note\ndescription: Alpha cluster architectural overview\nstatus: current\n---\n\n# Quantum Lattice Router\n\nLinks [[hub]] and [[alpha-leaf]]. Distributed consensus quorum protocol notes.\n",
    )
    .expect("write alpha.md");
    fs::write(
        root.join("notes/alpha-leaf.md"),
        "---\ntype: note\ndescription: Alpha leaf details\nstatus: current\n---\n\n# Alpha Leaf\n\nLinks [[alpha]].\n",
    )
    .expect("write alpha-leaf.md");
    fs::write(
        root.join("notes/beta.md"),
        "---\ntype: note\ndescription: Beta cluster architectural overview\nstatus: current\n---\n\n# Beta Cluster\n\nLinks [[hub]] and [[beta-leaf]].\n",
    )
    .expect("write beta.md");
    fs::write(
        root.join("notes/beta-leaf.md"),
        "---\ntype: note\ndescription: Beta leaf details mentioning router\nstatus: current\n---\n\n# Beta Leaf\n\nLinks [[beta]]. We benchmarked the quantum lattice router throughput carefully.\n",
    )
    .expect("write beta-leaf.md");
    fs::write(
        root.join("notes/claim-a.md"),
        "---\ntype: claim\ndescription: Claim A asserting lock order\nstatus: current\nobserved_at: \"2026-01-10\"\nconflicts_with: [\"[[claim-b]]\"]\n---\n\n# Claim A\n\nAlways acquire the write lock before unlinking stale sockets.\n",
    )
    .expect("write claim-a.md");
    fs::write(
        root.join("notes/claim-b.md"),
        "---\ntype: claim\ndescription: Claim B conflicting with Claim A\nstatus: current\nobserved_at: \"2026-02-15\"\n---\n\n# Claim B\n\nUnlink stale sockets before acquiring the write lock.\n",
    )
    .expect("write claim-b.md");
    let dup_body = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n";
    fs::write(
        root.join("notes/dup-1.md"),
        format!(
            "---\ntype: note\ndescription: Socket lock startup guide\n---\n\n# Dup 1\n\n{dup_body}"
        ),
    )
    .expect("write dup-1.md");
    fs::write(
        root.join("notes/dup-2.md"),
        format!("---\ntype: note\ndescription: Copied socket lock startup guide\n---\n\n# Dup 2\n\n{dup_body}"),
    )
    .expect("write dup-2.md");
    fs::write(
        root.join("gov/corr-1.md"),
        "---\ntype: correction.open::tb-govern\ntldr: Keep IPC socket probes symlink-safe\n---\n\n# Correction\n",
    )
    .expect("write corr-1.md");
}

fn spawn_test_daemon(ws: &Path, home: &Path) -> (DaemonGuard, PathBuf) {
    let canonical = fs::canonicalize(ws).expect("canonicalize ws");
    let sock = socket_path_in_home(home, &canonical);
    let child = Command::new(bin_path())
        .env("2BRAIN_HOME", home)
        .args([
            "daemon",
            "start",
            canonical.to_str().expect("canonical utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn 2brain daemon");
    let guard = DaemonGuard { child };

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock.exists() {
            let client = tb_ipc::IpcClient::with_timeout(sock.clone(), Duration::from_millis(250));
            if client
                .call_read("daemon_info", &serde_json::Map::new())
                .is_ok()
            {
                return (guard, sock);
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("daemon failed to become ready at {}", sock.display());
}

fn run_cli_json(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, Value, String) {
    let mut cmd = Command::new(bin_path());
    cmd.env("2BRAIN_HOME", home)
        .env_remove("TWOBRAIN_IN_PROCESS");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.args(args).output().expect("run 2brain CLI");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let val = if code == 0 {
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("invalid JSON for {args:?}: {e}\nstdout={stdout}\nstderr={stderr}")
        })
    } else {
        Value::Null
    };
    (code, val, stderr)
}

fn strip_elapsed(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("elapsed_ms");
    }
    v
}

struct MockSocketServer {
    stop: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
    sock_path: PathBuf,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockSocketServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock accept() by connecting briefly.
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn spawn_mock_socket<F>(sock_path: PathBuf, handler: F) -> MockSocketServer
where
    F: Fn(&Value) -> Value + Send + Sync + 'static,
{
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent).expect("create socket parent dir");
    }
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind mock unix socket");
    let stop = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop_c = Arc::clone(&stop);
    let hits_c = Arc::clone(&hits);
    let handler = Arc::new(handler);

    let handle = thread::spawn(move || {
        for stream_res in listener.incoming() {
            if stop_c.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream_res else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).is_err() {
                continue;
            }
            hits_c.fetch_add(1, Ordering::SeqCst);
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            if stream.read_exact(&mut body).is_err() {
                continue;
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let reply = handler(&req);
            let reply_bytes = serde_json::to_vec(&reply).expect("serialize mock reply");
            let header = u32::try_from(reply_bytes.len())
                .expect("mock reply fits u32")
                .to_be_bytes();
            let _ = stream.write_all(&header);
            let _ = stream.write_all(&reply_bytes);
            let _ = stream.flush();
        }
    });

    MockSocketServer {
        stop,
        hits,
        sock_path,
        handle: Some(handle),
    }
}

#[test]
fn w38_t5_ipc_vs_in_process_bit_for_bit_json_schema_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let home = dir.path().join("home");
    build_fixture_workspace(&ws);
    let _daemon = spawn_test_daemon(&ws, &home);
    let ws_s = ws.to_str().unwrap();

    let commands: Vec<(&str, Vec<&str>)> = vec![
        ("wakeup", vec!["wakeup", ws_s, "--json"]),
        ("mentions", vec!["mentions", ws_s, "--json"]),
        ("analyze", vec!["analyze", ws_s, "--json"]),
        ("health", vec!["health", ws_s, "--json"]),
        ("fragility", vec!["fragility", ws_s, "--json"]),
        ("surprising", vec!["surprising", ws_s, "--json"]),
        (
            "audit-claims",
            vec!["audit-claims", ws_s, "--as-of", "2026-03-01", "--json"],
        ),
        (
            "blast-radius",
            vec!["blast-radius", ws_s, "notes/hub.md", "--json"],
        ),
        ("duplicates", vec!["duplicates", ws_s, "--json"]),
    ];

    for (name, ipc_args) in commands {
        let mut inproc_args = ipc_args.clone();
        inproc_args.push("--in-process");

        let (code_ipc, val_ipc, err_ipc) = run_cli_json(&home, &ipc_args, &[]);
        assert_eq!(code_ipc, 0, "IPC '{name}' failed: {err_ipc}");

        let (code_inproc, val_inproc, err_inproc) = run_cli_json(&home, &inproc_args, &[]);
        assert_eq!(code_inproc, 0, "--in-process '{name}' failed: {err_inproc}");

        assert_eq!(
            strip_elapsed(val_ipc),
            strip_elapsed(val_inproc),
            "JSON mismatch between IPC and --in-process for '{name}'"
        );
    }

    // Verify human-readable text rendering over IPC succeeds for a representative sample.
    let text_out = Command::new(bin_path())
        .env("2BRAIN_HOME", &home)
        .env_remove("TWOBRAIN_IN_PROCESS")
        .args(["analyze", ws_s])
        .output()
        .expect("run text analyze");
    assert!(text_out.status.success());
    let text_str = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text_str.contains("ipc="),
        "expected IPC banner in text analyze output, got:\n{text_str}"
    );
}

#[test]
fn w38_t6_version_protocol_and_unknown_verb_mismatch_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let home = dir.path().join("home");
    build_fixture_workspace(&ws);
    let canonical = fs::canonicalize(&ws).unwrap();
    let ws_s = canonical.to_str().unwrap();
    let sock = socket_path_in_home(&home, &canonical);

    let (code_ref, ref_val, _) =
        run_cli_json(&home, &["health", ws_s, "--in-process", "--json"], &[]);
    assert_eq!(code_ref, 0);
    let expected = strip_elapsed(ref_val);

    // (a) Older daemon version "0.7.0" -> silent fallback to --in-process.
    {
        let ws_root_str = canonical.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(sock.clone(), move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": "0.7.0",
                        "ipc_protocol": 1,
                        "workspace_root": ws_root_str,
                        "generation": 1
                    }
                }
            })
        });
        let (code, val, err) = run_cli_json(&home, &["health", ws_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert!(mock.hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(strip_elapsed(val), expected);
    }

    // (b) Wrong ipc_protocol 99 -> silent fallback to --in-process.
    {
        let ws_root_str = canonical.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(sock.clone(), move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": 99,
                        "workspace_root": ws_root_str,
                        "generation": 1
                    }
                }
            })
        });
        let (code, val, err) = run_cli_json(&home, &["health", ws_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert!(mock.hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(strip_elapsed(val), expected);
    }

    // (c) Older daemon rejecting `daemon_info` with unknown read verb -> silent fallback.
    {
        let mock = spawn_mock_socket(sock, |_req| {
            json!({
                "type": "error",
                "id": 1,
                "error": "invalid_arguments: unknown read verb 'daemon_info'"
            })
        });
        let (code, val, err) = run_cli_json(&home, &["health", ws_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert!(mock.hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(strip_elapsed(val), expected);
    }
}

#[test]
fn w38_t7_cross_workspace_isolation_and_symlink_socket_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let ws_a = dir.path().join("ws-a");
    let home = dir.path().join("home");
    build_fixture_workspace(&ws_a);
    let canonical_a = fs::canonicalize(&ws_a).unwrap();
    let ws_a_s = canonical_a.to_str().unwrap();
    let sock_a = socket_path_in_home(&home, &canonical_a);

    let (code_ref, ref_val, _) =
        run_cli_json(&home, &["health", ws_a_s, "--in-process", "--json"], &[]);
    assert_eq!(code_ref, 0);
    let expected = strip_elapsed(ref_val);

    // (a) Mock socket at workspace A's hash reporting a DIFFERENT workspace_root -> refused!
    {
        let mock = spawn_mock_socket(sock_a.clone(), |req| {
            if req.get("read").and_then(Value::as_str) == Some("daemon_info") {
                json!({
                    "type": "response",
                    "id": 1,
                    "ready": true,
                    "result": {
                        "daemon_info": {
                            "version": env!("CARGO_PKG_VERSION"),
                            "ipc_protocol": 1,
                            "workspace_root": "/tmp/some-other-workspace",
                            "generation": 1
                        }
                    }
                })
            } else {
                panic!("CLI must NEVER send query verb after workspace_root mismatch!");
            }
        });
        let (code, val, err) = run_cli_json(&home, &["health", ws_a_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        assert_eq!(strip_elapsed(val), expected);
    }

    // (b) Symlink at workspace A's socket path pointing to another real socket -> refused via lstat!
    {
        let real_target = dir.path().join("real-target.sock");
        let canonical_str = canonical_a.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(real_target.clone(), move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": 1,
                        "workspace_root": canonical_str,
                        "generation": 1
                    }
                }
            })
        });
        fs::create_dir_all(sock_a.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&sock_a);
        std::os::unix::fs::symlink(&real_target, &sock_a).expect("create symlink socket");

        let (code, val, err) = run_cli_json(&home, &["health", ws_a_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            0,
            "symlink socket MUST be refused by lstat before connect()"
        );
        assert_eq!(strip_elapsed(val), expected);
        let _ = fs::remove_file(&sock_a);
    }
}

#[test]
fn w38_t8_flag_semantics_bypass_and_ipc_error_propagation() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let home = dir.path().join("home");
    build_fixture_workspace(&ws);
    let canonical = fs::canonicalize(&ws).unwrap();
    let ws_s = canonical.to_str().unwrap();
    let sock = socket_path_in_home(&home, &canonical);

    // 1. `--in-process` and `TWOBRAIN_IN_PROCESS=1` bypass a healthy live socket completely (0 hits).
    {
        let ws_root_str = canonical.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(sock, move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": 1,
                        "workspace_root": ws_root_str,
                        "generation": 1
                    }
                }
            })
        });
        let (code_flag, _, err_flag) =
            run_cli_json(&home, &["health", ws_s, "--in-process", "--json"], &[]);
        assert_eq!(code_flag, 0, "stderr={err_flag}");
        let (code_env, _, err_env) = run_cli_json(
            &home,
            &["health", ws_s, "--json"],
            &[("TWOBRAIN_IN_PROCESS", "1")],
        );
        assert_eq!(code_env, 0, "stderr={err_env}");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            0,
            "--in-process and TWOBRAIN_IN_PROCESS=1 must never touch the daemon socket"
        );
    }

    // 2. Live daemon error propagation: invalid args exit 2 cleanly over IPC.
    let _daemon = spawn_test_daemon(&ws, &home);
    for (label, args) in [
        (
            "mentions unknown repo",
            vec!["mentions", ws_s, "--repo", "nonexistent", "--json"],
        ),
        (
            "duplicates unknown repo",
            vec!["duplicates", ws_s, "--repo", "nonexistent", "--json"],
        ),
        (
            "audit-claims bad as-of",
            vec!["audit-claims", ws_s, "--as-of", "bad-date", "--json"],
        ),
        (
            "blast-radius invalid locator",
            vec!["blast-radius", ws_s, "a//b.md", "--json"],
        ),
    ] {
        let (code, _, stderr) = run_cli_json(&home, &args, &[]);
        assert_eq!(
            code, 2,
            "expected exit code 2 for '{label}', got {code} (stderr={stderr})"
        );
    }

    // 3. `2brain schema <cmd> --json` advertises `--in-process` on all 9 read-only commands.
    for cmd_name in [
        "wakeup",
        "mentions",
        "analyze",
        "health",
        "fragility",
        "surprising",
        "audit-claims",
        "blast-radius",
        "duplicates",
    ] {
        let (code, val, stderr) = run_cli_json(&home, &["schema", cmd_name, "--json"], &[]);
        assert_eq!(code, 0, "schema {cmd_name} failed: {stderr}");
        let flags = val["flags"]
            .as_array()
            .unwrap_or_else(|| panic!("missing flags array for {cmd_name}: {val}"));
        assert!(
            flags
                .iter()
                .any(|f| f["long"].as_str() == Some("--in-process")
                    && f["takes_value"].as_bool() == Some(false)),
            "expected boolean --in-process flag in schema for '{cmd_name}'"
        );
    }
}

#[test]
fn w38_b3_empty_repo_and_scope_repo_fail_closed_exit_2_ipc_and_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let home = dir.path().join("home");
    build_fixture_workspace(&ws);
    let (_daemon, sock) = spawn_test_daemon(&ws, &home);
    let ws_s = ws.to_str().unwrap();

    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "mentions empty repo",
            vec!["mentions", ws_s, "--repo", "", "--json"],
        ),
        (
            "mentions whitespace repo",
            vec!["mentions", ws_s, "--repo", "   ", "--json"],
        ),
        (
            "duplicates empty repo",
            vec!["duplicates", ws_s, "--repo", "", "--json"],
        ),
        (
            "blast-radius empty repo",
            vec!["blast-radius", ws_s, "notes/hub.md", "--repo", "", "--json"],
        ),
        (
            "blast-radius empty scope-repo",
            vec![
                "blast-radius",
                ws_s,
                "notes/hub.md",
                "--scope-repo",
                "",
                "--json",
            ],
        ),
        (
            "wakeup empty repo",
            vec!["wakeup", ws_s, "--repo", "", "--json"],
        ),
        (
            "health empty repo",
            vec!["health", ws_s, "--repo", "", "--json"],
        ),
        (
            "surprising empty repo",
            vec!["surprising", ws_s, "--repo", "", "--json"],
        ),
    ];

    for (label, ipc_args) in cases {
        let mut inproc_args = ipc_args.clone();
        inproc_args.push("--in-process");

        let (code_ipc, _, err_ipc) = run_cli_json(&home, &ipc_args, &[]);
        let (code_inproc, _, err_inproc) = run_cli_json(&home, &inproc_args, &[]);
        assert_eq!(
            code_ipc, 2,
            "IPC '{label}' must fail closed with exit 2, got {code_ipc} (stderr={err_ipc})"
        );
        assert_eq!(
            code_inproc, 2,
            "--in-process '{label}' must fail closed with exit 2, got {code_inproc} (stderr={err_inproc})"
        );
    }

    // Direct IPC frames with explicit empty `"repo": ""` must also fail closed on the server.
    let client = tb_ipc::IpcClient::new(sock);
    let mut empty_repo_args = serde_json::Map::new();
    empty_repo_args.insert("repo".into(), json!(""));
    for verb in ["unlinked_mentions", "find_duplicates"] {
        let err = client
            .call_read(verb, &empty_repo_args)
            .expect_err("explicit empty repo must fail closed over direct IPC");
        assert!(
            matches!(err, tb_app::AppError::InvalidArguments(_)),
            "expected InvalidArguments for verb '{verb}', got {err:?}"
        );
    }
}

#[test]
fn w38_b4_ipc_cli_refuses_symlink_run_dir_and_world_writable_run_dir() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    build_fixture_workspace(&ws);
    let canonical = fs::canonicalize(&ws).unwrap();
    let ws_s = canonical.to_str().unwrap();

    let ref_home = dir.path().join("ref-home");
    let (code_ref, ref_val, _) =
        run_cli_json(&ref_home, &["health", ws_s, "--in-process", "--json"], &[]);
    assert_eq!(code_ref, 0);
    let expected = strip_elapsed(ref_val);

    // (a) Symlinked `run_dir` (`$2BRAIN_HOME/engine/run` -> real_dir with healthy mock socket)
    //     MUST be refused by `openat(..., O_DIRECTORY | O_NOFOLLOW)` BEFORE connect().
    {
        let home_sym = dir.path().join("home-sym");
        let real_run_dir = dir.path().join("real-run-dir");
        fs::create_dir_all(&real_run_dir).unwrap();
        fs::set_permissions(&real_run_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let expected_sock = socket_path_in_home(&home_sym, &canonical);
        let sock_name = expected_sock.file_name().unwrap();
        let target_sock = real_run_dir.join(sock_name);

        let canonical_str = canonical.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(target_sock, move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": 1,
                        "workspace_root": canonical_str,
                        "generation": 1
                    }
                }
            })
        });

        let engine_dir = home_sym.join("engine");
        fs::create_dir_all(&engine_dir).unwrap();
        std::os::unix::fs::symlink(&real_run_dir, engine_dir.join("run"))
            .expect("create symlinked run_dir");

        let (code, val, err) = run_cli_json(&home_sym, &["health", ws_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            0,
            "symlinked run_dir MUST be refused before connect()"
        );
        assert_eq!(strip_elapsed(val), expected);
    }

    // (b) World-writable `run_dir` (0o777) holding a healthy mock socket MUST be refused
    //     by `fstat` mode check `(st_mode & 0o002) != 0` BEFORE connect().
    {
        let home_ww = dir.path().join("home-ww");
        let sock = socket_path_in_home(&home_ww, &canonical);
        let run_dir = sock.parent().unwrap();
        fs::create_dir_all(run_dir).unwrap();
        fs::set_permissions(run_dir, fs::Permissions::from_mode(0o777)).unwrap();

        let canonical_str = canonical.to_string_lossy().into_owned();
        let mock = spawn_mock_socket(sock, move |_req| {
            json!({
                "type": "response",
                "id": 1,
                "ready": true,
                "result": {
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": 1,
                        "workspace_root": canonical_str,
                        "generation": 1
                    }
                }
            })
        });

        let (code, val, err) = run_cli_json(&home_ww, &["health", ws_s, "--json"], &[]);
        assert_eq!(code, 0, "stderr={err}");
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            0,
            "world-writable run_dir MUST be refused before connect()"
        );
        assert_eq!(strip_elapsed(val), expected);
    }
}

#[test]
fn t5_daemon_persists_run_receipt_and_serves_procedure_history_over_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    build_fixture_workspace(&ws);
    let canonical = fs::canonicalize(&ws).unwrap();
    let ws_s = canonical.to_str().unwrap();
    let home = dir.path().join("home");

    let (_daemon, sock) = spawn_test_daemon(&canonical, &home);
    let client = tb_ipc::IpcClient::new(sock);

    // 1. Dispatch `run_procedure` through the running daemon over IPC.
    let mut args = serde_json::Map::new();
    args.insert(
        "spec".to_owned(),
        json!({
            "schema_version": "2brain.procedure/v1",
            "id": "proc-t5-ipc",
            "title": "Daemon persisted receipt",
            "required_grants": ["mutations", "procedures"],
            "dry_run": false,
            "steps": [
                {
                    "op": "create_file",
                    "repo": "vault",
                    "path": "notes/daemon_proc_out.md",
                    "content": "---\ntype: note\ndescription: Created by daemon run_procedure for T5.\n---\n\nDAEMON_T5_TOKEN\n"
                }
            ],
            "postconditions": [
                { "kind": "file_exists", "repo": "vault", "path": "notes/daemon_proc_out.md" },
                { "kind": "contains_text", "repo": "vault", "path": "notes/daemon_proc_out.md", "needle": "DAEMON_T5_TOKEN" }
            ]
        }),
    );
    args.insert("held_grants".to_owned(), json!(["mutations", "procedures"]));
    let outcome = client
        .call_mutation("run_procedure", &args)
        .expect("daemon run_procedure succeeded");
    let receipt = &outcome.payload["run_receipt"];
    assert_eq!(receipt["procedure_id"], "proc-t5-ipc");
    assert_eq!(receipt["operation_outcome"], "committed");
    assert_eq!(receipt["postcondition_outcome"], "verified");
    assert_eq!(receipt["verified_success"], true);
    assert_eq!(receipt["persisted"], true);
    assert!(receipt["recorded_unix_ms"].as_u64().is_some());

    // 2. CLI `2brain procedure history <ws> --json` (over verified IPC) MUST match
    //    `--in-process --json` bit-for-bit.
    let (code_ipc, val_ipc, err_ipc) =
        run_cli_json(&home, &["procedure", "history", ws_s, "--json"], &[]);
    assert_eq!(code_ipc, 0, "stderr={err_ipc}");

    let (code_inproc, val_inproc, err_inproc) = run_cli_json(
        &home,
        &["procedure", "history", ws_s, "--in-process", "--json"],
        &[],
    );
    assert_eq!(code_inproc, 0, "stderr={err_inproc}");
    assert_eq!(val_ipc, val_inproc);
    assert_eq!(val_ipc["schema_version"], "2brain.run-receipt-history/v1");
    assert_eq!(val_ipc["total"], 1);
    assert_eq!(val_ipc["receipts"][0], *receipt);
}

#[test]
fn w40_t3_fragility_f18_in_process_ipc_and_schema_parity() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    build_fixture_workspace(&ws);
    let canonical = fs::canonicalize(&ws).unwrap();
    let ws_s = canonical.to_str().unwrap();
    let home = dir.path().join("home");

    let (_daemon, sock) = spawn_test_daemon(&canonical, &home);

    // 1. NB3: verify raw daemon `fragility_report` RPC directly over the socket so an IPC fallback
    //    can never mask a missing/broken daemon response.
    let client = tb_ipc::IpcClient::new(sock);
    let mut rpc_args = serde_json::Map::new();
    rpc_args.insert("limit".to_owned(), json!(10));
    let raw_daemon = client
        .call_read("fragility_report", &rpc_args)
        .expect("raw daemon fragility_report RPC");
    let daemon_frag = &raw_daemon["fragility_report"];
    let daemon_hubs = daemon_frag["fragile_hubs"]
        .as_array()
        .expect("daemon fragile_hubs array");
    assert!(!daemon_hubs.is_empty(), "fixture must have fragile hubs");
    for h in daemon_hubs {
        assert!(
            h.get("components_created")
                .and_then(Value::as_u64)
                .is_some(),
            "daemon response missing components_created on {h:?}"
        );
        assert!(
            h.get("inter_community_bridges_severed")
                .and_then(Value::as_u64)
                .is_some(),
            "daemon response missing inter_community_bridges_severed on {h:?}"
        );
    }

    // 2. Both IPC CLI and `--in-process` CLI match the raw daemon payload bit-for-bit.
    let (code_ipc, val_ipc, err_ipc) = run_cli_json(&home, &["fragility", ws_s, "--json"], &[]);
    assert_eq!(code_ipc, 0, "stderr={err_ipc}");

    let (code_inproc, val_inproc, err_inproc) =
        run_cli_json(&home, &["fragility", ws_s, "--in-process", "--json"], &[]);
    assert_eq!(code_inproc, 0, "stderr={err_inproc}");

    assert_eq!(&val_ipc["fragility"], daemon_frag);
    assert_eq!(val_ipc["fragility"], val_inproc["fragility"]);

    // 2. `2brain schema fragility --json` still succeeds and stays backward-compatible.
    let (code_schema, val_schema, err_schema) =
        run_cli_json(&home, &["schema", "fragility", "--json"], &[]);
    assert_eq!(code_schema, 0, "stderr={err_schema}");
    assert_eq!(val_schema["command"], "fragility");
}
