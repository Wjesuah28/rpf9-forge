# D3D12 Compute Baseline

## Entorno validado

- CachyOS x86_64
- Intel Core i5-10500H
- NVIDIA RTX 3060 Laptop, 6 GiB VRAM
- NVIDIA Driver 580.196.07
- Proton Experimental
- VKD3D-Proton 3.1.0
- DXC 1.9.2609.5

## Resultados experimentales

| Categoria | Resultado |
|---|---:|
| Baseline compute | 20/20 |
| Aritmetica y control de flujo | 4/4 |
| Conversiones FP32/FP16 | 2/2 |
| IR sintetica | 2/2 |
| SSA y PHI ciclicos | 2/2 |
| Total regresiones | 30/30 |
| Comparaciones numericas GPU | 1792/1792 |
| Integridad baseline original | 42/42 |

## Shaders DXIL de gran tamano y sensibilidad a la pila

En pruebas sinteticas con desenrollado explicito (`512`, `1024` y `2048` pasos, `cs_6_6`, validados con `dxv` y ejecutados con `VKD3D_SHADER_CACHE_PATH=0`):

| Caso | DXIL (bytes) | Lineas `.ll` | Etiquetas `; <label>:` | Pila | Estado | Tiempo PSO / proceso |
|---|---:|---:|---:|---|---|---|
| `complexity-512-O0` | 36864 | - | - | 1 MiB (`main`) | PASS | 1.967 s proceso |
| `complexity-512-O3` | 19828 | - | - | 1 MiB (`main`) | PASS | 1.567 s proceso |
| `complexity-1024-O0` | 71916 | - | - | 1 MiB (`main`) | PASS | 2.668 s proceso |
| `complexity-1024-O3` | 36972 | 8292 | 0 | 1 MiB (`main`) | PASS | 2.167 s proceso |
| `complexity-2048-O0` | 141680 | 41076 | 4099 | 1 MiB (`main`) | PASS | 3345.972 ms PSO (4.721-5.423 s proceso) |
| `complexity-2048-O3` | 70764 | 16484 | 0 | 1 MiB (`main`) | FAIL | `stack overflow` tras `PSO_BEGIN` (`0x6ffffff77357`), timeout `124` |

### Barrido de tamano de pila para `complexity-2048-O3`

Instrumentando `complexity-probe` en hilo dedicado (`probe-stack`) sobre el mismo `complexity-2048-O3.dxil` (con `DEVICE_OK` ~811-833 ms y `ROOT_OK` ~0.023 ms):

| Pila | Codigo de salida | `TIMING_PSO_MS` | Resultado |
|---|---:|---:|---|
| 1 MiB | 101 | - | `stack overflow` (`2048 bytes`, `0x6ffffff77357` en `ntdll.dll`) |
| 2 MiB | 0 | 4830.678 ms | `PSO_OK`, `NUMERIC_VALIDATION_PASS` (64/64) |
| 4 MiB | 0 | 3503.826 ms | `PSO_OK`, `NUMERIC_VALIDATION_PASS` (64/64) |
| 8 MiB | 0 | 3510.176 ms | `PSO_OK`, `NUMERIC_VALIDATION_PASS` (64/64) |

### Conclusiones verificadas

- El tamano bruto en bytes del DXIL no explica por si solo el fallo: `complexity-2048-O0` (`141680` bytes, `4099` bloques basicos adicionales) completa con `1 MiB` de pila, mientras que `complexity-2048-O3` (`70764` bytes, cadena SSA recta en un unico bloque basico) desborda `1 MiB` dentro de `CreateComputePipelineState`.
- El consumo de pila observado para `complexity-2048-O3` es acotado y cae en el rango `(1 MiB, 2 MiB]`.

## Alcance y limitaciones

Pruebas realizadas con shaders sinteticos independientes.
No identifican en que funcion interna exacta (`vkd3d-proton`/`dxil-spirv` o compilador del driver NVIDIA) se acumulan los marcos de pila.
No certifican el traductor completo ni la compatibilidad integral del port.
La causa raiz del fallo original en el runtime permanece sin demostrar de forma integral.
