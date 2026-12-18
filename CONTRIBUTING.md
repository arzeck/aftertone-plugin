# Contributing to AfterTone Plugin

Thank you for contributing to `aftertone-plugin`! Please follow these guidelines to keep contributions clean and reviewable.

## Proposing Changes
- For larger architectural changes or new streaming providers, open an issue first to discuss the approach.
- Bug fixes, performance improvements, and documentation updates can be submitted directly as a Pull Request.

## Pull Request Workflow
1. Fork the repository and create a descriptive branch (e.g., `fix/range-cache`, `feat/tray-menu`).
2. Keep pull requests focused on a single change or fix.
3. Run the full test suite before opening a PR:
   ```powershell
   cargo test
   ```
4. Verify a release build compiles without warnings:
   ```powershell
   cargo build --release
   ```

## Development Requirements
- **Rust**: Stable toolchain (`rustup` / `cargo`)
- **yt-dlp**: Available on `PATH` for YouTube fallback resolution
- **Windows SDK / MSVC Build Tools** (for Windows tray and release builds)

## Licensing
`aftertone-plugin` is licensed under the **GNU General Public License v3.0 (GPLv3)**. All contributions must be compatible with GPLv3.
