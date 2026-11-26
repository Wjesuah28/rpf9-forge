# Crash 0x80000003 en +0x2237178 (System Init)

## Resumen
- Binario objetivo: `game_scarlett_master.exe` (ImageBase `0x140000000`), ejecutado via `VItoriaBr` en CachyOS / Fish.
- Estado previo al fallo: `imports bound` en `160 hle, 427 host, 0 title, 0 missing`; `dstorage` inicializado con 12 workers; `Game State: System Init`, `Frame: 0`.
- Excepcion: `0x80000003` (`EXCEPTION_BREAKPOINT`, `int3`) en RVA `+0x2237178` (`0x142237178`).

## Cadena de instrucciones observada
1. En `0x14223716c..0x142237178`:
   - `mov ecx, DWORD PTR [rsi+0xc]`
   - `call 0x140006170` (`test ecx, ecx; setne al; ret`)
   - `test al, al` -> `jne 0x142237179` -> si `al == 0`, ejecuta `int3` (`0xcc`) en `0x142237178`.
2. En `0x1422371f0` (helper llamado con `rcx = rsi`):
   - Estructura tipo vector/lista con puntero de datos en `[rsi+0x10]`, capacidad en `[rsi+0x8]` y tamano/conteo en `[rsi+0xc]`.
   - `[rsi+0xc] == 0` indica que el arreglo no recibio elementos antes de la validacion final.
3. Rutas de salto tempranas relevantes:
   - `0x142236f3b`: `cmp QWORD PTR [rsi], 0x0` (`jne 0x14223716c`).
   - `0x142236f73..0x142236f7a`: `call 0x142237480` -> `test al, al` -> `je 0x14223716c` (accede a `gs:0x58` y `0x1455db994`).

## Notas de compatibilidad (VItoriaBr / Loader)
- `victory-loader/src/tls.rs` redirige cargas de TLS static (`mov r64, gs:[0x58]`) hacia thunks cuando el indice TLS asignado no es `0`.
- `victory-loader/src/crash.rs` trata `EXCEPTION_BREAKPOINT` (`0x80000003`) como fatal en su reporte vectored/unhandled.
