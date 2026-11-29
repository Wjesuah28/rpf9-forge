# Arquitectura de memoria y estado experimental

## Inventario y dependencias

```text
vram-policy
└── vram-reservations
    └── vram-transactions

memory-pool                 (comparación independiente de allocators)
vulkan-memory-lab           (sonda Vulkan y auditor offline)
```

| Parte | Ubicación | Rol y evidencia |
|---|---|---|
| `bin-inspect` | `tools-rust/bin-inspect/` | Parser/inspector binario de solo lectura; también valida contenedores SYN1. |
| `SYN1` | `docs-formats/syn1.md`, `tools-python/generate_syn1.py` | Contenedor sintético propio para pruebas de parsing, no un formato de terceros. |
| `d3d12-pso-probe` | `labs-and-misc/d3d12-pso-probe/` | Probe D3D12 de shaders sintéticos ejecutado bajo Wine/Proton. Su README registra resultados de GPU y deja explícito que no resuelve el breakpoint de un juego. |
| `vram-policy` | `crates/vram-stack/` | Crate Rust Edition 2024 con reglas de presión y admisión. |
| `vram-reservations` | `crates/vram-stack/reservations/` | Crate del workspace que consume `vram-policy` y representa reservas. |
| `vram-transactions` | `crates/vram-stack/transactions/` | Workspace separado que consume `vram-reservations`; aporta IPC y auditoría de transacciones. |
| `memory-pool` | `crates/vram-stack/memory-pool/` | Crate separado con ejecutor y suite que generan trazas CPU sintéticas para comparar estrategias. |
| `vulkan-memory-lab` | `labs-and-misc/vulkan-memory-lab/` | El probe C puede recoger telemetría Vulkan real en modo pilot/full; Python audita esa evidencia offline. `test_pressure.py` comprueba reglas con fixtures sintéticos y no ejecuta el probe. |

Las suites Rust y el test Python ofrecen verificaciones reproducibles de
estados, políticas, reservas, transacciones, presión y auditoría. La CI
`memory-stack` ejecuta fmt, Clippy, tests y builds para los tres crates Rust,
más Ruff y el test focalizado de presión. La CI no sustituye un piloto Vulkan
ni una prueba con un juego.

## Estado verificado: Fases 8.5A y 8.5B

- **8.5A — política y reservas:** existen `vram-policy` y
  `vram-reservations`, con pruebas Rust y una dependencia local explícita entre
  ambos. Los resultados de la lógica de admisión y de sus fixtures deben
  interpretarse como evidencia de software, no como mediciones de FPS.
- **8.5B — transacciones, pools y laboratorio:** están presentes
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

## Hoja de ruta: Fase 8.6

**Objetivo futuro, aún no implementado ni medido:** streaming asíncrono con
varios batches en vuelo. La implementación deberá conservar límites explícitos
de memoria y backpressure, y ordenar las operaciones por dependencias:

1. Alimentar el flujo de forma incremental, sin duplicar entradas grandes.
2. Admitir batches acotados con identidad, reserva y fence propios.
3. No reutilizar ni liberar recursos hasta recibir evidencia de finalización.
4. Mantener drenaje/cancelación fail-closed y reconciliar los cargos al cerrar.
5. Validar primero con trazas y propietarios sintéticos; después, realizar un
   piloto Vulkan controlado antes de cualquier comparación de rendimiento.

La concurrencia, los límites de cola y el tamaño de ventana se deben fijar y
probar explícitamente; no se deben inferir a partir de resultados de un solo
batch ni de fixtures sintéticos.

## Límites operativos

- CachyOS/Linux es el entorno objetivo; respetar 6 GiB de VRAM y no duplicar
  archivos voluminosos.
- No copiar ni modificar assets externos del juego; son solo lectura.
- Las pruebas offline pueden usar fixtures sintéticos. La sonda física debe
  cumplir sus propias precondiciones de alimentación, temperatura y presupuesto.
- Nunca presentar métricas sintéticas como rendimiento de juego ni prometer
  una tasa de cuadros determinada.
