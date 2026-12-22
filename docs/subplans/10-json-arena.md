# JSON en sal: representación y plan (T85)

Checklist completo OpenCode (runtime, librerías, compilador): [11-opencode-parity.md](11-opencode-parity.md).

Este documento sustituye al «patrón arena» anterior. El patrón arena sigue siendo el núcleo, pero con
una representación concreta y con dos capas de API, y con lo que el lenguaje ya permite hoy (no hay
que tocar el compilador para la v1).

## 0. Decisión

1. **No usar `Dict` como árbol JSON.** Ni `Dict[String, JsonValue]` ni un DOM de enums con `Dict`
   dentro. Tres motivos verificables en la SPEC y en el runtime:
   - `dict_get` devuelve una **copia profunda** del valor (`sal_enum_copy` para un enum, con sus
     `String` y cajas). Navegar `a["x"]["y"]["z"]` copia el subárbol en cada paso: `Dict` convierte
     la navegación en cuadrática.
   - `dict_keys` daba **orden no especificado** cuando se escribió esto; T85 exige orden estable
     para paridad byte a byte con las capturas de OpenCode. Desde el 2026-12-22 la SPEC garantiza
     el orden de inserción (`python-dictionaries.md`, P4), pero los otros dos motivos siguen.
   - Cada entrada guarda la clave y la caja del valor: muchas asignaciones por nodo.
   `Dict[String, Int|String]` sigue siendo correcto para **mapas planos de configuración**, no para
   un documento.
2. **Implementación propia, y propia quiere decir tape plano**, como simdjson/yyjson: los nodos
   viven contiguos en un `List[JsonNode]` (sin una caja por nodo), cada nodo lleva **su clave y su
   cadena dentro**, y la estructura (hijo, tamaño) va en índices `Int` internos. Es la
   representación por defecto: orden estable por construcción, sin copias al navegar, liberación
   en una pasada.

   Corrección de la versión anterior de este documento: decía que «un struct con un `String` no
   tiene descriptor». **Es falso.** SPEC «Memoria» excluye del descriptor solo los structs con
   `List`, `Dict`, `Bytes` o parámetros de tipo; un campo `String` es `s` en el descriptor
   (`src/ir.rs::field_desc`) y una lista de esos structs guarda los campos en su propio bloque y los
   libera en el sitio (`desc_free_fields` en `runtime/sal_runtime.c`). Por eso el nodo puede llevar
   sus cadenas dentro y no hace falta la tabla de cadenas con índices.
3. **Un árbol de enums (`JsonValue`) no es la API principal.** Es cómodo de escribir y lo usan
   serde_json/Zig, pero en sal cada payload de enum va en caja (`sal_enum_copy`, `sal_enum_new`),
   así que cuesta ≥1 asignación por nodo más una por lista y por elemento de struct, y liberar es
   recursivo. Se ofrece solo como conversión explícita (`doc.to_value()` / `value.to_doc()`) para
   interoperar con `std/reflect`, nunca en el camino caliente.
4. **La API de trabajo es un cursor sobre el tape**, equivalente a `parseFromSlice(T)` de Zig o a
   `json.Unmarshal` de Go: decodificar directamente a structs del usuario sin materializar un DOM.
   En la v1 los decodificadores se escriben a mano con el cursor (2–4 líneas por struct); no hay
   derive (ver «Impacto en SPEC»).
5. La v1 **no añade primitivas ni builtins**. Usa lo que ya existe: `String.char/len/slice/index_of`,
   `Bytes.new/set_u8/write_str/view_mem`, `List`, `Result`, `str_to_f64_bits`, `f64_bits_to_str`,
   `int_to_str`. Todo lo demás (spans sin copia, UTF-8 estricto, `SIMD`, float shortest) queda en
   fases posteriores con su checklist de compilador.

   Ojo: **`String.to_int` no parsea**: está mapeado a `str_as_int`, la dirección de los bytes (SPEC
   «Frontera de asas»). Los enteros se parsean en sal, byte a byte, con la gramática de JSON y
   comprobación de desbordamiento (que además es lo que queremos para decidir `i64` frente a `raw`).

