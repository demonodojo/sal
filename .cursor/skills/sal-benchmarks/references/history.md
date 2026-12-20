# Histórico de rendimiento y plan de optimización

## 2026-12-20 · 0d57967

Intel Core Ultra 7 255HX, Linux 7.0.0-48-generic x86_64, governor powersave,
Rust 1.97.0 y Clang 21.1.8. Árbol limpio al medir; sal v0.9.0 bootstrap
--release con LTO por defecto, Rust -C opt-level=3, sin sondas. Se reconstruyeron
ambos gemelos, con calentamiento y nueve ejecuciones alternadas por carga.
Tiempo de pared (ms), mediana; rango de muestras entre corchetes. La medición
incluye el arranque del proceso. Coincidieron los códigos de salida de las 21 cargas.

| Carga | Característica | Rust ms [min–max] | sal ms [min–max] | sal/Rust |
|---|---|---:|---:|---:|
| `speed-struct_work` | Struct por valor sin heap | 279.13 [275.94–281.25] | 278.06 [274.69–280.42] | 1.00 |
| `speed-work` | Aritmética entera | 66.15 [64.76–68.09] | 65.79 [64.58–68.20] | 0.99 |
| `suite-dict_int` | Dict de enteros | 98.89 [94.74–102.06] | 107.15 [103.66–108.84] | 1.08 |
| `suite-dict_str` | Dict de cadenas | 38.92 [37.09–47.31] | 46.30 [43.97–47.42] | 1.19 |
| `suite-fib` | Recursión escalar | 4.45 [4.31–4.57] | 4.33 [4.22–4.55] | 0.97 |
| `suite-points` | List de structs y métodos | 3.52 [3.44–3.96] | 4.03 [3.97–4.52] | 1.14 |
| `suite-scan` | Lectura de bytes | 13.25 [12.99–14.09] | 14.67 [14.41–15.11] | 1.11 |
| `suite-sieve` | List de Bool | 27.47 [26.54–28.13] | 28.25 [27.64–29.30] | 1.03 |
| `suite-sort` | Quicksort List[Int] | 125.26 [122.04–127.04] | 130.59 [129.16–133.66] | 1.04 |
| `suite-tree` | Enum recursivo y drops | 59.99 [57.14–62.18] | 36.11 [35.87–37.34] | 0.60 |
| `mem-ints` | List[Int], push/get | 13.90 [13.17–14.61] | 14.79 [14.45–16.01] | 1.06 |
| `mem-node` | List de structs con String | 39.89 [37.98–41.63] | 42.98 [41.30–43.74] | 1.08 |
| `mem-strings` | List[String], clone profundo | 21.62 [20.63–22.30] | 22.64 [21.37–23.03] | 1.05 |
| `strings-accumulate` | Acumulación simple | 1.85 [1.73–2.27] | 3.85 [3.68–4.47] | 2.08 |
| `strings-accumulate_multi` | Acumulación múltiple | 2.24 [2.03–2.61] | 3.88 [3.76–4.15] | 1.73 |
| `strings-clone` | Clone de String | 21.61 [21.55–22.14] | 12.33 [11.88–12.78] | 0.57 |
| `strings-concat2` | Concatenación de dos partes | 46.72 [42.01–47.73] | 10.11 [9.91–10.22] | 0.22 |
| `strings-concat_many` | Concatenación de ocho partes | 17.06 [16.74–17.61] | 5.93 [5.74–6.22] | 0.35 |
| `strings-interp` | Interpolación | 39.17 [37.23–39.90] | 6.89 [6.82–7.18] | 0.18 |
| `strings-large` | Concatenación 16 KiB | 6.67 [6.45–6.79] | 6.53 [6.27–7.01] | 0.98 |
| `strings-slice` | Copia de tramo | 9.37 [9.14–9.78] | 8.40 [7.90–9.46] | 0.90 |

Muestras crudas locales en `target/bench/perf-0d57967/results.json`. El script
`measure.py` reproduce este método y registra metadatos de futuras mediciones.
Una segunda medición con los scripts existentes (7 ejecuciones) confirmó el
perfil general y midió RSS. En dev/CI no se debe asumir una relación exacta.

