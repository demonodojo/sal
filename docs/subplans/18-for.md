# Subplan: bucle `for`

La autoridad de la superficie es [SPEC.md](../../SPEC.md). Este subplan fija la gramática nueva, el texto de la SPEC que la acompaña, los archivos, el algoritmo y los tests. Mientras la SPEC no lleve el texto de «SPEC», `for` sigue siendo un nombre y `for x in xs` es `E_PARSE`.

Objetivo: recorrer un rango de enteros o los elementos de una `List` sin escribir el índice a mano, con la semántica de `for` en Rust: `for x in &xs` presta la lista y `x` es `&T`; `for x in xs` la consume y `x` es `T`.

## Decisiones

- **Azúcar, no un nodo hasta el final.** `for` es un `Stmt::For` en el AST (para `fmt` y los diagnósticos del parser) y un pase nuevo, `desugar_for`, lo reescribe a `while` antes de inferir tipos, como `break` e `inline for`. Ningún pase posterior ve un `for`: tipos, préstamos, efectos, drops, IR y LLVM no cambian.
- **Tres formas, por fases.**
  - Rango: `for i in a..b`. `i` es `Int`.
  - Préstamo: `for x in &xs`. `xs` es una `List[T]` y `x` es `&T` (lo que da `xs.get(i)`).
  - Por valor: `for x in xs`. Mueve la lista al bucle y cada elemento a `x`.

  `for x in &mut xs` es `E_TYPE` en este subplan: un `&mut T` a un elemento sin bloque propio (`Int`) necesitaría una celda sobre el hueco de la lista, y las celdas son hoy de locales.