## 1. Por qué el tape y no el árbol, con la literatura

| Representación | Dónde se usa | Coste en sal | Orden de claves | Navegación |
|---|---|---|---|---|
| `Dict[String, Value]` | Go `map[string]any`, serde_json `Map` (BTreeMap/IndexMap) | copia profunda en `get`; caja por entrada | no (sal) | O(1) con hash, O(n) con BTree |
| Árbol de enums | serde_json `Value`, Zig `std.json.Value` | 1 caja por nodo + lista + caja por struct | sí | O(1) |
| Tape plano de índices | simdjson (tape), yyjson, sajson | 1 solo bloque que crece; 0 por nodo | sí | O(1) por índice |
| On-demand (sin materializar) | simdjson ondemand | 0 por nodo; re-escanea | sí | perezosa |

Datos publicados que sostienen la elección: simdjson (tape) ~1.4 GB/s frente a RapidJSON 0.56 GB/s en
un fichero de 84 MB; yyjson (arena propia) 1.72 GB/s y 1.80 GB/s in-situ, por encima de simdjson y
muy por encima de RapidJSON/Nlohmann; en el benchmark kostya, simdjson on-demand 0.067 s frente a
Serde 0.11 s, RapidJSON 0.25 s, Go 0.86 s y Nlohmann 1.3 s. Zig `std.json.Value` guarda el objeto en
`StringArrayHashMap` (orden de inserción) y, además del número parseado, el texto original
(`number_string`): esa es la lección para precisión. Nuestro tape es el mismo compromiso que
simdjson/yyjson, sin SIMD.

Lo que **no** copiamos de simdjson en v1: el escáner SIMD de 64 bytes. Sal no expone intrinsics y el
runtime se compila con Clang; dejar que autovectorice un bucle de clasificación es posible, pero se
mide antes de escribirlo (fase 7), no antes.

### Consecuencia de layout

Lo que el runtime hace de verdad con `List[JsonNode]()` cuando `JsonNode` tiene campos `String`
(descriptor `S(iiiiiiiss)`, `sal_list_new_desc`):

- `l->flat` con `stride = 9`; no hay un bloque por nodo ni un puntero por elemento.
- `nodes.get(i)` devuelve un **puntero interior** a los 9 slots (`sal_list_get_typed`), así que leer
  campos no copia ni asigna.
- `push`/`set` copian los 9 slots (`memcpy`) y liberan la caja temporal sin liberar sus campos: las
  cadenas se **mueven** al tape.
- Soltar la lista libera cada `String` en el sitio (`desc_free_fields`), en una pasada, sin
  recursión por nodo.

Coste: 9 slots = 72 B por nodo. El gasto real no es el nodo sino **una asignación por token de
cadena** (cada clave y cada valor de tipo `str`), que es el precio de materializar y que la fase 7
(spans sin copia) puede quitar si el benchmark lo justifica. Los números **no** asignan: su texto
sale de `src[off..end]`.

## 2. Modelo de datos

```sal
struct JsonNode
    kind: Int     # 0 null, 1 bool, 2 num, 3 str, 4 array, 5 object
    flags: Int    # 1 = `val` lleva un i64 exacto; 2 = número fuera del rango de f64
    val: Int      # bool (0/1); i64; bits de f64; índice del primer hijo (contenedor)
    count: Int    # hijos (array) o miembros (objeto); 0 en escalares
    size: Int     # slots del subárbol, este nodo incluido (1 en escalares)
    off: Int      # byte del token en `src`
    end: Int      # byte siguiente al token en `src`
    str: String   # valor decodificado si `kind == 3`; `d""` en el resto
    key: String   # clave si es el valor de un miembro de objeto; `d""` en el resto
```

`struct JsonDoc`
- `src: String` — el documento original, dueño; de ahí sale el texto de cada número.
- `nodes: List[JsonNode]` — el tape, en preorden; `nodes[0]` es el **centinela** y `root` la raíz.
- `root: Int` — 1 en un documento normal; explícito para poder devolver subdocumentos.

