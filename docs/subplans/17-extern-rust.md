# Subplan: enlace con Rust (`extern fn`)

La autoridad de la superficie es [SPEC.md](../../SPEC.md) («Enlace con Rust»). Este subplan fija los archivos, el algoritmo y los tests. Si diverge de la SPEC, manda la SPEC.

Objetivo: un programa sal llama a funciones escritas en Rust y les pasa o recibe valores con dueño (`String`, `Bytes`) sin salir del modelo de memoria de Rust.

## Decisiones

- **`extern fn` es un `FnDef` sin cuerpo.** Lleva `extern_sym: Some(símbolo)` (AST `schema_version` 10; el campo solo se serializa cuando existe). Como es un `Item::Fn`, la tabla de tipos, la cualificación, los imports con alias, los efectos, los movimientos y los préstamos lo tratan igual que a cualquier firma de otro módulo (`FnDef::signature`). Solo lo excluyen los sitios que miran un cuerpo:
  - `infer_fn` comprueba la firma (`check_extern_fn`) en lugar del cuerpo.
  - La bajada no emite función.
  - `drops` da por propio el `String` que devuelve (`owned_return_fns`).
  - Los modos de parámetro salen del tipo (`&T` presta, lo demás se toma), no del cuerpo.
- **`extern` es contextual.** Solo `extern` seguido de `fn` en posición de item. En cualquier otro sitio sigue siendo un identificador.
- **Bajada.** `IrModule.extern_fns` lista las extern que el módulo ve (las suyas y las del grafo, de `callees`). `ir_to_text` las imprime como `extern fn n = @sym(tipos) -> tipo` delante de las funciones. LLVM declara cada símbolo con sus tipos C (`i64`, `double`, `i1 zeroext`, `ptr`, `void`). En la llamada convierte los operandos i64: `bitcast` para `Float`, `icmp ne` para `Bool`, `inttoptr` para punteros. Al volver deshace la conversión. El símbolo de Rust se llama tal cual, sin el prefijo `sal_u_` de las fns de sal, así que no puede chocar con una fn de sal del mismo nombre. `compile::extern_fn_arity` no las declara como fns de otro módulo.
- **Asignador.** Lo que cruza con dueño lo reserva y lo libera el runtime de sal:
  - `sal_ffi_str_new` y `sal_ffi_bytes_new` crean valores para Rust y salen siempre del `malloc` del sistema (`sal_arena_hold(NULL)`).
  - Un `String` o un `Bytes` que se mueve a Rust pasa por `sal_ffi_own_str` / `sal_ffi_own_bytes`: si está en una región `@arena` activa, se copia al `malloc` del sistema. Un `Bytes` vista cuyo bloque está en la región se convierte en un `Bytes` propio.
  - El `Drop` de `SalString` / `SalBytes` llama a `sal_free` / `sal_bytes_free`, que ya ignoran los punteros de una región.
- **Crate de apoyo** `ffi/sal-ffi` (sin dependencias): `SalString`, `SalStr<'a>`, `SalBytes`, `SalBytesRef<'a>`, `SalBytesMut<'a>`, todos `#[repr(transparent)]` sobre el puntero. El usuario lo añade como dependencia `path` o `git` de su crate.
- **Enlace** (`src/rust_link.rs`):
  - Lee `[rust]` del `Sal.toml` raíz.
  - Compila cada crate con `cargo rustc --lib --crate-type staticlib --message-format=json-render-diagnostics --target-dir <raíz>/target/sal-rust [--release] -- --print native-static-libs`.
  - El `.a` es el último `compiler-artifact`.
  - Las bibliotecas nativas salen de la nota de `rustc`. Se guardan en `lib<crate>.native` para cuando cargo encuentra el crate al día y no vuelve a llamar a `rustc`. Sin ese fichero se usa la lista de `std` en linux-gnu.
  - Antes de enlazar, `check_symbols` lee los símbolos definidos con `nm` (o `llvm-nm`). Una `extern fn` sin definición es `E_TYPE` en su declaración. Si no hay `nm`, informa el enlazador.
- **Fuera de este corte.** Por eso son `E_TYPE`:
  - structs (también `@layout(c)`), `List`, `Dict`, enums, tensores, `any[P]` y funciones en la frontera;
  - `&mut String` (va en celda);
  - una referencia como retorno;
  - una extern como tarea de `Thread.spawn` o de `parallel`;
  - la sección `[rust]` de una dependencia.

  Una extern en soso es `E_TARGET`.

## Archivos (arranque)

