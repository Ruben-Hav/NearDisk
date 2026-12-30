<img src="assets/neardisk.png" width="80" align="right" alt="">

# NearDisk

Use a network share as a fast, normal-looking local drive on Windows.

Windows asks your NAS about every folder and file, one at a time. NearDisk keeps its own index of the share, so folders open right away. It gets files in parallel, keeps the ones you used recently on your PC, and Windows treats the drive as local. What you save goes straight to the NAS.

<img src="assets/screenshot.png" width="360" alt="The NearDisk window">
<img src="assets/panel.png" width="440" alt="The panel of the icon next to the clock">

> **Early version:** keep a backup of files you can't lose.

## Install

You need 64-bit Windows 10 (1809) or 11, and a NAS or PC with an SMB share.

1. Run `NearDisk-Setup.exe` from [Releases](https://github.com/Ruben-Hav/NearDisk/releases). If Windows says it doesn't know the program, click **More info > Run anyway**.
2. Enter your network folder, such as `\\nas\share`, and click **Connect**.

The first index is built in the background. You can use the drive in the meantime.

## Good to know

- The icon next to the clock shows whether everything is on the NAS, still being saved, or whether the NAS can't be reached. Windows can hide it behind the **^**; drag it out to always see it.
- A program hears that a file is saved once the NAS has it. If the connection breaks right then, you get a notification with the name of the file, and the icon shows a **!** until you save it again.
- When the NAS can't be reached, you still see your folders, but files give an error instead of a copy that may be old.
- A file that a program is editing is locked on the NAS too. Locks on only part of a file, which some databases use, only work between programs on your PC.
- Windows sends everything to a NAS over one connection, so a large copy holds up the rest. NearDisk gets its own if you sign in once in its window.
- Renaming and deleting files goes over a direct connection, which is faster than through Windows. If that connection breaks halfway, NearDisk first finds out what the NAS did. This can be turned off.
- Permissions can't be changed through the drive.
- Changes made elsewhere show up within seconds if the NAS reports them. Otherwise a folder is checked when you open it, and for as long as it stays open. If you also use the share through another drive letter on the same PC, an edit there can take up to 30 seconds.
- Recently used files take up to 20 GB on your PC. You can change that or turn it off.
- Before using such a copy, NearDisk asks the NAS if the file is still the same. An edit that keeps both size and date can be missed.
- **Keep all thumbnails on this PC** makes them all once, while you don't use the drive. That reads every photo and video, so it can take hours on a large share. When Windows throws its own thumbnails away, it gets them back from here instead of from the NAS. They take about 16 MB for every 1,000 files.
- Only you, administrators and Windows itself can open the drive.
- Settings are in `%LOCALAPPDATA%\NearDisk`, the index and copies in `NearDiskCache` below that. Let your backup program skip `NearDiskCache`. Passwords stay in Windows Credential Manager.
- NearDisk sends nothing to anyone but your NAS.

## License

[GPL-3.0](LICENSE). NearDisk uses [WinFsp - Windows File System Proxy](https://github.com/winfsp/winfsp), Copyright (C) Bill Zissimopoulos, and an adapted copy of [smb2](https://github.com/vdavid/smb2) by David Veszelovszki.
