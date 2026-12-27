---
name: sal-standard
description: >-
  Linter de estilo standard (standard/, escrito en sal): check y fix in situ.
  Usar al editar .sal, al aplicar buenas prácticas, al ampliar una regla que
  todavía no existe, al editar cops o fixtures, o tras cambios en
  str_concat/str_append, strdup, else+if anidado, if/elsif homogéneo → `match`
  (`Style/MatchIf`), if anidado con el mismo else (`&&`), o la llamada a un
  builtin que ya tiene método (`str_len` → `.len()`, `list_new[T]` → `List.new[T]`).
---

# Standard (linter de estilo)

Herramienta aparte de `sal fmt` y de `selfhost/`. **No** cambia la gramática ni los códigos `E_*` del compilador. Reescribe texto fuente con parches por bytes sobre tokens propios (`standard/lexer.sal`).

Las buenas prácticas de los `.sal` se aplican con `standard`, no solo a ojo. `check` señala lo que no cumple; `fix` reescribe el fichero cuando el aviso es la práctica acordada, y el diff se revisa.

Si una práctica se repite y ninguna regla la cubre, se le da esa capacidad a `standard` en el mismo cambio: cop, entrada en `run_all_cops`, fixtures y test. No dejarla como nota ni corregirla solo a mano. El linter puede crecer.

## Binario

Tras `cargo build --bins`:

- `target/debug/standard` (wrapper Rust en `src/bin/standard.rs` que compila y ejecuta `standard/main.sal`).

```bash
cargo run --bin standard -- check path/to/file.sal
cargo run --bin standard -- fix path/to/file.sal   # reescribe el fichero in situ
cargo run --bin standard -- fix path/to/file.sal --start N --end M
```

Como el wrapper compila `standard/main.sal` en cada llamada, a través de la caché de `target/incremental`, **no lances dos `standard` a la vez** sobre el mismo árbol (por ejemplo, dos sustituciones de proceso `<(standard check …)` en un `diff`). Se pisan el `module.ll` y clang revienta con `E_INTERNAL`. Para comparar avisos antes y después de un cambio, guarda cada salida en un fichero, una tras otra.

`--start` y `--end` son bytes UTF-8, intervalo semiabierto. Solo se aplican los arreglos cuyo span solapa `[N, M)`; el resto del fichero queda igual. Sin esos flags, `fix` reescribe el fichero entero. Un flag mal formado sale 2 y no escribe.

Salida de `check`: avisos en stderr (código tipo `Style/DupString`). Exit distinto de 0 si hay infracciones. Con `--error-format json`, una línea JSON por aviso, con `code`, `message`, `span` (`start`/`end` en bytes) y `fix` (texto de reemplazo, o `null` si no hay arreglo). La extensión usa ese `fix` como quick fix.

## Reglas actuales

