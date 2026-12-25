//! End-to-end regression test for the native live-server (#100): spawn the built binary and
//! drive a full JSON-line protocol-v2 session over stdio, asserting the wire contract the VS
//! Code extension depends on — `ready`, `hello`, `diff`, `review`, `cancel`, clean EOF exit.
//! Self-contained (shells out to `git`, no Python); fails closed when verified
//! bundled Wasm parsers or `git` are unavailable.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};

/// The dev-layout wasm dir (walk ancestors for `src/intentumdiff/wasm`), manifest-verified.
fn find_wasm_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("INTENTUMDIFF_TEST_WASM_DIR") {
        let path = PathBuf::from(dir);
        assert!(
            path.join("parser_manifest.json").is_file(),
            "test parser manifest missing"
        );
        return Some(path);
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for ancestor in manifest.ancestors() {
        let dev = ancestor.join("src").join("intentumdiff").join("wasm");
        if dev.join("parser_manifest.json").is_file() {
            return Some(dev);
        }
    }
    None
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git spawn");
    assert!(status.success(), "git {args:?} failed");
}

fn unique_temp_dir() -> PathBuf {
    // Tests run in parallel. A timestamp alone is not unique: macOS and Windows clocks are
    // coarser than a nanosecond, so two tests starting together got the same directory and
    // their concurrent `git init` collided. A per-process counter makes every name unique,
    // and create_dir (not create_dir_all) refuses a directory that already exists.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "intentumdiff-live-it-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("unique temp dir");
    dir
}

struct Session {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<Value>,
}

impl Session {
    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").expect("write");
        self.stdin.flush().expect("flush");
    }

    /// Blocking read of the next protocol line (debug core JITs wasm on first diff).
    fn recv(&self) -> Value {
        self.rx
            .recv_timeout(Duration::from_secs(120))
            .expect("timed out waiting for a protocol line")
    }
}

fn spawn(bin: &str, repo: &Path, wasm_dir: &Path) -> Session {
    spawn_with_extra_args(bin, repo, wasm_dir, &[])
}

fn spawn_with_extra_args(bin: &str, repo: &Path, wasm_dir: &Path, extra_args: &[&str]) -> Session {
    // Exercise the extension-shaped argv (`live-server <root> --stdio --ref R ...`).
    let mut child = Command::new(bin)
        .args([
            "live-server",
            &repo.to_string_lossy(),
            "--stdio",
            "--ref",
            "HEAD",
            "--wasm-dir",
            &wasm_dir.to_string_lossy(),
        ])
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn live-server");

    let stdout = child.stdout.take().expect("piped stdout");
    let stdin = child.stdin.take().expect("piped stdin");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { return };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                if tx.send(msg).is_err() {
                    return;
                }
            }
        }
    });

    Session { child, stdin, rx }
}

