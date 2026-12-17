---
name: sal-autohospedaje
description: >-
  Mantiene el compilador escrito en sal (selfhost/), el preludio y el corpus
  de las tres cadenas con IR idéntica. Usar al editar selfhost/ (lexer, parser,
  infer, ownership, effects, device, attrs, fuse, tensorops, emit, qualify,
  modules), std/prelude.sal, corpus/, o tests/selfhost_ir.rs, o al hablar de
  stage1, stage2, paridad con el arranque o autohospedaje.
---

# Autohospedaje

`selfhost/` es el mismo lenguaje, no un dialecto ni un programa que devuelve 0. Lee fuente, construye el AST de la gramática recursiva por la izquierda, tipa, posee, baja a la misma IR y emite código.

## Estado (no está completo)

La fuente de verdad del estado es la tabla «Estado» de [docs/subplans/07-selfhost.md](../../../docs/subplans/07-selfhost.md); léela antes de afirmar qué cubre el selfhost. Resumen a fecha de esta skill:

- **Hay** lexer, parser (incl. `match`, `enum`, `frame`, lambda, `try`, atributos), efectos, dispositivos, ownership, inferencia parcial, IR (`fuse.sal` con `fused.sal`, `frc.sal`, `desc.sal`, más `tensorops.sal`, `tshape.sal`) y calificadores/módulos.
- **El backend (`emit.sal`, texto en `irtext.sal`, C en `tcstate.sal` / `cenv.sal` / `cbuiltin.sal` / `cir.sal`) emite IR de texto y C**, no LLVM ni objeto propio. Dos caminos a C: desde el AST (escalares, strings, structs, bytes, `syscall`) y, para funciones con tensores, desde la IR (`cir_*`). La cola de campos de struct en C (`emit_c_struct_scope_frees`) debe coincidir con `fuse.sal` / `frc.sal`. Tensores: región fusionada libera con el camino IR/`sal_place_free`; literal `tensor` escalar sigue [sal-memoria](../sal-memoria/SKILL.md).
- **`infer.sal` modela escalares y las formas de tensor**: `matmul`, `transpose`, `reshape`, `softmax`, `attention`, `qmatmul`, `reduce` y `rms_norm` comprueban elemento, rango, dimensión interior y lugar con el mismo código que el arranque (`selfhost_tensor_diagnostics_carry_the_bootstrap_code`). Genéricos, enums y builtins con firma siguen pendientes (punto 1 de «Pendiente» en el subplan).
- Los pases se aplican solo al compilar (`-o`); `emit ir` no comprueba. Los tipos del AST siguen siendo texto.
- Los métodos de tipos básicos (`x.sqrt()`, `xs.push(v)`) y `Tipo.nuevo[T]()` están en los dos compiladores.
- Los structs se pasan como puntero a slots `int64_t`; `p.x = v` copia antes de escribir para conservar la semántica de valor.
- Desde el 2026-11-24 ningún test de `tests/lang` lleva `# selfhost-xfail:`: un hueco nuevo del selfhost se marca y se cierra como dice [sal-conformidad](../sal-conformidad/SKILL.md).

No describas el selfhost como equivalente al arranque en lo que el subplan lista como pendiente.

## Cortes

`selfhost/front/lexer.sal` devuelve `Toks` (listas paralelas de tipo, texto y valor) y `selfhost/front/parser.sal` lleva su estado en el struct `Parser` y construye el AST tipado (`Expr`/`TBlock`/`TStmt`/`TFn`/`TProgram`, `ast/tast.sal`). Lo que aún guarda asas `Int` (punteros a vec, mapa o texto) está inventariado en «Residual de asas» del subplan 07; ver «Migración de asas» más abajo. Los módulos de `selfhost/` siguen los cortes del arranque: lexer, parser, tipos, ownership, efectos, lugares, IR, fusión, emisión. `1 - 2 - 3` tiene el mismo árbol que en `src/parser.rs`. **`selfhost/ir/drops.sal`** espeja **`src/drops.rs`** (`fresh_kind`, `OWNED_FNS`, `discard_kind`, `hard_move`, `box_shell`, `dr_transfers_box`, `struct_free_box`, `ArgMove` vía `mov` 1/2/3 en `dr_call_args`, …); **`selfhost/ir/frc.sal`** guarda `FRC` con sus métodos y la cola IR (`drop_fields`, `fr_*`, `strings_moved`, `container_tainted`); **`selfhost/ir/desc.sal`** el descriptor (`drop_field_fn`, enums y **`List[P]`** struct describible); **`selfhost/ir/fuse.sal`** la baja (`emit_struct_drops`, `lower_fn`); **`selfhost/emit/emit.sal`** la misma cola en C (`emit` importa `fuse`, `frc` y `desc`). `elaborate_drops` + `lower_fn` aplican el pase antes de bajar. Criterio y huecos abiertos: [sal-memoria](../sal-memoria/SKILL.md). En **`selfhost/ir/fused.sal`**, `FO_COLUMN` y `collect_fused_binary` reflejan `FusedOp::ColumnBin` del arranque.

