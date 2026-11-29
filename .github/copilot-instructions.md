# Instrucciones de Copilot / Copilot instructions

- **Entorno / Environment:** Linux CachyOS (Arch); usa / use Fish para / for scripts under `scripts/fish/`; valida / validate with `fish -n`.
- **Rust:** Edition 2024; crates de memoria / memory crates must declare `#![forbid(unsafe_code)]`. Ejecuta / Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` y / and `cargo build --locked --release`. Para Windows cross-builds / For applicable Windows cross-builds: `cargo xwin clippy --target x86_64-pc-windows-msvc -- -D warnings`.
- **Python:** Usa / Use el / the repository-local `.venv`; ejecuta / run Ruff (`ruff check`) y / and pytest desde ese entorno / from that environment.
- **Seguridad / Safety:** Assets externos del juego son solo lectura / External game assets are read-only: never copy or modify them. No uses rutas absolutas codificadas / Do not hardcode absolute or personal paths; use CLI arguments, environment variables or `$HOME`. Mantén `configs/` solo con plantillas `*.example.*` / Keep `configs/` to `*.example.*` templates.
- **Artefactos / Artifacts:** No añadas / Never add heavy binaries, logs or caches. No subas / Do not commit `*.rpf`, `*.xvd`, `*.dmp`, `target/`, `.venv/` or `build.64/`. Respeta el límite de 6 GB de VRAM / Respect the 6 GB VRAM limit.
