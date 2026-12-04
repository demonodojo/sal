# Subplan: símbolos (`:nombre`)

La autoridad de la superficie es [SPEC.md](../../SPEC.md). Este subplan fija la gramática nueva, el texto de la SPEC que la acompaña, la representación, los archivos, las fases y los tests.

**Estado (2026-12-04): fases 0 a 4 hechas**, en el arranque y en el selfhost. La SPEC lleva el texto («Cadenas» para `SYMBOL`, «Tipos» para `Symbol`, «Constantes», «Memoria» y el `match`).

Objetivo: nombres cortos y baratos, como los símbolos de Ruby, para etiquetas, claves y estados (`:ok`, `:pendiente`, `d.put(:host, …)`).

## Por qué no basta `String`

Un `String` de sal ya es inmutable (subplan [immutable-strings](immutable-strings.md)). Lo que no tiene es lo que hace útil a un símbolo:

| | `String` | `Symbol` |
|---|---|---|
| Copiar | se mueve; la copia es `.clone()` (reserva) | `Copy`, como `Int` |
| Soltar | glue de drop | nada |
| Comparar | `str_eq`, O(longitud) | una comparación de enteros |
| Clave de `Dict` | copia la clave | la clave es el entero |
| Efecto | `alloc` al construir | ninguno |

## Decisiones

Tomadas con el usuario (2026-12-03):

- **Literal `:nombre`**, como Ruby. `:"con espacios"` admite cualquier texto con los escapes de `STRING`, sin interpolación. `:foo` y `:"foo"` son el mismo símbolo.
- **Tabla cerrada.** Los símbolos de un programa son los literales que aparecen en él: todos los módulos del grafo, incluidos los paquetes y el preludio. No se crean en ejecución. `Symbol.from(&s)` busca en la tabla y devuelve `Option[Symbol]`. No hay tabla global mutable, ni candado entre hilos, ni memoria que crezca con la entrada.

Derivadas:

- **Tipo `Symbol`, `Copy`.** Pasa, se asigna y entra en contenedores sin moverse. No tiene glue de drop.
- **Operaciones:**
  - `==` y `!=` dan `Int` (`0`/`1`), como entre `Int`.
  - `<`, `<=`, `>`, `>=` y la aritmética son `E_TYPE`: el orden entre símbolos no está especificado.
  - Comparar un `Symbol` con un `String` es `E_TYPE`.
- **`s.to_str() -> String`** devuelve el nombre, sin `:`. Es un literal de rodata (`cap` 0), así que no reserva, no lleva efecto `alloc` y soltarlo no hace nada, igual que un `String` constante.
- **`Symbol.from(s: &String) -> Option[Symbol] ! alloc`.** El `alloc` es por la caja del `Some`.
- **`Dict[Symbol, V]`.** `K` admite `Int`, `String` y `Symbol`. Con `Symbol`, la clave se guarda como su entero. `d.keys()` es una `List[Symbol]`.
- **`match`.** Un patrón `:nombre` exige un escrutado `Symbol` y coincide por igualdad. Mezclarlo con patrones de enteros, cadenas, regex o variantes es `E_TYPE`.
- **Constantes.** `ROJO = :rojo` es una expresión constante.
- **Interpolación y `print`.** Un `Symbol` dentro de `f"#{s}"`, pasado a `print` o donde se espera un `String` es `E_TYPE`; se escribe `s.to_str()`. No hay conversión implícita.
- **Lugares.** Un símbolo es un valor de `cpu`, como `String`: `to gpu` sobre él o usarlo en código de `gpu`/`tpu` es `E_PLACE`, el mismo código que da `String` (este subplan decía `E_DEVICE`; la SPEC usa `E_PLACE` para un valor que no puede vivir en ese lugar).
- **Reflexión.** Un campo `Symbol` no se describe todavía; queda para una fase propia.
- **`Symbol` es un nombre de tipo básico**, como `String`. Hoy un `struct String` de usuario no da error y `struct Symbol` tampoco: cerrar ese hueco es de todos los tipos básicos, no de este subplan.

## Léxico

`:` forma un símbolo cuando se cumplen las dos condiciones:

- va **inmediatamente** seguido (sin espacio) de un carácter que empieza un identificador o de `"`;
- el carácter anterior **no** es de identificador ni `)`, `]` o `"`.

Así `x: Int`, `x:Int` y `fn f(a:Int)` siguen siendo `Colon`: el `:` va pegado a un nombre. En cambio `(:a, :b)`, `= :ok`, `=> :fin` y `[:x]` son símbolos.