#[test]
fn native_live_server_serves_the_protocol() {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    assert!(git_available(), "git is required for protocol verification");
    let bin = env!("CARGO_BIN_EXE_intentumdiff-live-server");

    let base = unique_temp_dir();
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("a.ts"), "const x: number = 1;\n").unwrap();
    git(&repo, &["add", "a.ts"]);
    git(&repo, &["commit", "-m", "v1"]);
    // An uncommitted working-tree change so the HEAD-vs-working-tree review has a file.
    std::fs::write(repo.join("a.ts"), "const x: number = 2;\n").unwrap();

    let mut s = spawn(bin, &repo, &wasm_dir);

    // 1. The ready line: protocol v2, stdio, the resolved repo + wasm dir.
    let ready = s.recv();
    assert_eq!(ready["op"], "ready");
    assert_eq!(ready["ok"], true);
    assert_eq!(ready["protocol_version"], 2);
    assert_eq!(ready["transport"], "stdio");
    assert_eq!(ready["ref"], "HEAD");
    assert!(
        ready["wasm_dir"].is_string(),
        "wasm_dir should be resolved: {ready}"
    );
    assert!(
        ready["capabilities"]["review"].as_bool().unwrap_or(false),
        "review capability should be advertised: {ready}"
    );

    assert_eq!(ready["capabilities"]["stream"], false);
    assert_eq!(ready["capabilities"]["review_streaming"], false);
    assert_eq!(ready["capabilities"]["edit_deltas"], false);
    assert_eq!(ready["capabilities"]["cancel_interrupts"], false);

    // 2. hello echoes the protocol handshake.
    s.send(&json!({"op": "hello", "seq": 1}));
    let hello = s.recv();
    assert_eq!(hello["op"], "hello");
    assert_eq!(hello["seq"], 1);
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["protocol_version"], 2);

    // 3. A live diff of the buffer against HEAD.
    s.send(&json!({
        "op": "diff", "seq": 2, "path": "a.ts",
        "content": "const x: number = 42;\n", "ref": "HEAD",
    }));
    let diff = s.recv();
    assert_eq!(diff["op"], "diff", "unexpected: {diff}");
    assert_eq!(diff["seq"], 2);
    assert_eq!(diff["ok"], true);
    assert_eq!(diff["diff"]["language"], "typescript");
    let change_types: Vec<&str> = diff["diff"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["change_type"].as_str())
        .collect();
    assert!(
        change_types.contains(&"MODIFICATION"),
        "got {change_types:?}"
    );

    // 4. A working-tree review (old_ref HEAD, no new_ref = the extension's default).
    s.send(&json!({"op": "review", "seq": 3, "old_ref": "HEAD"}));
    let review = s.recv();
    assert_eq!(review["op"], "review", "unexpected: {review}");
    assert_eq!(review["seq"], 3);
    assert_eq!(review["ok"], true);
    let file_diffs = review["commit_diff"]["file_diffs"].as_array().unwrap();
    assert!(
        file_diffs.iter().any(|f| {
            f["old_filename"].as_str() == Some("a.ts") || f["new_filename"].as_str() == Some("a.ts")
        }),
        "the review should include the modified a.ts: {review}"
    );

    // 5. cancel is answered (no in-flight work to cancel).
    s.send(&json!({"op": "cancel", "seq": 4}));
    let cancel = s.recv();
    assert_eq!(cancel["op"], "cancel");
    assert_eq!(cancel["ok"], true);
    assert_eq!(cancel["cancelled"], 0);
    assert_eq!(cancel["interrupted"], false);

    std::fs::write(repo.join("card.png"), include_bytes!("fixtures/before.png")).unwrap();
    git(&repo, &["add", "card.png"]);
    git(&repo, &["commit", "-m", "image base"]);
    std::fs::write(repo.join("card.png"), include_bytes!("fixtures/after.png")).unwrap();
    s.send(&json!({"op": "asset_diff", "seq": 5, "path": "card.png"}));
    let asset = s.recv();
    assert_eq!(
        asset["op"], "asset_diff",
        "asset operation must be dispatched: {asset}"
    );
    assert_eq!(asset["ok"], true, "{asset}");
    assert_eq!(asset["result"]["status"], "compared");
    for layer in [
        "before",
        "after",
        "diff",
        "heatmap",
        "mask",
        "overlay",
        "contact_sheet",
    ] {
        let path = Path::new(
            asset["result"]["artifacts"][layer]
                .as_str()
                .expect("artifact path"),
        );
        assert!(path.is_file(), "missing artifact {layer}");
        assert!(
            path.starts_with(repo.join(".intentumdiff-cache")),
            "artifact escaped cache"
        );
    }
    assert!(
        std::fs::read_to_string(repo.join(".intentumdiff-cache/.gitignore"))
            .unwrap()
            .contains('*')
    );
    s.send(&json!({"op": "asset_diff", "seq": 6, "path": "../outside.png"}));
    let asset = s.recv();
    assert_eq!(
        asset["op"], "asset_diff",
        "asset operation must be dispatched: {asset}"
    );
    assert_eq!(asset["ok"], false);
    assert_eq!(asset["error"]["code"], "invalid_request");

    // 6. Clean shutdown on stdin EOF (#73).
    drop(s.stdin);
    let status = s.child.wait().expect("wait");
    assert!(status.success(), "clean exit expected, got {status:?}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn native_review_preserves_mixed_code_and_image_changes() {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    assert!(git_available(), "git is required for protocol verification");
    let base = unique_temp_dir();
    git(&base, &["init"]);
    git(&base, &["config", "user.email", "t@example.com"]);
    git(&base, &["config", "user.name", "T"]);
    std::fs::write(base.join("a.ts"), "const x: number = 1;\n").unwrap();
    std::fs::write(base.join("card.png"), include_bytes!("fixtures/before.png")).unwrap();
    git(&base, &["add", "."]);
    git(&base, &["commit", "-m", "mixed base"]);
    std::fs::write(base.join("a.ts"), "const x: number = 2;\n").unwrap();
    std::fs::write(base.join("card.png"), include_bytes!("fixtures/after.png")).unwrap();
    let mut session = spawn(
        env!("CARGO_BIN_EXE_intentumdiff-live-server"),
        &base,
        &wasm_dir,
    );
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "review", "seq": 1, "old_ref": "HEAD"}));
    let response = session.recv();
    assert_eq!(
        response["ok"], true,
        "mixed review must preserve code and assets: {response}"
    );
    let files = response["commit_diff"]["file_diffs"]
        .as_array()
        .expect("file diffs");
    assert!(
        files.iter().any(|file| file["new_filename"] == "a.ts"),
        "missing code: {response}"
    );
    // Both Python and native text review skip binary bytes. VS Code requests the
    // image separately from its Git snapshot; exercise that same wire contract.
    session.send(&json!({"op": "asset_diff", "seq": 2, "path": "card.png", "ref": "HEAD"}));
    let image = session.recv();
    assert_eq!(image["ok"], true, "mixed image review failed: {image}");
    assert_eq!(image["result"]["status"], "compared");
    assert!(
        image["result"]["changed_pixel_percentage"]
            .as_f64()
            .unwrap_or_default()
            > 0.0
    );
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(base);
}

