# Arke — version tiroir (BCS)

Version personnelle d'Arke (https://github.com/Koimsurai/Arke, licence AGPL-3.0), basée sur Arke 0.12.3.

Ajout : un mode « tiroir ». Quand le pointeur reste contre le bord gauche de l'écran, dans sa partie basse,
la fenêtre Arke complète apparaît en bas de l'écran (40 % de la hauteur), puis se cache quand le pointeur s'en va.

- Code du tiroir : `crates/app/src/drawer.rs` (+ petits raccords dans `app_windows.rs`, `lib.rs`, `open_request.rs`, `session.rs`).
- Réglages par défaut : `bcs-tiroir/drawer.json`, à copier dans `%APPDATA%\Arke\drawer.json`.
- Compilation : `cargo build -p arke-app --profile release-fast` (exécutable : `target\release-fast\arke.exe`).
