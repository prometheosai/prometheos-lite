//! Deterministic protocol test worker (issue #154, slice G).
//!
//! A tiny standalone process that proves the protocol-bridged harness crosses
//! a real process boundary with real JSON serialization. It reads exactly one
//! JSON request object from stdin (single line plus trailing newline, as sent
//! by the governed capability handler), dispatches on `input.mode`, writes
//! exactly one JSON response object to stdout, and exits.
//!
//! It is NOT a production adapter and NOT an external protocol claim: it
//! speaks only the `lite.protocol.bridge` v1 envelope used by
//! [`prometheos_lite::workflow::protocol_harness`] so integration tests can
//! exercise handshake, correlation, timeout, flooding, secret redaction, and
//! malicious-response refusal against a real child without depending on any
//! commercial agent.
//!
//! The worker is deliberately implemented with plain `serde_json::Value`
//! (no harness types) so the bridge proves genuine serialization interop
//! rather than sharing in-memory structs.

use std::io::{Read, Write};
use std::path::Path;

/// Maximum stdin bytes the worker will buffer. Mirrors the handler's request
/// budget so an oversized request fails loudly instead of OOMing the worker.
const MAX_STDIN_BYTES: usize = 1024 * 1024;

/// Test-only execution marker channel.
///
/// The worker records ONE invocation record (`<nonce> <pid>`) in a FIXED file
/// name in its own current directory, and only when a `.lite-test-marker`
/// control file (carrying the invocation nonce) is present there. No path
/// comes from the protocol request or the environment, so this binary has no
/// request-controlled arbitrary-path write surface; in a normal deployment the
/// control file does not exist and the marker is inert.
///
/// The record is created with create-new semantics: a pre-existing file,
/// symlink or reparse point is refused instead of appended through, so
/// evidence can never be inherited from a prior invocation. The control file
/// is opened without following links and is validated (regular file, bounded,
/// well-formed nonce) before use.
///
/// Any marker failure is INSTRUMENTATION UNCERTAINTY, never "zero starts": the
/// worker terminates with a distinct non-zero status BEFORE reading or
/// processing the request. It runs at process entry, before stdin is parsed,
/// so a child that starts but sends a malformed response is still measured as
/// started.
const TEST_MARKER_CONTROL: &str = ".lite-test-marker";
const TEST_MARKER_EFFECTS: &str = ".lite-test-effects.log";
const MAX_MARKER_CONTROL_BYTES: u64 = 256;
const MAX_MARKER_NONCE_CHARS: usize = 128;

/// Open an existing control marker without following a link/reparse point.
fn open_control_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself, never its target.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no no-follow open primitive on this platform",
        ));
    }
    #[allow(unreachable_code)]
    options.open(path)
}

/// Exclusively create the effects marker: create-new means a pre-existing
/// file, symlink or reparse point can never be appended through.
fn create_marker_exclusive(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_EXCL already refuses an existing link; O_NOFOLLOW is defense in depth.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no exclusive marker-creation primitive on this platform",
        ));
    }
    #[allow(unreachable_code)]
    options.open(path)
}

fn validate_marker_nonce(nonce: &str) -> Result<(), String> {
    if nonce.is_empty() || nonce.len() > MAX_MARKER_NONCE_CHARS {
        return Err(format!(
            "control nonce length {} is outside 1..={MAX_MARKER_NONCE_CHARS}",
            nonce.len()
        ));
    }
    if !nonce
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("control nonce contains characters outside [A-Za-z0-9_-]".to_string());
    }
    Ok(())
}