El pase IR **`finish_module_box_shell_drops`** (caja tras `list_get` + llamada escalarizada) vive en el arranque (`src/fuse.rs` / `src/ir.rs`). Al **compilar** el árbol `selfhost/`, el arranque desactiva ese pase por módulo para evitar LLVM inválido en bucles del compilador; la paridad IR de programas de usuario que usan caja se mide con `sal emit ir` / `parity` sobre esos ficheros, no asumiendo que stage1 reproduzca cada `sal_struct_free_box` del bootstrap en fuentes del propio selfhost.

Los `.sal` viven por pase: `front/` (`lexer`, `parser`, `loops`, `for_loops`, `inline_for`, `threads`, `drop_call`, `reflect/`), `ast/` (`tast`, `tytext`, `ttypes`, `tygeneric`, `thash`, `tshape`, `tir`), `sem/` (`infer`, `ownership`, `borrowck`, `effects`, `device`, `attrs`, `checks`, `consteval`, `deprecation`, `methods`, `protocols`, `specialize`, `lambda_specialize`, `struct_mono`, `provided_copy`, `mono_ctx`), `ir/` (`ir`, `fuse`, `fused`, `frc`, `desc`, `tensorops`, `drops`, `stradd`, `local_cells`, `lam`, `extern_fns`), `emit/` (`emit`, `irtext`, `tcstate`, `lit_pool`, `shadow`, `cenv`, `cbuiltin`, `cextern`, `cir`), `pkg/` (`modules`, `qualify`, `cache`, `str_path`, `result`, `rust_link`, `dep_bases`, `module_externs`). `main.sal` y `models.sal` se quedan en `selfhost/`. Un import del mismo directorio sigue siendo `import nombre`; entre carpetas es una ruta relativa (`import "../ast/tast.sal"`), y el calificador implícito sigue siendo el último segmento. Un pase nuevo del arranque en `src/<x>.rs` debería tener su `selfhost/<pase>/<x>.sal`; atributos (`src/attrs.rs` ↔ `selfhost/sem/attrs.sal`), calificadores (`src/qualify.rs` ↔ `selfhost/pkg/qualify.sal`) y dispositivos (`src/device.rs` ↔ `selfhost/sem/device.sal`) ya son pares.

En el parser, `parse_if` coincide con `src/parser.rs`: acumula `elsif` con `parse_elsif_arms` mientras `p_peek` sea `TK_ELSIF()`, y `else` solo si después es `TK_ELSE()`; si no, `ex_if(..., else_b = 0, arms)` y el resto del pipeline ya trata el bloque `0` como vacío. La bajada anida cada `elsif` como un `if` en la rama else.

Las primitivas de tensor no se reimplementan en sal. Se llaman y el runtime del arranque las resuelve.

`std/prelude.sal` define `Option`, `Result` y las firmas de `List`, `map`, `reduce`, `matmul`, `softmax`, `reshape`, `transpose`, `relu`, `load` y `print`. `load` se escribe `load[F32, 4, 4](path)`. La E/S del compilador vive en `std/io/`. En un proyecto externo esa copia está en `sal_modules/io/` y el import es `import "io/io.sal"`.

**Imports y paquetes (`selfhost/pkg/modules.sal`)**: debe coincidir con `src/modules.rs` y `src/packages.rs`. Escanea `sal_modules/` del proyecto, `Sal.toml` (`path` y nombre de dependencia) y `Sal.lock` (`name` + `version` → `$SAL_PACKAGES` o `~/.sal/packages`). No invoca git ni red; `sal fetch` materializa la caché antes de compilar con stage1/stage2. Tras cambiar la resolución, `cargo test --test selfhost_ir selfhost_resolves_git` y los tests `fetch_*` de `toolchain`.

## Corpus

`corpus/` cubre, como mínimo: un movimiento legal, efectos declarados, un `to` explícito, un `forward` del que se mira `peak_bytes`, un `load` de `.salt`, **`corpus/column_ops.sal`** (operadores columnares en `on`, región `ColumnBin`) y un programa pensado para `--instrument`.

## Tres cadenas

```text
bootstrap Rust  → compila selfhost/  → stage1
stage1          → compila selfhost/  → stage2
bootstrap, stage1 y stage2 compilan cada fichero de corpus/
```

