#!/bin/bash
# Creates HFS+ test volumes in image files. Touches only its own folder and the
# devices that hdiutil hands out for these files.
set -eu
cd ~/hfsbridge-tests
attach() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" | awk 'NR==1{print $1}'; }
[ -f rich.img ] && exit 0
mkfile -n 400m rich.img
d=$(attach rich.img); newfs_hfs -J -v "Mac Töst" "${d/disk/rdisk}" >/dev/null
mkdir -p mnt; mount -t hfs -o nobrowse "$d" mnt 2>/dev/null || diskutil mount -mountPoint "$PWD/mnt" "$d" >/dev/null
cd mnt
mkdir -p Documents "Größe & Maße" "Many files" Photos
for i in $(seq 1 3000); do echo "file $i" > "Many files/note $i.txt"; done
head -c 5000000 /dev/urandom > Photos/large.raw
head -c 700000 /dev/urandom > Photos/tagged.jpg
xattr -w com.apple.quarantine "0081;00000000;Safari;" Photos/tagged.jpg
xattr -w com.apple.metadata:kMDItemWhereFroms "https://example.org" Photos/tagged.jpg
xattr -wx com.example.large "$(head -c 60000 /dev/urandom | xxd -p | tr -d '\n')" Photos/tagged.jpg
head -c 30000 /dev/urandom > Photos/fork.bin
head -c 90000 /dev/urandom > Photos/fork.bin/..namedfork/rsrc
echo locked > Documents/locked.txt; chflags uchg Documents/locked.txt
echo odd > 'Documents/what?.txt'; echo odd > 'Documents/a:b.txt'; echo odd > 'Documents/ends with dot.'
echo ümläut > "Größe & Maße/ä ö ü ß é.txt"
ln -s Documents/locked.txt link
echo hard > Documents/one; ln Documents/one Documents/two
echo replace me > Documents/report.txt; xattr -w com.example.note "keep me" Documents/report.txt
seq 1 200000 > ../plain.txt; ditto --hfsCompression ../plain.txt Documents/compressed.txt; rm ../plain.txt
mkfile 20m frag1; mkfile 20m frag2; rm frag1; rm frag2
cd ..
find mnt -type f ! -path '*/.*' -print0 | sort -z | xargs -0 shasum -a 256 > rich.sha
sync; umount mnt || diskutil unmount mnt; /sbin/fsck_hfs -fn "${d/disk/rdisk}" 2>&1 | tail -2; hdiutil detach "$d" >/dev/null
echo made
