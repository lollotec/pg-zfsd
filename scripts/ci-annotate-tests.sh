#!/usr/bin/env bash
# Turn a `cargo test` log into GitHub Actions annotations: one notice with every
# "test result:" line, and an error per panic (with the line after it), so results can be read
# from the check run without the job log.
#
#   scripts/ci-annotate-tests.sh <title> <cargo test log>
set -uo pipefail
title=$1
log=$2
if [ ! -s "$log" ]; then
    echo "::error title=$title::no test output (the build or the test run did not start)"
    exit 0
fi
results=$(grep -E '^test result:' "$log" | grep -v ' 0 passed; 0 failed' | sed 's/; finished in.*//')
echo "::notice title=$title::${results//$'\n'/%0A}"
grep -A1 -E "panicked at" "$log" | grep -v '^--$' | paste -d ' ' - - | head -10 | while IFS= read -r line; do
    echo "::error title=$title::$line"
done
grep -E '^error(\[|:)' "$log" | head -5 | while IFS= read -r line; do
    echo "::error title=$title::$line"
done
