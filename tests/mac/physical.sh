#!/bin/bash
# physical.sh <expected checksums>: waits for the drive, then checks it. Changes nothing itself.
cd ~/hfsbridge-tests
for i in $(seq 1 280); do
  for v in /Volumes/*; do [ -f "$v/HFSBridge test drive.txt" ] && break 2; done; v=; sleep 2
done
[ -n "$v" ] || { echo "drive did not appear"; exit 2; }
sleep 3; echo "mounted at $v"; mount | grep "$v" | sed 's/^[^ ]* on //'
sed "s|  mnt/|  $v/|" "$1" | shasum -a 256 --quiet -c - ; bad=$?; echo "$(wc -l < "$1") files compared, exit $bad"
d=$(diskutil info "$v" | awk -F': *' '/Device Identifier/{print $2}'); diskutil info "$d" | grep -E "File System Personality|Volume Free|Read-Only Volume"
diskutil verifyVolume "$d"; rc=$?
[ $bad = 0 ] && [ $rc = 0 ] && echo "PHYSICAL CHECK PASSED"
