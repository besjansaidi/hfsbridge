#!/bin/bash
# physical-use.sh <volume> <name>: the Mac works on the drive, records checksums, ejects it.
set -e
v="$1"; n="$2"; f="$v/$n"; out=~/hfsbridge-tests/"$n.expected"
[ -f "$v/HFSBridge test drive.txt" ] || { echo "not the test drive"; exit 2; }
mkdir "$f"; mkdir "$f/many"
dd if=/dev/urandom of="$f/large.bin" bs=1m count=600 2>/dev/null
for i in $(seq 1 400); do echo "mac $i $RANDOM" > "$f/many/note $i.txt"; done
for i in $(seq 1 4 400); do rm "$f/many/note $i.txt"; done
echo "question" > "$f/what?.txt"; echo "locked" > "$f/locked.txt"; chflags uchg "$f/locked.txt"
echo "extras" > "$f/tagged.txt"; xattr -w com.example.note "$(head -c 9000 /dev/zero | tr '\0' x)" "$f/tagged.txt"
(cd "$v" && find "$n" -type f ! -name '._*' -exec shasum -a 256 {} + ) | sed 's|^\([0-9a-f]*\)  |\1  mnt/|' > "$out"
wc -l < "$out"
cd /; sync; diskutil eject "$(diskutil info "$v" | awk -F': *' '/Part of Whole/{print $2}')"
