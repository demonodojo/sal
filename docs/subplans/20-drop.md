# Subplan: `Drop` de usuario (liberar recursos al salir del ámbito)

La autoridad de la superficie es [SPEC.md](../../SPEC.md). Este subplan fija la gramática, el texto de la SPEC, la bajada, los archivos, las fases y los tests.

**Estado (2026-12-05): hecho. El arranque y el selfhost comprueban y bajan `Drop` con la misma IR (`tests/lang/drop_impl/` sin marcas), y `std/io` tiene `OwnedFd` (fase 4).** El usuario aceptó las recomendaciones de D1, D4, D5 y D11 (2026-12-04). El resto se deriva de ellas o del modelo de Rust (AGENTS.md, regla 7).

## Problema

La memoria se libera sola: cada valor con dueño se suelta al salir de su ámbito con `drop.<Tipo>` («Liberación de locales»), también en `return`, `break` y `?`. Un recurso que no es memoria, no:

- `Fd` es un struct de un campo `Int`: es `Copy`, no tiene glue y soltarlo no cierra nada.
- Un `flock` se suelta con `LOCK_UN`, al cerrar el descriptor o al salir el proceso.
- Una conexión de Rust tras `extern fn` (p. ej. TLS) es un `Int` opaco que nadie libera.

Con `Result` y `?`, una salida temprana se salta el `close()` escrito después. Hoy se cierra a mano en cada rama.

## Por qué `Drop` y no `finally`/`defer`

- El modelo de memoria de sal es el de Rust (AGENTS.md, regla 7). En Rust esto es `impl Drop`.
- La glue `drop.<T>` ya se inserta en cada salida de cada ámbito, con banderas `__live` para los movimientos parciales. `Drop` solo añade una llamada al principio de esa glue: no hay un sitio nuevo donde insertar código.
- El cierre queda en el tipo, una vez, no repetido en cada función que abre el recurso.
- `finally`/`defer` serían construcciones ajenas al modelo que además conviven mal con los movimientos: ¿qué hace `defer f.close()` si `f` se movió?

## `@resource` sigue reservado

La SPEC reserva `@resource` (`E_PARSE`), que en el plan original del lenguaje es otra garantía: un tipo lineal que **no se puede** destruir sin consumirlo. `Drop` no lo sustituye ni lo implementa: con `Drop` el valor se destruye solo. Este subplan no toca `@resource`.

## Decisiones

### D1. Sintaxis (decidida)

Propuesta: un protocolo `Drop` del compilador, como el `Drop` de Rust, reclamado con la sintaxis de protocolos que ya existe:

```sal
struct File impl Drop
    fd: Int

method File.drop(&mut self) ! io
    close_fd(self.fd)
```

- `Drop` es un protocolo del compilador, no un item del preludio: el preludio solo entra con `import`, y un tipo con `Drop` no debería depender de eso. Su único método es `method drop(&mut self) -> Unit`. `any[Drop]` es `E_TYPE`.
- `impl Drop` en la cabecera, o el item `impl File Drop`, como cualquier protocolo.
- Falta el método o la firma no es `(&mut self) -> Unit`: `E_TYPE`, la regla de hoy para un método requerido. Los efectos de `drop` no tienen que coincidir con nada: los fija D6.
- En este corte, solo un `struct` sin parámetros de tipo: `impl Drop` en un `enum` es `E_TYPE`, y en un `struct` genérico, `E_PARSE` (la regla de hoy para cualquier protocolo).

Alternativa descartada: que baste con definir `method T.drop`. Un nombre de método no debería cambiar la semántica de movimiento del tipo sin que la cabecera lo diga.

### D2. Un tipo con `Drop` no es `Copy`

En Rust, `Copy` y `Drop` se excluyen. En sal `Copy` es estructural («un struct cuyos campos lo son»), así que la regla es: **un struct o enum con `impl Drop` nunca es `Copy`**, y tampoco lo es un struct que lo contiene. Se mueve como cualquier valor con dueño: usarlo después es `E_MOVED`.

- Un struct de un campo con `Drop` sigue teniendo la representación del campo (newtype transparente), pero tiene glue: `drop.<T>` llama a `T__drop` con una celda, como un receptor `&mut self` de hoy.
- Un tipo con `Drop` **no es «de stack»** a efectos de `@stack` y `@no_heap`: su liberación ejecuta código de usuario.

