# Cursor hook scripts

Reference copies of the four Cursor hook scripts. The copies that ship are in `morph-cli/assets/cursor/hooks/`; they are compiled into `morph`, and `morph setup cursor` writes them to `.cursor/` in a project. Edit those, then copy the change here. Nothing reads this directory.

Setup guide: [docs/CURSOR-SETUP.md](../docs/CURSOR-SETUP.md)

| File | Cursor event | Purpose |
|------|--------------|---------|
| `morph-record-prompt.sh` | `beforeSubmitPrompt` | Appends the prompt to `.morph/hooks/pending-<conversation_id>.jsonl` |
| `morph-record-response.sh` | `afterAgentResponse` | Parses the transcript into structured events, builds a Run and Trace, stores them with `morph session import` |
| `morph-record-stop.sh` | `stop` | Does the same if `afterAgentResponse` did not fire |
| `morph-record-checks.sh` | `stop` | Runs `morph eval gaps --json` and prints gaps to stderr |

The scripts need `python3` and `morph` on PATH. They log to `.morph/hooks/logs/` and `.morph/hooks/debug/`; see [Debugging hooks](../docs/CURSOR-SETUP.md#debugging-hooks).
