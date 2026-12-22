#!/bin/bash
# Checks for several volumes side by side.
cd ~/hfsbridge-tests; for n in "$@"; do ( bash check.sh $n.img $n.expected > $n.result 2>&1 ) & done; wait
bad=0; for n in "$@"; do echo "== $n"; tail -n 6 $n.result; grep -q "MAC CHECK PASSED" $n.result || bad=1; done; exit $bad