### D3. Orden

Como en Rust:

1. Los locales se sueltan en orden inverso de declaración (igual que hoy).
2. Dentro de un valor: primero `T__drop(&mut self)`, después sus campos con su glue, en orden de declaración.
3. En `x = nuevo`, el valor nuevo se calcula, después se suelta el viejo (con su `drop`) y `x` toma el nuevo (igual que hoy). Lo mismo al sobrescribir un campo (`p.f = v`) y en `list_set`/`dict_put` sobre una entrada existente.

### D4. Llamar a `drop` a mano (decidida)

- `x.drop()` directo es `E_TYPE` (Rust, E0040): ejecutaría el cierre y luego la glue otra vez.
- Para soltar antes de tiempo, `drop(x)`: una función del compilador (no hace falta importar nada) que mueve `x` y lo suelta, como `std::mem::drop`. Vale para cualquier valor con dueño; con un `Copy` no hace nada. Sus efectos no se suman al que llama: ya los tiene por tener `x` (D6). Si el módulo define su propia `fn drop`, gana la suya.

### D5. Sacar un campo de un tipo con `Drop`

`n = p.name` (movimiento parcial) o un `match` que mueve un payload de un tipo con `Drop` deja un valor a medias sobre el que luego correría `drop`. Rust lo prohíbe (E0509). Decidido: **`E_MOVED`**, porque es un movimiento que no se permite. Leer un campo `Copy` y prestar (`&p.name`) siguen valiendo.

### D6. Efectos

`drop` declara sus efectos como cualquier método (`! io`, `! alloc`, `! panic`); `gpu`/`tpu` en `drop` son `E_EFFECT`. La liberación es implícita y puede caer en cualquier salida, así que la regla se fija por lo que la función tiene, no por dónde se suelta: **una función que tiene un valor con dueño de un tipo con `Drop` (lo construye, lo recibe por valor, lo liga o llama a algo que lo devuelve) necesita los efectos de su `drop`**, también si después lo devuelve o lo mueve. Si no los declara, `E_EFFECT` en la función, como cualquier efecto que falta. Es más estricta que «donde se suelta», pero no depende del análisis de movimientos. Un tipo que contiene uno con `Drop` hereda sus efectos.

### D7. `clone`

`x.clone()` hace una copia profunda campo a campo. En un `File` duplicaría el descriptor y lo cerraría dos veces. Propuesta: **`clone` de un tipo con `Drop`, o de un struct, enum o contenedor que lo contiene, es `E_TYPE`**. Quien necesite copiar escribe su método (`method File.dup(&self) -> File`).

### D8. Contenedores, enums, `any[P]` e hilos

La glue de cada uno ya llama a `drop.<T>`; basta con que esa glue llame primero a `T__drop`:

- `List[T]`: un struct con `Drop` **no es describible**: no va en el bloque de campos con el descriptor `S(..)`, sino en un bloque por elemento con `drop.elem.<T>` (como hoy un struct con `List`). Así `pop`, `set` y soltar la lista pasan por la glue.
- `Dict[K, V]`, la caja de un enum (`Some(f)`, `Ok(f)`), `any[P]`, `Mutex[T]`, `Channel[T]` (lo que queda en la cola) y el `R` de un `Thread`: sin regla nueva.
- `xs.pop()` como sentencia suelta el elemento (ya lo hace).

### D9. `@arena`

- Al salir de una `@arena` se sueltan los locales (con su `drop`) y después se descartan las páginas: el orden de hoy ya ejecuta el `drop`.
- Guardar un valor con `Drop` en un `&mut List`/`&mut Dict` de parámetro dentro de una `@arena` es `E_TYPE`: esa escritura copia en profundidad (D7).

### D10. Pánico

Un pánico aborta el proceso: **no se ejecuta ningún `drop`**. El sistema operativo cierra descriptores y suelta `flock`. La SPEC lo dice ya para la memoria («un pánico puede fugar»); se amplía a los recursos.

### D11. Adopción en `std` (decidida: opción a)

`Fd` es `Copy` y se copia en 11 sitios de `std/` y en los consumidores (salkit, supercoder). Opciones:

