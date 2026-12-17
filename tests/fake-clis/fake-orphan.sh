#!/bin/sh
# Simulates a CLI that finishes but leaves a background child holding stdout open.
echo '{"type":"start","session":"fake-4"}'
echo '{"type":"result","status":"success"}'
sleep 3600 &
exit 0
