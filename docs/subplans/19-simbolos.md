# Subplan: símbolos (`:nombre`)

La autoridad de la superficie es [SPEC.md](../../SPEC.md). Este subplan fija la gramática nueva, el texto de la SPEC que la acompaña, la representación, los archivos, las fases y los tests. Mientras la SPEC no lleve el texto de «SPEC», `:nombre` es `E_PARSE`.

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
- **Interpolación y `print`.** Un `Symbol` dentro de `f"#{s}"` o pasado a `print_str` es `E_TYPE`; se escribe `s.to_str()`. No hay conversión implícita.
- **Lugares.** Un símbolo es un valor de `cpu`, como `String`: en un tensor o en código de `gpu`/`tpu` es `E_DEVICE`.
- **Reflexión.** Un campo `Symbol` no se describe todavía: `Reflect`/`from_dict` sobre él es `E_TYPE` hasta una fase propia.
- **`Symbol` es un nombre de tipo nuevo.** Un `struct Symbol` de usuario choca con él (`E_TYPE`), como con `String`.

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
| Parser y fmt | `parser.rs`: `Expr::Symbol`, `Pattern::Symbol`; `fmt.rs` lo escribe `:nombre` o `:"…"` | `front/parser.sal`, fmt |
| Tipos | `infer.rs`: tipo `Symbol`, `==`/`!=`, `to_str`, `Symbol.from`, clave de `Dict`, patrón, constante; los `E_TYPE` de «Decisiones» | `sem/infer.sal` |
| Ownership, préstamos, drops | `Symbol` es `Copy` (`is_copy`), sin glue | `sem/ownership.sal`, `sem/borrowck.sal`, `ir/drops.sal` |
| Lugares | `device.rs`: `E_DEVICE` fuera de `cpu` | (el selfhost no ejecuta `check_devices`) |
| IR y LLVM | `ir.rs`: `Inst::SymbolAddr(nombre)`; `llvm.rs`: globals `linkonce_odr` y la tabla en el raíz | `emit/` (IR y C) |
| Runtime | `sal_runtime.c`: `sal_symbol_from(const char*, len) -> i64` (0 = no está) | el mismo |
| Módulos | `compile.rs`/`modules.rs`: reunir los símbolos del grafo para la tabla del raíz | `pkg/modules.sal` |

## Fases

0. **Auditoría y tests** (hecha, 2026-12-03; ver «Fase 0»).
1. **Arranque: núcleo.** Literal, tipo, `Copy`, `==`/`!=`, `to_str`, los errores, `fmt`, y la identidad entre módulos. Entra el texto de «SPEC» de lo que esta fase implementa: mientras la SPEC no lo lleve, `:nombre` es `E_PARSE`, así que el texto va con el código y no antes.
2. **Arranque: el resto.** `Symbol.from` con su tabla, `Dict[Symbol, V]`, `match`, constantes y `E_DEVICE`.
3. **Selfhost.** Espejo de las fases 1 y 2, con paridad de IR en `PARITY_FILES` y los tests de conformidad sin `selfhost-xfail`.
4. **Uso.** `standard` y `sal fmt` sobre los ficheros que lo usen, y una línea en README/LEEME.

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

Fuera de `tests/lang/symbols/`:

- **`collections/dict_symbol_keys.sal`** (fase 2, exit 23). Una `Dict[Symbol, String]` con `put`, una segunda `put` que sustituye el valor, `get` y `keys`. Está en un área que cubre `memory_asan`, y tiene que salir limpia.
- **`modules/sym_across_modules.sal`** con `modules/mods/sym_defs.sal` (fase 2, exit 3). Un símbolo creado en un módulo es igual al mismo literal de otro, y `Symbol.from` encuentra un símbolo que solo escribe el módulo importado.
- **soso.** `sal build --target soso` de `sym_from.sal`, y ejecutarlo en una imagen, como se hizo con `flock`.

## Riesgos

- **La regla léxica del `:`.** Es la única ambigüedad nueva. Si la auditoría encuentra un caso válido que cambia de lectura, se ajusta la regla antes de la fase 1, y no al revés.
- **`linkonce_odr` con LTO** (`--release`). La deduplicación tiene que conservar la identidad. Un test con `--release` entre dos módulos lo fija.
- **Caché por módulo.** La tabla del raíz depende de los símbolos de todo el grafo. Esto ya lo cubre `import_graph_digest`, pero conviene un test que cambie un símbolo solo en un módulo importado y compruebe `Symbol.from`.