- **(a) Recomendada.** `Fd` sigue siendo el descriptor crudo (`Copy`, como `RawFd`). Se añade un tipo dueño en `std/io` (`OwnedFd`, o `File`/`Socket`) con `impl Drop`, `as_fd(&self) -> Fd` e `into_raw(self) -> Int`. Nada existente cambia.
- (b) `Fd` pasa a `impl Drop`. Rompe todo el código que copia un `Fd`.

Los manejadores de `extern fn` (TLS) siguen el mismo patrón: un struct de un `Int` con `impl Drop` que llama a la `extern fn` de liberación.

### Fuera de este subplan

- `@resource` (tipos lineales).
- Reflexión: un tipo con `Drop` se describe igual (solo se lee por referencia); `from_dict`/`default` lo construyen y la glue lo suelta. Si aparece un caso que copie, es `E_TYPE` por D7.
- `extern fn`: un struct no cruza la frontera, con o sin `Drop`.
- Destino soso: `Drop` es independiente del destino.

## Texto de la SPEC

- «Protocolos»: el protocolo `Drop` del compilador (D1) y que su método no se llama a mano (D4).
- «Memoria»: `Copy` excluye `Drop` (D2); movimiento parcial (D5); `clone` (D7).
- «Liberación de locales»: el orden (D3), `drop.<T>` llama primero a `T__drop`, y el pánico (D10).
- «Funciones `@arena`» (D9) y «Atributos» (`@stack`/`@no_heap`, D2).
- «Efectos»: D6.

## Archivos

| Pase | Arranque | Selfhost |
|------|----------|----------|
| Protocolo y `drop(x)` | `src/protocols.rs`, `src/infer.rs` (builtin) | `selfhost/sem/protocols.sal`, `selfhost/sem/infer.sal` |
| Protocolos / tipos | `src/infer.rs`, `src/methods.rs` (firma de `drop`, `x.drop()` directo, `clone`) | `selfhost/sem/infer.sal`, `selfhost/sem/methods.sal`, `selfhost/sem/protocols.sal` |
| Copy | `src/borrowck.rs` (`is_copy`), `src/ownership.rs` (`is_copy_type_ext`), `src/specialize.rs` (`is_copy_capture`) | `selfhost/sem/borrowck.sal`, `selfhost/sem/ownership.sal`, `selfhost/sem/specialize.sal` |
| Movimiento parcial | `src/borrowck.rs` | `selfhost/sem/borrowck.sal` |
| Efectos | `src/effects.rs` | `selfhost/sem/effects.sal` |
| Glue | `src/ir.rs` (`struct_glue_fns`, `struct_glue_body`, descriptor), `src/drops.rs` (`struct_glue_candidate`, `struct_glue_release`) | `selfhost/ir/fuse.sal` (`struct_glue_fn`), `selfhost/ir/drops.sal`, `selfhost/emit/` (camino C) |
| Atributos | `src/attrs.rs` (`@stack`, `@no_heap`, `@arena`) | `selfhost/sem/attrs.sal` |
| std | `std/io/` (D11) | — |

La fase 0 confirma estos nombres antes de tocar nada.

## Tests

- `tests/lang/drop_impl/` (área nueva), con la cabecera escrita a mano:
  - `drop` corre al salir del ámbito, en `return`, en `break`, en `?` y al reasignar (exit/stdout con el orden).
  - Orden: locales en orden inverso; `drop` antes que los campos; struct anidado.
  - Movimiento: tras mover, se suelta una sola vez (el nuevo dueño); movido solo en una rama (`__live`).
  - Contenedores: `List`, `pop`, `set`, `Dict`, `Option`, `any[P]`.
  - `drop(x)` suelta antes de tiempo.
  - Errores: `E_MOVED` (usar tras mover, sacar un campo); `E_TYPE` (`x.drop()`, `clone`, firma de `drop` mal, guardar en `@arena`, `@stack`); `E_EFFECT` (soltar sin los efectos de `drop`).
- `tests/memory_asan.rs` cubre el área nueva: cero informes, también en el camino de `pop`/`set`.
- `selfhost_meets_language_conformance` sin `# selfhost-xfail:` al cerrar la fase 4.
- `tests/lang/ffi`: un manejador de `extern fn` con `Drop` se libera una vez.
- `std`: `tests/sal/` del tipo de D11 (se cierra el descriptor: una segunda lectura da `EBADF`).

