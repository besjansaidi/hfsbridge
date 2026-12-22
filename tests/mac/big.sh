#!/bin/bash
# A volume with 150,000 files.
set -eu
cd ~/hfsbridge-tests; [ -f big.img ] && exit 0
attach() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" | awk 'NR==1{print $1}'; }
mkfile -n 3g big.img; d=$(attach big.img); mkdir -p bigmnt
newfs_hfs -J -v Big "${d/disk/rdisk}" >/dev/null; mount -t hfs -o nobrowse "$d" bigmnt
python3 - <<'PY'
import os
for a in range(300):
    os.makedirs(f'bigmnt/folder {a:03}')
    for b in range(500):
        with open(f'bigmnt/folder {a:03}/a file with a usual name {b:03}.txt','w') as f: f.write(f'{a} {b}\n')
PY
sync; umount bigmnt; hdiutil detach "$d" >/dev/null; echo big made