Un `:` suelto delante de algo que no es identificador ni `"` sigue siendo `Colon`. Donde la gramática no lo espera, el parser da el `E_PARSE` de hoy.

La fase 0 audita todo el `.sal` del repo, el corpus y los consumidores (salkit, supercoder) para confirmar que ningún código válido cambia de lectura.

## Gramática

En «Expresiones», `primary` gana una alternativa:

```text
primary      → …
             | SYMBOL
pattern      → …
             | SYMBOL
SYMBOL       → ":" IDENT | ":" STRING      (sin espacio tras ":", ver «Léxico»)
```

En «Tipos», `Symbol` es un tipo básico.

## SPEC

Texto que entra en «Tipos», tras `String`:

> `Symbol` es un nombre inmutable e internado, como los símbolos de Ruby. El literal es `:nombre` (`nombre` como un `IDENT`) o `:"texto"` (los escapes de `STRING`, sin interpolación), y `:a` y `:"a"` son el mismo símbolo. El `:` va pegado al nombre y no puede seguir a un identificador, `)`, `]` ni `"`: `x:Int` sigue siendo una anotación. `Symbol` es `Copy` y no tiene glue de drop. `==` y `!=` dan `Int` y comparan en tiempo constante. El orden, la aritmética y comparar con un `String` son `E_TYPE`. `s.to_str()` da el nombre sin `:` como un `String` de rodata (`cap` 0, sin `alloc`). Los símbolos de un programa son los literales de todos sus módulos: no se crean en ejecución. `Symbol.from(&s)` devuelve `Some` del símbolo cuyo nombre es `s`, o `None` si ningún módulo lo escribe (efecto `alloc`). Un `Symbol` vale como clave de `Dict` y como patrón de `match` (`:ok => …`, solo con escrutado `Symbol`). Interpolarlo o imprimirlo sin `to_str()` es `E_TYPE`. Es un valor de `cpu`.

En «Memoria», `Symbol` se añade a la lista de `Copy`. En la tabla de `Dict`, `K` ∈ `Int`, `String`, `Symbol`.

## Representación

El valor de un símbolo es un `i64`: la dirección de los bytes de un literal `String` de rodata. Su layout es `[cap 0][len][bytes][0]`, alineado a 16, el mismo que un literal hoy.

- **Identidad entre módulos.** Cada módulo compila a su propio `.o`, en caché (subplan 06), así que no puede numerar los símbolos por su cuenta. Cada módulo emite por cada símbolo que usa:

  ```llvm
  @"sal.sym.<hex del nombre>" = linkonce_odr constant …
  ```

  El enlazador se queda con una sola copia, y las dos lecturas de `:ok` en módulos distintos dan la misma dirección.

  El nombre va en hexadecimal para que `:"con espacios"` y cualquier byte den un símbolo de enlace válido. Sin `unnamed_addr`: la dirección es la identidad. En el camino C del selfhost, el mismo nombre con `__attribute__((weak))`.
- **`to_str`** es el propio valor reinterpretado como `String` (identidad, como `str_from_int`). Por eso no reserva.
- **Tabla de `Symbol.from`.** Solo la puede emitir quien ve el grafo entero. Por eso la emite el módulo raíz de `sal build`, que ya conoce todos los módulos (`import_graph_digest` entra en su clave de caché):

  ```llvm
  @sal_sym_table = constant [N x i64] [...]   ; ordenada por nombre
  @sal_sym_count = constant i64 N
  ```

  Las entradas son las direcciones de `@"sal.sym.*"`. El runtime (`sal_symbol_from`) busca por bisección con `memcmp` sobre los nombres.

  Un programa sin símbolos emite `N = 0`. Con un módulo de biblioteca no hay problema: referencia la tabla como externa, y en el enlace final la tabla siempre existe. No hace falta una sección del enlazador, así que vale igual con el `link.ld` de soso.
- **`Dict[Symbol, V]`** baja como `Dict[Int, V]`: hash del entero, y la clave no se copia ni se suelta.
- **`match`** baja como el de `Int`: compara con la dirección del literal.

## Pases y archivos