La IR normalizada de cada programa del corpus es idéntica en las tres. Normalizar quita nombres frescos que no sean estructurales y deja operaciones, lugares, `fused` y `peak_bytes`.

Stage1 sale de compilar `selfhost/` con el arranque. Stage2 sale de compilar `selfhost/` con stage1. Ninguno reimprime la IR del otro.

`selfhost/` compilado con `--instrument` termina sin `LEAK`, `OOB`, `USE_AFTER_FREE`, `DOUBLE_FREE`, `BAD_PLACE`, `NAN` ni `INF`. Compilar no exige GPU ni TPU.

## Pruebas que miden la paridad

En `tests/selfhost_ir.rs`:

| Test | Qué fija |
|------|----------|
| `selfhost_ir_matches_bootstrap_on_parity_files` | La IR del selfhost coincide con la del arranque en todo `.sal` del repo que el arranque baja (incluido `selfhost/`) |
| `selfhost_binaries_behave_like_bootstrap_binaries` | Mismo código de salida y stdout en ejemplos y corpus (salvo `examples/infer/tiny_*`, que imprimen tiempos) |
| `selfhost_meets_language_conformance` | Cumple `tests/lang/**/*.sal`; salta los que llevan `# xfail:` o `# selfhost-xfail:` |
| `selfhost_matches_bootstrap_on_every_repo_program` | Compara ambos compiladores en `examples/`, `corpus/`, `tests/`, `std/`, `benches/` |
| `selfhost_resolves_git_package_import`, `selfhost_import_*`, `selfhost_instrumented_clean_on_hello`, `selfhost_model_package_tests_exit_zero` | Módulos, paquetes, instrumentación, modelos |

Al diagnosticar `assertion left == right` de paridad: `left` es el **arranque** y `right` el selfhost (`assert_eq!(boot, got, …)`); el bucle de `PARITY_FILES` para en el primer fichero que difiere, así que un fallo anterior oculta los siguientes. Para ver la IR del selfhost sin el test: `SAL_SELFHOST_CACHE=<dir> SAL_PROJECT_ROOT=$PWD target/sal-out/selfhost-stage1 f.sal` (el binario lo deja `selfhost_ir`), y compáralo con `target/release/sal emit ir f.sal`. Un cambio en `src/drops.rs` casi siempre pide su espejo en `selfhost/ir/drops.sal`; las reglas que dependen de tipos por expresión (p. ej. escalar copiado) no se pueden espejar ahí. Con el árbol sucio, `git stash -- <ficheros>` para comparar con HEAD **debe terminar con `git stash pop`**: si matas el comando a medias, los ficheros quedan apartados.

Para localizar una divergencia de IR antes de abrir el test: `cargo run -- parity <fichero.sal>` (con `sal selfhost` ejecutado antes) imprime la primera línea que difiere entre el arranque y `target/sal-out/selfhost-stage2`. Acepta `--selfhost <bin>` para otro binario.

Un hueco que solo es del selfhost se marca en el `.sal` de `tests/lang/` con `# selfhost-xfail: motivo`; ver [sal-conformidad](../sal-conformidad/SKILL.md). Quitar el hueco al arreglarlo.

## Cierre

`tests/selfhost_ir.rs` compara las tres IR y falla si una difiere. No marcar el criterio como cumplido con un stub.

Cada ampliación del lenguaje que este compilador implementa lleva tests de ese funcionamiento en el mismo cambio. El corpus o un test del pase tiene que ejercitar la construcción nueva; coincidir la IR de programas que no la usan no cuenta como prueba.

`selfhost/` también pasa por `standard check` / `fix`. Esa limpieza no sustituye el test de IR. Si una práctica del compilador escrito en sal se repite y `standard` no la cubre, se amplía el linter en el mismo cambio; ver [sal-standard](../sal-standard/SKILL.md).

Los enums y el `match` (sobre variantes y escalar: enteros, `"…"`, `r"…"`) tienen los dos caminos. En C salen por `emit.sal` (`emit_c_match`, `emit_c_variant_make`) con la caja `[tag, campos…]` del runtime. En IR de texto, `fuse.sal` (`lower_match_chain`, `lower_match_arms`) emite el mismo `Switch`/`If` de primera coincidencia que `src/ir.rs`; los `tests/lang/{control_flow,enums,functions,try}` correspondientes están en `PARITY_FILES`.

## Migración de asas

