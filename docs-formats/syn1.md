# SYN1 — formato sintetico de pruebas

Formato propio e independiente para probar el lector binario. No describe ni
pretende ser compatible con formatos de terceros. Todos los enteros son
unsigned little-endian; los offsets son absolutos desde el inicio del buffer.

## Cabecera (16 bytes)

| Offset | Bytes | Campo | Restriccion |
|---:|---:|---|---|
| 0 | 4 | Magic | ASCII `SYN1` |
| 4 | 2 | Version | 1 |
| 6 | 2 | Flags | 0 |
| 8 | 4 | Numero de registros | 0 a 4096 |
| 12 | 4 | Offset de tabla | 16 |

## Tabla de registros

Cada registro ocupa 8 bytes: un offset u32 y una longitud u32. La tabla
comienza en el byte 16 y termina en `16 + 8 * count` (limite exclusivo).
La tabla completa debe existir en el buffer antes de reservar memoria para
los registros. Cada payload debe tener longitud positiva, comenzar despues
o justo al final de la tabla, y terminar dentro del buffer. Los registros
se ordenan por offset ascendente y no pueden solaparse. Se permiten huecos
y bytes finales sin referenciar; un contenedor sin registros es valido.

El parser devuelve slices prestados, no copias del payload. No abre archivos,
extrae datos ni modifica el buffer. El limite de 4096 registros acota la
asignacion de la tabla de resultados, no el tamano del buffer del llamante.