El nodo 0 es un `null` con `str` y `key` vacías y `size = 1`; el nodo raíz real empieza en 1. Así
una vista «ausente» puede ser `node == 0` y sus accesores devuelven cadenas vacías sin ramificar y
sin asignar.

Sin tabla de cadenas. La cadena viaja en el nodo: `str` para un valor de tipo `str` y `key` para
cada miembro. Un nodo por miembro, no dos: el objeto guarda solo los valores y cada uno lleva su
clave.

Invariantes:
- Preorden: el contenedor se empuja **antes** que sus hijos y se **parchea** al cerrarlo (`val` =
  índice del primer hijo, `count`, `size`, `end`). El parcheo muta el nodo en su sitio con
  `nodes.get_mut(i)` y no asigna ni mueve sus cadenas. Un contenedor nunca tiene `str`, pero **sí**
  puede tener `key`: el de un objeto o array que es valor de un miembro (`{"a": {…}}`) se guarda
  en el nodo del contenedor al abrirlo y el parcheo lo conserva. Reconstruir el nodo con `list_set`
  borraría esa clave (y `dup` para salvarla asignaría), por eso se parchea campo a campo.
- Los hijos del nodo `i` ocupan `[i+1, i+size)`, y el siguiente hermano del nodo `j` está en
  `j + nodes.get(j).size`. **No hay puntero `next`**: `size` lo sustituye y además permite saltar un
  subárbol entero en O(1).
- `size` de un objeto = 1 + suma de los `size` de sus valores; `count` es el número de miembros.
- Claves duplicadas: se conservan todas en el tape y al serializar; la búsqueda devuelve la
  **última** (Go, serde_json y Zig). Se documenta y se prueba.
- Una clave realmente vacía (`{"": 1}`) y «no es miembro» no se confunden porque quien recorre un
  objeto ya sabe que sus hijos son miembros.
- Profundidad máxima: 512 (constante). Superarla es error, no desbordamiento de pila. El parser y el
  drop del tape son iterativos o acotados, nunca recursivos sin tope.

### Números

El texto original manda y no se copia: el token es `src[off..end]`.
- Sin `.`, `e`/`E`: se acumula en `Int` comprobando antes de cada `* 10 + d` que no se cruza
  `9223372036854775807` / `-9223372036854775808` (la aritmética de `Int` da la vuelta, no avisa). Si
  cabe, `val` lleva el entero y `flags` marca el bit 1. Si no cabe, `val` = bits de `str_to_f64_bits`
  (con bit 2 si es infinito) y `as_int` da `J_RANGE`; no se satura en silencio.
- Con fracción o exponente: `str_to_f64_bits` sobre el token ya validado, y `val` = bits. Si además
  el token cabe exacto en `i64` (p. ej. `1e2`), se guarda también el bit 1, pero `as_float` sigue
  siendo el camino por defecto.
- El serializador emite **el texto original** cuando el nodo viene del parser: conserva `1.0`,
  `1e400` y enteros de 30 dígitos. Solo formatea cuando el valor se construyó por API
  (`JsonDoc.num(…)`), con `int_to_str` o `f64_bits_to_str`.
- Magnitud fuera de `f64` (`1e400`): el texto se conserva y `as_float` da `J_RANGE`, no `inf`. Un
  `inf` de tarea no se convierte nunca en `"inf"` al serializar.

`str_to_f64_bits` es `strtod`, que acepta `inf`, `nan` y `0x…`: **el token se valida con la gramática
de RFC 8259 antes de llamarlo**. `NaN`/`Infinity` no existen en JSON: son error de parseo. Un valor
que empieza por `+` o `.` (`+1`, `.5`) es `J_NUMBER`; `nan` o `inf`, que no empiezan ningún valor,
son `J_UNEXPECTED`.

## 3. Parser

Una pasada, descendente recursivo con tope de profundidad, sobre `src.char(i)` (byte a byte). Lo
primero es empujar el centinela (nodo 0); el nodo raíz real queda en 1.

