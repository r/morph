//! Exercise the actual JSON-RPC transport, including long lines, schema
//! discovery, structured receipts and readback from a second tool call.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn harness_can_retry_and_audit_a_large_turn_over_stdio() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    morph_core::init_repo(dir.path()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_morph-mcp"))
        .current_dir(dir.path())
        .env("MORPH_WORKSPACE", dir.path())
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.org")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (send, recv) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in output.lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut seq = 0;
    let mut request = |method: &str, params: Value| -> Value {
        seq += 1;
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        let notification = method.starts_with("notifications/");
        if !notification {
            body["id"] = seq.into();
        }
        writeln!(input, "{body}").unwrap();
        input.flush().unwrap();
        if notification {
            return Value::Null;
        }
        loop {
            let line = recv.recv_timeout(Duration::from_secs(30)).unwrap();
            let mut response: Value =
                serde_json::from_str(&line).expect("stdout must contain JSON-RPC only");
            if response.get("method").is_some() {
                continue;
            }
            assert_eq!(response["id"], seq);
            assert!(response.get("error").is_none(), "{}", response["error"]);
            assert_ne!(response["result"]["isError"], true);
            return response["result"].take();
        }
    };
    request(
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"morph-test","version":"1"}}),
    );
    request("notifications/initialized", json!({}));
    let catalog = request("tools/list", json!({}));
    let tools = catalog["tools"].as_array().unwrap();
    for name in [
        "morph_record_session",
        "morph_session_events",
        "morph_prompt_show",
        "morph_prompt_diff",
        "morph_git_stage",
        "morph_reference_sync",
        "morph_commit",
        "morph_comparison",
        "morph_gate",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "{name} missing");
    }
    let mut call = |name: &str, args: Value| {
        let mut result = request("tools/call", json!({"name":name,"arguments":args}));
        if name == "morph_record_session" {
            let receipt: Value =
                serde_json::from_str(result["content"][1]["text"].as_str().unwrap()).unwrap();
            assert_eq!(receipt, result["structuredContent"]);
        }
        result["structuredContent"].take()
    };
    let text = format!("\n{}  end\n", "📝 <tag> \r\n".repeat(25000));
    let data = json!({
        "agent_id":"stdio","session_id":"conversation","turn_id":"turn1",
        "parameters":{"agent_version":"2.3.1","model_version":"r7"},
        "messages":[
            {"role":"user","content":text},
            {"role":"tool_call","content":"shell","metadata":{"call_id":"a","input":{"command":text}}},
            {"role":"tool_result","content":"","metadata":{"call_id":"a","result":[text]}},
            {"role":"assistant","content":text}
        ]
    });
    let first = call("morph_record_session", data.clone());
    let retry = call("morph_record_session", data);
    assert!(first["run"].as_str().is_some_and(|s| s.len() == 64));
    assert_eq!(first["run"], retry["run"]);
    let saved = call("morph_show", json!({"hash":first["run"]}));
    assert_eq!(saved["object"]["agent"]["version"], "2.3.1");
    assert_eq!(saved["object"]["environment"]["version"], "r7");
    assert_eq!(saved["object"]["morph_version"], env!("CARGO_PKG_VERSION"));
    let pending = call("morph_session_status", json!({}));
    assert_eq!(pending["pending"].as_array().unwrap().len(), 1);
    let source = call("morph_prompt_show", json!({"revision":first["run"]}));
    assert!(source["prompts"][0]["text"] == text);
    assert_eq!(source["prompts"][0]["hash"], first["prompts"][0]);
    let start = call(
        "morph_session_events",
        json!({"run":first["run"],"limit":2}),
    );
    assert!(start["events"][1]["payload"]["input"]["command"] == text);
    let rest = call(
        "morph_session_events",
        json!({"run":first["run"],"offset":start["next_offset"]}),
    );
    assert!(rest["events"][0]["payload"]["result"][0] == text);
    assert!(rest["events"][1]["payload"]["text"] == text);
    assert!(rest["next_offset"].is_null());
    let status = call("morph_status", json!({}));
    assert_eq!(status["agent_sessions"]["pending"], json!([first["run"]]));
    let eval = call(
        "morph_eval_run",
        json!({"runner":"cargo","command":["sh","-c",
        "echo 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'; exit 2"]}),
    );
    assert_eq!(eval["exit_code"], 2);
    assert_eq!(eval["success"], false);
    assert_eq!(eval["metrics"]["tests_passed"], 2.0);
    assert_eq!(eval["trace"].as_str().unwrap().len(), 64);
    let commit = call(
        "morph_commit",
        json!({"git_staged":true,"message":"prompt only","sessions":[first["run"]],
               "metrics":{"tests_total":1,"tests_passed":1}}),
    );
    assert!(commit["git_origin_sha"].as_str().is_some());
    let evidence = json!([first["run"], first["trace"]]);
    for h in [
        call("morph_head", json!({})),
        call("morph_status", json!({}))["head"].take(),
        call("morph_log", json!({}))["commits"][0].take(),
        call("morph_show", json!({"hash":"HEAD"}))["object"].take(),
    ] {
        assert_eq!(h["pipeline"], first["pipeline"]);
        assert_eq!(h["evidence_refs"], evidence);
        assert_eq!(h["git_origin_sha"], commit["git_origin_sha"]);
    }
    // A separate holder can publish the Git tree without running hooks.
    let held = call(
        "morph_record_session",
        json!({"agent_id":"held","session_id":"job","turn_id":"step",
               "prompt":"External turn","response":"Completed"}),
    );
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(dir.path())
            .args([
                "-c",
                "user.name=Agent",
                "-c",
                "user.email=agent@example.org",
            ])
            .args(args)
            .env("MORPH_INTERNAL", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["commit", "--allow-empty", "-qm", "External commit"]);
    let git_sha = git(&["rev-parse", "HEAD"]);
    let args = json!({"bindings":[{"git_sha":git_sha,"sessions":[held["run"]]}]});
    let bound = call("morph_reference_sync", args.clone());
    assert_eq!(bound["git_origin_sha"], git_sha);
    assert_eq!(bound["bindings"][0]["hash"], bound["hash"]);
    assert_eq!(bound["bindings"][0]["sessions"][0], held["run"]);
    assert_eq!(call("morph_reference_sync", args)["already_synced"], true);
    let check = call("morph_session_status", json!({"run":held["run"]}));
    assert_eq!(check["queued"], false);
    assert_eq!(check["commits"][0]["git_sha"], git_sha);
    drop(input);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
}
