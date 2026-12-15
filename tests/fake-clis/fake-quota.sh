#!/bin/sh
# Simulates a CLI that hits its rate limit / quota immediately.
echo '{"type":"start","session":"fake-2"}'
echo "Error: 429 rate limit exceeded: you have exhausted your quota. Try again later." >&2
exit 1