El selfhost va pasando de asas `Int` (`vec_new`/`vec_get`/`vec_push`, `str_as_int`/`str_from_int`, `map_*` sobre un `Int`) a tipos con dueño, por oleadas que fija el subplan 07 («Migración residual asas → structs» y «Residual de asas»: qué queda, en qué fichero y en qué orden). Cerradas hasta la S: el contexto IR→C (`Cc`, con los nombres IR como `String` y sus constantes en `HT`), los búferes de líneas C (`List[String]`), `ModuleExterns`, `QualCtx`, `DepBases`, los conjuntos de `modules.sal`/`qualify.sal` la tabla de nombres de función (`Cx['a]` con `fn_map: &'a HT`) los enlaces locales de la bajada (`Bind` en `Cx.binds`, nombrados por id) las variantes de enum (`VariantRec` en `Cx.variants`) las regiones `on` (`Region` con `List[FOp]`, pico en `Peak`; sin `tir.sal`) las formas de tensor de la bajada (`List[Int]`) los conjuntos de `FRC` (`List[String]`) el camino de error (`Result[Int, String]` / `Result[String, String]`, sin `struct Res`) los avisos de `deprecation.sal` (`List[String]`, `TyCur.offs` como `List[Int]`) y los nombres SSA de `tensorops.sal` (`String`, con `fresh_s`/`ir_*_s` y puentes `ssa_h` hacia `fuse.sal`). Cada oleada actualiza esas dos secciones del subplan en el mismo cambio.

Cómo convertir, con lo que ya ha funcionado:

- Un búfer que se rellena por el camino pasa como `&mut List[String]`; dentro de una fn que ya lo recibe así se reenvía tal cual (`f(stmts)`), y un local se presta con `&mut x`. `xs.push(v)` vale `Unit`: si era la cola de una fn `-> Int`, añade `0` detrás.
- Una tabla que comparten muchas funciones y no cambia no se copia en cada contexto: el struct lleva un lifetime y un campo prestado (`Tc['a]` con `pool: &'a mut LitPool`, `Cx['a]` con `fn_map: &'a HT`).
- Datos heterogéneos de un vec (pares nombre/aridad, nombre/ruta) pasan a un struct con listas paralelas, en su propio fichero (`ModuleExterns`, `DepBases`).
- Las funciones que devolvían un vec dentro de `Res.val` pasan a llenar un `&mut List[…]` que les da el llamante y devuelven `result_ok(0)`.
- Una comparación por identidad (`str_as_int(&a) != str_as_int(b)`, `vec_get(v, i) == k`) pasa a comparar contenido (`.eq`); dilo en el subplan, porque puede cambiar qué se deduplica.
- No ligues `x = &xs.get(i)…` a un local: pasa `&xs.get(i).campo` como argumento a una fn auxiliar, que es la forma que ya usa el resto del árbol.
- Un objeto que se compartía por asa y se modificaba desde varios sitios (los enlaces de `Cx`) pasa a una `List[T]` del contexto y se nombra por id (posición más uno, 0 = ninguno); los accesores reciben el contexto y los que escriben, `&mut`. Lo que antes vivía fuera de la lista va en otra con ids negativos, para no cambiar lo que ven los recorridos.
- Si stage1 da bien la IR pero stage2 revienta, sospecha de un fallo del arranque al compilar el propio `selfhost/`: stage1 queda mal compilado y estropea lo que compila después. Así pasó con `bind_mut(cx, b).ssa = v`, que el arranque soltaba sin aviso hasta que se arregló (`lower_borrowed_field_assign`). Lo localizas reproduciendo con programas pequeños, en el arranque y con stage1 (`selfhost-stage1 f.sal -o bin`).
- Pasa a texto (`String`) lo que se guardaba como asa de texto y quita el `str_from_int`; no ligues a un local un `str_from_int(vec_get(…))` de una lista que no es tuya: el local se soltaría.

Verificación de cada oleada, en este orden: `sal check selfhost/main.sal`; `standard check` de cada fichero tocado, comparado con HEAD (no debe subir ningún aviso; ejecuta los `standard` **en serie**: dos a la vez se pisan en `target/incremental` y clang revienta con `E_INTERNAL`); y `cargo test --test selfhost_ir -- --test-threads=16` (unos 30 minutos; en serie, el doble). Si toca el emisor C, mide además el pico de stage1 (`/usr/bin/time -f %M`) al compilar `fuse.sal`, `emit.sal` y stage2 (`selfhost/main.sal -o`), contra un stage1 de la misma rama sin el cambio.

Mientras corre `selfhost_ir` no edites `selfhost/` en ese árbol: la suite recompila stage1 instrumentado y stage2 a mitad de ejecución y cogería las fuentes a medias. La oleada siguiente se prepara en un worktree (`git worktree add <dir> -b <rama>`, `sal check` con el binario del árbol principal) y se trae con `git diff | git apply` cuando la anterior está validada.
