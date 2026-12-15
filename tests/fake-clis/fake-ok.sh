#!/bin/sh
# Simulates a healthy agent CLI: a few JSON stream lines, then success.
echo '{"type":"start","session":"fake-1"}'
echo '{"type":"message","text":"working on it"}'
echo '{"type":"usage","input_tokens":120,"output_tokens":45,"cost_usd":0.002}'
echo '{"type":"result","status":"success"}'
exit 0
