# Arke — drawer mode (BCS)

This personal fork of [Arke](https://github.com/Koimsurai/Arke) is based on Arke 0.12.3 and licensed under AGPL-3.0.

This fork adds drawer mode. When the pointer rests on the lower part of the screen's left edge,
the full Arke window appears at the bottom of the screen, taking up 40% of its height.
The window hides when the pointer moves away.

- Drawer code lives in `crates/app/src/drawer.rs`, with small changes in `app_windows.rs`, `lib.rs`, `open_request.rs`, and `session.rs`.
- For the default settings, copy `bcs-tiroir/drawer.json` to `%APPDATA%\Arke\drawer.json`.
- Run `cargo build -p arke-app --profile release-fast` to build `target\release-fast\arke.exe`.
