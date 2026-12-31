"""Simulate two turns and an interrupted tool call. See README.md for the tour."""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def project(folder, home):
    # Keep settings and hooks in this disposable project.
    env = {
        "HOME": home,
        "XDG_CONFIG_HOME": home,
        "GIT_CONFIG_NOSYSTEM": "1",
        "PATH": os.environ["PATH"],
        "TMPDIR": home,
    }
    for prefix in ("GIT_AUTHOR", "GIT_COMMITTER", "MORPH_AUTHOR"):
        env[prefix + "_NAME"] = "Morgan"
        env[prefix + "_EMAIL"] = "review@example.invalid"

    def run(*args, body=None):
        data = None if body is None else json.dumps(body).encode()
        return subprocess.check_output(args, input=data, env=env, cwd=folder).decode()

    def morph(*args, body=None):
        return json.loads(run("morph", *args, "--json", body=body))

    def send(turn, events):
        return morph(
            "session",
            "record",
            "--messages",
            "-",
            "--agent-id",
            "example-agent",
            "--model-name",
            "demo",
            "--session-id",
            "uploads",
            "--turn-id",
            turn,
            body={
                "messages": events,
                "parameters": {"agent_version": "1.0", "model_version": "simulated"},
            },
        )

    def event(role, content, **metadata):
        return {"role": role, "content": content, "metadata": metadata}

    def save(title, turn, instruction, tests, source):
        pipeline = run(
            "morph",
            "prompt",
            "write",
            "-",
            body=[
                {"name": "uploads/retry", "text": instruction},
                {"name": "uploads/test", "text": tests},
            ],
        ).strip()
        (folder / "retry.py").write_text(source)
        # The model messages and tool calls are synthetic. Execute the small
        # example locally so the observed answers really match this tree.
        answers = json.loads(run(sys.executable, "-I", "-B", "retry.py"))
        score = sum(a == b for a, b in zip(answers, [True, False, False]))
        report = f"{score} of 3 checks passed"
        receipt = send(
            turn,
            [
                event("user", instruction + "\n" + tests),
                event(
                    "assistant",
                    "I’ll check a timeout, a lost connection and a rejected request.",
                ),
                event(
                    "tool_call",
                    "Write retry.py",
                    name="write",
                    call_id="edit-1",
                    input={"path": "retry.py", "content": source},
                ),
                event("tool_result", "Wrote retry.py", call_id="edit-1"),
                event(
                    "tool_call",
                    "python3 -I -B retry.py",
                    name="shell",
                    call_id="check-2",
                    input={"command": "python3 -I -B retry.py"},
                ),
                event(
                    "tool_result",
                    report,
                    call_id="check-2",
                    result={
                        "timeout": answers[0],
                        "connection": answers[1],
                        "rejected": answers[2],
                    },
                ),
                event(
                    "assistant",
                    report
                    + (
                        ". Only timeouts trigger a retry."
                        if score == 3
                        else ". A lost connection also triggers a retry."
                    ),
                ),
            ],
        )
        assert receipt["capture"]["status"] == "complete"
        run("git", "add", "--", "retry.py")
        commit = morph(
            "commit",
            "--staged",
            "--session",
            receipt["run"],
            "--no-auto-run",
            "--pipeline",
            pipeline,
            "--metrics",
            json.dumps({"passed": score}),
            "--measurement",
            "-",
            "-m",
            title,
            body={
                "protocol": "uploads/v1",
                "fixtures": "three-cases",
                "environment": "python",
                "units": {"passed": "checks"},
                "directions": {"passed": "maximize"},
                "denominators": {"passed": 3},
            },
        )
        link = morph("session", "status", receipt["run"])
        assert not link["queued"]
        assert any(row["hash"] == commit["hash"] for row in link["commits"])
        return commit

    run("git", "init", "-q", "-b", "main")
    run("morph", "init", "--no-agent-capture")
    code = """import json


def retry(error):
    return error in ("timeout", "connection")


print(json.dumps([retry(e) for e in ["timeout", "connection", "rejected"]]))
"""
    first = save(
        "Retry failed uploads",
        "initial",
        "Retry uploads after a network interruption.",
        "Check a timeout and a rejected upload.",
        code,
    )
    second = save(
        "Retry only timed-out uploads",
        "narrow",
        "Retry an upload only after a timeout.",
        "Also check that losing a connection never replays the upload.",
        code.replace('in ("timeout", "connection")', '== "timeout"'),
    )
    pending = send(
        "backoff",
        [
            event("user", "What is the retry delay?"),
            event(
                "tool_call",
                "Read retry.py",
                name="read",
                input={"path": "retry.py"},
                call_id="read-3",
            ),
        ],
    )
    assert pending["capture"]["status"] == "partial"
    assert first["hash"] != second["hash"]
    assert len(morph("prompt", "diff", "HEAD~1", "HEAD")["changes"]) == 2
    assert len(morph("session", "status")["pending"]) == 1
    assert run("git", "ls-files") == "retry.py\n"
    return second["hash"]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "folder", type=Path, help="a new directory for the example repository"
    )
    args = parser.parse_args()
    if not shutil.which("git") or not shutil.which("morph"):
        parser.error("put Git and the Morph 0.52 build on PATH")
    # Refuse to write in an existing folder, even an empty one.
    try:
        args.folder.mkdir()
    except FileExistsError:
        parser.error(f"{args.folder} already exists. Choose a new directory.")
    with tempfile.TemporaryDirectory() as home:
        head = project(args.folder.resolve(), home)
    print("Created a two-commit simulation in", args.folder)
    print("Run morph serve from that directory and select the newest commit.")
    print("Choose Compare with parent. Go back and open the trace. Search for check-2.")
    print("The pending backoff turn is deliberately incomplete.")
    print("HEAD", head)
