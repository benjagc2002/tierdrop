#!/bin/sh
# Simulates a slow agent CLI: pauses 1s between start and message, then succeeds.
echo '{"type":"start","session":"fake-slow"}'
sleep 1
echo '{"type":"message","text":"working on it"}'
echo '{"type":"result","status":"success"}'
exit 0
