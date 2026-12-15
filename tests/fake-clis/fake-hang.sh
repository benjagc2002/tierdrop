#!/bin/sh
# Simulates a hung agent: emits one line, then never produces output again.
echo '{"type":"start","session":"fake-3"}'
while true; do
  sleep 3600
done