## Fases

0. **Auditoría (hecha 2026-12-04: nada en el repo ni en los repos vecinos define `Drop`, `method T.drop` ni `fn drop`).** Confirmar dónde se asume que un struct de campos `Copy` es `Copy` o describible, y que ningún `.sal` del repo ni de los consumidores define ya un `protocol Drop`, un `method T.drop` o una `fn drop`. Tests de conformidad de la fase 1 con su resultado esperado.
1. **SPEC y comprobación.** Texto de la SPEC y este subplan; protocolo `Drop`, `Copy`, D4, D5, D6, D7, D9 y atributos en el arranque. Solo diagnósticos: nada se baja todavía.
2. **Bajada en el arranque.** Glue que llama a `T__drop`, newtype con celda, no describible, contenedores. `tests/lang/drop_impl` y `memory_asan` en verde.
3. **Selfhost.** Los mismos pases en `selfhost/`, misma IR (`PARITY_FILES`), conformidad sin marcas.
4. **std.** El tipo dueño de D11 y su test; documentación de `std/io`.

Cada fase pasa los tests de su pase (tabla de AGENTS.md), `memory_asan` desde la 2 y `selfhost_ir` en serie desde la 3.

## Bajada en el arranque (fase 2)

- `drop.<T>` llama primero a `T__drop`: un struct de varios campos le pasa su bloque; uno de un campo, una celda (`sal_cell_new`/`get`/`free`), y suelta los campos con lo que el método dejó (`emit_user_drop` en `src/ir.rs`). Un struct con `Drop` siempre tiene glue, aunque sus campos sean `Copy`.
- Un struct con `Drop` no tiene descriptor (`struct_desc`): la lista lo guarda en un bloque por elemento con `drop.elem.<T>`. Un campo struct con `Drop` se suelta con su glue (`field_drop`), no en línea.
- Los locales de un struct con `Drop` los suelta el pase de drops (`struct_glue_candidate`, `DROP_STRUCTS`), junto con los demás locales y en el mismo orden inverso; la cola de structs de `src/ir.rs` ya no los ve porque el pase los marca como movidos. Llevan bandera solo si alguna sentencia los mueve (`soft`), como las de Rust.
- `Dict[K, V]` con `V` que contiene un `Drop`: `sal_dict_set_drop` guarda la glue del valor en el runtime (`val_drop`), que la usa en `put` sobre una clave y al soltar el `Dict`; el local lo posee (`dict_args`).
- La caja de un enum (`Some(F(3))`) toma el tipo del payload de la expresión cuando contiene un `Drop`, y registra la glue aunque el struct sea de un campo (`enum_struct_glue_type`).
- `let o: Option[F] = …` anotado se suelta cuando el tipo contiene un `Drop` (`annotation_matches_release`).
- `try`: el pase de drops guarda en el nodo (`Expr::Try.on_err`) lo que un `return` soltaría en ese punto, y la bajada lo emite en el camino del fallo antes de volver. En todo programa desde el subplan 13 (antes, solo con `Drop`).
- `drop(x)` se reescribe tras parsear a `__sal_drop(x)`, una genérica `fn __sal_drop[T](x: T) -> Unit` que se añade al módulo (`desugar_drop_calls`); el efecto no se comprueba en ella.

## Huecos anteriores encontrados (fuera de este subplan)

Con tipos sin `Drop` siguen como estaban, porque el selfhost los baja igual y cambiarlos rompe la paridad; se cierran aparte, en los dos compiladores:

- `Some(P(1, s))` con el constructor dentro no suelta el struct del payload (`payload_field_type` solo mira un `Ident`).
- Un `let` anotado de tipo distinto de `String` (`let xs: List[Int] = …`) no se suelta.
- ~~El fallo de `try` no suelta los locales vivos.~~ Cerrado en el subplan 13 (2026-12-17): suelta lo que un `return` en ese punto, también lo movido a un argumento de una llamada que no corre.
- Un `Dict[K, V]` con `V` un struct sin descriptor (con una `List`, por ejemplo) no suelta sus valores.
- `1.to_str()`: el lexer toma `1.` como FLOAT; `1.5.to_str()` sí funciona.

## Comprobaciones en el selfhost (fase 3, primera parte)

