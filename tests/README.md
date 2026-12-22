# Tests

Most tests need no Mac and no real drive.

## Automatic tests

    cargo test --release --locked

These work on small volumes in memory. The most important ones simulate a drive that loses power at every single write of a save, while a random part of the latest writes is missing. Afterwards the volume must have exactly the old or the new state, both after HFSBridge's repair and by the rules that macOS follows. The run takes one to two minutes. Two tests are ignored because they need an image from a Mac.

## Through Windows, with volumes in image files

No administrator rights and no real drive needed. The images come from a Mac: run `mac/make.sh` there, which puts them into `~/hfsbridge-tests`, and copy them to the PC with the files that end in .sha. The tests change the images, so work with copies. `<program>` is the hfsbridge.exe you built.

| Command | What it checks |
| --- | --- |
| `python tests/e2e.py <program> rich.img rich.sha` | Everyday work: copying, renaming, deleting, ejecting |
| `python tests/e2e-auto.py <program> rich.img` | New volumes open for writing, looking changes nothing, read-only is remembered |
| `python tests/e2e-load.py <program> rich.img 1500 4000` | Many files, and a process that is ended while it writes |
| `python tests/e2e-read.py <program> yank1.img yank2.img yank3.img` | Volumes that were not ejected on the Mac, from `mac/yank.sh` |

Afterwards macOS judges the result: copy the image and its .expected file back to the Mac and run `mac/check.sh <image> <expected>`. It compares all files, runs Apple's disk check and then works on the volume itself.

`mac/cuts.sh` goes further: macOS opens volumes whose save was cut off at many different points. `mac/cuts.sh make` creates cuts.img. On the PC, set HFS_CUTS to its path and run `cargo test --release cuts_for_a_mac -- --ignored`. Copy the folder cuts.cuts to the Mac and run `mac/cuts.sh judge`.

## On a real drive

**These tests can destroy everything on the drive.** Use one that holds nothing you need, and mark it as a test drive with a file named `HFSBridge test drive.txt` in its top folder. The scripts for the Mac look for that file.

`release-check.ps1` runs everything on the PC, as administrator: it installs the package from dist, writes and reads large and many files, ends the program during saves on purpose, checks all files and ejects the drive. Then plug the drive into a Mac and run `mac/physical.sh release.expected` there.
