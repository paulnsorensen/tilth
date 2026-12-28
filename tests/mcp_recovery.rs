use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

fn stdio_responses(input: &[u8]) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tilth"))
        .args(["--mcp", "--scope"])
        .arg(dir.path())
        .env_remove("TILTH_TIMEOUT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "tilth exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn invalid_utf8_gets_one_parse_error_then_ping_succeeds() {
    let responses = stdio_responses(
        b"\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\xff\"}\r\n\
          {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}",
    );
    assert_eq!(responses.len(), 2, "{responses:?}");
    let error = &responses[0];
    assert_eq!(error["jsonrpc"], "2.0");
    assert_eq!(error.get("id"), Some(&Value::Null));
    assert_eq!(error["error"]["code"], -32700);
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": 2, "result": {}})
    );
}

// Run with RUSTFLAGS="--cfg tilth_mcp_panic_probe" cargo test --release --test mcp_recovery.
#[cfg(tilth_mcp_panic_probe)]
#[test]
fn worker_panic_gets_one_tool_error_then_ping_succeeds() {
    let responses = stdio_responses(
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"tilth_panic_probe","arguments":{}}}
{"jsonrpc":"2.0","id":2,"method":"ping"}
"#,
    );
    assert_eq!(
        responses,
        [
            json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {
                    "isError": true,
                    "content": [{"type": "text", "text": "tool panicked during execution"}],
                },
            }),
            json!({"jsonrpc": "2.0", "id": 2, "result": {}}),
        ]
    );
}
