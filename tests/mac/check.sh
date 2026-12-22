#!/bin/bash
# check.sh <image> <expected checksums>: Apple's own checks on a volume written by Windows.
set -u
cd ~/hfsbridge-tests; bad=0
attach() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" | awk 'NR==1{print $1}'; }
d=$(attach "$1"); r=${d/disk/rdisk}; m=$(mktemp -d mnt.XXXX)
fsck_hfs -fn "$r" > "$1.fsck" 2>&1 || { echo "FSCK BEFORE MOUNT FAILED"; cat "$1.fsck"; bad=1; }
mount -t hfs -o nobrowse "$d" "$m" || { echo "MOUNT FAILED"; hdiutil detach "$d" >/dev/null; exit 1; }
if [ -n "${2:-}" ]; then
  sed "s|  mnt/|  $m/|" "$2" | shasum -a 256 -c --quiet - || { echo "CONTENTS DIFFER"; bad=1; }
  echo "files compared: $(wc -l < "$2" | tr -d ' ')"
fi
if [ -e "$m/Documents/locked.txt" ]; then
  ls -lO "$m/Documents/locked.txt" | grep -q uchg || { echo "lock lost"; bad=1; }
  [ "$(xattr -p com.example.note "$m/Documents/report.txt")" = "keep me" ] || { echo "attribute lost"; bad=1; }
  [ "$(seq 1 200000 | shasum -a 256)" = "$(shasum -a 256 < "$m/Documents/compressed.txt")" ] || { echo "compressed file damaged"; bad=1; }
  [ "$m/Documents/one" -ef "$m/Documents/two" ] && [ "$(cat "$m/Documents/two")" = hard ] || { echo "hard link damaged"; bad=1; }
  [ "$(readlink "$m/link")" = Documents/locked.txt ] || { echo "symlink damaged"; bad=1; }
fi
# Work on it as a Mac does.
mkdir "$m/From Mac" && for i in $(seq 1 200); do echo "mac $i" > "$m/From Mac/m$i.txt"; done
head -c 9000000 /dev/urandom > "$m/From Mac/big"; xattr -w com.example.mac yes "$m/From Mac/big"
rm -rf "$m/From Windows/Sub folder"; sync
[ -e "$m/From Mac/m200.txt" ] || { echo "Mac could not write"; bad=1; }
umount "$m"; fsck_hfs -fn "$r" > "$1.fsck" 2>&1 || { echo "FSCK AFTER MAC WORK FAILED"; cat "$1.fsck"; bad=1; }
tail -1 "$1.fsck"; hdiutil detach "$d" >/dev/null; rmdir "$m"
[ $bad = 0 ] && echo "MAC CHECK PASSED"; exit $bad