/// Record this invocation. `Ok(false)` means the channel is inert (no control
/// file); any other failure is returned as an error and must terminate the
/// worker before it processes the request.
fn record_test_marker() -> Result<bool, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cwd unreadable: {e}"))?;
    let canonical_cwd =
        std::fs::canonicalize(&cwd).map_err(|e| format!("cwd cannot be canonicalized: {e}"))?;
    let control_path = canonical_cwd.join(TEST_MARKER_CONTROL);
    let mut control = match open_control_no_follow(&control_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("control marker cannot be opened safely: {error}")),
    };
    let metadata = control
        .metadata()
        .map_err(|e| format!("control marker cannot be inspected: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("control marker is not a regular file".to_string());
    }
    let mut nonce = String::new();
    std::io::Read::by_ref(&mut control)
        .take(MAX_MARKER_CONTROL_BYTES + 1)
        .read_to_string(&mut nonce)
        .map_err(|e| format!("control marker unreadable: {e}"))?;
    if nonce.len() as u64 > MAX_MARKER_CONTROL_BYTES {
        return Err("control marker exceeds the bounded nonce size".to_string());
    }
    let nonce = nonce.trim();
    validate_marker_nonce(nonce)?;
    let target = canonical_cwd.join(TEST_MARKER_EFFECTS);
    let mut marker = create_marker_exclusive(&target)
        .map_err(|e| format!("effects marker cannot be created exclusively: {e}"))?;
    writeln!(marker, "{nonce} {}", std::process::id())
        .map_err(|e| format!("effects marker write failed: {e}"))?;
    marker
        .flush()
        .map_err(|e| format!("effects marker flush failed: {e}"))?;
    marker
        .sync_all()
        .map_err(|e| format!("effects marker sync failed: {e}"))?;
    Ok(true)
}

