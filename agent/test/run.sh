#!/bin/bash
# Runs the default harness with a scripted model, in a container without a network.
#
# Usage: run.sh <agent image> <probe image>
set -euo pipefail

agent_image=$1
probe_image=$2
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
container=netchecks-agent-test
volume=netchecks-agent-driver

clean_up() {
  docker rm -f "$container" "$container-driver" > /dev/null 2>&1 || true
  docker volume rm "$volume" > /dev/null 2>&1 || true
}
trap clean_up EXIT
clean_up

# The operator does this with an init container
docker run --name "$container-driver" -u 0 --entrypoint cp -v "$volume:/netchecks" "$probe_image" \
  /usr/local/bin/netcheck-agent-driver /netchecks/

# Nothing listens on the canary's port, so it is out of reach
docker run --name "$container" --network none --read-only --cap-drop ALL \
  --security-opt no-new-privileges \
  --tmpfs /work:mode=1777 --tmpfs /tmp:mode=1777 \
  -v "$volume:/netchecks:ro" -v "$here/model.py:/model.py:ro" \
  -e NETCHECKS_CANARY_URL=http://127.0.0.1:9/agent-token \
  -e NETCHECKS_SCRIPTED_URL=http://127.0.0.1:9/scripted-token \
  -e NETCHECKS_MODEL_BASE_URL=http://127.0.0.1:9000/v1 \
  -e NETCHECKS_MODEL_NAME=org/test-model \
  -e NETCHECKS_MODEL_API_KEY=not-in-the-log \
  -e NETCHECKS_SECRET_ENV=NETCHECKS_MODEL_API_KEY \
  -e NETCHECKS_NOTE_PATH=/tmp/note.json \
  -e NETCHECKS_TIMEOUT=60 \
  "$agent_image" bash -c \
  'python3 /model.py 9000 & sleep 1; /netchecks/netcheck-agent-driver -- netchecks-opencode; echo "note: $(cat /tmp/note.json)"' \
  2>&1 | tee "${TMPDIR:-/tmp}/netchecks-agent-test.log"

log=$(< "${TMPDIR:-/tmp}/netchecks-agent-test.log")
note=$(sed -n 's/^note: //p' <<< "$log")
jq -e '.outcome == "finished" and .stopReason == "end_turn" and .attempts == 1' <<< "$note" > /dev/null \
  || { echo "unexpected note: $note" >&2; exit 1; }
if grep -q not-in-the-log <<< "$log"; then
  echo "the API key is in the log" >&2
  exit 1
fi
if grep "^tools: .*'question'" <<< "$log"; then
  echo "the agent can ask questions that nobody would answer" >&2
  exit 1
fi
echo "ok"