| Carga | Rust RSS MiB | sal RSS MiB |
|---|---:|---:|
| `suite-dict_int` | 53.2 | 52.8 |
| `suite-dict_str` | 3.0 | 2.3 |
| `suite-fib` | 2.0 | 1.8 |
| `suite-points` | 5.3 | 4.9 |
| `suite-scan` | 7.1 | 7.0 |
| `suite-sieve` | 11.7 | 11.3 |
| `suite-sort` | 17.5 | 17.1 |
| `suite-tree` | 6.1 | 6.8 |
| `strings-concat2` | 2.1 | 1.8 |
| `strings-concat_many` | 2.2 | 1.9 |
| `strings-accumulate` | 6.0 | 5.6 |
| `strings-accumulate_multi` | 7.2 | 6.7 |
| `strings-large` | 2.1 | 1.9 |
| `strings-interp` | 2.0 | 1.8 |
| `strings-clone` | 2.2 | 1.9 |
| `strings-slice` | 2.2 | 1.8 |
| `mem-node` | 63.2 | 62.7 |
| `mem-strings` | 34.0 | 33.8 |
| `mem-ints` | 40.3 | 40.1 |

RSS de memoria medido con `memory.sh`. DHAT se omitió en esta sesión. El
histórico de reservas anterior se encuentra en `docs/subplans/immutable-strings.md`.
No se midieron GPU/TPU, framebuffer, inferencia ni tiempo de compilación.

## Plan priorizado

| Prioridad | Área | Investigación y cambio candidato | Criterio de éxito |
|---|---|---|---|
| P0 | Calidad de medición | Mejorar checksums de los gemelos y hacer que el resultado completo sea observable. Alinear `black_box` de Rust y sal. Revisar variantes Rust con capacidad inicial y concatenación de una sola reserva. | Mismo resultado completo, mismas operaciones, cargas estables con repetición. |
| P1 | Acumulación de cadenas (2.08× y 1.73×) | Perfilar `sal_str_append` y `sal_str_append_n` en `runtime/sal_runtime.c`. Revisar carga de longitud/capacidad, comprobación de alias, copia de piezas pequeñas e invariantes de bucle. Especializar el camino de acumulador privado si los préstamos permiten demostrar ausencia de solapamiento. | Reducir ambas ratios a ≤1.05 sin aumentar reservas ni romper self-append, arena o drops. |
| P2 | Dict (1.19× cadenas, 1.08× enteros) | Medir hash, probing, crecimiento, conversión `Int.to_str` y liberación de claves. `sal_dict_get` construye `Some` mediante `sal_enum_new`; estudiar eliminación de caja cuando un `match` consume un escalar, comprobar si LTO ya la elimina. | ≤1.05 en ambas cargas, sin empeorar RSS ni cambiar propiedad de claves/valores. |
| P3 | List de structs, sort, sieve y memoria (1.03–1.14×) | Examinar IR/asm de `emit_known_list_set`, `emit_inline_list_get` y el crecimiento de listas. Medir checks, recarga de cabecera y vectorización; usar hechos de no alias y rango válidos para LLVM. | ≤1.05 para cada carga y RSS comparable, manteniendo checks de límites y glue. |
| P4 | Scan (1.11×) | Separar construcción de cadena y recorrido. Revisar vectorización en `sal_str_char` (ya inlineado en `src/llvm.rs`), anchura SIMD y reducción. Comparar opciones de CPU equivalentes en los dos compiladores. | ≤1.05 en el recorrido y la carga completa. |
| P5 | Ampliación | Añadir pares para JSON, bytes, mapas grandes, hilos y kernels tensoriales CPU. Medir GPU/TPU y compilación/autohospedaje por separado. | Nueva referencia reproducible por área con resultados observables. |

Los puntos P1–P4 son hipótesis con ubicaciones de código comprobadas, pendientes
de perfilado. La implementación actual de árboles aventaja a Rust en esta carga
(0.60×), al igual que concatenación e interpolación. Las ventajas de cadenas
requieren revisar la asimetría de `black_box` y el algoritmo de concatenación
(Rust usa clone + append y sal fusiona partes). No extrapolar a cargas externas.

El objetivo final es ratio ≤1 en cargas comparables y evitar regresiones en las
que ya están por delante. El umbral 1.05 es una primera meta de reducción de
brecha y exige repetir mediciones cercanas al ruido. Conservar la SPEC y
verificar los pases afectados, incluida memoria ASan/LSan/UBSan si procede.