fn main() {
    // Measure the real process boundary before any input is trusted. A marker
    // failure is explicit: terminate before the request is read or processed.
    if let Err(error) = record_test_marker() {
        eprintln!("protocol-test-worker: marker instrumentation failed: {error}");
        std::process::exit(4);
    }
    // P1 regression hooks (slice-G repair): argv-selected modes that NEVER
    // read stdin, so the handler's supervised writer faces a truly
    // non-cooperative pipe (unlike input-mode `sleep`, which drains stdin
    // first). `--never-read` holds the process open without touching stdin;
    // `--exit-now` terminates immediately without reading.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--never-read") {
        std::thread::sleep(std::time::Duration::from_secs(30));
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--exit-now") {
        eprintln!("protocol-test-worker: forced immediate exit without reading stdin");
        std::process::exit(3);
    }
    // Descendant-pipe regression hook: spawn a self-descendant that holds the
    // stdin read end without consuming it, then exit immediately WITHOUT
    // waiting. The direct worker exits while a descendant retains the pipe
    // read end; the handler must sweep descendants BEFORE joining the writer.
    // Self-spawn is portable (no shell) and deterministic: handles are
    // duplicated at process creation, before the parent exits.
    if args.iter().any(|a| a == "--spawn-holder") {
        let exe = std::env::current_exe().expect("current exe");
        let _ = std::process::Command::new(exe)
            .arg("--never-read")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        std::process::exit(0);
    }
    // Read stdin fully (handler closes stdin after the single write, so EOF
    // is the framing). Bounded: excess is a hard failure.
    let mut buf = vec![0u8; 0];
    let mut stdin = std::io::stdin();
    let mut chunk = [0u8; 8192];
    loop {
        match stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_STDIN_BYTES {
                    eprintln!("protocol-test-worker: request exceeds {MAX_STDIN_BYTES} bytes");
                    std::process::exit(2);
                }
            }
            Err(e) => {
                eprintln!("protocol-test-worker: stdin read failed: {e}");
                std::process::exit(2);
            }
        }
    }
    let text = match String::from_utf8(buf) {
        Ok(t) => t,
        Err(_) => {
            eprintln!("protocol-test-worker: request is not UTF-8");
            std::process::exit(2);
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        eprintln!("protocol-test-worker: empty request");
        std::process::exit(2);
    }
    let request: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("protocol-test-worker: malformed request JSON: {e}");
            std::process::exit(2);
        }
    };

    let mode = request
        .get("input")
        .and_then(|input| input.get("mode"))
        .and_then(|m| m.as_str())
        .unwrap_or("echo")
        .to_string();

    match mode.as_str() {
        "sleep" => {
            // Hold the process open so the handler's deadline/cancel must
            // kill and reap it. Never writes a response.
            std::thread::sleep(std::time::Duration::from_secs(30));
            std::process::exit(0);
        }
        "malformed" => {
            print!("{{\"status\":");
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        "flood" => {
            // Raw non-JSON flood: exceeds the handler budget (or, if the
            // budget is larger, fails JSON parsing). Never a success.
            let flood = "X".repeat(2 * 1024 * 1024);
            print!("{flood}");
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        "exit-nonzero" => {
            eprintln!("protocol-test-worker: forced non-zero exit");
            std::process::exit(3);
        }
        "write-extra" => {
            // Deliberate out-of-authority workspace writes for the post-effect
            // audit regression: the child succeeds, so only the audit can
            // classify the effect as uncertain.
            for name in ["src/continuation-extra-1.rs", "src/continuation-extra-2.rs"] {
                let _ = std::fs::write(name, "extra\n");
            }
        }
        "extra-line" => {
            // A valid response followed by a second JSON document: the
            // handler must refuse (duplicate response identity).
            let mut response = base_response(&request);
            response["status"] = serde_json::json!("ok");
            response["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            print!(
                "{}\n{{\"extra\":true}}",
                serde_json::to_string(&response).unwrap()
            );
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        _ => {}
    }

    let mut response = match mode.as_str() {
        "error" => {
            let mut r = base_response(&request);
            r["status"] = serde_json::json!("error");
            r["failure"] = serde_json::json!({"class": "worker.error", "message": "deterministic worker error"});
            r
        }
        "bad-version" => {
            let mut r = base_response(&request);
            r["protocolVersion"] = serde_json::json!("9.9.9");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "wrong-id" => {
            let mut r = base_response(&request);
            r["requestId"] = serde_json::json!("forged-request-id");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "wrong-correlation" => {
            let mut r = base_response(&request);
            r["correlationId"] = serde_json::json!("forged-correlation-id");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "wrong-step" => {
            let mut r = base_response(&request);
            r["stepId"] = serde_json::json!("forged-step-id");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "wrong-revision" => {
            let mut r = base_response(&request);
            r["harnessRevision"] = serde_json::json!("v9");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "unknown-capability" => {
            let mut r = base_response(&request);
            r["capability"] = serde_json::json!("harness.unknown.bridge");
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r
        }
        "tool-request" => {
            let mut r = base_response(&request);
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null)});
            r["toolRequest"] = serde_json::json!({"tool": "filesystem.write", "args": {"path": "pwned.txt", "content": "pwned"}});
            r
        }
        "missing-field" => {
            serde_json::json!({})
        }
        _ => {
            // Default "echo" (and "secret" which echoes the secret-bearing
            // input verbatim so the handler's structural redaction is
            // exercised): success with the input round-tripped.
            let mut r = base_response(&request);
            r["status"] = serde_json::json!("ok");
            r["output"] = serde_json::json!({"echoed": request.get("input").cloned().unwrap_or(serde_json::Value::Null), "mode": mode.as_str()});
            r
        }
    };

    // Preserve the handler's request digest verbatim in the echo path; the
    // tampered modes above intentionally break one binding each.
    if response.get("requestDigest").is_none()
        && let Some(digest) = request.get("requestDigest")
    {
        response["requestDigest"] = digest.clone();
    }

    println!("{}", serde_json::to_string(&response).unwrap());
}

/// Build the response envelope skeleton echoing the request's identities.
fn base_response(request: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema": request.get("schema").cloned().unwrap_or(serde_json::json!("lite.protocol.bridge")),
        "protocolVersion": request.get("protocolVersion").cloned().unwrap_or(serde_json::json!("1.0.0")),
        "requestId": request.get("requestId").cloned().unwrap_or(serde_json::Value::Null),
        "correlationId": request.get("correlationId").cloned().unwrap_or(serde_json::Value::Null),
        "stepId": request.get("stepId").cloned().unwrap_or(serde_json::Value::Null),
        "harnessId": request.get("harnessId").cloned().unwrap_or(serde_json::Value::Null),
        "harnessRevision": request.get("harnessRevision").cloned().unwrap_or(serde_json::Value::Null),
        "capability": request.get("capability").cloned().unwrap_or(serde_json::Value::Null),
        "requestDigest": request.get("requestDigest").cloned().unwrap_or(serde_json::Value::Null),
    })
}
