<img src="assets/neardisk.png" width="80" align="right" alt="">

# NearDisk

Use a network share as a fast, normal-looking local drive on Windows.

Windows asks your NAS about every folder and file, one at a time. NearDisk keeps its own index of the share, so folders open right away. It gets files in parallel, keeps the ones you used recently on your PC, and Windows treats the drive as local.

<img src="assets/screenshot.png" width="360" alt="The NearDisk window">

> **Early version:** the drive is read-only for now. Your files on the NAS can't be changed through it.

## Install

You need 64-bit Windows 10 (1809) or 11, and a NAS or PC with an SMB share.

1. Run `NearDisk-Setup.exe` from [Releases](https://github.com/Ruben-Hav/NearDisk/releases).
2. Enter your network folder, such as `\\nas\share`, and click **Connect**.

The first index is built in the background. You can use the drive in the meantime.

## Good to know

- Changes made elsewhere show up within seconds if the NAS reports them. Otherwise a folder is checked when you open it.
- Recently used files take up to 20 GB on your PC. You can change that or turn it off. They also open when the NAS is off.
- Before using such a copy, NearDisk asks the NAS if the file is still the same. An edit that keeps both size and date can be missed if it's made while NearDisk isn't running.
- **Prepare thumbnails in the background** has Windows make them all once, while you don't use the drive. That reads every photo and video, so it can take hours on a large share.
- Only you, administrators and Windows itself can open the drive.
- Settings are in `%LOCALAPPDATA%\NearDisk`, the index and copies in `NearDiskCache` below that. Let your backup program skip `NearDiskCache`. Passwords stay in Windows Credential Manager.
- NearDisk sends nothing to anyone but your NAS.

## Planned

- [x] Index and read-only drive
- [x] Cache and parallel reading
- [ ] Safe writing
- [ ] Faster uploads of many small files

## License

[GPL-3.0](LICENSE). NearDisk uses [WinFsp - Windows File System Proxy](https://github.com/winfsp/winfsp), Copyright (C) Bill Zissimopoulos.
