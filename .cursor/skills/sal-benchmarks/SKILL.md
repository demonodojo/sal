---
name: sal-benchmarks
description: >-
  Mide y compara el rendimiento de los ejecutables sal frente a Rust, registra
  tiempos y memoria por característica y detecta regresiones. Usar al evaluar
  velocidad, optimizar compilador o runtime, o consultar el historial de benchmarks.
---

# Benchmarks de sal

El objetivo es igualar o superar Rust con cargas y semánticas equivalentes. La
referencia vigente, el histórico por característica y el plan de optimización
están en [references/history.md](references/history.md).

## Medición CPU comparable

Desde la raíz del repositorio:

```bash
python3 .cursor/skills/sal-benchmarks/scripts/measure.py baseline-$(git rev-parse --short HEAD)
python3 .cursor/skills/sal-benchmarks/scripts/measure.py experimento suite strings --runs 9
```

El script compila el bootstrap actual con Cargo `--release --locked`, recompila
cada gemelo Rust con `rustc -C opt-level=3` y cada sal con `sal build --release`
(LTO por defecto en Linux). Los grupos son `speed`, `suite`, `mem`, `strings`.
Calienta cada binario, alterna el orden Rust/sal, comprueba los resultados, mide
el tiempo de pared de cada ejecución y guarda medianas y muestras en
`target/bench/measure/<etiqueta>/results.json`, junto con `metadata.json` y ambos
binarios. Usa una etiqueta nueva por medición.

## Inventario y scripts existentes

| Script | Cargas | Métricas |
|---|---|---|
| `benches/runtime.sh` | `speed/work` (mezcla entera en bucles anidados) | Tiempo y rango |
| `benches/suite.sh [cargas...]` | `dict_int`, `dict_str`, `fib`, `points`, `scan`, `sieve`, `sort`, `tree` | Tiempo y RSS pico |
| `benches/memory.sh` | `mem/node`, `mem/strings`, `mem/ints` | Tiempo, rango y RSS pico |
| `benches/strings.sh` | `concat2`, `concat_many`, `accumulate`, `accumulate_multi`, `large`, `interp`, `clone`, `slice` | Tiempo, RSS, reservas y bytes vía DHAT |
| `benches/compilers.sh` | Emisión de IR y compilación bootstrap/stage1, caché fría y caliente | Tiempo de compilación |
| `benches/infer_llama.sh` | Prefill/decode tiny frente a llama.cpp con los mismos pesos | Tiempo de inferencia |

`speed/struct_work` mide structs escalares sin heap y está incluido en el
script `measure.py`. `tests/bench_runtime.rs` verifica los resultados de `work`,
`struct_work` y `mem/*`. `tests/bench_framebuffer.rs` verifica `fill_copy.sal`;
`tests/bench_infer.rs` comprueba exportación de pesos y tipos. Estos tests de
Cargo son comprobaciones funcionales.

```bash
BENCH_REBUILD=1 BENCH_RUNS=9 BENCH_LABEL=antes ./benches/suite.sh
BENCH_RUNS=9 BENCH_LABEL=antes BENCH_DHAT=0 ./benches/strings.sh
BENCH_RUNS=9 ./benches/memory.sh
BENCH_RUNS=9 ./benches/runtime.sh
BENCH_COMPARE=antes,despues ./benches/suite.sh
BENCH_COMPARE=antes,despues ./benches/strings.sh
cargo test --test bench_runtime
```

Los scripts de suite y cadenas guardan JSON bajo `target/bench/<suite>/<etiqueta>/`.
Al activar DHAT (`BENCH_DHAT=1`, valor por defecto), Valgrind mide reservas de sal
en una ejecución aparte. `BENCH_REBUILD=1` recompila sal, pero algunos scripts
reutilizan referencias Rust según fecha de archivo. Usa `measure.py` para una
referencia reciente de ambas implementaciones. `compilers.sh` manipula la caché
incremental y crea/borra cachés de prueba. `infer_llama.sh` puede descargar y
compilar dependencias externas; comprueba el entorno antes de ejecutarlos.

## Protocolo y seguimiento

- Mide sin `--instrument` ni `--sanitize`, con la misma máquina, flags y tamaños.
  Ejecuta las pruebas de rendimiento en serie. Registra CPU, versiones, revisión,
  estado del árbol, LTO, características de la carga y número de repeticiones.
- `sal/rust = mediana_sal / mediana_rust`; menor que 1 favorece a sal. Para comparar
  revisiones, usa también tiempos absolutos, rango y muestras. Repite diferencias
  pequeñas y amplía cargas cuyo tiempo esté dominado por crear el proceso.
- Los benchmarks actuales devuelven un checksum de ocho bits. Una coincidencia
  es una comprobación parcial. Para nuevas cargas, usa un resultado completo
  observable y evita que LLVM elimine trabajo de una sola implementación. Revisa
  `black_box`, semántica de overflow, estrategias de hash, tamaños y drops.
- Antes y después de una optimización, mide la carga afectada y las relacionadas.
  Añade una sección fechada al [histórico](references/history.md) con revisión,
  método, tiempos de ambas implementaciones en ms, ratio, RSS si se midió y
  variabilidad. Conserva las secciones anteriores; marca cargas no medidas.
  Guarda los artefactos crudos bajo `target/bench/`; los datos resumidos del
  histórico son versionables. Evita mezclar series de distinta máquina o método.
- Para investigar, usa IR/LLVM, objdump, DHAT o Callgrind. Usa `perf stat/record`
  cuando el entorno permita contadores. Distingue hipótesis de perfil medido.
  Contrasta cambios de memoria con [sal-memoria](../sal-memoria/SKILL.md) y ejecuta
  las verificaciones del pase según [sal-verificar](../sal-verificar/SKILL.md).
