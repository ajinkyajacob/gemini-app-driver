use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_gemini-app-driver")
}

#[test]
fn cli_help_and_unknown_command_exit_codes() {
    let help = Command::new(bin_path())
        .arg("help")
        .output()
        .expect("run help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("gemini-app-driver"));
    assert!(stdout.contains("ask [options] <prompt>"));
    assert!(stdout.contains("delete-notebook"));
    assert!(stdout.contains("screenshot [path]"));

    let h_flag = Command::new(bin_path())
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(h_flag.status.success());
    assert_eq!(help.stdout, h_flag.stdout);

    let bad = Command::new(bin_path())
        .arg("no-such-subcommand")
        .output()
        .expect("run invalid cmd");
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("unrecognized subcommand") || stderr.contains("Unknown command"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn mcp_stdio_roundtrip_and_eof_shutdown() {
    let mut child = Command::new(bin_path())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{not valid json"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"unknown/method"}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"gemini_ask","arguments":{}}}"#,
    ];

    for line in requests {
        writeln!(stdin, "{line}").expect("write request");
    }
    stdin.flush().expect("flush");
    drop(stdin);

    let mut responses: Vec<Value> = Vec::new();
    let mut buf = String::new();
    while reader.read_line(&mut buf).expect("read line") > 0 {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            responses.push(serde_json::from_str(trimmed).expect("valid json response"));
        }
        buf.clear();
    }

    let status = child.wait().expect("wait child");
    assert!(status.success(), "mcp exited with {:?}", status.code());
    assert_eq!(responses.len(), 5, "notification should emit no response");

    let by_id = |id: Value| -> &Value {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}: {responses:?}"))
    };

    let init = by_id(serde_json::json!(1));
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "gemini-app-driver");

    let list = by_id(serde_json::json!(2));
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 25);
    assert_eq!(tools[0]["name"], "gemini_status");
    assert_eq!(tools[24]["name"], "gemini_screenshot");

    let parse_err = by_id(Value::Null);
    assert_eq!(parse_err["error"]["code"], -32700);

    let unknown_method = by_id(serde_json::json!(3));
    assert_eq!(unknown_method["error"]["code"], -32601);

    let ask_err = by_id(serde_json::json!(4));
    assert_eq!(ask_err["result"]["isError"], true);
}