// Incomplete source may be mentioned in a diagnostic, but must never be
// represented as a successful semantic Git review.
fn assert_incomplete_git_review(name: &str, old: &str, new: &str) {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let bin = std::env::var("INTENTUMDIFF_TEST_LIVE_SERVER")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_intentumdiff-live-server").to_owned());
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join(name), old).unwrap();
    git(&repo, &["add", name]);
    git(&repo, &["commit", "-m", "incomplete baseline"]);
    std::fs::write(repo.join(name), new).unwrap();

    let mut session = spawn(&bin, &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "review", "seq": 1, "old_ref": "HEAD", "stream": false}));
    let response = session.recv();
    assert_eq!(response["op"], "review", "unexpected operation: {response}");
    assert_eq!(response["seq"], 1, "request correlation was lost: {response}");
    assert_eq!(
        response["ok"], false,
        "{name} incomplete Git review must fail closed: {response}"
    );
    assert_eq!(response["error"]["code"], "native_parse_incomplete");
    let diagnostic = response["error"]["message"]
        .as_str()
        .expect("structured parse-incomplete diagnostic");
    assert!(diagnostic.contains(name), "missing failed file: {response}");
    assert!(
        diagnostic.contains("Incomplete or invalid syntax"),
        "missing original parser diagnostic: {response}"
    );
    assert!(
        response.get("commit_diff").is_none(),
        "incomplete review must not advertise a successful semantic diff: {response}"
    );
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}

#[test]
fn native_git_review_rejects_incomplete_python_evidence() {
    assert_incomplete_git_review("edit.py", "def f(", "def g(");
}

#[test]
fn native_git_review_rejects_incomplete_javascript_evidence() {
    assert_incomplete_git_review("edit.js", "function f(", "function g(");
}

fn assert_measured_parser_telemetry(
    diff: &Value,
    path: &str,
    language: &str,
    old: &str,
    new: &str,
) {
    let telemetry = &diff["metadata"]["engine_telemetry"];
    assert_eq!(
        telemetry["schema_version"], 1,
        "missing measured telemetry for {path}: {diff}"
    );
    let calls = telemetry["calls"]
        .as_array()
        .expect("engine telemetry calls");
    let processes: Vec<_> = calls
        .iter()
        .filter(|call| call["function"] == "process")
        .collect();
    assert!(
        !processes.is_empty(),
        "missing actual parser process measurements: {diff}"
    );
    let mut measured_sum = 0u64;
    let mut declared_total = 0u64;
    let mut peak = 0u64;
    for call in &processes {
        assert_eq!(call["engine_owner"], "rust");
        assert_eq!(call["engine"], "rust_wasmtime_plugin_host");
        assert_eq!(call["filename"], path);
        assert_eq!(call["language"], language);
        assert!(Path::new(call["plugin"].as_str().expect("actual parser path")).is_file());
        assert_eq!(call["call_count"], 1);
        assert_eq!(call["statuses"]["ok"], 1);
        let budget = call["fuel_budget"]
            .as_u64()
            .expect("actual metered fuel budget");
        let consumed = call["fuel_consumed"]
            .as_u64()
            .expect("actual consumed fuel");
        assert!(
            budget > 0 && consumed > 0 && consumed <= budget,
            "invalid fuel measurements: {call}"
        );
        let elapsed = call["elapsed_ms"].as_f64().expect("actual elapsed time");
        assert!(
            elapsed.is_finite() && elapsed >= 0.0,
            "invalid elapsed time: {call}"
        );
        let percent = call["max_fuel_used_percent"]
            .as_f64()
            .expect("measured fuel percentage");
        assert!((percent - consumed as f64 / budget as f64 * 100.0).abs() < 0.001);
        let bytes = call["input_bytes"].as_u64().expect("actual input bytes") as usize;
        assert!(
            bytes == old.len() || bytes == new.len(),
            "wrong parser input size: {call}"
        );
        assert_eq!(call["input_lines"], 1);
        measured_sum += consumed;
        declared_total += call["total_fuel_consumed"]
            .as_u64()
            .expect("actual total fuel");
        peak = peak.max(consumed);
    }
    for input in [old, new] {
        assert!(
            processes
                .iter()
                .any(|call| call["input_bytes"].as_u64() == Some(input.len() as u64)),
            "missing measurement for one source side: {diff}"
        );
    }
    assert_eq!(
        declared_total, measured_sum,
        "per-process total must match measured fuel"
    );
    assert!(declared_total >= peak && peak > 0);
}

