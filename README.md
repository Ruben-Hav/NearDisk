<img src="assets/neardisk.png" width="80" align="right" alt="">

# NearDisk

Use a network share as a fast, normal-looking local drive on Windows.

Windows asks your NAS about every folder and file, one at a time. NearDisk keeps its own index of the share, so folders open right away, and Windows treats the drive as local.

<img src="assets/screenshot.png" width="360" alt="The NearDisk window">

> **Early version:** the drive is read-only for now. Your files on the NAS can't be changed through it.

## Install

You need 64-bit Windows 10 (1809) or 11, and a NAS or PC with an SMB share.

1. Run `NearDisk-Setup.exe` from [Releases](https://github.com/Ruben-Hav/NearDisk/releases).
2. Enter your network folder, such as `\\nas\share`, and click **Connect**.

The first index is built in the background. You can use the drive in the meantime.

## Good to know

- Changes made elsewhere show up within seconds if the NAS reports them. Otherwise a folder is checked when you open it.
- Only you, administrators and Windows itself can open the drive.
- Settings and the index are in `%LOCALAPPDATA%\NearDisk`. Passwords stay in Windows Credential Manager.
- NearDisk sends nothing to anyone but your NAS.

## Planned

- [x] Index and read-only drive
- [ ] Cache and parallel reading
- [ ] Safe writing
- [ ] Faster uploads of many small files

## License

[GPL-3.0](LICENSE). NearDisk uses [WinFsp - Windows File System Proxy](https://github.com/winfsp/winfsp), Copyright (C) Bill Zissimopoulos.
