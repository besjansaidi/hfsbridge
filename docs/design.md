# How HFSBridge works

This text is for people who want to understand or change the program. Apple describes the HFS+ format in its Technical Note TN1150.

## Words used here

- **Block:** the unit in which a volume hands out space, here 4096 bytes. The **allocation map** has one bit for each block, set if it is in use.
- **Catalog:** the tree with all files and folders. A file with more than eight pieces has the rest of them in the **extents tree**. Tags and similar extras are in the **attributes tree**. Together with the volume header and the allocation map these are the **metadata**.
- **Journal:** an area on the drive where a system first writes down the metadata it is about to change. After an interruption the change can be repeated from there.
- **Save** or commit: bringing the changes since the last one to the drive, all or none.

## The parts of the program

The Windows service `HFSBridge` looks for Mac drives every 2 seconds and starts one process of its own for each volume. If such a process crashes, the other drives keep working. [WinFsp](https://winfsp.dev) connects the process to Windows, so that the volume appears as a drive.

| File in src | What it does |
| --- | --- |
| service.rs, windows.c | The service: finds disks, starts the processes, ejects, answers commands |
| setup.rs | Installs and removes the program |
| tray.c, tray.rs | The icon next to the clock |
| bridge.c, main.rs | What Windows asks through WinFsp, handed on to the Rust code |
| hfs.rs | Reads a volume. Enough for a read-only drive |
| session.rs, content.rs | A volume opened for writing, with the changes since the last save |
| catalog.rs, extents.rs, attributes.rs, nodes.rs | The trees, and changes to them |
| direct.rs, early.rs, journal.rs | Saving, repairing, the journal |
| names.rs | Comparing names, characters that Windows does not allow |
| storage.rs | Reading and writing sectors |

The process for a volume is `hfsbridge.exe serve` with one of four tasks:

- **enroll:** a volume that is new to this PC. Checks all of its metadata and stores a copy of it.
- **write** or **read:** shows the volume.
- **recover:** finishes an interrupted save.

It gets the opened disk as its standard input, and reports on its standard output.

What the service knows about a volume is in `data\volumes\<volume id>-<size>` beside the program:

| File | Meaning |
| --- | --- |
| metadata.bin | Copy of the metadata from before the first change |
| write.on | The check has passed |
| read.only | Someone has made this drive read-only |
| pending.bin | A save that may not be finished |

Commands go through the pipe `\\.\pipe\HFSBridge`: list, eject, open, write, readonly. The last two need an administrator. `hfsbridge.exe ask HFSBridge list` shows the drives. `hfsbridge.exe foreground <name> <image>` runs the same service on volumes in image files, without administrator rights. The tests use this.

## How a save works

Blocks in use are never overwritten with new file contents.

1. File contents go to free blocks and are read back. Large files go there while a program is still writing them. Nothing on the volume refers to these blocks yet.
2. The new metadata is worked out in memory and laid over the volume, and the result is read as a complete volume. It must hold exactly the files the session has. A mistake in the program shows here, before it can do damage.
3. The old and the new metadata are stored on the PC, in pending.bin.
4. The new metadata goes into the journal on the drive, then the journal is marked as valid.
5. The volume header is written, then the other metadata. The journal is marked as empty and pending.bin is removed.

Between these steps the program waits until the drive has really stored everything.

After an interruption before step 4 the volume has its old state. After that, macOS repeats the change from the journal when the drive is connected to a Mac, or HFSBridge finishes it from pending.bin when the drive returns to the PC. If a Mac has used the drive in the meantime, HFSBridge leaves it alone.

## When it saves

While files are being written, the program saves every 2 seconds, or less often on volumes where a save takes longer: there ten times the length of a save lies between two of them. One second after the last change it stops waiting that long. A drive can stall for many seconds, so one slow save does not count, only two in a row. A save goes before all other work that waits for the volume.

## Sleep

Before the PC goes to sleep, the service asks every process that writes to save at once. Shutting down with the fast startup of Windows is the same for a service. If a drive was without power during sleep, its process ends with an error and says whether anything was left to save. Only then the user gets a warning. The drive returns as a new one and is opened again.

The drive may also have been used on a Mac while the PC was asleep. So after waking up, and before any change that comes more than 5 seconds after the last look, the process compares the volume header and the journal with what it knows. If they differ, it writes nothing and the volume is opened anew.

## Rules that must not change

- **The volume header must say HFSJ in the field for the last system that used the volume.** macOS throws an unfinished journal away under any other name (hfs_vfsutils.c in Apple's published source). For the same reason HFSBridge does not write to a volume that carries another name.
- **The volume header must be written before all other metadata in step 5.**
- **A journal that a Mac has not finished is never cleared or written.** HFSBridge applies it in memory and shows the volume read-only.
- **What HFSBridge does not understand stays as it is.** Links, compressed files and the like are not shown, but their records are kept unchanged.