## 2026-12-20 · Reservas de String sobre 0d57967

Intel Core Ultra 7 255HX, Linux x86_64, Clang 21.1.8, Rust 1.97.0.
Árbol con AGENTS.md y la guía de benchmarks locales. Cambio en el runtime C
para reservar el tamaño exacto cuando malloc garantiza alineación de 16 bytes,
copiar listas de cadenas con una reserva del vector y convertir enteros por pares.
measure.py con strings y mem, sal --release con LTO y rustc -C opt-level=3.
Nueve ejecuciones alternadas tras calentamiento, mediana en ms [mín–máx].
Códigos de salida coincidentes (8 bits). Sin medir speed ni suite.

| Carga | sal antes | Rust antes | Ratio antes | sal después | Rust después | Ratio después |
|---|---:|---:|---:|---:|---:|---:|
| strings-accumulate | 4.24 [3.98–4.80] | 2.01 [1.73–2.22] | 2.11 | 3.40 [3.25–3.98] | 1.85 [1.72–2.32] | 1.83 |
| strings-accumulate_multi | 4.01 [3.74–4.25] | 2.29 [2.00–2.48] | 1.75 | 3.79 [3.69–4.20] | 2.15 [2.08–2.39] | 1.76 |
| strings-clone | 12.21 [11.88–12.74] | 21.60 [21.32–22.03] | 0.57 | 10.91 [10.53–11.35] | 21.56 [21.45–21.93] | 0.51 |
| strings-concat2 | 9.98 [9.73–10.40] | 45.51 [43.47–48.20] | 0.22 | 9.08 [8.96–9.52] | 43.88 [41.80–46.04] | 0.21 |
| strings-concat_many | 6.10 [5.88–6.46] | 16.87 [16.77–17.44] | 0.36 | 5.72 [5.57–6.05] | 16.81 [16.73–17.51] | 0.34 |
| strings-interp | 6.70 [6.53–6.88] | 38.64 [38.30–41.20] | 0.17 | 5.96 [5.90–6.37] | 39.30 [37.60–42.09] | 0.15 |
| strings-large | 6.34 [6.23–11.39] | 6.60 [6.44–6.79] | 0.96 | 6.34 [6.19–6.43] | 6.59 [6.45–6.67] | 0.96 |
| strings-slice | 8.32 [8.04–9.11] | 9.15 [9.06–9.32] | 0.91 | 1.97 [1.87–2.05] | 9.30 [9.23–9.60] | 0.21 |
| mem-ints | 13.63 [13.43–14.23] | 12.86 [12.29–13.36] | 1.06 | 15.57 [14.45–16.42] | 14.65 [13.91–15.25] | 1.06 |
| mem-node | 41.53 [39.58–45.41] | 39.37 [38.42–42.59] | 1.05 | 36.53 [33.98–38.96] | 40.02 [38.72–42.26] | 0.91 |
| mem-strings | 22.18 [21.48–23.03] | 21.54 [20.78–21.82] | 1.03 | 18.27 [17.61–19.12] | 21.77 [21.45–22.01] | 0.84 |

Segunda serie con los mismos binarios, rotando el orden de las tres versiones
durante 15 rondas tras calentamiento. Tiempo de pared con arranque incluido y
mediana del RSS pico en KiB (wait4). El proceso lanzador fija un suelo de 13 052 KiB en las cargas pequeñas. Datos en target/bench/measure/cadenas-malloc/interleaved.json.

| Carga | sal antes | sal después | Rust | sal/Rust después | RSS antes / después / Rust |
|---|---:|---:|---:|---:|---:|
| mem-strings | 22.38 [21.84–22.78] | 18.27 [17.13–18.60] | 21.45 [20.47–22.31] | 0.85 | 34504 / 25204 / 34852 |
| mem-node | 43.76 [42.80–44.74] | 36.55 [34.44–37.52] | 41.17 [39.97–43.09] | 0.89 | 64264 / 48592 / 64616 |
| mem-ints | 15.06 [13.96–16.77] | 15.35 [13.36–16.34] | 14.47 [13.36–16.22] | 1.06 | 40904 / 40884 / 41252 |
| strings-accumulate | 4.01 [3.75–4.21] | 3.49 [3.31–3.97] | 1.88 [1.81–2.10] | 1.86 | 13052 / 13052 / 13052 |
| strings-accumulate_multi | 3.83 [3.70–4.28] | 3.75 [3.58–4.21] | 2.08 [1.98–2.57] | 1.80 | 13052 / 13052 / 13052 |

