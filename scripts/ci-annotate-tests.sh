#!/usr/bin/env bash
# Turn a `cargo test` log into GitHub Actions annotations: one notice with every
# "test result:" line, and an error per panic (with the line after it), so results can be read
# from the check run without the job log.
#
#   scripts/ci-annotate-tests.sh <title> <cargo test log>
set -u  # no pipefail: a grep that matches nothing is not an error here
title=$1
log=$2
if [ ! -s "$log" ]; then
    echo "::error title=$title::no test output (the build or the test run did not start)"
    exit 0
fi
# The greps find nothing in a clean log; that is not a failure of this script.
results=$(grep -E '^test result:' "$log" | grep -v ' 0 passed; 0 failed' | sed 's/; finished in.*//' || true)
echo "::notice title=$title::${results//$'\n'/%0A}"
{ grep -A1 -E "panicked at" "$log" || true; } | grep -v '^--$' | paste -d ' ' - - | head -10 | while IFS= read -r line; do
    echo "::error title=$title::$line"
done || true
{ grep -E '^error(\[|:)' "$log" || true; } | head -5 | while IFS= read -r line; do
    echo "::error title=$title::$line"
done || true
exit 0