| Pase | Arranque (`src/`) | Selfhost (`selfhost/`) |
|---|---|---|
| Léxico | `lexer.rs`: token `Symbol(String)` con la regla del `:` | `front/lexer.sal` |
| Parser y fmt | `parser.rs`: el literal es la llamada interna `__symbol("nombre")` (como `d"…"` es `strdup`), y `Pattern::Symbol`; `fmt.rs` lo escribe `:nombre` o `:"…"` | `front/parser.sal` (`XCall("__symbol", …)`, patrón de clase 6) |
| Tipos | `infer.rs`: tipo `Symbol`, `==`/`!=`, `to_str`, `Symbol.from`, clave de `Dict`, patrón, constante; los `E_TYPE` de «Decisiones» | `sem/infer.sal` |
| Ownership, préstamos, drops | `Symbol` es `Copy` (`is_copy`), sin glue | `sem/ownership.sal`, `sem/borrowck.sal`, `ir/drops.sal` |
| Lugares | `device.rs`: `E_PLACE` fuera de `cpu`, como `String` | `sem/device.sal` |
| IR y LLVM | `ir.rs`: `IrInst::ConstSymbol { dest, name }`; `llvm.rs`: globals `linkonce_odr` y la tabla en el raíz | `ir/ir.sal` (`II_CSYM`), `ir/fuse.sal`, `emit/irtext.sal`; C en `emit/cenv.sal` (`sym_decl`, `sym_table`), `emit/lit_pool.sal`, `emit/emit.sal`, `emit/cir.sal` |
| Runtime | `sal_runtime.c`: `sal_symbol_from(const char *) -> i64` (el `Option` del preludio: 0 es `None`) y `sal_symbol_name`; `to_str` baja a `sal_str_from_int` | el mismo |
| Módulos | `symbols.rs` (`program_symbols`) reúne los símbolos del grafo; `compile.rs` se los da al raíz | `emit/emit.sal`: los acumula al emitir cada módulo y escribe la tabla en una unidad C aparte (`msyms.c`) al final |

## Fases

0. **Auditoría y tests** (hecha, 2026-12-03; ver «Fase 0»).
1. **Arranque: núcleo** (hecha). Literal, tipo, `Copy`, `==`/`!=`, `to_str`, los errores, `fmt`, y la identidad entre módulos, también con `--release` (LTO) entre dos módulos.
2. **Arranque: el resto** (hecha). `Symbol.from` con su tabla, `Dict[Symbol, V]`, `match`, constantes y `E_PLACE`.
3. **Selfhost** (hecha). Espejo de las fases 1 y 2: la IR coincide con la del arranque en los tests de `PARITY_FILES` (`symbols/sym_*.sal`, `collections/dict_symbol_keys.sal`), y ningún test de símbolos lleva `selfhost-xfail`. El camino C usa, por símbolo, el mismo global con `__attribute__((weak))`; la tabla va en una unidad aparte que se compila al final del grafo.
4. **Uso** (hecha). `standard check` sobre los `.sal` tocados, `sal fmt` idempotente con símbolos, y una línea en README/LEEME.

### Fases 1 a 4 (hechas, 2026-12-04)

- **Árbol.** No hay `Expr::Symbol`: `:nombre` es `Expr::Call` de `__symbol` con un `STRING`, como `d"…"`. Solo lo acepta con un literal (`__symbol(x)` escrito a mano es `E_TYPE`), y los pases que ya entienden llamadas lo recorren sin cambios.
- **`print`.** `print(:a)` es `E_TYPE` (`err_sym_print.sal`); antes del cambio el arranque lo aceptaba e imprimía la dirección.
- **soso.** El runtime de soso enlaza `sal_runtime.c`, así que `Symbol.from` y `to_str` necesitan un SDK compilado después de este cambio (`sal_symbol_from`, `sal_symbol_name`).

### Fase 0 (hecha, 2026-12-03)

**Regla léxica.** Un escáner que aplica la regla de «Léxico» fuera de cadenas y comentarios recorrió:

- todo el `.sal` de este repo (`std`, `selfhost`, `standard`, `corpus`, `examples`, `tests`);
- salkit, supercoder, questdb-sal, pgsal, salvi y seawater;
- los programas sal de soso (`tests`, `user`, `escritorio`, `rootfs/usr/share/sal`).

En total, 1 564 ficheros y 29 245 `:`. Ninguno pasaría a leerse como símbolo, y no hay ningún `:` con espacio delante y un nombre pegado detrás (`a :Int`), el único caso en que la regla cambia la lectura de una anotación. El escáner se comprobó antes con un fichero sintético que sí tiene esos casos.

**Tests escritos** (ver «Tests»). Los que necesitan símbolos llevan `# xfail:` con la fase del arranque que los cierra (1 o 2) y `# selfhost-xfail:` (fase 3); hoy dan `E_PARSE`. Dos pasan ya y quedan como guardas de la regla:

