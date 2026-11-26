# AGENTS.md — Reglas de ingenieria y Vibe Coding (rpf9-forge)

## 1. Proposito del repositorio
Monorepo nativo de Linux (CachyOS / Fish) para tooling de analisis RPF9/TTPF, codecs de texturas (BCPack), parches y pruebas de compatibilidad/port de Xbox Series en Linux.

## 2. Entorno y hardware
- SO: CachyOS (Arch Linux), shell principal: fish.
- Hardware: Intel Core i5-10500H, NVIDIA RTX 3060 Laptop GPU (6 GB VRAM), 32 GB RAM.
- Restriccion: respetar siempre el limite de 6 GB de VRAM y evitar duplicar archivos masivos en disco.

## 3. Estructura
- tools-rust/: herramientas CLI, parsers y codecs en Rust.
- tools-python/: scripts y utilidades en Python (usar siempre .venv local).
- docs-formats/: notas tecnicas de formatos (RPF9, BCPack, TTPF, shaders, crash logs).
- labs-and-misc/: parches (ej. vkd3d-xcl.patch) y pruebas acotadas de compatibilidad.
- scripts/fish/: automatizacion y lanzadores nativos en Fish.
- configs/: solo plantillas *.example.* sin rutas personales ni secretos.

## 4. Limites estrictos
1. Nunca copiar ni modificar assets externos del juego; son estrictamente solo lectura.
2. Prohibido subir *.rpf, *.xvd, *.dmp, *.log, binarios pesados o caches (target/, .venv/, build.64/).
3. Cero rutas hardcodeadas de Windows o usuario; usar CLI args, variables de entorno o $HOME.
4. Sin reescrituras destructivas ni stubs silenciosos que oculten fallos reales.

## 5. Flujo obligatorio de Vibe Coding
1. Presentar un plan breve antes de editar mas de 2 archivos.
2. Aplicar cambios pequenos y atomicos.
3. Verificar siempre antes de cerrar:
   - Rust: cargo clippy --all-targets -- -D warnings && cargo test
   - Windows cross (si aplica): cargo xwin clippy --target x86_64-pc-windows-msvc -- -D warnings
   - Python: ruff check . && pytest
   - Fish: fish -n scripts/fish/<archivo>.fish
