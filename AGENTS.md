# AGENTS.md — desarrollo de sal

Compilador del lenguaje **sal** (ownership inferido, CPU/GPU/TPU en el tipo). Dos compiladores conviven:

- **Arranque (bootstrap)** en Rust: `src/`, binario `sal`, lib `sal_compiler`, runtime C en `runtime/`. Clang compila el LLVM IR.
- **Autohospedaje** en sal: `selfhost/`. Valida al arranque; no lo sustituye.

Las guías detalladas por área están en `.cursor/skills/`, con enlaces en `.claude/skills/` (Claude Code) y `.agents/skills/` (Freebuff). Léelas antes de tocar el área correspondiente.

Para medir rendimiento, comparar con Rust y registrar la evolución por característica, usa [sal-benchmarks](.cursor/skills/sal-benchmarks/SKILL.md).

## Autoridad

1. [SPEC.md](SPEC.md) es la gramática y manda sobre todo.
2. [docs/subplans/](docs/subplans/) fija archivos, algoritmo y tests de cada pase (el estado del selfhost está en `07-selfhost.md`).
3. Si SPEC y código divergen, no arregles uno a ojo: avisa al usuario y cierra la divergencia en el mismo cambio.
4. No ampliar la superficie del lenguaje porque un diseño la mencione: lo reservado es `E_PARSE` hasta su fase.
5. Códigos de error cerrados: `E_PARSE`, `E_TYPE`, `E_MOVED`, `E_BORROW`, `E_EFFECT`, `E_PLACE`, `E_SHAPE`, `E_TENSOR_ELEM`, `E_DEVICE`, `E_DEVICE_MISSING`, `E_OOM`, `E_TARGET` (solo destino), `E_INTERNAL` (solo fallos del compilador). `E_BORROW` es un préstamo que se solapa, una referencia que sobrevive a su referente, o un lifetime elidido sin origen. Avisos, que no son errores ni paran la compilación: `W_DEPRECATED` (uso de un item `@deprecated`). No inventes códigos ni eventos de instrumentación.
6. La gramática es recursiva por la izquierda (`1 - 2 - 3` = `(1 - 2) - 3`); prefijos y lambda asocian a la derecha.
7. **Modelo de memoria: el de Rust, más `@arena`.** Un valor con dueño se mueve por defecto; `&T` y `&mut T` prestan (con lifetimes y elisión de Rust); la copia profunda es `x.clone()` explícito; y cada valor se libera al salir de su ámbito con la glue de su tipo (`drop.<Tipo>`). No hay modos `borrow`/`take` inferidos, ni copias implícitas, ni heurísticas de valor «fresco». `@arena` es la única extensión. Si el código o un test dice otra cosa, es una divergencia: se avisa y se cierra (ver [SPEC.md](SPEC.md) «Memoria» y [docs/subplans/13-ownership-rust.md](docs/subplans/13-ownership-rust.md)).

## Estructura

| Ruta | Contenido |
|------|-----------|
| `src/` | Compilador bootstrap (lexer, parser, infer, ownership, effects, device, drops, ir, fuse, llvm, compile, packages…) |
| `runtime/` | Runtime C (`sal_runtime.c`, `kernels.c`, `instrument.c`, `soso/`) |
| `selfhost/` | Compilador escrito en sal (espejo de los pases de `src/`) |
| `std/` | Biblioteca estándar y preludio en sal (`std/prelude.sal`, `std/io`, `http`, `json`, `text`) |
| `standard/` | Linter de estilo `standard`, escrito en sal |
| `ffi/sal-ffi/` | Crate de Rust con los tipos de sal para las `extern fn` (SPEC «Enlace con Rust») |
| `corpus/`, `examples/` | Programas de paridad y ejemplos |
| `tests/` | Tests de Rust; `tests/lang/<área>/*.sal` (conformidad, un subdirectorio por área), `tests/sal/` (tests de `std`) |

Orden de pases (subplan 13): `parse` → `expand_interpolation` → `rename_shadowed` (un nombre por variable, `src/shadow.rs`) → `infer_program` → `attrs` → `check_effects` → `check_borrows` → `check_devices` → `TypedProgram` → `elaborate_drops` → `lower_program` → `fuse_module` → LLVM → Clang. `check_borrows` fija primero los modos y `@frozen` (`check_moves`) y después comprueba los préstamos (`E_BORROW`) y los movimientos (`E_MOVED`, `src/move_flow.rs` / `selfhost/sem/move_flow.sal`, sobre los usos del borrow checker). `elaborate_drops` limpia la bandera de un local en el movimiento mismo y suelta detrás de ella; lo movido en todo camino no se suelta (elisión estática, `exit_live`), y lo movido solo en algunos caminos lo dice `move_flow` (`cond_moved`): no añadas al pase otra fuente de «¿suelto esto?» que no salga de `check_borrows`. No saltes un pase ni compruebes en uno posterior lo que ya tiene dueño.