- `selfhost/sem/protocols.sal`: `check_drop_claim` (struct, `T__drop` con `&mut self` y `Unit`, sin `gpu`/`tpu`), `protocol Drop` declarado es `E_TYPE`, y `ty_holds_drop` (struct, campos, variantes y argumentos de tipo). `parser.sal` cuenta también los `impl` de un enum para pasar por la comprobación.
- `Copy` excluye `Drop` en `own_is_copy_ext` (ownership, que usa el borrowck) e `infer_is_copy`; `tt_struct_has_drop` en `ttypes.sal`.
- `infer.sal`: `x.drop()` y `clone` de un tipo que contiene un `Drop` son `E_TYPE`.
- `borrowck.sal`: sacar un campo de un valor con `Drop` es `E_MOVED` (`bk_base_has_drop`).
- `attrs.sal`: un struct con `Drop` no es de pila (también en `@stack let f = File(3)` sin anotar, por el constructor) y `@arena` con `&mut List`/`&mut Dict` de `Drop` es `E_TYPE`.
- `effects.sal`: `fx_held_drop` suma los efectos de `T__drop` por los parámetros y por el tipo de cada llamada; `__sal_drop` no se comprueba.
- `front/drop_call.sal`: `drop(x)` → `__sal_drop(x)`; `parse_drop_fn` añade la genérica con sus posiciones tras las del módulo.

## Bajada en el selfhost (fase 3, segunda parte)

La IR es la del arranque en todos los programas de `tests/lang/drop_impl/` (`sal parity --selfhost`).

- `ir/fuse.sal`: `glue_user_drop` pone la llamada a `T__drop` (con celda si el struct es de un campo) al principio de `drop.<T>`. La tabla de drops recibe `dropimpl:drop.<T>`, `dropholder:<S>` (tiene o contiene un `Drop`) y `hasdrop:`. `dict_new` de un valor así emite `sal_dict_set_drop`. La caja de un enum toma el tipo de un constructor que contiene un `Drop` (`payload_field_text`) y registra la glue aunque el struct sea de un campo (`field_struct_glue`). `lower_try` baja las liberaciones del fallo.
- `ir/desc.sal`: un campo con `Drop` se suelta con `drop.<T>` (`drop_field_fn`), y la glue `clone.<S>` lo copia tal cual (nunca se llama: `clone` es `E_TYPE`).
- `ir/drops.sal`: `dr_branch_struct_kind` suelta los locales con `Drop` (`dr_drop_impl_kind`), también el que da `xs.pop()` de una lista de ellos (`delem`). Un `Dict` de valores con `Drop` es del local (`dx_val_ok`), y un `let` anotado se suelta si su tipo contiene un `Drop` (`dr_ann_matches`). Un `try` lleva sus liberaciones como `__try_rel(inner, { … })` (`dr_try_rel`, `dr_fill_try`), que `lower_try` deshace.
- `emit/cir.sal`: `sal_dict_set_drop` pasa la glue como puntero a función, como `sal_list_set_drop`.

## `OwnedFd` (fase 4)

`std/io/owned_fd.sal`: `struct OwnedFd impl Drop` con `new`, `as_fd(&self) -> Fd` e `into_raw(self) -> Int`. `drop` cierra el descriptor si no es negativo; `into_raw` lo pone a -1 antes de soltar `self`, como `mem::forget` en Rust. `new` e `into_raw` declaran `io` por D6 (tienen el valor). Test: `tests/sal/test_owned_fd.sal` (fin de ámbito, `drop(f)` e `into_raw`, con `flock` dando -EBADF en un descriptor cerrado).

Al escribirlo apareció un hueco de los dos compiladores: un parámetro `&T` cuyo cuerpo devuelve un campo (`self.n`) contaba como escape, y el que llamaba daba el valor por movido y no corría su `drop`. Ahora un `&T` de un struct con `Drop` sigue siendo de lectura (`ref_to_drop_struct`, `dr_ref_to_drop`); test `tests/lang/drop_impl/borrow_method_keeps_owner.sal`. Fuera de `Drop` la regla sigue como estaba.

Dos rarezas anteriores, fuera de este subplan: una sentencia `if` seguida de una línea que empieza por `(` se lee como una llamada (`E_TYPE: only direct calls supported`), y `sal fmt` quita `self` de `method T.f(self)`.