| Pase | Archivo | Qué |
|------|---------|-----|
| AST | `src/ast.rs` | `FnDef.extern_sym`, `FnDef::is_extern`, `AST_SCHEMA_VERSION` 10 |
| Parser / fmt | `src/parser.rs` (`parse_extern_fn`), `src/fmt.rs` | `E_PARSE` con cuerpo, con parámetros de tipo o con atributos |
| Tipos | `src/infer.rs` (`check_extern_fn`, `Thread.spawn`) | tipos de la frontera, `E_TARGET` en soso |
| Liberación | `src/drops.rs` (`owned_return_fns`) | el `String` devuelto es del llamador |
| Bajada | `src/ir.rs` (`IrExternFn`, `FfiTy`, `collect_extern_fns`), `src/scalarize.rs` | modos por tipo; sin función para la extern |
| LLVM | `src/llvm.rs` (`emit_extern_call`, `EXTERN_FNS`) | declaración tipada y conversiones |
| Enlace | `src/rust_link.rs`, `src/compile.rs` (`extern_decls`, `link_binary_multi`) | cargo, bibliotecas nativas, `nm` |
| Runtime | `runtime/sal_runtime.c`, `runtime/sal_runtime.h` | `sal_ffi_str_new`, `sal_ffi_bytes_new`, `sal_ffi_own_str`, `sal_ffi_own_bytes` |
| Rust | `ffi/sal-ffi/` | tipos del lado de Rust |

## Tests

- `tests/rust_ffi.rs`, sobre el proyecto `tests/ffi/basic` (crate `rs/`):
  - escalares, `String` en los dos sentidos, un `String` que Rust guarda, `&Bytes`, `&mut Bytes` y `Bytes` (`main.sal`);
  - import con alias, resultados en una `List`, reasignación, temporal y movimiento desde `@arena` (`more.sal`);
  - `--release` (LTO) y `--sanitize` sin informes;
  - la LLVM tipada y el texto de la IR;
  - `E_TYPE` por un símbolo sin definición y `E_TARGET` en soso.
- `tests/lang/ffi/err_*.sal`: `E_PARSE` (cuerpo, parámetros de tipo, atributo), `E_TYPE` (tipos de la frontera, `Thread.spawn`, `parallel`, símbolo sin `[rust]`), `E_MOVED`, `E_BORROW` y `E_EFFECT`.
- `tests/frontend.rs` (`extern_fn_parses_as_signature`) y `tests/parse_and_fmt.rs` (`fmt_extern_fn_idempotent`).

## Archivos (selfhost)

| Pase | Archivo | Qué |
|------|---------|-----|
| AST | `selfhost/ast/tast.sal` | `TFn.extern_sym` ("" en cualquier otra fn) |
| Parser | `selfhost/front/parser.sal` (`at_extern_fn`, `parse_extern_fn`) | los mismos `E_PARSE` |
| Tipos | `selfhost/sem/infer.sal` (`check_extern_fn`, `infer_spawn_fn`) | tipos de la frontera; `Thread.spawn` y `parallel` |
| Liberación | `selfhost/ir/drops.sal` (`owned_fns_ok`, `dr_ro_extern_flags`) | el `String` devuelto es del llamador; un `String` o `Bytes` por valor se mueve |
| Bajada | `selfhost/ir/fuse.sal` (`lower_fns`, `extern_modes_put`), `selfhost/ir/extern_fns.sal` | sin función para la extern; modos por tipo; líneas `extern fn` del texto de la IR |
| C | `selfhost/emit/cextern.sal` (`emit_c_extern_fn`), `selfhost/emit/emit.sal` | el símbolo con sus tipos C y un envoltorio `fn_<nombre>` con la convención `int64_t` |
| Enlace | `selfhost/pkg/rust_link.sal` (`RustLink`), `selfhost/emit/emit.sal` (`rust_link_checked`) | cargo, bibliotecas nativas, `nm`; la `.a` va a `sal_link_objs` tras los objetos |

El selfhost no tiene `--release` ni `--target`: compila los crates con el perfil de depuración, y el `E_TARGET` de soso es solo del arranque.

Tests del selfhost (`tests/selfhost_ir.rs`): `selfhost_links_rust_extern_fns` (IR idéntica a la del arranque y la misma salida en `tests/ffi/basic`) y `selfhost_rejects_bad_extern_fns` (el mensaje de cada regla). `tests/lang/ffi` ya no lleva `selfhost-xfail`.

## Pendiente

- Structs `@layout(c)` por puntero, `List[Int]`/`List[Float]` como `&[i64]`/`&[f64]`, y la sección `[rust]` de las dependencias.
