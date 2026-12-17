#!/bin/sh
# Simulates a broken CLI that rejects an unrecognized flag.
echo "error: unexpected argument '--output-format' found" >&2
exit 2