fn check_native_parser_telemetry_fixture(name: &str, language: &str, old: &str, new: &str) {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let bin = std::env::var("INTENTUMDIFF_TEST_LIVE_SERVER")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_intentumdiff-live-server").to_owned());
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    let fixtures = [(name, language, old, new)];
    for (name, _, old, _) in fixtures {
        std::fs::write(repo.join(name), old).unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "telemetry baseline"]);
    for (name, _, _, new) in fixtures {
        std::fs::write(repo.join(name), new).unwrap();
    }
    let mut session = spawn(&bin, &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    for (index, (name, language, old, new)) in fixtures.iter().enumerate() {
        session.send(&json!({"op":"diff", "seq":index + 1, "path":name, "content":new, "ref":"HEAD", "stream":false}));
        let response = session.recv();
        if *name == "broken.js" {
            // A parse-error/fallback is never a certified direct diff.
            // Keep the real parser fuel/telemetry checks in the review
            // assertion below; do not restore the old fail-open ok:true.
            assert_eq!(response["ok"], false, "{response}");
            assert_eq!(response["error"]["code"], "native_parse_incomplete", "{response}");
            assert!(response.get("diff").is_none(), "{response}");
        } else {
            assert_eq!(response["ok"], true, "{response}");
            assert_measured_parser_telemetry(&response["diff"], name, language, old, new);
        }
    }
    session.send(&json!({"op":"review", "seq":4, "old_ref":"HEAD", "stream":false}));
    let response = session.recv();
    assert_eq!(response["seq"], 4, "{response}");
    if name == "broken.js" {
        // Core must reject the entire commit, rather than certifying a
        // fallback parse and fabricating empty commit-level diagnostics (#193).
        assert_eq!(response["ok"], false, "{response}");
        assert_eq!(response["error"]["code"], "native_parse_incomplete", "{response}");
        assert!(response["error"]["message"].as_str()
            .is_some_and(|message| message.contains("broken.js")), "{response}");
        assert!(response.get("commit_diff").is_none(), "{response}");
    } else {
        assert_eq!(response["ok"], true, "{response}");
        let diffs = response["commit_diff"]["file_diffs"]
            .as_array().expect("complete review diffs");
        for (name, language, old, new) in fixtures {
            let diff = diffs.iter().find(|diff| diff["new_filename"] == name)
                .expect("review fixture");
            assert_measured_parser_telemetry(diff, name, language, old, new);
        }
    }
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}

#[test]
fn native_parser_telemetry_for_javascript() {
    check_native_parser_telemetry_fixture(
        "edit.js",
        "javascript",
        "function f(){return 1;}\n",
        "function f(){return 22;}\n",
    );
}

#[test]
fn native_parser_telemetry_for_json() {
    check_native_parser_telemetry_fixture(
        "settings.json",
        "json",
        "{\"count\":1}\n",
        "{\"count\":222}\n",
    );
}

#[test]
fn native_parser_telemetry_for_source_fallback() {
    check_native_parser_telemetry_fixture(
        "broken.js",
        "javascript",
        "function f(",
        "function longer(",
    );
}

#[test]
fn native_unlimited_live_diff_keeps_capped_measured_git_review() {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let bin = std::env::var("INTENTUMDIFF_TEST_LIVE_SERVER")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_intentumdiff-live-server").to_owned());
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    let old = "{\"count\":1}\n";
    let new = "{\"count\":22}\n";
    std::fs::write(repo.join("settings.json"), old).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "unlimited live baseline"]);
    std::fs::write(repo.join("settings.json"), new).unwrap();
    let mut session = spawn_with_extra_args(&bin, &repo, &wasm_dir, &["--fuel", "-1"]);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op":"review", "seq":1, "old_ref":"HEAD", "stream":false}));
    let review = session.recv();
    assert_eq!(review["ok"], true, "{review}");
    assert_eq!(
        review["metadata"]["review_fuel_capped"], true,
        "core review policy metadata was lost: {review}"
    );
    assert_eq!(review["metadata"]["review_plugin_fuel"], 100_000_000);
    let diff = &review["commit_diff"]["file_diffs"][0];
    assert_measured_parser_telemetry(diff, "settings.json", "json", old, new);
    for call in diff["metadata"]["engine_telemetry"]["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|call| call["function"] == "process")
    {
        assert_eq!(call["fuel_budget"], 100_000_000);
    }
    session.send(&json!({"op":"diff", "seq":2, "path":"settings.json", "content":new, "ref":"HEAD", "stream":false}));
    let direct = session.recv();
    assert_eq!(direct["ok"], true, "{direct}");
    let processes: Vec<_> = direct["diff"]["metadata"]["engine_telemetry"]["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|call| call["function"] == "process")
        .collect();
    assert!(
        !processes.is_empty(),
        "unlimited calls still need honest telemetry"
    );
    for call in processes {
        assert!(call["fuel_budget"].is_null());
        assert!(call["fuel_consumed"].is_null());
        assert!(call["total_fuel_consumed"].is_null());
        assert!(call["max_fuel_used_percent"].is_null());
        assert!(call["elapsed_ms"].as_f64().unwrap() >= 0.0);
    }
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}

#[test]
fn native_explicit_low_fuel_reports_parser_exhaustion() {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let bin = std::env::var("INTENTUMDIFF_TEST_LIVE_SERVER")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_intentumdiff-live-server").to_owned());
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("edit.js"), "function f(){return 1;}\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "low fuel baseline"]);
    let mut session = spawn_with_extra_args(&bin, &repo, &wasm_dir, &["--fuel", "100"]);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op":"diff", "seq":1, "path":"edit.js",
        "content":"function f(){return 22;}\n", "ref":"HEAD", "stream":false}));
    let response = session.recv();
    assert_eq!(
        response["ok"], false,
        "explicit fuel limit must not be silently promoted: {response}"
    );
    assert!(
        response["error"]["message"]
            .as_str()
            .expect("structured error")
            .to_lowercase()
            .contains("fuel"),
        "{response}"
    );
    assert!(response.get("diff").is_none());
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}

