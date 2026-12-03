# Hook scripts: test that the Cursor hook scripts correctly record
# prompts and create Run+Trace objects in the morph store. Claude Code
# needs no scripts (`morph capture claude-code`); its cases live in
# morph-cli/tests/specs/agent_capture.yaml.
# These scripts were broken by the Program→Pipeline rename (83ab660)
# and had no test coverage. This feature prevents future regressions.

Feature: IDE hook scripts record sessions to morph store

  # --- Cursor hooks ---

  Scenario: Cursor prompt hook appends to pending JSONL
    Given a morph repo
    When I pipe into hook "morph-cli/assets/cursor/hooks/morph-record-prompt.sh" the JSON:
      """
      {"workspace_roots":["<REPO>"],"conversation_id":"conv-xyz789","prompt":"fix bug"}
      """
    Then the hook exited successfully
    And the path ".morph/hooks/pending-conv-xyz789.jsonl" is present
    And the file ".morph/hooks/pending-conv-xyz789.jsonl" contains "fix bug"

  Scenario: Cursor response hook creates run and trace in store
    Given a morph repo
    When I pipe into hook "morph-cli/assets/cursor/hooks/morph-record-prompt.sh" the JSON:
      """
      {"workspace_roots":["<REPO>"],"conversation_id":"conv-resp01","prompt":"refactor"}
      """
    And I pipe into hook "morph-cli/assets/cursor/hooks/morph-record-response.sh" the JSON:
      """
      {"workspace_roots":["<REPO>"],"conversation_id":"conv-resp01","text":"refactored the module"}
      """
    Then the hook exited successfully
    And the path ".morph/runs" exists as a directory
    And the path ".morph/traces" exists as a directory
    And the path ".morph/hooks/pending-conv-resp01.jsonl" does not exist

  Scenario: Cursor stop hook creates run and trace in store
    Given a morph repo
    When I pipe into hook "morph-cli/assets/cursor/hooks/morph-record-prompt.sh" the JSON:
      """
      {"workspace_roots":["<REPO>"],"conversation_id":"conv-stop01","prompt":"add tests"}
      """
    And I pipe into hook "morph-cli/assets/cursor/hooks/morph-record-stop.sh" the JSON:
      """
      {"workspace_roots":["<REPO>"],"conversation_id":"conv-stop01"}
      """
    Then the hook exited successfully
    And the path ".morph/runs" exists as a directory
    And the path ".morph/traces" exists as a directory
    And the path ".morph/hooks/pending-conv-stop01.jsonl" does not exist
