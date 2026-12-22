# HFSBridge

HFSBridge lets Windows read and write Mac drives. Plug in a drive that was formatted on a Mac with **Mac OS Extended (HFS+)**, and it opens in Explorer like a USB stick. It is free and open source.

> **This is a beta. Keep a backup of everything on a drive before you connect it.** Drives can be written as soon as you plug them in. You can make single drives read-only.
>
> So far it has been tested on two PCs, one with Windows 10 and one with Windows 11, with one 1 TB USB drive, with test volumes in image files, and with a Mac that checked the results.

## Does it work with my drive?

To see the format of a drive, open **Disk Utility** on a Mac and click the volume.

**Read** means you can open files and copy them to the PC. **Write** means you can also save, change, rename and delete files on the drive.

| Drive | Read | Write | What it means |
| --- | --- | --- | --- |
| Mac OS Extended (Journaled) | yes | yes | The usual format of older Mac drives, also called HFS+. The journal is a small log on the drive that makes it possible to repair an interrupted save. |
| Mac OS Extended without journal | yes | no | Without that log a power cut could damage the drive. You can turn the journal on in Disk Utility, then writing works. |
| Not ejected on the Mac | yes | not yet | The Mac may have left unfinished changes. HFSBridge shows them, but leaves finishing them to the Mac. Connect the drive there once and eject it, then writing works. |
| Last written by another Windows or Linux program | yes | not yet | Here too, connect the drive to a Mac once and eject it. |
| Drives with 4096-byte sectors | yes | no | A few large external drives. Writing to them is not built yet. |
| **APFS** | no | no | The format of all current Macs and of many newer external drives. |
| Case-sensitive, encrypted, Fusion and Time Machine drives | no | no | HFSBridge does not open them and changes nothing on them. |

## Install

You need Windows 10 or 11 on a 64-bit Intel or AMD PC.

1. Install [WinFsp](https://winfsp.dev/rel/), a free program that HFSBridge needs to show drives in Windows.
2. Download the HFSBridge zip file from the [releases page](https://github.com/besjansaidi/hfsbridge/releases), unpack it and start **Install.cmd**.
3. Plug in the Mac drive.

Windows may warn about an unknown publisher, because the program is not signed.

The first time you connect a drive, HFSBridge checks it and stores a safety copy of its file lists on the PC, not of the files themselves. For a 1 TB drive that takes about 600 MB. If a drive does not pass the check, it opens read-only.

## Use

HFSBridge adds an icon next to the clock, possibly behind the small arrow. Click it to

- see all Mac drives, and why a drive cannot be opened or written,
- **eject** a drive,
- make a drive **read-only**, or allow writing again. HFSBridge remembers this.

**Always eject a drive before you unplug it.** You can also right-click the drive in Explorer and choose **Eject** (in Windows 11 under "Show more options").

## Good to know

- **Saving:** changes go to the drive every few seconds and when you eject. With very many files it takes longer: with 150,000 files a save takes about 3 seconds, the drive pauses for that time, and about half a minute can pass between saves while you keep writing. Wait a few seconds after the last change, or eject, and everything is saved.
- **If the cable comes off or the power fails,** the drive has everything up to the last save. Plug it into the same PC again before you use it on a Mac, so that HFSBridge can finish what was interrupted.
- **Sleep and shutdown:** HFSBridge saves before the PC goes to sleep or shuts down. Many PCs cut the power of USB drives during sleep. The drive then comes back a few seconds after waking up, but programs that had files open on it can report an error.
- **File names:** characters that Windows does not allow, such as ? and :, look different here. The name on the drive stays the same.
- **Locked files:** files locked on the Mac are read-only.
- **Files you do not see:** links, hard-linked files and files compressed by macOS are not shown. They stay on the drive unchanged, and a folder that contains some cannot be deleted. A copy made in Windows is therefore not a complete backup of a Mac drive.
- **Tags and other Mac extras** stay when you change a file. They are lost if a program replaces the file when saving, as many programs do.
- **Other people on this PC** can use the drive too, as with a USB stick.

## If something goes wrong

Click the icon next to the clock first, it usually shows the reason. A drive with errors has to be repaired on a Mac with Disk Utility.

Report problems under [Issues](https://github.com/besjansaidi/hfsbridge/issues). Please say which Windows version and which format the drive has, what you did and what happened. The logs in `C:\Program Files\HFSBridge\data` help (service.log and the folder logs). Read them before you post them. Do not post other files from that folder, they contain the names of your files.

## Uninstall

Use Windows Settings, Apps. The folder `C:\Program Files\HFSBridge\data` stays, because it can hold what is needed to finish an interrupted save. You can delete it once all your drives have been ejected.

## For developers

You need Rust (x64 MSVC), the C++ tools of Visual Studio 2022, a Windows SDK, and WinFsp 2.2 with its developer files. Put WinFsp's bin folder in PATH for the tests.

    cargo test --release --locked
    python tools/package.py

The second command builds the zip file in dist.

- [How it works](docs/design.md): the parts of the program, and how it saves without damaging a drive
- [Tests](tests/README.md): what is tested, and how to run it

## License

[Apache License 2.0](LICENSE), without any warranty. [NOTICES.txt](NOTICES.txt) lists the parts made by others, among them a table by Apple under the Apple Public Source License 2.0.

HFSBridge uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp, under its exception for free and open source software.

HFS+, Mac and macOS are names used by Apple Inc. This project is not made or approved by Apple.
