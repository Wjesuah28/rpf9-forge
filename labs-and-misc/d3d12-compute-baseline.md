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

## Alcance y limitaciones

Pruebas realizadas con shaders sinteticos independientes.
No certifican el traductor completo ni la compatibilidad integral del port.
La causa raiz del fallo original permanece sin determinar.
