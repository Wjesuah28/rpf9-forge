# Arquitectura de memoria y estado experimental

## Inventario y dependencias

```text
vram-policy
├── vram-reservations
│   └── vram-transactions
└── pool-retention-refined
    └── physical-retention-decoupled

memory-pool
└── pool-vulkan-adapter
    └── physical-pools
        └── pool-retention-refined
vulkan-memory-lab           (sonda Vulkan y auditor offline)
vulkan-imv                  (vram-policy + vram-reservations + memory-pool + pool-retention-refined)
```

Los nueve crates Rust de la pila VRAM son miembros del único workspace
`crates/vram-stack/` y comparten su `Cargo.lock`.

| Parte | Ubicación | Rol y evidencia |
|---|---|---|
| `bin-inspect` | `tools-rust/bin-inspect/` | Parser/inspector binario de solo lectura; también valida contenedores SYN1. |
| `SYN1` | `docs-formats/syn1.md`, `tools-python/generate_syn1.py` | Contenedor sintético propio para pruebas de parsing, no un formato de terceros. |
| `d3d12-pso-probe` | `labs-and-misc/d3d12-pso-probe/` | Probe D3D12 de shaders sintéticos ejecutado bajo Wine/Proton. Su README registra resultados de GPU y deja explícito que no resuelve el breakpoint de un juego. |
| `vram-policy` | `crates/vram-stack/` | Crate Rust Edition 2024 con reglas de presión y admisión. |
| `vram-reservations` | `crates/vram-stack/reservations/` | Crate del workspace que consume `vram-policy` y representa reservas. |
| `vram-transactions` | `crates/vram-stack/transactions/` | Crate del workspace que consume `vram-reservations`; aporta IPC y auditoría de transacciones. |
| `memory-pool` | `crates/vram-stack/memory-pool/` | Pools y suite de trazas CPU sintéticas para comparar estrategias. |
| `pool-vulkan-adapter` | `crates/vram-stack/pool-vulkan-adapter/` | Adaptador y modelo de colas/fences sobre `memory-pool`; sus tests son sintéticos. |
| `physical-pools` | `crates/vram-stack/physical-pools/` | Protocolo de propietario Vulkan; sus pruebas de ciclo de vida usan modelos CPU, no una GPU. |
| `pool-retention-refined` | `crates/vram-stack/pool-retention-refined/` | Retención refinada y reconciliación basada en muestras sintéticas. |
| `physical-retention-decoupled` | `crates/vram-stack/physical-retention-decoupled/` | Coordinador desacoplado, IPC y recuperación; las pruebas estándar usan fixtures C simulados. |
| `vulkan-imv` | `crates/vram-stack/vulkan-imv/` | Ventana multibatch y propietario Vulkan offscreen con timelines de transferencia y gráficos. |
| `vulkan-memory-lab` | `labs-and-misc/vulkan-memory-lab/` | El probe C puede recoger telemetría Vulkan real en modo pilot/full; Python audita esa evidencia offline. `test_pressure.py` comprueba reglas con fixtures sintéticos y no ejecuta el probe. |

Las suites Rust y el test Python ofrecen verificaciones reproducibles de
estados, políticas, reservas, transacciones, presión y auditoría. La CI
`memory-stack` valida los nueve crates mediante el workspace, además de Ruff y
el test focalizado de presión. Las pruebas de `physical-pools` no requieren
GPU; `physical-retention-decoupled` compila fixtures C simulados sin Vulkan ni
NVML. La prueba que necesita compilar el owner real Vulkan/NVML queda marcada
como ignorada en CI. Cinco pruebas de recuperación requieren expedientes
históricos que no están en este checkout y también quedan marcadas como
ignoradas. `vulkan-imv` verifica la coordinación con un backend en memoria.

## Estado consolidado previo a la IMV Vulkan

La integración de los ocho crates consolida las capas de política, reservas,
transacciones, pools, retención y coordinación desacoplada. Sus suites
verifican el software con cargas sintéticas y fixtures offline.

- **Política y reservas:** existen `vram-policy` y
  `vram-reservations`, con pruebas Rust y una dependencia local explícita entre
  ambos. Los resultados de la lógica de admisión y de sus fixtures deben
  interpretarse como evidencia de software, no como mediciones de FPS.