1. `skip_ws` (espacio, tabulador, LF, CR; en modo JSONC además comentarios y trailing commas).
2. `parse_value` según el byte: `{`, `[`, `"`, `t`, `f`, `n`, `-`/dígito.
3. Cadenas: se recorre hasta la comilla, `\` y secuencias `\uXXXX` (con pares surrogados, que se
   emiten como UTF-8; un surrogado suelto es error). Sin `\`, la cadena se copia en un solo `slice`.
   Con `\`, se decodifica a un `String` nuevo.
4. Se rechaza: coma final en modo JSON estricto, control `< 0x20` sin escapar, `\x`, números con
   cero inicial (`01`), `+` inicial, `.5`, `1.`, exponente vacío, literales mal escritos, basura tras
   el valor raíz, BOM (se acepta y se salta solo al principio).
5. Al abrir `{`/`[` se empuja el nodo del contenedor (con `val`, `count` y `size` a 0) y se
   recuerda su índice; al cerrarlo se comprueba que el delimitador coincide y se parchea con `val`
   = primer hijo, `count` y `size` = `nodes.len() - índice`, y `end` = byte tras el delimitador.
   Cada valor de un miembro se empuja con su clave ya en `key` (también cuando el valor es un
   contenedor, que la conserva en el parcheo), así que un miembro es un solo nodo. La `String` de
   una clave o de un valor se mueve al nodo al empujarlo (sin `dup`).

La recursión por valor está acotada (512). Si en la fase 7 se quiere quitar el tope, se pasa a una
pila explícita en `List[Int]` con la misma representación.

## 4. Acceso

El tape no se toca desde fuera. El API es un **cursor** `JsonView['a]` —un `&JsonDoc`, el índice del
nodo y el límite de su contenedor— y ningún `Int` aparece en el código del usuario. `node == 0` es
«ausente» (el centinela): no hace falta un `Option` alrededor de una referencia.

```sal
struct JsonView['a]
    doc: &'a JsonDoc
    node: Int      # 0 = ausente (el centinela)
    limit: Int     # primer índice fuera del contenedor que lo guarda (`next` se para aquí)

method JsonDoc.root(&self) -> JsonView
method JsonView.ok(&self) -> Bool          # node > 0
method JsonView.kind(&self) -> Int
method JsonView.len(&self) -> Int          # count
method JsonView.field(&self, k: &String) -> JsonView
method JsonView.at(&self, n: Int) -> JsonView
method JsonView.next(&self) -> JsonView    # hermano siguiente, O(1) con `size`
method JsonView.key(&self) -> &String      # clave del miembro; d"" si no lo es
method JsonView.str(&self) -> &String      # d"" si no es una cadena
method JsonView.raw(&self) -> String       # token original: src[off..end]
method JsonView.as_int(&self) -> Result[Int, JsonError]
method JsonView.as_float(&self) -> Result[Float, JsonError]
method JsonView.as_bool(&self) -> Result[Bool, JsonError]
```

`as_float` tiene un hueco conocido: un `Float` en ejecución ya es su i64 de bits, pero el lenguaje
no expone la reinterpretación inversa de `str_to_f64_bits` (`int_to_float` convierte el valor
numérico, no los bits). Hasta que la fase 6 añada ese builtin mínimo (SPEC, `src/`, `selfhost/` y
tests), el cursor ofrece `as_int` (con `J_RANGE` si no cabe) y `raw` (el texto original); `as_float`
se implementa entonces sobre la reinterpretación, no con otra copia del token.

Los accesores de campo no ramifican ni declaran `alloc`: `kind` es
`self.doc.nodes.get(self.node).kind`, y `key`/`str` son `&self.doc.nodes.get(self.node).key`
(`&` sobre el campo de un elemento prestado, que es como se devuelve un `&String`). Con `node == 0`
devuelven las cadenas del centinela. Comprobado con el arranque: un `struct View['a]` con
`doc: &'a JsonDoc`, métodos `-> View` con el lifetime elidido, accesores `&String` sin `alloc`, el
recorrido por `size` y el parcheo `nodes.set(i, Node(…, d"", d""))` compilan y ejecutan.

Ojo al escribir decodificadores: **`==` no está definido para `String`** (solo para `Int` y `Float`);
comparar una clave es `key.eq(k)` (`str_eq`), no `key == k`. Y `>=`, `==` numéricos valen `Int`
(0/1), no `Bool`: en una firma `-> Bool` se usa un `if`.

`key`, `str` y `raw` **prestan** del documento: navegar y comparar no copia. Un struct que quiera ser
el dueño de sus cadenas hace `.dup()` una vez; uno que pueda vivir lo mismo que el documento guarda
`&'a String` en sus campos, como `&str` en serde.

`at(n)` es O(n) (recorre `size` desde el primer hijo) y `next()` es O(1); recorrer un array entero es
un `while` con `next()`, O(n) total. No hay iteradores en el lenguaje todavía.

### Coste de `field`: por qué no es cuadrático

Hay dos formas de leer un objeto y las dos son lineales en el número de miembros:

- **Una pasada** con `len`, `at` (o `next`) y `key`: O(m) por objeto. Es la forma recomendada de
escribir un decodificador, y la que usa `serde`/`simdjson ondemand`.
- **`field` por clave**: recorre los miembros y compara claves con `.eq` (sin copiar), O(m) por
llamada y O(f·m) para f campos; con claves duplicadas devuelve la última. Con objetos de 3–10
miembros —lo habitual— es lo más rápido (y no asigna). Sobre un objeto ancho con muchas claves sí
escala mal.

Por eso: (a) el plan documenta la pasada única como patrón de decodificador, y (b) la fase 3b añade
un índice de miembros para objetos anchos: al cerrar un objeto con `count > 8` se guarda en un
`List[Int]` global un tramo de pares (hash FNV-1a de la clave, índice del valor) ordenado por hash;
`field` lo busca con bisección y verifica la clave, y una colisión se resuelve con los vecinos.
Coste: 2 `Int` por miembro, cero asignaciones por objeto (el tramo vive en una lista plana de
`Int`). Se retira si el benchmark de objetos anchos dice que pierde. Un `Dict[String, Int]` por
objeto también daría O(1), pero cuesta una tabla por objeto, y la mayoría de los objetos son
pequeños: se descarta.

## 5. Serialización

`serialize(doc: &JsonDoc, pretty: Bool) -> String` y `serialize_node(v: &JsonView, pretty: Bool) -> String`.

- Orden: el del tape. Sin `Dict`, sin ordenación implícita. Los hijos se recorren con `at`/`next`,
  O(n) por contenedor.
- Escritura eficiente con las primitivas existentes: un `JsonBuf` (`Bytes` + longitud, crecimiento
  por duplicación con `bytes_new` + `bytes_copy`). Los tramos sin escapar se copian con
  `write_str(off, s)`; solo los bytes que hay que escapar se escriben con `set_u8`. Nada de
  concatenar un `String` por token.
- Escapes: `"` `\` `\b` `\f` `\n` `\r` `\t`, y `< 0x20` como `\u00XX`. Opcional: escapar `/` y
  no-ASCII (modo `ascii_only`) para paridad con capturas.
- `pretty`: dos espacios por nivel, `": "` tras clave, un elemento por línea, `[]`/`{}` vacíos en
  una línea.
- Números: `src[off..end]` si el nodo viene del parser; si no, `int_to_str` o `f64_bits_to_str`.
  `f64_bits_to_str` usa `%.17g`, que **no es la representación más corta** (`0.1` → `0.10000000000000001`): es JSON válido
  y redondea al mismo `f64`, pero rompe la paridad byte a byte. Fase 6 lo arregla en sal puro
  (recortar dígitos del `%.17g` y comprobar con `str_to_f64_bits` que los bits no cambian), sin
  primitiva nueva. Mientras tanto se documenta como hueco conocido en los tests de paridad.

## 6. JSONC

`jsonc_skip` ya existe y se reutiliza tal cual en el escáner: `#` y `//` hasta fin de línea (el
upstream de OpenCode usa `#` en algunos ficheros), y opcionalmente `/* */`, comas finales y claves sin
comillas si algún fixture lo exige. El modo se pasa como parámetro (`strict: Bool`), no como dos
parsers.

## 7. Errores

`JsonError` es un struct de std, no un diagnóstico del compilador: **no se inventan códigos `E_*`**.

```sal
struct JsonError
    code: Int    # constantes J_*
    off: Int     # byte en src
    line: Int    # 1-based, calculada al formatear
    col: Int
```

Constantes: `J_UNEXPECTED`, `J_EOF`, `J_TRAILING`, `J_DEPTH`, `J_ESCAPE`, `J_SURROGATE`,
`J_NUMBER`, `J_CONTROL`, `J_DUPLICATE` (solo en modo estricto opcional), `J_TYPE` (acceso con el tipo
equivocado), `J_RANGE`. `message(err, src)` da el texto con línea y columna.

Firmas de parseo en `std/json/parse.sal`: `json_parse(src: String, jsonc: Bool) -> Result[JsonDoc, JsonError]`
y `json_parse_copy(src: &String, jsonc: Bool)` para cuando el llamante conserva el texto. Son
funciones libres, no `JsonDoc.parse`: los métodos de un tipo solo se pueden definir en el módulo
que lo declara (SPEC «Métodos»), y `JsonDoc` vive en `tape.sal`.

## 8. API de trabajo: decodificar a structs

Camino recomendado para el uso habitual (peticiones/respuestas, sesiones):

```sal
struct Msg
    role: String
    content: String

static Msg.from_json(v: &JsonView) -> Result[Msg, JsonError] ! alloc
    r = v.field(&d"role")
    c = v.field(&d"content")
    if !r.ok()
        Err(json_missing(&d"role", v))
    elsif !c.ok()
        Err(json_missing(&d"content", v))
    else
        Ok(Msg(r.str().dup(), c.str().dup()))
```

No hay `?` en sal: el `if`/`match` es el equivalente, y el plan no añade azúcar al lenguaje. El
cursor basta para 2–4 líneas por struct; `json_missing` da un `JsonError` con el offset del objeto.
Para un objeto ancho, la misma función se escribe con una pasada (`len`/`at`/`key`) sin cambiar de
tipo.

`JsonValue` (enum espejo del `Value` de `std/reflect`) se ofrece solo como puente:
`v.to_value() -> JsonValue` y `JsonDoc.from_value(v) -> JsonDoc`. Sirve para `Reflect` y para
quien quiera un árbol cómodo; se documenta que copia y que es el camino lento.

### `@arena`

Dos modos, ambos ya soportados por el lenguaje:

- **Documento que sobrevive:** `parse` normal, devuelve `JsonDoc` con heap del hilo; se libera al
  salir del ámbito con la glue de `List`/`String`.
- **Parsear y usar en la misma llamada:** `@arena fn handle(body: &String) -> Int ! alloc` construye
  el doc en las páginas de la región; al volver se descartan enteras. Es el patrón «parser
  reutilizable» de simdjson, sin primitiva nueva. `@arena` no puede devolver el doc (el retorno es de
  stack) ni recibir `&mut JsonDoc` (solo `&mut List`/`&mut Dict`): la API de arena usa variables
  locales, no parámetros de salida.

`soso`: `str_to_f64_bits` depende de `strtod` y `f64_bits_to_str` de `snprintf`; si el destino no
los tiene, los números con fracción son `E_TARGET` allí. Los enteros y JSONC sí deben funcionar. Se
prueba en `tests/soso_target.rs` y se documenta en el skill de stdlib.

## 9. Archivos

| Ruta | Contenido |
|---|---|
| `std/json/tape.sal` | `JsonNode`, `JsonDoc`, `JsonView` (cursor) y construcción |
| `std/json/parse.sal` | escáner, parser, cadenas, números, `JsonError`, `json_parse` |
| `std/json/emit.sal` | `JsonBuf`, `serialize`, `pretty`, escapes, formato de números |
| `std/json/jsonc.sal` | ya existe; se queda el salto de comentarios y lo reutiliza el escáner |
| `std/json/build.sal` | se queda para cuerpos ad-hoc; se reescribe sobre `emit` y deja de concatenar |
| `std/json/arena.sal` | se retira en la fase 5, cuando `build.sal` migra a `emit`; `tape.sal` conserva los nombres `json_kind_*` |
| `std/reflect/reflect.sal` | sin cambios; el puente `to_value` vive en `std/json` |

`std/text/strutil.sal` mantiene `json_esc_content` como atajo de compatibilidad, pero el camino nuevo
es `emit`. `arena.sal` se queda hasta la fase 5 para no romper `test_json_arena.sal` ni los fixtures
del cop `stdapi`; nada nuevo lo importa. Los `@deprecated` actuales se conservan hasta migrar `std/http` y `tests/sal`.

Tests: `tests/sal/test_json_parse.sal`, `test_json_strings.sal`, `test_json_numbers.sal`,
`test_json_errors.sal`, `test_json_view.sal`, `test_json_lookup.sal`, `test_json_emit.sal`,
`test_json_roundtrip.sal`,
`test_json_jsonc.sal`. Los tres existentes (`test_json_build`, `test_json_esc`, `test_json_arena`)
se migran al API nueva en el mismo cambio que retira la vieja.

## 10. Fases

| Fase | Entrega | Criterio de aceptación |
|---|---|---|
| 0 | Este documento; corregir la afirmación «`Dict` solo Int/Float/Bool» del skill `sal-stdlib` | Hecho: el skill cita la SPEC y este plan |
| 1 | `JsonNode`/`JsonDoc` con `size` y cadenas en el nodo, parcheo de contenedores | Test de construcción manual, `size`/`count` y `str`/`key` |
| 2 | Parser estricto + JSONC, errores con offset | Acepta/rechaza el corpus de RFC 8259; tests de cada error |
| 3 | `JsonView` (`field`, `at`, `next`, `len`, `key`, `str`, `as_*`) | Tests de claves duplicadas, arrays vacíos, objeto ancho, anidamiento 512 |
| 3b | Índice de miembros para `count > 8` (si el benchmark lo pide) | Medir `field` sobre el fixture ancho, con y sin índice |
| 4 | `serialize` + `pretty` + escapes | Round-trip byte a byte de los fixtures (los números se reemiten desde `src[off..end]`) |
| 5 | `build.sal` sobre `emit`; `std/http` y SSE usan el cursor | `tests/sal` y `tests/t85_lib.rs` verdes |
| 6 | Formato float shortest en sal para números de API; `ascii_only`; `to_value` | Paridad de los cuerpos construidos; tests de `0.1`, `1e20`, `1e-7`, `-0` |
| 7 (opcional) | Spans sin copia (`JsonStr` + comparación en runtime) y/o escáner vectorizado | Solo con benchmark que demuestre la mejora; checklist completo de SPEC + `src` + `selfhost` |
| 8 (opcional) | UTF-8 estricto; decodificadores generados | Solo si aparece un consumidor real |

La v1 es la suma de 0–5. La fase 6 es la que cierra la paridad de OpenCode. Las fases 7 y 8 no se
empiezan sin números.

## 11. Benchmarks

Sin medida no hay afirmación de eficiencia.

- `benches/json/` con fixtures versionados (nada de red en CI): uno pequeño de sesión OpenCode, uno
  sintético de 1–5 MB con objetos anchos y arrays largos, uno de muchos floats, uno de muchas
  cadenas con escapes.
- `benches/json/bench.sal`: parsear, contar nodos y serializar; imprime ns y MB/s. Lo conduce
  `tests/bench_json.rs` como `tests/bench_runtime.rs`.
- Medir también asignaciones: `--instrument` da los eventos de `alloc`/`free`, y con `--sanitize` se
  comprueba que no queda memoria viva tras soltar el doc.
- Líneas base a comparar, todas medidas en la misma máquina: (a) el código ad-hoc actual
  (`extract_quoted_after`), (b) tape, (c) árbol de enums, (d) `Dict[String, JsonValue]` solo para
  documentar por qué se descarta. Los resultados se anotan en este documento antes de fijar metas.

## 12. Impacto en SPEC y en los dos compiladores

- **v1 (0–6): ninguno en el arranque.** Es `std/` en sal sobre builtins existentes. Se verifica con
  `cargo run -- test`, `cargo test --test t85_lib --test std_io_linux` y, si `std/json` entra en
  `corpus/`, `cargo test --test selfhost_ir -- --test-threads=1`.
- **Selfhost:** `str_to_f64_bits` y `f64_bits_to_str` están en el arranque (`src/infer.rs`,
  `src/llvm.rs`) pero el selfhost no los emite. Mientras no se añadan allí (cambio pequeño de
  compilador, con su test de paridad), `std/json` con números de fracción no está en el conjunto
  soportado por el selfhost; enteros y JSONC sí. Se declara, no se finge paridad.
- **Fase 7:** un builtin nuevo (`str_span_eq`/`str_span_hash` o un escáner) obliga a SPEC, al pase
  dueño, a `src/` y a `selfhost/`, con test en los dos. El plan es no necesitarlo.
- **Fase 8 (derive):** `Reflect` está reconocido por nombre en el compilador; un `@derive(Json)`
  sería un cambio de lenguaje con SPEC + `src` + `selfhost` + tests. Por eso la v1 usa cursor y
  decodificadores a mano.
- No se amplía la superficie del lenguaje para JSON: nada de `Dict` con orden, ni `String` mutable,
  ni `append`.

## 13. Riesgos

- **Formato de float:** `%.17g` no es shortest y `-0.0` sale `-0`. Afecta a los cuerpos que se
  construyen por API (peticiones), no a parse→emit, que reemite el texto original. Se cierra en la fase 6 con
  el recorte + reparseo, sin primitiva.
- **Profundidad:** sin tope, un documento hostil tumba el proceso. El tope 512 es parte del contrato.
- **Cadenas y claves materializadas:** una asignación por token de cadena, incluida cada clave. Es
  el coste dominante frente a simdjson/yyjson, que comparan claves por span. Si el benchmark de la
  fase 7 demuestra que domina, se pasa a `key` como span (`koff`/`kend`) con decodificación solo
  cuando la clave lleva escapes.
- **Parcheo de contenedores:** cerrar un objeto/array muta cuatro campos en su sitio
  (`get_mut`), sin asignar ni mover cadenas; la `key` del contenedor miembro se conserva. Si el
  parcheo volviera a ser un `list_set` que reconstruye el nodo, borraría esa clave o exigiría un
  `dup` por contenedor: no lo hagas.
- **`soso`:** sin `strtod`/`snprintf` los floats no están; se declara `E_TARGET` y se prueba.
- **Duplicados:** la política (último gana, todos se conservan al serializar) tiene que quedar en el
  documento y en los tests, o dos consumidores la interpretan distinto.

## Referencias

- Keiser y Lemire, *On-Demand JSON: A Better Way to Parse Documents?*, Software: Practice and
  Experience, 2024. <https://onlinelibrary.wiley.com/doi/10.1002/spe.3313>
- Langdale y Lemire, *Parsing Gigabytes of JSON per Second*, 2019. <https://arxiv.org/html/1902.08318v7>
- simdjson, *The Basics* y *Performance Notes*.
  <https://simdjson.github.io/simdjson/md_doc_2basics.html>
- yyjson, comparativas y diseño de arena. <https://github.com/ibireme/yyjson>
- `serde_json::Value` (BTreeMap por defecto, `preserve_order`).
  <https://docs.rs/serde_json/latest/serde_json/value/enum.Value.html>
- Zig `std.json`: `Value` con `number_string` y `StringArrayHashMap`; `Parsed(T)` con arena.
  <https://github.com/ziglang/zig/blob/master/lib/std/json.zig>
- Go `encoding/json/v2`, correspondencia tipos JSON ↔ Go. <https://pkg.go.dev/encoding/json/v2>
- RFC 8259. <https://datatracker.ietf.org/doc/html/rfc8259>