| Cop | Qué hace |
|-----|----------|
| `Style/DupString` | `strdup("…")` → `d"…"` |
| `Style/Elsif` | `else` + bloque con un solo `if` → `elsif` (casos ambiguos solo avisan). Si hay sentencias antes del `if` o después de él en el mismo bloque, no se toca: mover el `if` a `elsif` dejaría esas sentencias solo en una rama (`else_tail_in.sal`) |
| `Style/MatchIf` | `if` con al menos un `elsif` y un `else` (sin él, al `match` le faltaría `_`: `E_TYPE`) sobre el mismo escrutado (`n == 1`, `s.eq("a") == 1`, `str_eq(s, "a") == 1`) → `match` con los mismos literales; cuerpos en bloque se conservan (`cop_matchif.sal`). Un solo `if`/`else` no se reescribe. No aplica con `break`, `return`, un `if` o un `match` anidado en algún cuerpo, condiciones heterogéneas o mezcla int/cadena. El `match` anidado deja el arreglo quieto: si un `if` interior pasa a `match`, la cadena exterior no se reescribe en el pase siguiente. `fix` puede necesitar varios pases si choca con `Style/Method` en `str_eq` |
| `Style/And` | `if A` cuyo then es un solo `if B`, y los dos `else` son el mismo bloque → `if A && B`. Si `A` o `B` tienen `\|\|` en la raíz, se parentizan. Un comentario que el parche tiraría solo avisa |
| `Style/StringPlus` | `str_concat` / `str_append` → `+`; cadenas de `var = str_append(var, …)` en varias líneas → una asignación con `+`. `str_append` ya no compila (`E_TYPE`, `String` es inmutable): el arreglo migra el código viejo |
| `Style/PlusLiteral` | `d"…"` operando de `+` → `"…"` (el `+` ya copia; no hace falta dup en constantes) |
| `Style/UnusedBinding` | `x = f(…)` o `x = a.f(…)` como sentencia cuyo nombre nadie más lee en su ítem (`fn`, `method`…) → la llamada sola. No aplica si la sentencia es la última de su bloque (su valor es el del bloque) ni si el nombre aparece en un `f"…#{x}…"`. Su `fix` quita `x = ` y, con `_x`, el `_` |
| `Style/StdApi` | Llamadas libres de `std` con reemplazo que no cambia ownership (`read_fd` → `Fd.new(…).read(…)`, `http_get` → `Response.get(…).raw`, `getcwd_str` → `Path.cwd()`, …); tabla cerrada en `cop_stdapi.sal` |
| `Style/Method` | Llamada a un builtin que ya es método (tabla de la SPEC): `str_len(s)` → `s.len()`, `list_push(xs, v)` → `xs.push(v)`, `bytes_copy(b, …)` → `b.copy(…)`, `int_to_str(n)` → `n.to_str()`, `float_pow(x, y)` → `x.pow(y)`, `list_new[T]()` → `List.new[T]()`, `dict_new[K, V]()` → `Dict.new[K, V]()`, `bytes_new(n)` → `Bytes.new(n)`, `char_to_str(c)` → `String.from_char(c)`, `strdup(s)` → `s.dup()`. El receptor se envuelve en paréntesis si no es un postfix (`(a - b).abs()`, `(1.5).sqrt()`). No toca `str_concat` ni `str_append` (los cubre `Style/StringPlus`), ni una definición `fn`, ni un nombre cualificado (`m.str_len`), ni el receptor que es un módulo importado (`import desc` y `str_len(desc)`; `desc.len()` sería una llamada a módulo), ni una aridad o unos argumentos de tipo que no coinciden (`list_new()`, `dict_new[Int]()`). `str_eq` no está en la tabla: también compara asas `Int` (`str_eq(handle, "…")`), que no tienen `.eq()`. Una asa `Int` de cadena no admite métodos: se envuelve con `str_from_int(a).len()` / `str_from_int(a).char(i)` |
| `Style/MapMembership` | `dict_has(d, "key")` → `("key" in d)`; `!dict_has(d, "key")` → `("key" not in d)`. Solo un receptor identificador y una clave literal String, Int o Symbol, sin imports ni redefinición local. Las expresiones calculadas mantienen la llamada de método: `in` evalúa la clave antes del mapa. |
| `Style/MapDelete` | `dict_remove(d, "key")` → `(delete d["key"])` preservando el resultado Bool; mismos límites de receptor y clave que `Style/MapMembership`. |
| `Style/MapWrite` | `dict_put(d, "key", 1)` → `d["key"] = 1`, solo como sentencia independiente, receptor identificador y clave y valor literales no asignantes, sin imports ni redefinición. No invierte el orden de evaluación de expresiones calculadas. |
| `Style/MapLiteral` | Une un literal vacío con anotación y al menos dos escrituras consecutivas por índice con claves y valores literales, conservando el orden y las claves repetidas. No cruza comentarios, expresiones calculadas ni límites ambiguos de bloque. |
| `Style/MapComprehension` | Une un literal vacío de `Dict[Int, Int]` y un bucle de rango entero constante con una sola escritura por índice, usando la variable del bucle y expresiones enteras sencillas sin efectos. No toca llamadas, comentarios ni cuerpos con varias sentencias. |
| `Style/MapUnion` | `d.update(other)` → `d |= other` si la línea previa declara un Dict con tipo y literal explícitos, el origen es un identificador y la llamada es una sentencia independiente. |
| `Style/MapSpread` | Inicialización tipada vacía seguida de `d.update(other)` → `{...other}` si no hay comentarios ni límites de bloque ambiguos; consume el origen sin copiarlo. |
| `Style/EmptyMap` | `let d: Dict[K, V] = Dict.new[K, V]()` → `let d: Dict[K, V] = {}` si ambos argumentos de tipo coinciden textualmente y la inicialización ocupa una línea. No toca bindings sin anotación, expresiones encadenadas ni otras construcciones. |
| `Style/ConstFn` | `fn`/`method`/`static` con nombre `^[A-Z][A-Z0-9_]*$`, sin parámetros (un `method` puede llevar solo `self`) y cuerpo que es una expresión constante → `NOMBRE = expr`. Las llamadas `NOMBRE()` y `Tipo.NOMBRE()` pierden los paréntesis. No toca efectos, parámetros, cuerpos con varias líneas o comentarios, atributos que no sean `@deprecated`, ni un `method` al que se llame con un receptor que no es un identificador (`g().NOMBRE()`) |

`sal fmt` **no** aplica estas sustituciones; para estilo de API de runtime usar `standard fix` o corregir a mano y dejar `standard check` limpio. La extensión de VS Code muestra los avisos de `standard check` junto a los `E_*`. Si el aviso trae reemplazo, la bombilla lo aplica. `SAL: Standard Fix` aplica `fix` al buffer entero, o solo a la selección si el editor tiene un trozo marcado (`--start`/`--end`).

## Layout

| Ruta | Rol |
|------|-----|
| `standard/main.sal` | CLI `check` / `fix`, orquesta cops |
| `standard/lexer.sal` | Tokens con spans; comentarios fuera del flujo; `TK_RSTRING` (`r"…"`) como en el compilador |
| `standard/patch.sal` | Avisos, parches sin solape, punto fijo |
| `standard/cop_*.sal` | Una regla por fichero |
| `standard/fixtures/` | Entrada/salida esperada |
| `tests/standard.rs` | Integración (compila `main.sal` una vez por proceso, borrando `target/sal-out` antes; copia el binario a `/tmp`; `--test-threads=1`) |

Al añadir o cambiar una regla: cop nuevo, enchufar en `run_all_cops` de `main.sal`, fixtures `_in.sal` / `_out.sal`, test en `tests/standard.rs`.

## Verificar

```bash
cargo test --test standard -- --test-threads=1
```

Tras editar cops, comprobar idempotencia: `fix` sobre `_out.sal` no debe cambiar nada.

Ver también [sal-verificar](../sal-verificar/SKILL.md) y [sal-fuente](../sal-fuente/SKILL.md).