#[test]
fn native_diff_rejects_uncertified_parse_fallback_without_lying_about_success() {
    // A deliberately wrong-grammar .py buffer is still correctly selected as
    // Python by filename. A Rust diff with parse errors is not a successful
    // semantic review, even when it contains an unparsed_source addition (#17).
    let wasm_dir = find_wasm_dir().expect("verified parser manifest is required");
    assert!(git_available(), "git required for source-judged stdio test");
    let bin = env!("CARGO_BIN_EXE_intentumdiff-live-server");
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("README.md"), "baseline\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "baseline"]);

    let mut session = spawn(bin, &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({
        "op": "diff", "seq": 71, "path": "notebook.py", "ref": "HEAD",
        "content": "name: etl_job\nparameters:\n  - name: env\n    default: prod\ntasks:\n  - task_key: ingest\n    notebook_task:\n      notebook_path: /notebooks/ingest\n"
    }));
    let failed = session.recv();
    assert_eq!(failed["op"], "diff", "{failed}");
    assert_eq!(failed["seq"], 71, "{failed}");
    assert_eq!(failed["ok"], false, "parser fallback is not a certified diff: {failed}");
    assert!(failed.get("diff").is_none(), "{failed}");
    assert!(failed["error"]["message"].as_str().is_some_and(|s| !s.is_empty()), "{failed}");

    // Control: the same pinned Rust/Python engine must still serve valid .py.
    session.send(&json!({
        "op": "diff", "seq": 72, "path": "example.py", "ref": "HEAD",
        "content": "answer = 42\n"
    }));
    let good = session.recv();
    assert_eq!(good["seq"], 72);
    assert_eq!(good["ok"], true, "valid source must remain accepted: {good}");
    assert_eq!(good["diff"]["is_fallback"], false);
    assert_eq!(good["diff"]["parse_errors"], json!([]));

    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}

fn startup(repo: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_intentumdiff-live-server"))
        .arg("--repo").arg(repo).args(args).stdin(Stdio::null())
        .output().expect("native startup")
}

fn assert_config_rejected(output: std::process::Output) {
    assert!(!output.status.success(), "configuration failure must exit nonzero");
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let response: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(response["op"], "ready", "{response}");
    assert_eq!(response["ok"], false, "{response}");
    assert!(text.contains("invalid_config"), "{text}");
}

#[test]
fn startup_never_replaces_invalid_config_with_defaults() {
    let repo = unique_temp_dir();
    std::fs::write(repo.join("intentumdiff.yaml"), "config: [broken").unwrap();
    assert_config_rejected(startup(&repo, &[]));
    std::fs::remove_file(repo.join("intentumdiff.yaml")).unwrap();
    for args in [
        vec!["--config-json", "{broken"],
        vec!["--config-json", "{broken", "--fuel", "100"],
        vec!["--config-json", "[]", "--fuel", "100"],
        vec!["--config-json", "null", "--fuel", "100"],
        vec!["--fuel", "garbage"],
        vec!["--fuel"],
        vec!["--config-json"],
    ] {
        assert_config_rejected(startup(&repo, &args));
    }
    for args in [vec![], vec!["--config-json", "{}"], vec!["--config-json", ""], vec!["--fuel", "-1"],
                 vec!["--config-json", r#"{"max_nodes":100}"#, "--fuel", "100"]] {
        let output = startup(&repo, &args);
        assert!(output.status.success());
        let ready: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(ready["ok"], true, "{ready}");
    }
    std::fs::remove_dir_all(repo).unwrap();
}

#[cfg(unix)]
#[test]
fn startup_rejects_dangling_project_config() {
    let repo = unique_temp_dir();
    std::os::unix::fs::symlink("missing.yaml", repo.join("intentumdiff.yaml")).unwrap();
    assert_config_rejected(startup(&repo, &[]));
    std::fs::remove_dir_all(repo).unwrap();
}

// ---------------------------------------------------------------------------
// 0.0.2 independent review (#24, Core #229): judge the native `diff` op against the
// expected result, not against the Python runtime (both share one Core).
// ---------------------------------------------------------------------------

fn native_live_diff(path: &str, old: &str, new: &str) -> Value {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    assert!(git_available(), "git is required for protocol verification");
    let base = unique_temp_dir();
    git(&base, &["init"]);
    git(&base, &["config", "user.email", "t@example.com"]);
    git(&base, &["config", "user.name", "T"]);
    std::fs::write(base.join(path), old).unwrap();
    git(&base, &["add", "."]);
    git(&base, &["commit", "-m", "base"]);
    let mut session = spawn(env!("CARGO_BIN_EXE_intentumdiff-live-server"), &base, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "diff", "seq": 1, "path": path, "content": new, "ref": "HEAD"}));
    let response = session.recv();
    drop(session.stdin);
    let _ = session.child.wait();
    let _ = std::fs::remove_dir_all(base);
    response
}

