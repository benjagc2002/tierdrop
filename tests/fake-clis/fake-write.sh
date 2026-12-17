#!/bin/sh
# Simulates a healthy agent CLI that writes a file in cwd, then succeeds.
echo hi > "tierdrop-fake-$$.txt"
echo '{"type":"start","session":"fake-1"}'
echo '{"type":"message","text":"working on it"}'
echo '{"type":"usage","input_tokens":120,"output_tokens":45,"cost_usd":0.002}'
echo '{"type":"result","status":"success"}'
exit 0