## Reglas de cambio

- **Todo cambio de memoria se contrasta con Rust**: antes de implementarlo, la regla correspondiente tiene que existir en la SPEC igual que en Rust (mover, préstamo, lifetime, `clone`, glue). Un test de memoria que describa el modelo viejo se migra en el mismo cambio, con el IR o la salida esperados fijados a mano según la SPEC.
- **Todo cambio de lenguaje toca, en el mismo cambio**: la SPEC, el subplan del pase, el pase dueño y los tests que ejercitan lo nuevo. Un test que sigue pasando con el código viejo no cuenta.
- Un diagnóstico nuevo se afirma con su código `E_*` exacto; un programa válido, con el árbol, tipo, IR o ejecución exactos.
- Si la construcción vive en los dos compiladores, el test del arranque no sustituye al del selfhost. Un pase nuevo de `src/<x>.rs` debería tener su `selfhost/<x>.sal`.
- Hueco conocido de conformidad: se marca en la cabecera de `tests/lang/*/*.sal` (`# xfail: motivo` para el arranque, `# selfhost-xfail: motivo` para el selfhost) con motivo concreto. Al arreglarlo, **quita la marca** en el mismo cambio. Antes de afirmar que algo está soportado, mira si su test la lleva (`grep -rl xfail tests/lang`).
- `tests/memory_asan.rs` compila con `sal --sanitize` los programas de `tests/lang/{drops,ownership,collections,structs,enums,strings,methods,generics}` y `tests/memory/` y exige cero informes de ASan/LSan/UBSan. Una fuga conocida se marca `# asan-xfail: motivo` (como `xfail`); al arreglarla, quita la marca. Un cambio de memoria no está hecho hasta pasar este test.
- Los resultados esperados de `tests/lang` se escriben a mano según la SPEC; no se copian de la salida de un compilador.
- No describas el selfhost como equivalente al arranque en lo que el subplan lista como pendiente.
- Los métodos (`method`/`static`/`init`, los de tipos básicos como `s.len()`, `xs.push(v)`, y `List.new[T]()`) están en los dos compiladores: los cubren `tests/lang/methods` y `selfhost_meets_language_conformance`.

## Estilo de fuente `.sal`

- Sangría de espacios (un tabulador es `E_PARSE`), comentarios con `#`, última expresión del bloque es el valor.
- Al programar en sal, prefiere `method` y `static` a las funciones, tanto al definirlos como al llamarlos. Definición: `method T.f()` mejor que `fn f(t: T)` cuando hay receptor, y `static T.f()` mejor que `fn f(...)` cuando no lo hay y `T` es un tipo propio del módulo. Llamada: `s.len()` mejor que `str_len(s)`, `xs.push(v)` mejor que `list_push(xs, v)`, `List.new[Int]()` mejor que `list_new()`. Vale también para `selfhost/`.
- Un struct por fichero, y el nombre del fichero es el del struct en snake_case (`TypeEnv` → `type_env.sal`). En el fichero, el struct con sus `method` y `static` va al principio; las funciones, al final. Agrupa los ficheros en carpetas y subcarpetas por función, con un nombre que diga de qué van.
- Todo `.sal` editado pasa por `standard check`; usa `standard fix` y revisa el diff. Si una práctica se repite y ninguna regla la cubre, amplía `standard` en el mismo cambio (cop + `run_all_cops` + fixtures `_in/_out` + test en `tests/standard.rs`).
- `sal fmt` es idempotente y no aplica las reglas de `standard`.

## Compilar y ejecutar

```bash
cargo build --release          # sal y standard en target/release/
cargo run -- check|fmt|run|build <fichero.sal>
cargo run -- emit ast|ir <fichero.sal>
cargo run -- test              # tests/sal/test_*.sal
cargo run -- selfhost          # stage1 (arranque) y stage2 (stage1 compila selfhost)
cargo run --bin standard -- check|fix <fichero.sal>
```

Flags: `--release`, `--device cpu|gpu|tpu`, `--instrument`, `--sanitize` (ASan+LSan+UBSan; no vale para soso), `--target linux|soso`, `--error-format json`.

`--release` en linux enlaza por LTO completo: módulos y runtime C van como bitcode (`module.lto.o`) y el camino rápido del runtime se inlinea en el programa. `SAL_LTO=0` lo desactiva; tampoco se aplica con `--instrument`, `--sanitize` ni soso.

