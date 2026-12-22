#!/bin/bash
# A volume as it is when somebody pulls the drive off a Mac: copied while in use.
set -eu
cd ~/hfsbridge-tests; attach() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" | awk 'NR==1{print $1}'; }
cp -c cuts.img use.img; d=$(attach use.img); m=$(mktemp -d mnt.XXXX); mount -t hfs -o nobrowse "$d" "$m"
( for i in $(seq 1 3000); do echo "live $i" > "$m/live $i.txt"; [ $((i%3)) = 0 ] && rm "$m/live $((i-1)).txt"; done; sync ) & w=$!
for n in 1 2 3; do sleep 0.4; cp -c use.img yank$n.img; done; wait $w; umount "$m"; hdiutil detach "$d" >/dev/null
for n in 1 2 3; do
  cp -c yank$n.img seen.img; d=$(attach seen.img); mount -t hfs -o nobrowse "$d" "$m"
  (cd "$m"; find . -type f ! -path './.*' -print0 | xargs -0 shasum -a 256 | sed 's|  \./|  mnt/|') > yank$n.sha; umount "$m"; hdiutil detach "$d" >/dev/null
  echo "yank$n: $(wc -l < yank$n.sha) files, attributes $(xxd -s 1028 -l 4 -p yank$n.img)"
done; rmdir "$m"