- `sym_colon.sal`: `x:Int`, `a:Int` y `let y:Int` siguen siendo anotaciones (exit 7, también en el selfhost);
- `err_sym_space.sal`: `: a` es `E_PARSE` en el arranque. El selfhost lo rechaza por otro camino: su parser se salta el `:` suelto y falla con «unknown variable `a`» sin código. La fase 3 lo deja en `E_PARSE`.

**Fallo de `sal fmt` encontrado de paso** (no es de símbolos). `fmt` escribía `let x = e` sin tipo como `x = e`. Desde la fase 1 de `for`, `let` liga un nombre nuevo que sombrea, así que la reescritura cambiaba el programa: `fmt_preserves_ir_on_language_corpus` fallaba en `control_flow/let_shadow_assign_in_loop.sal`. Ahora `src/fmt.rs` conserva siempre `let`.

## Tests

En `tests/lang/symbols/`, con el resultado escrito a mano según la SPEC:

| Test | Comprueba | Resultado | Fase |
|---|---|---|---|
| `sym_eq.sal` | `:a == :a`, `:a != :b`, `:a == :"a"` | exit 7 | 1 |
| `sym_copy.sal` | pasar, copiar a otro local y meter en una `List` sin `E_MOVED` | exit 3 | 1 |
| `sym_to_str.sal` | `:"hola mundo".to_str()` y `:ok.to_str()` impresos | stdout `hola mundo\|ok` | 1 |
| `sym_const.sal` | `ROJO = :rojo` usado en dos funciones | exit 2 | 2 |
| `sym_match.sal` | `match` con patrones `:rojo`, `:verde` y `_` | exit 111 | 2 |
| `sym_from.sal` | `Symbol.from(&d"ok")` da `Some(:ok)`; `nadie` da `None` | exit 3 | 2 |
| `sym_colon.sal` | `x:Int`, `fn f(a:Int)` y `let y:Int` siguen siendo anotaciones | exit 7 | ya pasa |
| `err_sym_lt.sal` | `:a < :b` | `E_TYPE` | 1 |
| `err_sym_vs_string.sal` | `:a == "a"` | `E_TYPE` | 1 |
| `err_sym_interp.sal` | `f"#{s}"` con `s: Symbol` | `E_TYPE` | 1 |
| `err_sym_match_mix.sal` | `:a` y `1` en el mismo `match` | `E_TYPE` | 2 |
| `err_sym_space.sal` | `: a` como expresión | `E_PARSE` | ya pasa |
| `err_sym_print.sal` | `print(:a)` sin `to_str()` | `E_TYPE` | 2 |

Fuera de `tests/lang/symbols/`:

- **`collections/dict_symbol_keys.sal`** (fase 2, exit 23). Una `Dict[Symbol, String]` con `put`, una segunda `put` que sustituye el valor, `get` y `keys`. Está en un área que cubre `memory_asan`, y tiene que salir limpia.
- **`tensors/err_place_symbol_gpu.sal`** (fase 2, `E_PLACE`). `to gpu` sobre un símbolo.
- **`modules/sym_across_modules.sal`** con `modules/mods/sym_defs.sal` (fase 2, exit 3). Un símbolo creado en un módulo es igual al mismo literal de otro, y `Symbol.from` encuentra un símbolo que solo escribe el módulo importado.
- **soso.** `sal build --target soso` de `sym_eq`, `sym_from`, `sym_to_str` y `sym_match`, ejecutados en una imagen con QEMU (2026-12-04, con un SDK compilado desde este árbol): dan 7, 3, `hola mundo|ok` y 111, como en linux.

## Riesgos

- **La regla léxica del `:`.** Es la única ambigüedad nueva. Si la auditoría encuentra un caso válido que cambia de lectura, se ajusta la regla antes de la fase 1, y no al revés.
- **`linkonce_odr` con LTO** (`--release`). La deduplicación tiene que conservar la identidad. Un test con `--release` entre dos módulos lo fija.
- **Caché por módulo.** La tabla del raíz depende de los símbolos de todo el grafo. Lo cubre `import_graph_digest`, y lo fija `symbol_table_follows_imported_module_change` en `tests/toolchain.rs`: cambia un símbolo solo en el módulo importado y comprueba `Symbol.from`.
- **LTO.** `sym_across_modules.sal` da lo mismo con `--release` (LTO completo): `linkonce_odr` conserva una sola copia por símbolo.
