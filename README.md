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
| `pool-vulkan-adapter` | `crates/vram-stack/pool-vulkan-adapter/` | Adaptador de pools y protocolo de colas/fences validado con modelos sintéticos. |
| `physical-pools` | `crates/vram-stack/physical-pools/` | Protocolo de propietario Vulkan y pruebas offline del ciclo de vida de pools. |
| `pool-retention-refined` | `crates/vram-stack/pool-retention-refined/` | Retención refinada, reconciliación y selección de pools con fixtures CPU. |
| `physical-retention-decoupled` | `crates/vram-stack/physical-retention-decoupled/` | Coordinación desacoplada y auditoría; las suites offline usan propietarios C simulados. |
| `vulkan-imv` | `crates/vram-stack/vulkan-imv/` | Streaming de hasta dos lotes en vuelo con un propietario Vulkan offscreen y pruebas Rust en memoria. |
| `vulkan-memory-lab` | `labs-and-misc/vulkan-memory-lab/` | Sonda Vulkan y auditoría de presión; `test_pressure.py` usa fixtures sintéticos. |

Los nueve crates de memoria forman un único workspace Cargo en
`crates/vram-stack/`, con un lockfile común.

La arquitectura, los límites de evidencia y la hoja de ruta están en
[docs/memory-architecture.md](docs/memory-architecture.md).

## Estado y alcance de resultados

Las suites CPU/offline verifican la política, reservas, retención y
coordinación multibatch. El probe D3D12 registra ejecuciones de shaders
sintéticos. El rendimiento de la IMV física está pendiente de medición.

## IMV Vulkan en Linux

Desde la raíz, ejecuta el lanzador con Rust estable, `glslc`, un compilador
C23, los headers y el loader Vulkan, y `nvidia-smi`. El dispositivo seleccionado
debe admitir Vulkan 1.3, `VK_EXT_memory_budget` y `VK_EXT_pci_bus_info`.

```sh
tools-python/.venv/bin/python crates/vram-stack/vulkan-imv/native/run-imv.py --dry-run
tools-python/.venv/bin/python crates/vram-stack/vulkan-imv/native/run-imv.py --paced-60fps --frames 120 --shader-iters 8
```

El lanzador compila Rust, los shaders y el código C en un directorio temporal.
`--dry-run` muestra los comandos sin cargar Vulkan ni consultar sensores.
Usa `--unpaced` para quitar el límite de cadencia, `--gpu` para elegir la GPU
NVIDIA y `--ac-online` si hay varias entradas de alimentación. El monitor
detiene la admisión si AC deja de estar en línea, la GPU alcanza 85 °C o la
CPU alcanza 95 °C. `--cpu-temp` permite seleccionar el sensor de CPU cuando
el host usa una zona térmica distinta de `thermal_zone2`.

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
set fixtures crates/vram-stack/target/retention-test-fixtures
mkdir -p $fixtures crates/vram-stack/target/retention-tests
cc -std=gnu11 -O2 crates/vram-stack/physical-retention-decoupled/fixtures/mock-owner.c \
    -o $fixtures/mock-owner; or exit 1
cc -std=gnu11 -O2 crates/vram-stack/physical-retention-decoupled/ac-reader.c \
    -o $fixtures/ac-reader; or exit 1
cc -std=gnu11 -O2 -DAC_TEST_IGNORE_TERM \
    crates/vram-stack/physical-retention-decoupled/ac-reader.c \
    -o $fixtures/ac-reader-ignore; or exit 1
cc -std=gnu11 -O2 -DAC_TEST_WRONG_FRAMES \
    crates/vram-stack/physical-retention-decoupled/ac-reader.c \
    -o $fixtures/ac-reader-wrong-frames; or exit 1
cc -std=gnu11 -O2 crates/vram-stack/physical-retention-decoupled/fixtures/ac-extra-fd.c \
    -o $fixtures/ac-reader-extra-fd; or exit 1
set -lx RETENTION_TEST_ROOT "$PWD/crates/vram-stack/target/retention-tests"
set -lx RETENTION_TEST_OWNER "$PWD/$fixtures/mock-owner"

pushd crates/vram-stack >/dev/null
cargo +stable fmt --all -- --check; or exit 1
cargo +stable clippy --workspace --locked --all-targets -- -D warnings; or exit 1
cargo +stable test --workspace --locked; or exit 1
cargo +stable build --workspace --locked --release; or exit 1
popd >/dev/null

source tools-python/.venv/bin/activate.fish
ruff check labs-and-misc/vulkan-memory-lab \
    crates/vram-stack/transactions/audit.py \
    crates/vram-stack/memory-pool/suite.py \
    crates/vram-stack/vulkan-imv/native/run-imv.py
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