- **Rango semiabierto.** `a..b` recorre `a, a+1, …, b-1`; con `a >= b`, ninguna vez. `a` y `b` son `Int` y se evalúan una sola vez, antes del bucle, `a` primero. Cambiar en el cuerpo lo que `b` leía no cambia el número de vueltas. No hay `..=`, paso ni orden inverso. `..` solo vale en la cabecera de un `for`: en cualquier otro sitio es `E_PARSE`.
- **La variable es una ligadura nueva en cada vuelta**, como en Rust. Sombrea un local del mismo nombre solo dentro del cuerpo, aunque el tipo sea otro. Reasignarla en el cuerpo no cambia la vuelta siguiente. El desugar la liga con `let` (que ya sombrea en el bloque).
- **El índice avanza antes del cuerpo**, así un `break` (que el pase de `break` convierte en bandera) no necesita saltar el incremento, y la sentencia que sigue a un `break` tampoco.
- **Ámbito.** Todo el desugar va dentro de un `if true`, como cada copia de `inline for`. El temporal que guarda el iterable y el índice se sueltan al acabar el bucle, no al acabar el bloque de fuera (como el temporal de la cabecera de un `for` en Rust).
- **El iterable de `&expr` que no es un lugar** (`for k in &d.keys()`) se liga antes a un local oculto, que vive todo el bucle (Rust extiende ese temporal igual).
- **Tipo del iterable.** El desugar no sabe tipos, así que la longitud la pide `list_len(__forN_xs)`, y `infer` reconoce el local oculto: solo acepta `&List[T]`. Con cualquier otro tipo da `E_TYPE` con un mensaje de `for` (``for` walks a range (`a..b`) or a `&List[T]`; found `&Dict[Int, Int]` ``) en la línea del iterable, en vez del error de un `len` o un `get` generados. Así un `Dict[Int, V]` no se recorre por error con `get(i)`. `String` y `Bytes` tampoco son iterables aquí.
- **Préstamo durante el bucle.** `for x in &xs` deja vivo un `&xs` en un local oculto que la condición lee en cada vuelta. Por eso `xs.push(v)`, `xs.set(i, v)` o mover `xs` en el cuerpo son `E_BORROW`, como en Rust (fase 0).
- **Por valor.**
  - La lista se mueve a un local oculto, `__forN_own`, se le da la vuelta en su sitio con un builtin interno (`list_reverse`, sin reservar memoria) y cada vuelta saca un elemento con `list_pop`, que lo entrega y deja la lista sin él. Sale en el orden original. No hay huecos vacíos: la glue de lista no cambia.
  - La lista oculta se suelta al acabar el bucle, con los elementos que un `break` o un `return` dejaron sin visitar.
  - `x` es dueño de lo que `pop` le da y se suelta al final de cada vuelta si el cuerpo no lo movió (drops ya lo hace con un local de `let`). Con `T` `Copy` es lo mismo: `pop` copia.
  - Antes de inferir no se sabe si `xs` es una `List` propia o un `&List[T]` (un parámetro, que se recorre prestado), así que la forma se decide después, por tipo (ver «Desugar»).
- **Nombres ocultos.** El desugar usa `__forN` (índice), `__forN_xs` (el iterable o su préstamo), `__forN_v` (el iterable de `for x in xs` mientras no se sabe su tipo), `__forN_own` (la lista que consume) y `__forN_end` (el final de un rango), con `N` por función, como `__brkN`. Un diagnóstico que nombre uno de ellos es un fallo del desugar.
- **`for` y `in` son contextuales.** `for` solo forma un bucle al inicio de una línea de bloque, seguido de `IDENT` y de `in`; en cualquier otro sitio sigue siendo un nombre. `in` ya es palabra clave (índices de `kernel`, `inline for`). `inline for` no cambia.

## Gramática

En «Bloque»:

```text
line         → …
             | "for" IDENT "in" for_iter suite
for_iter     → expr ".." expr
             | "&" expr
             | expr
```

Léxico: `..` es un token nuevo. El lexer de números deja de comerse un `.` seguido de otro: hoy `0..n` se lee como el número `0..` (`src/lexer.rs`, el bucle de dígitos y `.`). `1.5` sigue siendo un `Float`.

## SPEC

Texto que entra en «Bloque», tras el párrafo de `break`:

> `for x in a..b` repite el cuerpo con `x` = `a`, `a + 1`, …, `b - 1`; con `a >= b`, ninguna vez. `a` y `b` son `Int` (si no, `E_TYPE`) y se evalúan una vez, en ese orden, antes de la primera vuelta. `for x in &xs`, con `xs: List[T]`, presta `xs` durante todo el bucle y liga `x: &T` a cada elemento en orden; mutar o mover `xs` en el cuerpo es `E_BORROW`. `for x in xs` mueve `xs` al bucle (usarla después es `E_MOVED`) y mueve cada elemento a `x: T`; los elementos que no se visitan (por `break` o `return`) se sueltan con la lista al salir. Otro iterable (`Dict`, `String`, `Bytes`, `&mut xs`…) es `E_TYPE`. `x` es una ligadura nueva en cada vuelta: sombrea un nombre de fuera solo en el cuerpo, y reasignarla no cambia la vuelta siguiente. `break` sale del `for` y `return` de la función. `for` y `..` solo forman un bucle al inicio de una línea; `for` sigue valiendo como nombre, y `..` fuera de la cabecera de un `for` es `E_PARSE`.

Y en «Memoria», una línea: el préstamo de `for x in &xs` dura hasta el final del bucle; los elementos movidos por `for x in xs` son de `x`.

## Desugar

Rango (`N` es el contador de la función):

```text
for i in a..b              if true
    cuerpo                     let __forN: Int = a
                               let __forN_end: Int = b
                     ==>       while __forN < __forN_end
                                   let i = __forN
                                   __forN = __forN + 1
                                   cuerpo
```

Las anotaciones `: Int` dan el `E_TYPE` de una cota que no es entera en el span de la cota.

Préstamo:

```text
for x in &xs               if true
    cuerpo                     let __forN_xs = &xs          # &d.keys(): el temporal vive lo que el local
                     ==>       let __forN = 0
                               while __forN < list_len(__forN_xs)
                                   let x = list_get(__forN_xs, __forN)
                                   __forN = __forN + 1
                                   cuerpo
```

`for x in xs` sale de `desugar_for` con la forma del préstamo y el local `__forN_v`. Después de monomorfizar (al final de `methods::prepare_program` en un fichero, y de `monomorphize_graph` en un grafo de módulos), `resolve_by_value` infiere el programa (`infer` apunta en `TypeEnv::for_iterables` el tipo de cada `__forN_v` que ve en `list_len`, sin error) y reescribe cada bucle por ese tipo:

```text
for x in xs                if true
    cuerpo                     let __forN_own = xs              # mueve xs
                     ==>       list_reverse(__forN_own)
                               let __forN = 0
                               while list_len(__forN_own) > 0
                                   let x = list_pop(__forN_own)
                                   __forN = __forN + 1
                                   cuerpo
```

Con cualquier otro tipo, `__forN_v` pasa a ser `__forN_xs` y valen los errores de la fase 1 (un `&mut List[T]`, un `Dict`…). Un `__forN_v` que llega a la inferencia final es `E_INTERNAL` (un camino que no llamó a `resolve_by_value`).

Orden de pases: `parse` → `expand_interpolation` → `unroll_inline_for` → **`desugar_for`** → `desugar_break` → `desugar_spawn` → `infer_program` … El `for` va antes de `break` para que un `break` en su cuerpo salga del `while` generado. Un `for` en el cuerpo de un `inline for` se reescribe en cada copia. Un `for` en una lambda o en `on` se reescribe igual. Un `return` en su cuerpo sigue las reglas de `while`.

## Runtime

- `sal_list_reverse(list)`: da la vuelta a los elementos en su sitio (punteros, `i64`, structs planos con su `stride` y `Bytes`), sin reservar. Es interno: solo lo escribe `resolve_by_value`, y los pases lo tratan como `list_pop` (presta `&mut` la lista).
- `list_pop` ya entregaba el elemento (una caja nueva para un struct con descriptor), así que no hace falta glue con huecos vacíos.

## Fases

### Fase 0: el préstamo que cruza la vuelta del bucle (hecha, 2026-12-03)

El arranque compilaba esto sin error, y en Rust es `E_BORROW`:

```text
r = &xs
k = 0
while k < r.len()
    xs.push(1)          # r se lee en la condición de la vuelta siguiente
    k = k + 1
```

Pasaba lo mismo con `r` leído en el cuerpo antes del `push`. Fuera de un bucle sí era `E_BORROW`.

- **Causa.** `src/borrowck.rs` ya alarga hasta el final del bucle un préstamo de antes del bucle que se usa dentro (`finish`, `reachable`). Pero medía el bucle con el span de `Stmt::While`, que solo cubre la palabra `while`. Tras `desugar_break`, el bloque del cuerpo lleva ese mismo span. Así, ningún uso caía dentro y la regla no se aplicaba nunca.
- **Arreglo.** `Cx.hi` guarda el mayor offset recorrido (bloques, eventos, usos). Cada `while` entra en `whiles` desde su palabra hasta el `hi` que deja su cuerpo. El span del AST no cambia, porque otros pases lo usan como clave.
- **Selfhost.** `selfhost/sem/borrowck.sal` mide los bucles con su reloj de posiciones (`bk_clock`, `w_start`/`w_end`) y ya daba `E_BORROW`: la divergencia era solo del arranque.
- **Tests** (en `tests/lang/ownership/`):
  - `err_borrow_live_across_loop.sal` (uso en la condición), `err_borrow_live_across_loop_body.sal` (uso en el cuerpo antes del `push`) y `err_borrow_live_across_loop_break.sal` (con `break`), los tres `E_BORROW`;
  - `borrow_in_loop_per_iteration_ok.sal` (`exit: 8`): un préstamo hecho en el cuerpo acaba en su vuelta, y uno cuyo último uso es anterior al bucle no entra en él.
- **Comprobación.** Ningún `.sal` del repo cambia de resultado.

### Fase 1: rango y préstamo (hecha, 2026-12-03)

Lexer (`..` y números), parser, `fmt`, `desugar_for`, la SPEC y los tests de abajo, en los dos compiladores.

- **Sin builtin `for_len`.** El desugar llama a `list_len` y `list_get` sobre el local oculto `__forN_xs`; `infer` reconoce ese local en `list_len` y da los `E_TYPE` de `for` (iterable que no es `List`, `&mut List`, `List` por valor). `for x in xs` con `xs: &List[T]` (un parámetro) vale: es la misma forma.
- **Sombra de `let`.** El cuerpo empieza con `let x = …`, que tiene que ocultar un `x` de fuera solo dentro del cuerpo. Eso destapó dos fallos que ya existían con `let` en un `while`, arreglados aquí:
  - arranque, `collect_assigned_block` (`src/ir.rs`): un nombre que liga un `let` anterior del mismo bloque ya no se arrastra como variable del bucle (antes `x = …` tras `let x` pisaba el `x` de fuera);
  - selfhost: `infer` no trata un `let` como reasignación (`infer_check_rebind`); `fuse.sal` da a cada `let` un enlace propio que recuerda el que oculta y `kill_new_binds` lo devuelve al cerrar el ámbito; `assigned_block` filtra los nombres ligados por `let`; el camino C desde el AST renombra los `let` que ocultan (`selfhost/emit/shadow.sal`).
- **Préstamos en el selfhost.** Un préstamo que vive en un bucle se ensancha hasta `we + 1` (el último evento del cuerpo incluido), como el arranque, que lo alarga hasta el final del bloque: un `push` como última sentencia del cuerpo es `E_BORROW` (`tests/lang/ownership/err_borrow_live_across_loop_last.sal`).
- **Nombre nuevo en el cuerpo de un `while`.** Se infería sobre el entorno de fuera, así que un nombre asignado por primera vez en el cuerpo (o un `let`) seguía visible tras el bucle y el arranque daba `E_INTERNAL` en LLVM. Ahora el cuerpo es un bloque propio, como una rama de `if` (`Stmt::While` en `src/infer.rs`, `infer_while` en el selfhost): usarlo después es `E_TYPE`. En el selfhost, además, `y.len()` sin `y` daba un `sal_y.len` sin error (`infer_dotted_other`). Tests: `err_while_local_after_loop.sal`, `err_while_let_after_loop.sal`, `while_outer_assign_kept.sal`, `types/err_method_unknown_receiver.sal`.
- **`..` suelto.** Es `E_PARSE` en los dos (el selfhost tenía una rama que convertía cualquier token inesperado en `0`).
- **Paridad.** Los `for_*` válidos y `let_shadow_assign_in_loop.sal` dan la misma IR en las dos cadenas y están en `PARITY_FILES`.

### Fase 2: por valor (hecha, 2026-12-03)

`for x in xs` con una `List` propia, en los dos compiladores: `resolve_by_value` (`src/for_loops.rs`) y `for_resolve` (`selfhost/front/for_loops.sal`), `list_reverse` en el runtime y en cada pase. Con esto `for k in d.keys()` recorre las claves de un `Dict`.

- **Por qué no `list_take`.** Dejar huecos vacíos obligaba a que toda la glue de lista los tolerara. `reverse` + `pop` usa solo lo que ya existía.
- **Elementos de una lista que llega con dueño.** Drops no soltaba lo que `pop` saca de una lista movida desde otro local (`v = ks`), de `d.keys()` / `d.values()` (las copias de `String` del runtime) ni de `xs.clone()`. Era una fuga anterior que el `for` por valor hacía corriente. `note_owned_list` (`src/drops.rs`) y `dr_note_owned_list` (`selfhost/ir/drops.sal`) le dan a esa lista la clase de elemento de su origen, o `free` si es una `List[String]`. El selfhost no tiene tipos en drops: apunta los `dict_new[K, V]` con `String` y lee el texto del tipo de los parámetros (el parser lo escribe con espacios: `&List [String ]`).
- **Ids de sentencia en el selfhost.** Las sentencias que crea `desugar_for` tenían id 0, y `drops.sal` asocia los movimientos al id: la lista movida no se soltaba. Ahora llevan ids propios desde 2^51 (los de `parallel` empiezan en 2^50), y el `list_reverse` de `for_resolve` usa el id de su `let` más 2^52.
- **Préstamo que acaba justo antes del bucle (selfhost).** `bk_widen_one` alargaba también un préstamo cuyo fin exclusivo coincidía con el principio del `while` (`xs.pop()` como sentencia y luego `while`, dentro de un `if`): `E_BORROW` falso. Ahora solo alarga si hay un uso dentro, como `finish` en `src/borrowck.rs`.
- **`list_len` en un módulo sin preludio (arranque).** El preludio define envoltorios con nombre de builtin (`fn list_len(xs: &List[Int])`), y `qualify` rechazaba la llamada desde un módulo que no lo importa: cualquier `for` sobre una lista, también el de la fase 1, en un grafo de módulos. Un builtin del runtime es siempre visible (`check_call_visible`).
- **Tests.** `collections/for_value_strings.sal`, `for_value_ints.sal`, `for_value_break.sal`, `for_value_keys.sal`, `for_value_param.sal`, `for_value_clone.sal`, `for_value_dict_param.sal`; `control_flow/err_for_value_moved.sal` y `err_for_value_push_inside.sal` (`E_MOVED`); `drops/drop_pop_moved_list.sal` y `drop_pop_dict_keys.sal`; `modules/for_value_module.sal`. Sale `control_flow/err_for_by_value.sal`. Todos limpios con ASan en los dos; los válidos de un fichero, en `PARITY_FILES`.

### Fase 3: `Dict` prestado (hecha, 2026-12-22; P5 de [python-dictionaries.md](python-dictionaries.md))

`for k in d`, `for k in &d` y `for k, v in d.items()` sobre un `Dict` (o un `&Dict`), en los dos compiladores. A diferencia de una `List` propia, el `Dict` no se consume: el bucle lo presta, como `for (k, v) in &map` en Rust, y recorre su orden de inserción (P4).

- **Forma.** `for x in &xs` ya no se decide en `desugar_for`: como `for x in xs`, deja `__forN_v` y espera al tipo (`resolve_by_value` / `for_resolve`). Un `&List[T]` sigue siendo `__forN_xs` con `list_len`/`list_get`. Un `Dict` o `&Dict` (`Walk::Dict` en el arranque, banderas `"2"`/`"3"` en el selfhost) se reescribe con el cursor `$dict_iter_*`:

  ```text
  let __forN_xs = &d                                 # `d` propio; un `&Dict` se copia tal cual
  let __forN = $dict_iter_next(__forN_xs, 0)
  while __forN < $dict_iter_end(__forN_xs)
      let k = $dict_iter_key(__forN_xs, __forN)
      let v = $dict_iter_value(__forN_xs, __forN)    # solo con `for k, v in d.items()`
      __forN = $dict_iter_next(__forN_xs, __forN + 1)
      body
  ```

  El paso se busca también dentro del `if` en que `desugar_break` envuelve el cuerpo cuando tiene un `break`, y tras la bandera `__brkN` que pone delante del `while` (`dict_step` en `src/for_loops.rs`; en el selfhost, `fl_rename_block` lo encuentra al renombrar). Sin eso, un `break` dejaba el contador en `__forN + 1` y una entrada borrada daba panic.
- **Cursor.** `sal_dict_iter_end`, `sal_dict_iter_next`, `sal_dict_iter_key` y `sal_dict_iter_value` (`runtime/sal_runtime.c`) leen el vector de orden de P4: `next` salta las entradas muertas, `key`/`value` devuelven lo que guarda la ranura, sin copia. El préstamo de `__forN_xs` vive en todo el cuerpo, así que nada inserta, borra ni compacta mientras se recorre y una posición no cambia. Son internos: `$` en el AST, fuera de la superficie (`lowering_only_runtime_fn`).
- **Tipos.** `infer_dict_iter` (arranque) e `infer_t_dict_iter` (selfhost): una clave o un valor escalar (`Int`, `Float`, `Bool`, `Symbol`) por valor, otro como `&K`/`&V`; `&mut Dict` es `E_TYPE`, y `d.items()` solo presta los valores que presta `d[k]` (`dict_shared_lookup_supported`; un struct daba doble liberación, así que es `E_TYPE` hasta que `d[k]` lo preste). Antes de resolver, `list_get` de un `__forN_v` que es un `Dict` ya se tipa como la clave, para que la primera inferencia llegue a los bucles siguientes de la misma fn.
- **Dos variables.** `for k, v in` (`Stmt::For.value` en el arranque; el campo `ty` de la sentencia de clase 7 en el selfhost) exige `x.items()` como iterable; el desugar se queda con `x` y añade el `let v`. Con otro iterable es `E_TYPE` en el desugar; con un `x` que no es `Dict`, en la inferencia (`$dict_iter_value`).
- **Préstamos y memoria.** El borrow checker trata el cursor como `list_get`: prestan su primer argumento (`param_kind` en `src/borrowck.rs`, `rf_name` en `selfhost/sem/borrowck.sal`). `put`, `remove`, `clear`, `d[k] = v`, `delete` o mover `d` en el cuerpo son `E_BORROW`. Drops no suelta `k` ni `v`. Los válidos dan la misma IR en las dos cadenas y pasan limpios con ASan.
- **Tests.** `collections/dict_for_*.sal` (claves, `&d`, `items`, valores prestados de varios tipos, claves `Int`/`Symbol`, parámetro `&Dict`, `break`/`return`, temporal, entradas borradas con y sin `break`, dos bucles anidados sobre el mismo `Dict`, vacío y `clear`, la instantánea `keys()` que deja mutar) y sus `E_BORROW`/`E_TYPE`; `control_flow/err_for_dict.sal` pasa a ser `for_dict_ref.sal` (válido). `dict_for_key_outlives_dict_rejected.sal` lleva `selfhost-xfail`: el selfhost tampoco ve, con `for x in &xs`, una referencia del bucle que sobrevive a su referente.

### Fuera de este subplan

- `&mut xs`.
- Iterar `String` o `Bytes` directamente.
- `..=`, paso, `rev`.
- `continue`.
- Rangos como valores (`r = 0..n`).
- Iteradores o protocolos de iteración.

Cada uno es una construcción nueva con su propio cambio de SPEC.

## Archivos (arranque)

| Pase | Archivo | Qué |
|------|---------|-----|
| Léxico | `src/lexer.rs` | `TokenKind::DotDot`; el número no se come `..` |
| AST | `src/ast.rs` | `Stmt::For { var, iter: ForIter::{Range(a, b), Ref(e), Value(e)}, body, span }`, `AST_SCHEMA_VERSION` 11 |
| Parser / fmt | `src/parser.rs`, `src/fmt.rs` | la línea `for`; `..` fuera de la cabecera es `E_PARSE`; `fmt` conserva `for` |
| Desugar | `src/for_loops.rs` (nuevo), `src/compile.rs`, `src/main.rs`, `src/modules.rs` | `desugar_for`, en los mismos sitios que `desugar_break` y antes que él |
| Tipos | `src/infer.rs` | `list_len` de un `__forN_xs` (solo `&List[T]`, con el mensaje de `for`); fase 2: `for_iterables`, `list_get` de un `__forN_v` propio como `pop`, `list_reverse` |
| Por valor | `src/for_loops.rs`, `src/methods.rs`, `src/modules.rs` | fase 2: `resolve_by_value` tras monomorfizar; `unresolved` en la inferencia final |
| Módulos | `src/qualify.rs` | fase 2: un builtin es siempre visible |
| Drops | `src/drops.rs` | fase 2: `note_owned_list`; `list_reverse` presta |
| Préstamos | `src/borrowck.rs` | fase 0 |
| IR / LLVM | `src/ir.rs`, `src/llvm.rs`, `src/ownership.rs` | `let` que oculta en un `while` (fase 1); fase 2: `list_reverse` como `sal_list_reverse` |
| Runtime | `runtime/sal_runtime.c`, `runtime/sal_runtime.h` | fase 2: `sal_list_reverse`; fase 3: `sal_dict_iter_*` |
| Fase 3 (`Dict`) | `src/ast.rs`, `src/parser.rs`, `src/fmt.rs`, `src/for_loops.rs`, `src/infer.rs`, `src/borrowck.rs`, `src/drops.rs`, `src/ownership.rs`, `src/ir.rs`, `src/llvm.rs` | `Stmt::For.value`; `Walk`, `dict_cursor`, `dict_step`; `infer_dict_iter`; el cursor en las listas de builtins que leen su contenedor; `sal_dict_iter_*` en LLVM |

## Archivos (selfhost)

| Pase | Archivo | Qué |
|------|---------|-----|
| Léxico | `selfhost/front/lexer.sal` | `..` y números |
| AST | `selfhost/ast/tast.sal` | la sentencia `for` (un `kind` nuevo, con la variable, la forma y el cuerpo) |
| Parser | `selfhost/front/parser.sal` | la línea `for`; `desugar_for_loops` en las dos cadenas (`parse_program_post` y `parse_program_deferred_post`), entre `desugar_inline` y `desugar_break` |
| Desugar | `selfhost/front/for_loops.sal` (nuevo) | espejo de `src/for_loops.rs`, con ids de sentencia y offsets de llamada propios, como `inline_for.sal` |
| Tipos | `selfhost/sem/infer.sal` | `list_len` de un `__forN_xs`; `let` no es reasignación; fase 2: `IC.fors`, `list_reverse`, `E_INTERNAL` si queda un `__forN_v` |
| Por valor | `selfhost/front/for_loops.sal`, `selfhost/front/parser.sal`, `selfhost/pkg/modules.sal`, `selfhost/emit/emit.sal` | fase 2: `for_resolve` al final de `parse_program_resolve_methods`; `for_resolve_graph` tras `monomorphize_graph` |
| Préstamos | `selfhost/sem/borrowck.sal` | fase 0; préstamo ensanchado hasta `we + 1`; fase 2: solo si hay un uso dentro; `list_reverse` muta |
| Drops | `selfhost/ir/drops.sal`, `selfhost/sem/ownership.sal`, `selfhost/ast/ttypes.sal` | fase 2: `dr_note_owned_list`, `sdicts`; `list_reverse` presta |
| IR / C | `selfhost/ir/fuse.sal`, `selfhost/ir/ir.sal`, `selfhost/front/shadow.sal` (renombra tras el parse desde 2026-12-25; ver `13-ownership-rust.md`), `selfhost/emit/emit.sal` | `let` que oculta (`cx_bind_let`, `kill_new_binds`) |
| Fase 3 (`Dict`) | `selfhost/front/parser.sal`, `selfhost/front/for_loops.sal`, `selfhost/sem/infer.sal`, `selfhost/ast/ttypes.sal`, `selfhost/sem/borrowck.sal`, `selfhost/ir/drops.sal`, `selfhost/ir/ir.sal` | `for k, v in` en `ty`; `fl_items_base`, banderas `"2"`/`"3"`, `fl_sub_dict`, `fl_dict_next`; `infer_t_dict_iter`; el cursor como `list_get`; `runtime_name` `$dict_iter_x` → `sal_dict_iter_x` |

## Tests

Resultados escritos a mano según la SPEC (`# exit:` / `# stdout:` / `# error:`), en `tests/lang/control_flow/` salvo los de memoria:

- Rango:
  - `for_range_sum.sal`: la suma de `0..10` es 45;
  - `for_range_empty.sal`: con `a >= b`, ninguna vuelta;
  - `for_range_bounds_once.sal`: `b` es una llamada con efecto `io` que imprime; se imprime una vez, después de `a`;
  - `for_range_var_shadows.sal`: un `x: String` de fuera sigue igual tras `for x in 0..3`, y reasignar `x` en el cuerpo no cambia las vueltas;
  - `for_nested.sal`: dos `for` anidados con `break` en el de dentro.
- Préstamo:
  - `for_ref_list.sal`: `List[Int]`, `List[String]` (longitudes) y lista de structs con descriptor;
  - `for_ref_temp.sal`: `for k in &d.keys()`;
  - `for_break_return.sal`: `break` y `return` desde el cuerpo.
- Por valor (fase 2):
  - `for_value_strings.sal`: mueve cada `String` a una lista nueva;
  - `for_value_break.sal`: `break` a mitad con elementos `String`, struct con glue y enum sin visitar;
  - `for_value_moved.sal`: usar `xs` tras el bucle es `E_MOVED`.
- Errores:
  - `err_for_push_while_borrowed.sal` (`E_BORROW`);
  - `err_for_dict.sal`, `err_for_string.sal`, `err_for_mut_ref.sal` y `err_for_float_bound.sal` (`E_TYPE`, con el mensaje de `for`);
  - `err_dotdot_outside_for.sal` (`E_PARSE`).
- `tests/frontend.rs`: `for` sigue valiendo como nombre (`for = 1`); `0..n` da `Int`, `..`, `IDENT`.
- `tests/parse_and_fmt.rs`: `fmt` de un `for` es idempotente.
- `tests/memory_asan.rs`: `tests/lang/control_flow` no está en su lista, así que los `for_value_*` y `for_ref_*` van a `tests/memory/` (o se añade el área), sin informes de ASan/LSan.
- Selfhost:
  - `selfhost_meets_language_conformance` cubre los de `tests/lang`;
  - un programa con las tres formas entra en `PARITY_FILES` (`tests/selfhost_ir.rs`), con IR idéntica en las tres cadenas.
- `standard`: valorar una regla que proponga `for i in 0..n` en vez del `while` con índice a mano, una vez que el selfhost compile `for` (antes no se puede usar en `selfhost/`).

## Verificación

- `cargo test --test frontend --test parse_and_fmt --test semantics --test lang`
- `cargo test --test drops --test memory_asan -- --test-threads=1`
- `cargo test --test selfhost_ir -- --test-threads=1`
- `standard check` de cada `.sal` nuevo.

## El elemento `Copy` como `&T` (2026-12-28)

`x` de `for x in &xs`, y las claves y los valores de un mapa recorrido, conservan el tipo `T` cuando es `Copy` (`x + 1` lo lee por valor) y quedan marcados como prestados, igual que el payload de un `match` sobre `&E`: donde se espera un `&T` valen sin `&x`. Antes `f(x)` era `E_TYPE` en el arranque.

- **Arranque.** `walked_from` (`src/infer.rs`) reconoce el `let` que escribe `for_loops.rs` y marca el nombre con `lent_key`; `lend_payload` hace el resto. `note_walked` (`src/borrowck.rs`) le da los préstamos de `__forN_xs`: guardar `x` como `&T` y escribir `xs` después, o devolverlo de una lista local, es `E_BORROW`.
- **Selfhost.** `tt_walked_from` (`ast/ttypes.sal`) hace lo mismo para `infer` y para `bk_bind_walked` (`borrowck.sal`). `for x in xs` con `xs: &'a List[T]` daba `E_TYPE`, porque `infer_no_spaces` pegaba el lifetime al tipo.
- **Lista con dueño.** En `for x in xs` cada `x` es un `T` propio: se presta con `&x`, y `f(x)` sigue siendo `E_TYPE`.
- **Pendiente en el selfhost**, con `selfhost-xfail`: acepta un `T` con dueño donde se espera `&T`, y olvida los préstamos que un bloque interior añade a un struct de fuera.
- **Tests.** `collections/for_ref_copy_elem_{lent,returned}.sal`, `mapping/walk_copy_entry_lent.sal`, `ownership/err_for_ref_copy_elem_{outlives_write,returned_local}.sal`, `ownership/err_for_owned_copy_elem_lend.sal`.