fn assert_semantic_operator_change(path: &str, old: &str, new: &str) {
    let r = native_live_diff(path, old, new);
    assert_eq!(r["ok"], true, "{path}: operator change must be served, got: {r}");
    assert_eq!(r["diff"]["is_style_only"], false, "{path}: operator change reported style-only: {r}");
    assert_eq!(r["diff"]["has_semantic_changes"], true, "{path}: {r}");
    assert!(
        !r["diff"]["changes"].as_array().map(Vec::is_empty).unwrap_or(true),
        "{path}: operator change produced no changes: {r}"
    );
}

#[test]
fn native_python_operator_change_is_semantic() {
    assert_semantic_operator_change(
        "a.py",
        "def f(a, b):\n    return a + b\n",
        "def f(a, b):\n    return a - b\n",
    );
}

#[test]
fn native_javascript_operator_change_is_semantic() {
    assert_semantic_operator_change(
        "a.js",
        "function f(a, b) {\n  return a + b;\n}\n",
        "function f(a, b) {\n  return a - b;\n}\n",
    );
}

#[test]
fn native_go_operator_change_is_semantic() {
    assert_semantic_operator_change(
        "a.go",
        "package m\n\nfunc F(a, b int) int {\n\treturn a + b\n}\n",
        "package m\n\nfunc F(a, b int) int {\n\treturn a - b\n}\n",
    );
}

#[test]
fn native_python_comment_only_edit_is_served_as_style_only() {
    // #24: this returned `native_fallback` ("style-only changed file is not certified"),
    // so every formatting/comment edit in a Python file errored in the default runtime.
    let r = native_live_diff(
        "a.py",
        "def f(a, b):\n    return a + b\n",
        "def f(a, b):\n    # sum\n    return a + b\n",
    );
    assert_eq!(r["ok"], true, "comment-only Python edit must be served: {r}");
    assert_eq!(r["diff"]["is_style_only"], true, "{r}");
    assert_eq!(r["diff"]["has_semantic_changes"], false, "{r}");
}

// ---------------------------------------------------------------------------
// #26: the EFFECTIVE startup configuration (project YAML, --config-json, --fuel) is
// validated before `ready`; unknown keys, wrong types, out-of-range and unsupported
// values fail with invalid_config (exit 2) instead of announcing readiness.
// ---------------------------------------------------------------------------

fn assert_config_rejected_naming(output: std::process::Output, needle: &str) {
    assert_eq!(output.status.code(), Some(2), "invalid config must exit 2");
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(text.contains(needle), "error should name {needle:?}: {text}");
    assert_config_rejected(output);
}

