# Standalone synthetic PSO probe

Windows PE test program cross-compiled on Linux and executed under Wine/Proton.
It reads three synthetic fixture arguments: root signature, DXIL shader, and 256-byte CPU reference.
`RPF9_PSO_STACK_KIB` requests a worker stack (1024–16384 KiB). `RPF9_EXPECT_VENDOR` optionally requires a hexadecimal DXGI vendor ID.
The entire D3D12 probe executes on the worker. No game assets or generated binaries belong in Git.
## Verified PSO stack experiment — 2026-11-27

Environment:
- CachyOS Linux, Wine from Proton Experimental.
- NVIDIA RTX 3060 Laptop GPU (6 GiB), driver 580.196.07.
- VKD3D-Proton 3.2.0.
- Synthetic DXIL compute shader, SM 6.6, 2048 explicitly unrolled steps.
- Shader size: 70,764 bytes.

| Requested worker stack | Repetitions | Result |
| --- | --- | --- |
| 1024 KiB | 3/3 | STACK_OVERFLOW |
| 2048 KiB | 3/3 | PASS |
| 4096 KiB | 3/3 | PASS |
| 8192 KiB | 3/3 | PASS |

Every passing run completed PSO creation, GPU dispatch,
readback, and numerical validation of 64 uint32 values.

Inputs were unchanged after execution (INPUT_INTEGRITY=PASS).

DXIL SHA-256:
bfdcd948c9369cda258593b1dcad71e9cfa5629ec173dab6b5eb3e98eff53560

The requested stack-size threshold is bounded between 1 and
2 MiB for this specific synthetic shader and environment.

This does not identify the internal cause of stack consumption,
prove a universal minimum stack size, or resolve the original
game initialization breakpoint.

The sweep runner is run_stack_sweep.py. External synthetic
fixtures, generated executables, logs, and caches are not
committed to this repository.
