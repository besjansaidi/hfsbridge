#!/bin/bash
# cuts.sh make | cuts.sh judge: volumes whose power was cut during a save by Windows.
set -u
cd ~/hfsbridge-tests
attach() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" | awk 'NR==1{print $1}'; }
if [ "$1" = make ]; then
  rm -f cuts.img; mkfile -n 160m cuts.img; d=$(attach cuts.img); mkdir -p mnt
  newfs_hfs -J 2m -v Cuts "${d/disk/rdisk}" >/dev/null; mount -t hfs -o nobrowse "$d" mnt || exit 1
  mkdir "mnt/Many files"; for i in $(seq 1 500); do echo "file $i" > "mnt/Many files/note $i.txt"; done
  head -c 300000 /dev/urandom > mnt/tagged.bin; head -c 50000 /dev/urandom > mnt/tagged.bin/..namedfork/rsrc
  xattr -wx com.example.large "$(head -c 40000 /dev/urandom | xxd -p | tr -d '\n')" mnt/tagged.bin
  sync; umount mnt; hdiutil detach "$d" >/dev/null; exit 0
fi
cat > judge.py <<'PY'
import os, sys, unicodedata
root, cuts = sys.argv[1:3]
def load(name):
    out = {}
    for line in open(f'{cuts}/{name}', encoding='utf-8', newline='\n').read().split('\n'):
        if line:
            p, size, total = line.split('\0'); out[unicodedata.normalize('NFD', p.lstrip('/'))] = (int(size), int(total))
    return out
found = {}
for folder, _, files in os.walk(root):
    for f in files:
        p = os.path.join(folder, f); rel = os.path.relpath(p, root)
        if rel.startswith('.'): continue
        data = open(p, 'rb').read(); s = 0
        for b in data: s = (s * 31 + b) & 0xffffffff
        found[unicodedata.normalize('NFD', rel)] = (len(data), s)
for name in ('old', 'new'):
    if found == load(name): print(name); break
else: print('MIXED'); sys.exit(1)
PY
bad=0; old=0; new=0; n=0
for p in cuts.cuts/*.patch; do
  cp -c cuts.img case.img
  python3 -c 'import sys
f=open("case.img","r+b"); p=open(sys.argv[1],"rb")
while (h:=p.read(4)): f.seek(int.from_bytes(h,"big")*4096); f.write(p.read(4096))' "$p"
  d=$(attach case.img); m=$(mktemp -d mnt.XXXX)
  if mount -t hfs -o nobrowse "$d" "$m"; then
    s=$(python3 judge.py "$m" cuts.cuts); umount "$m"
    if ! fsck_hfs -fn "${d/disk/rdisk}" > case.fsck 2>&1; then s="FSCK FAILED"; cat case.fsck; fi
  else s="MOUNT FAILED"; fi
  case "$s" in old) old=$((old+1));; new) new=$((new+1));; *) bad=$((bad+1)); echo "$p: $s";; esac
  n=$((n+1)); hdiutil detach "$d" >/dev/null; rmdir "$m"
done
echo "$n cuts: $old old, $new new, $bad bad"; [ $bad = 0 ] && [ $n -gt 0 ]