- **Transacciones, pools y laboratorio:** están presentes
  `vram-transactions`, `memory-pool` y `vulkan-memory-lab`; las herramientas
  separan el replay sintético y las auditorías de una ejecución física
  controlada. Los tests de `test_pressure.py` solo usan datos construidos en
  memoria. Una ejecución `pilot/full` del probe es otra actividad, requiere
  hardware y su evidencia debe conservarse y auditarse por separado.
- **Otras verificaciones:** `bin-inspect` y SYN1 prueban parsing binario con
  fixtures propios. El baseline D3D12 y el PSO probe registran experimentos con
  shaders sintéticos; no acreditan compatibilidad integral con juegos.

Por tanto, el estado reproducible hasta 8.5A/8.5B no implica rendimiento real
en juegos. Las ejecuciones de shader sintético en GPU son una evidencia más
acotada que una carga de juego: no se extrapolan a frametimes ni garantizan
60 FPS. Cualquier afirmación de rendimiento en juego requiere una campaña
separada, con build, entorno, carga, mediciones y límites documentados.

## IMV Vulkan de la Fase 8.6

Rust agrupa las subasignaciones de un frame en un `SUBMIT_FRAME_BATCH`. La
ventana admite hasta dos lotes. Las ocho losas de staging de 4 MiB se reciclan
según la timeline de transferencia, independientemente de las demás losas.
Los buffers se retiran al completar ambas timelines. Los padres lineales
son de 16 MiB para trabajo base y de 4 MiB para P2. Los padres óptimos de
16 MiB alojan los targets de color y profundidad de 1920×1080. Con familias
distintas, el owner emite una pareja de barreras release/acquire por buffer.

La compuerta de admisión exige presupuesto de hasta 500 ms y evidencia de
seguridad vigente. El lector AC se consulta a 1 Hz. La presión elevada o
crítica descarta P2 pendiente y marca para descarte sus resultados en vuelo.
El trabajo despachado conserva sus recursos hasta completar las dos colas.

Desde la raíz, en un host Linux con Vulkan 1.3, `VK_EXT_memory_budget`,
`VK_EXT_pci_bus_info`, `nvidia-smi`, `glslc` y un compilador C23:

```sh
cargo build --manifest-path crates/vram-stack/Cargo.toml --offline --workspace --locked --release
tools-python/.venv/bin/python crates/vram-stack/vulkan-imv/native/run-imv.py --dry-run
tools-python/.venv/bin/python crates/vram-stack/vulkan-imv/native/run-imv.py --paced-60fps --frames 120 --shader-iters 8
```

El lanzador también compila Rust y aloja todos los binarios y SPIR-V de la
sesión en un directorio temporal. El reporte JSON incluye percentiles de
latencia desde el envío del frame hasta observar ambas timelines, picos de
memoria comprometida y retenida, asignaciones y liberaciones Vulkan, y
transferencias de propiedad. La cadencia de `--paced-60fps` limita los envíos.

### Resultados medidos en el host real

En la NVIDIA RTX 3060 Laptop configurada a 75 W, el piloto con Validation
Layers registró 0 VUID y 0 mensajes de sincronización (`SYNC`). También se
ejecutó una carga de 600 frames con `--paced-60fps` y un soak con `--unpaced`.
Estas cifras describen cargas sintéticas offscreen a 1920×1080; no son FPS de
juegos ni permiten inferir rendimiento, frametimes o compatibilidad en juegos.
No se dispone aquí de la duración/número de frames del soak ni de los
percentiles exactos del reporte.

## Límites operativos

- CachyOS/Linux es el entorno objetivo; respetar 6 GiB de VRAM y no duplicar
  archivos voluminosos.
- No copiar ni modificar assets externos del juego; son solo lectura.
- Las pruebas offline pueden usar fixtures sintéticos. La sonda física debe
  cumplir sus propias precondiciones de alimentación, temperatura y presupuesto.
- Nunca presentar métricas sintéticas como rendimiento de juego ni prometer
  una tasa de cuadros determinada.
