# Contributing

Bug reports and pull requests are welcome. For larger changes, please open an issue first.

You need [Rust](https://rustup.rs), the Visual Studio C++ build tools, [LLVM](https://releases.llvm.org) and [WinFsp](https://winfsp.dev) 2.1 or newer.

```powershell
cargo test
cargo clippy --all-targets
cargo run                          # the drive
cargo run --bin neardisk-settings  # the window
```

- Set `NEARDISK_DATA` to a folder to keep test settings apart from your real ones.
- If the build can't find `windows.h`, run it from a Visual Studio developer prompt.
- `installer\build.ps1` makes the installer. It also needs Python and [Inno Setup 6](https://jrsoftware.org/isinfo.php).
- To release, update the version in `Cargo.toml` and `CHANGELOG.md`, then push a `v*` tag. CI makes a draft release.
