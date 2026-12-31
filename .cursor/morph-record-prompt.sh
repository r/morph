#!/usr/bin/env bash
# Keep all three Cursor callbacks on the same pending queue and parser.
exec bash "$(dirname "$0")/morph-record-response.sh" beforeSubmitPrompt