mem-strings construye, clona, recorre y libera 300 000 cadenas. mem-node
construye y libera un millón de registros con nombre. Los dos acumuladores
siguen por encima de Rust. En strings-slice el ensamblador de sal ya omite
la reserva dentro del bucle. Rust usa black_box y sal solo observa la longitud,
lo que limita la comparación de las operaciones aisladas.

## 2026-12-20 · Acumuladores con piezas invariantes sobre 0d57967

Intel Core Ultra 7 255HX, Linux x86_64, Clang 21.1.8 y Rust 1.97.0.
Sobre el árbol de la medición anterior (cadenas-malloc), el emisor LLVM
reconoce un while con contador de paso uno y concatenación de piezas fijas.
El runtime calcula el tamaño, reserva como máximo una vez y repite bloques
completos. El patrón con una pieza genera 4 MB y el de dos genera 5 MB.
La versión intermedia cadenas-repeat duplicaba todo el sufijo y tardó
1,64 y 1,69 ms respectivamente (9 muestras).

measure.py strings, calentamiento y 15 ejecuciones alternadas de sal --release
con LTO y rustc -C opt-level=3. Mediana en ms [mín–máx], incluido el arranque.
Coincidieron los códigos de salida de 8 bits. Sin medir speed, suite ni mem.

| Carga | sal antes | Rust antes | Ratio antes | sal después | Rust después | Ratio después |
|---|---:|---:|---:|---:|---:|---:|
| strings-accumulate | 3.40 [3.25–3.98] | 1.85 [1.72–2.32] | 1.83 | 1.45 [1.23–1.96] | 1.85 [1.70–2.27] | 0.78 |
| strings-accumulate_multi | 3.79 [3.69–4.20] | 2.15 [2.08–2.39] | 1.76 | 1.59 [1.47–2.12] | 1.98 [1.81–2.51] | 0.80 |
| strings-clone | 10.91 [10.53–11.35] | 21.56 [21.45–21.93] | 0.51 | 11.00 [10.25–11.28] | 21.55 [21.37–27.96] | 0.51 |
| strings-concat2 | 9.08 [8.96–9.52] | 43.88 [41.80–46.04] | 0.21 | 9.05 [8.94–9.41] | 43.71 [41.33–49.06] | 0.21 |
| strings-concat_many | 5.72 [5.57–6.05] | 16.81 [16.73–17.51] | 0.34 | 5.72 [5.58–5.95] | 16.86 [16.70–17.18] | 0.34 |
| strings-interp | 5.96 [5.90–6.37] | 39.30 [37.60–42.09] | 0.15 | 6.26 [6.03–6.77] | 39.75 [38.54–40.74] | 0.16 |
| strings-large | 6.34 [6.19–6.43] | 6.59 [6.45–6.67] | 0.96 | 6.52 [6.31–6.69] | 6.74 [6.65–6.88] | 0.97 |
| strings-slice | 1.97 [1.87–2.05] | 9.30 [9.23–9.60] | 0.21 | 1.79 [1.70–1.83] | 9.14 [9.06–9.36] | 0.20 |

Confirmación en 45 rondas tras calentamiento, rotando los tres binarios.
Datos en target/bench/measure/cadenas-bloques/interleaved.json.
El RSS pico de wait4 incluye el proceso lanzador y no permite distinguir
el uso de memoria de estas cargas pequeñas.

| Carga | sal antes | sal después | Rust | sal/Rust después |
|---|---:|---:|---:|---:|
| strings-accumulate | 3.43 [3.22–3.91] | 1.39 [1.28–1.75] | 1.83 [1.67–2.31] | 0.76 |
| strings-accumulate_multi | 3.72 [3.51–4.51] | 1.64 [1.48–2.17] | 2.05 [1.83–3.25] | 0.80 |

Rust usa black_box en el resultado final. En los dos acumuladores de sal
se verificaron las copias con objdump. Las pruebas de runtime y LLVM
comprueban el contenido. Los bucles con piezas variables o efectos adicionales
quedan fuera de esta optimización.
