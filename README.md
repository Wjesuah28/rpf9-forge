# rpf9-forge-linux

Monorepo Linux (CachyOS / Fish) para herramientas de inspección, parsers,
política de memoria y experimentos controlados de compatibilidad. Los assets
externos del juego son de solo lectura y no se incluyen.

## Inventario

| Componente | Ubicación | Alcance |
|---|---|---|
| `bin-inspect` | `tools-rust/bin-inspect/` | Inspección binaria de solo lectura. |
| `SYN1` | `docs-formats/syn1.md`, `tools-python/generate_syn1.py` | Formato propio de fixtures sintéticos para probar el parser; no representa un formato de juego. |
| `d3d12-pso-probe` | `labs-and-misc/d3d12-pso-probe/` | Sonda D3D12 bajo Wine/Proton con shaders e inputs sintéticos. |
| `vram-policy` | `crates/vram-stack/` | Política de presión, márgenes y admisión de memoria. |
| `vram-reservations` | `crates/vram-stack/reservations/` | Reservas tipadas, dependiente de `vram-policy`. |
| `vram-transactions` | `crates/vram-stack/transactions/` | Coordinación y auditoría de transacciones; depende de `vram-reservations`. |
| `memory-pool` | `crates/vram-stack/memory-pool/` | Comparación de estrategias de asignación mediante trazas CPU sintéticas. |
| `vulkan-memory-lab` | `labs-and-misc/vulkan-memory-lab/` | Sonda Vulkan y auditoría de presión; `test_pressure.py` usa fixtures sintéticos. |

La arquitectura, los límites de evidencia y la hoja de ruta están en
[docs/memory-architecture.md](docs/memory-architecture.md).

## Estado y alcance de resultados

El estado documentado llega a las Fases 8.5A/8.5B: están presentes las capas
de política, reservas, transacciones y memory-pool, junto con suites de pruebas
y herramientas de auditoría. La CI incluye validación Rust y Python para ellas.
Los resultados de trazas, fixtures y modelos son sintéticos y reproducibles;
no equivalen a rendimiento en juegos. El probe D3D12 registra ejecuciones de
GPU para shaders sintéticos, pero no certifica el runtime completo ni el
comportamiento de un juego. No se garantiza 60 FPS.

La Fase 8.6 está planificada para streaming asíncrono multibatch; no se presenta
como implementada ni medida.

## Preparación Python

```fish
cd tools-python
python -m venv .venv
source .venv/bin/activate.fish
python -m pip install -r requirements-dev.txt
cd ..
```

## Validación local en Fish

```fish
for crate in crates/vram-stack crates/vram-stack/transactions crates/vram-stack/memory-pool
    pushd $crate >/dev/null; or exit 1
    cargo fmt --check; or exit 1
    cargo clippy --locked --all-targets -- -D warnings; or exit 1
    cargo test --locked; or exit 1
    cargo build --locked --release; or exit 1
    popd >/dev/null
end

source tools-python/.venv/bin/activate.fish
ruff check labs-and-misc/vulkan-memory-lab \
    crates/vram-stack/transactions/audit.py \
    crates/vram-stack/memory-pool/suite.py
python -m pytest -v labs-and-misc/vulkan-memory-lab/test_pressure.py
```

Las herramientas generales también pueden validarse con:

```fish
fish scripts/fish/check-env.fish
fish scripts/fish/validate-tools.fish
```

La validación de hardware es independiente de estas pruebas. Respeta el límite
de 6 GiB de VRAM; no ejecutes el modo físico sin revisar sus precondiciones y
la documentación de la sonda.

## Otras herramientas

- `scripts/fish/check-env.fish`: verificación del entorno.
- `scripts/fish/validate-tools.fish`: validación de herramientas existentes.
- `labs-and-misc/d3d12-compute-baseline.md`: resultados y límites del baseline
  D3D12 sintético.