#[test]
fn startup_rejects_invalid_config_json_before_ready() {
    let repo = unique_temp_dir();
    for (config, needle) in [
        (r#"{"bogus_key":1}"#, "bogus_key"),
        (r#"{"unknown_audit_key":1}"#, "unknown_audit_key"),
        (r#"{"ignore_styel":true}"#, "ignore_styel"),
        (r#"{"plugin_fuel":"x"}"#, "plugin_fuel"),
        (r#"{"plugin_fuel":"bad"}"#, "plugin_fuel"),
        (r#"{"min_similarity":2}"#, "min_similarity"),
        (r#"{"max_nodes":-1}"#, "max_nodes"),
        (r#"{"detect_refactorings":false}"#, "detect_refactorings"),
        (r#"{"guardrails_enabled":"false"}"#, "guardrails_enabled"),
        (r#"{"guardrail_policy_path":7}"#, "guardrail_policy_path"),
        (r#"{"strict_plugins":"yes"}"#, "strict_plugins"),
        (r#"{"allowed_plugins":"python"}"#, "allowed_plugins"),
    ] {
        assert_config_rejected_naming(startup(&repo, &["--config-json", config]), needle);
    }
    std::fs::remove_dir_all(repo).unwrap();
}

#[test]
fn startup_rejects_invalid_project_yaml_values_before_ready() {
    for (yaml, needle) in [
        ("config:\n  plugin_fuel: bad\n", "plugin_fuel"),
        ("config:\n  min_similarity: 2\n", "min_similarity"),
        ("config:\n  detect_refactorings: false\n", "detect_refactorings"),
        ("config:\n  bogus_key: 1\n", "bogus_key"),
    ] {
        let repo = unique_temp_dir();
        std::fs::write(repo.join("intentumdiff.yaml"), yaml).unwrap();
        assert_config_rejected_naming(startup(&repo, &[]), needle);
        std::fs::remove_dir_all(repo).unwrap();
    }
}

#[test]
fn startup_accepts_valid_overrides_and_reports_the_effective_config() {
    let repo = unique_temp_dir();
    let output = startup(
        &repo,
        &[
            "--config-json",
            r#"{"min_similarity":0.7,"max_nodes":100,"guardrails_enabled":false,"detect_refactorings":true,"strict_plugins":true,"allowed_plugins":["python"]}"#,
            "--fuel",
            "1234",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let ready: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(ready["ok"], true, "{ready}");
    assert_eq!(ready["config_source"], "flag");
    assert_eq!(ready["config"]["min_similarity"], 0.7, "{ready}");
    assert_eq!(ready["config"]["max_nodes"], 100);
    assert_eq!(ready["config"]["plugin_fuel"], 1234);
    assert_eq!(ready["config"]["guardrails_enabled"], false);
    std::fs::write(repo.join("intentumdiff.yaml"), "config:\n  min_similarity: 0.6\n  plugin_fuel: 10_000\n").unwrap();
    let ready: Value = serde_json::from_slice(&startup(&repo, &[]).stdout).unwrap();
    assert_eq!(ready["ok"], true, "{ready}");
    assert_eq!(ready["config_source"], "intentumdiff.yaml");
    assert_eq!(ready["config"]["min_similarity"], 0.6, "{ready}");
    assert_eq!(ready["config"]["plugin_fuel"], 10000);
    std::fs::remove_dir_all(repo).unwrap();
}

// ── core #252: review completeness is forwarded verbatim ────────────────────────────────

/// A committed `files` fixture; returns the repo.
fn completeness_repo(files: &[(&str, &str)]) -> PathBuf {
    assert!(git_available(), "git is required for protocol verification");
    let base = unique_temp_dir();
    git(&base, &["init"]);
    git(&base, &["config", "user.email", "t@example.com"]);
    git(&base, &["config", "user.name", "T"]);
    for (path, text) in files {
        std::fs::write(base.join(path), text).unwrap();
    }
    git(&base, &["add", "."]);
    git(&base, &["commit", "-m", "base"]);
    base
}

/// The three core #252 fields of a served review.
fn completeness_fields(diff: &Value) -> Value {
    json!({
        "completeness": diff["completeness"],
        "incomplete": diff["incomplete"],
        "equivalence_proof": diff["metadata"]["equivalence_proof"],
    })
}

/// The diff frame for `new` against the committed `old`, plus the linked core's own
/// answer for the identical request (the server's startup config is `{}` here).
fn diff_frame_and_core(path: &str, old: &str, new: &str) -> (Value, Value) {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let repo = completeness_repo(&[(path, old)]);
    let mut session = spawn(env!("CARGO_BIN_EXE_intentumdiff-live-server"), &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "diff", "seq": 1, "path": path, "content": new, "ref": "HEAD"}));
    let frame = session.recv();
    drop(session.stdin);
    let _ = session.child.wait();
    let core: Value = serde_json::from_str(
        &intentumdiff_rust_core::live_server::live_handle_diff_impl(
            &repo.to_string_lossy(), path, "HEAD", new, "{}", &wasm_dir.to_string_lossy(),
        ).expect("core diff"),
    ).unwrap();
    let _ = std::fs::remove_dir_all(repo);
    (frame, core)
}

fn frame_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

/// The transport envelope is the same for every completeness state: the review travels
/// inside `diff` exactly as core produced it, and the server adds nothing of its own
/// (in particular no URL handling: core never sends anything and neither does the server).
fn assert_forwarded_verbatim(frame: &Value, core: &Value, completeness: &str) {
    assert_eq!(frame["ok"], true, "{frame}");
    assert_eq!(frame_keys(frame), ["diff", "metadata", "ok", "op", "seq"], "{frame}");
    assert_eq!(
        frame_keys(&frame["metadata"]),
        ["change_count", "duration_ms", "guardrail_violation_count", "language", "style_only"],
        "{frame}"
    );
    assert_eq!(frame["diff"]["completeness"], completeness, "{frame}");
    assert_eq!(completeness_fields(&frame["diff"]), completeness_fields(&core["diff"]), "{frame}");
}

#[test]
fn an_incomplete_review_frame_carries_the_core_fields_verbatim() {
    // An array-element reorder the engine cannot explain (core #252): incomplete.
    let (frame, core) = diff_frame_and_core("a.ts", "const a = [1, 2];\n", "const a = [2, 1];\n");
    assert_forwarded_verbatim(&frame, &core, "incomplete");
    let diff = &frame["diff"];
    assert_eq!(diff["incomplete"], core["diff"]["incomplete"], "the whole object, verbatim");
    let incomplete = &diff["incomplete"];
    assert_eq!(incomplete["reason"], "unexplained_source_delta");
    assert!(incomplete["message"].as_str().unwrap().contains("could not explain"));
    assert!(!incomplete["source_ranges"].as_array().unwrap().is_empty(), "{incomplete}");
    let report = &incomplete["report"];
    for field in ["title", "body_markdown", "issue_url"] {
        assert!(report[field].is_string(), "report.{field}: {report}");
    }
    assert!(report["truncated"].is_boolean() && report["outline"].is_object(), "{report}");
    assert_eq!(incomplete["report_url"], report["issue_url"]);
    // Core never fabricates changes for it, and the transport does not either.
    assert_eq!(diff["changes"], json!([]));
    assert_eq!(frame["metadata"]["change_count"], 0);
}

#[test]
fn complete_and_equivalent_review_frames_are_unchanged() {
    let (frame, core) =
        diff_frame_and_core("a.ts", "const x: number = 1;\n", "const x: number = 2;\n");
    assert_forwarded_verbatim(&frame, &core, "complete");
    assert!(frame["diff"]["incomplete"].is_null(), "{frame}");
    assert!(frame["metadata"]["change_count"].as_u64().unwrap() > 0, "{frame}");

    // Byte-identical input is `complete`, never `equivalent`.
    let (frame, core) = diff_frame_and_core("a.ts", "const x = 1;\n", "const x = 1;\n");
    assert_forwarded_verbatim(&frame, &core, "complete");
    assert!(frame["diff"]["incomplete"].is_null(), "{frame}");

    // A proved equivalence (unordered mapping member order) keeps core's proof.
    let (frame, core) =
        diff_frame_and_core("a.json", "{\"a\": 1, \"b\": 2}\n", "{\"b\": 2, \"a\": 1}\n");
    assert_forwarded_verbatim(&frame, &core, "equivalent");
    assert!(frame["diff"]["incomplete"].is_null(), "{frame}");
    assert!(frame["diff"]["metadata"]["equivalence_proof"].is_string(), "{frame}");
}

#[test]
fn review_frames_forward_each_file_completeness_verbatim() {
    let wasm_dir =
        find_wasm_dir().expect("set INTENTUMDIFF_TEST_WASM_DIR to verified parser components");
    let repo = completeness_repo(&[
        ("lost.ts", "const a = [1, 2];\n"),
        ("kept.ts", "const x: number = 1;\n"),
    ]);
    std::fs::write(repo.join("lost.ts"), "const a = [2, 1];\n").unwrap();
    std::fs::write(repo.join("kept.ts"), "const x: number = 2;\n").unwrap();
    let mut session = spawn(env!("CARGO_BIN_EXE_intentumdiff-live-server"), &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "review", "seq": 1, "old_ref": "HEAD"}));
    let frame = session.recv();
    drop(session.stdin);
    let _ = session.child.wait();
    let core: Value = serde_json::from_str(
        &intentumdiff_rust_core::live_server::live_handle_review_impl(
            &repo.to_string_lossy(), "HEAD", "", "{}", &wasm_dir.to_string_lossy(),
        ).expect("core review"),
    ).unwrap();
    let _ = std::fs::remove_dir_all(&repo);
    assert_eq!(frame["ok"], true, "{frame}");
    let by_name = |v: &Value, name: &str| -> Value {
        v["commit_diff"]["file_diffs"].as_array().unwrap().iter()
            .find(|f| f["new_filename"] == name).cloned()
            .unwrap_or_else(|| panic!("{name} missing: {v}"))
    };
    for (name, state) in [("lost.ts", "incomplete"), ("kept.ts", "complete")] {
        let served = by_name(&frame, name);
        assert_eq!(served["completeness"], state, "{name}: {served}");
        assert_eq!(completeness_fields(&served), completeness_fields(&by_name(&core, name)), "{name}");
    }
}

#[test]
fn native_impact_lists_the_files_a_changed_function_reaches() {
    let wasm_dir = find_wasm_dir().expect("verified parser manifest is required");
    assert!(git_available(), "git required");
    let repo = unique_temp_dir();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("prices.py"), "def total(a, b):\n    return a + b\n").unwrap();
    std::fs::write(
        repo.join("shop.py"),
        "from prices import total\n\n\ndef checkout():\n    return total(1, 2)\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "baseline"]);
    std::fs::write(repo.join("prices.py"), "def total(a, b, tax):\n    return a + b + tax\n").unwrap();

    let mut session = spawn(env!("CARGO_BIN_EXE_intentumdiff-live-server"), &repo, &wasm_dir);
    assert_eq!(session.recv()["op"], "ready");
    session.send(&json!({"op": "impact", "seq": 11}));
    let response = session.recv();
    assert_eq!(response["op"], "impact", "{response}");
    assert_eq!(response["seq"], 11, "{response}");
    assert_eq!(response["ok"], true, "{response}");
    assert!(response["result"].to_string().contains("shop.py"), "{response}");
    drop(session.stdin);
    assert!(session.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(repo);
}