## Verificar (el test del pase tocado, no la suite entera por costumbre)

| Se tocó | Comando |
|---------|---------|
| Lexer / parser | `cargo test --test frontend --test parse_and_fmt` |
| Tipos, ownership, efectos, lugares | `cargo test --test semantics` |
| Drops | `cargo test --test drops --test memory_asan -- --test-threads=1` |
| IR / fusión | `cargo test --test forward_ir` |
| Runtime / kernels | `cargo test --test kernels --test exec_matmul --test exec_column --test exec_salt` |
| LLVM / enlace | `cargo test --test run_hello` |
| Memoria real (fugas, doble free, uso tras free) | `cargo test --test memory_asan -- --test-threads=1` |
| Instrumentación | `cargo test --test instrument_events --test instrument_leak --test instrument_sal` |
| CLI / módulos / caché / paquetes | `cargo test --test toolchain --test run_hello` |
| Comportamiento del lenguaje | `cargo test --test lang` (+ `selfhost_meets_language_conformance` si el selfhost lo implementa) |
| Builtins mal usados | `cargo test --test builtin_errors` |
| `extern fn`, enlace con Rust (`src/rust_link.rs`, `ffi/`) | `cargo test --test rust_ffi` (+ `tests/lang/ffi` vía `--test lang`) |
| Destino linux/soso | `cargo test --test soso_target --test cli_target --test std_io_linux` |
| `std/` | `cargo run -- test` |
| `standard/` | `cargo test --test standard -- --test-threads=1` |
| `selfhost/`, preludio, `corpus/` | `cargo test --test selfhost_ir -- --test-threads=16` |

Una tarea no está hecha hasta que pasa el test del pase y cubre lo añadido. `cargo test --locked` completo es la puerta de un release.

## Trampas de entorno

- `tests/selfhost_ir.rs` corre en paralelo (`-- --test-threads=16`, unos 12 minutos, marcados por los cuatro tests instrumentados largos): cada test tiene su caché y las ejecuciones de stage1 sobre `selfhost/` se turnan solas. `tests/bins.rs` y `tests/standard.rs` siguen en serie (`-- --test-threads=1`).
- `target/` pesa varios GB y los tests de selfhost dejan temporales; la cuota de disco se llena. Antes de borrar nada en `target/` o `/tmp`, avisa al usuario.
- Sin `--instrument` el binario no lleva sondas, tampoco con `--release`.
- Huecos de liberación cerrados y pendientes: `.cursor/skills/sal-memoria/SKILL.md`; cómo medirlos con ASan/LSan (`sal --sanitize`, `tests/memory_asan.rs`, `# asan-xfail:`): `.cursor/skills/sal-memoria-asan/SKILL.md`.

## CI y Release

- **CI** (`.github/workflows/ci.yml`): en `pull_request` y `push` a `main`, jobs por área en paralelo (`scripts/test-area.sh`, con `--locked`; `selfhost_ir` repartido en `selfhost-*` y `rest` para los tests que ningún área nombra) y un job `gate` que solo exige que todas pasen. El release llama a este mismo workflow (`workflow_call`) como puerta del tag. No clona otros repos: el runtime `soso` está vendorizado en `runtime/soso/` y el formato `.som` se lee en `src/som_export.rs`.
- **Release** (`.github/workflows/release.yml`): al pushear un tag `vX.Y.Z`, o con Actions → Release (`workflow_dispatch`, input `version` = `X.Y.Z`): el dispatch hace bump + commit + tag; el push del tag verifica la versión, corre las áreas de `ci.yml` en paralelo y, si pasan todas, build `--release` y `gh release create` con `sal`/`standard` linux-x86_64 y el paquete `sal-X.Y.Z-linux-x86_64.tar.gz` (`scripts/paquete-linux.sh`), que es el que instala mise. No hay `cargo publish`. Detalle en `.claude/skills/sal-release/SKILL.md`. No toques `std/io/Sal.toml` ni el repo `opencode-sal`.

## Git

Commits y pushes solo cuando el usuario los pida. No incluyas cambios ajenos a la tarea (hay trabajo en curso en `selfhost/`).

## Licencias

- El código original de SAL se licencia bajo `Apache-2.0 WITH LLVM-exception`, salvo indicación contraria.
- Preserva licencias, copyrights y avisos de terceros; no relicencies código ajeno sin autorización.
- Para nuevos archivos propios, usa `SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception` cuando proceda.
- Incluye LICENSE.txt, NOTICE y avisos de terceros aplicables en las distribuciones del compilador, runtime y herramientas. No confundas las obligaciones de una distribución del compilador con las de los ejecutables generados.
