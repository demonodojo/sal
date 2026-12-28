# Especificación del lenguaje sal (arranque)

La gramática de este documento es la definición del lenguaje. Es recursiva por la izquierda en las listas, en los operadores binarios y en los postfijos. Esa recursión es la asociatividad: la derivación izquierda de `1 - 2 - 3` es `(1 - 2) - 3`, la de `a.b.c` es `(a.b).c` y la de `f(x)(y)` es `(f(x))(y)`.

Los prefijos (`try`, `-`, `!`, `to`, `&`, `&mut`, `*`) y la lambda son recursivos por la derecha. `x => y => z` es `x => (y => z)` y `- - x` es `- (- x)`. Una reescritura recursiva por la derecha de los operadores no es esta gramática: cambiaría el árbol.

El lexer parte el fuente en terminales e inserta `NEWLINE`, `INDENT` y `DEDENT`. La sangría son espacios; un tabulador es `E_PARSE`. Una línea en blanco o con solo un comentario no abre ni cierra un bloque, tenga la sangría que tenga, y no añade `NEWLINE`. Entre líneas el parser acepta uno o más `NEWLINE`. Los comentarios `#` desaparecen en el lexer y no tienen producción.

`INT` es una secuencia de dígitos decimales (`35`). `FLOAT` lleva un punto: dígitos, `.` y dígitos opcionales (`0.35`, `35.`), o `.` seguido de dígitos (`.35` es `0.35`). No hay exponente (`1e3` es `1` seguido de `e3`). Un literal lleva un punto como mucho: el siguiente es un acceso a miembro, así que `1.5.to_str()` llama al método de `1.5` y `1.2.3` es `E_PARSE` (tras `.` va un nombre). Un `.` pegado a un dígito empieza un `FLOAT` solo si el carácter anterior no es de identificador ni `)`, `]` o `"`: `y.3` es un acceso a miembro (`E_PARSE`) y `x * .5`, `f(.5)` y `-.5` son números. `..` es siempre el de un rango (`0..5`). El `-` de `-.5` es el operador prefijo.

Mientras haya un `(` o un `[` sin cerrar, un salto de línea emite `NEWLINE` y no inserta `INDENT` ni `DEDENT`. En ese tramo el parser ignora `NEWLINE` antes de un operador, un operando, una coma o el cierre. La expresión sigue siendo una: `1 - 2 - 3` partido dentro de paréntesis es el mismo árbol que en una línea. Fuera de `(…)` y `[…]`, el salto de línea sigue terminando la sentencia.

## Superficie

- Indentación significativa; comentarios `#`.
- Bloque: la última expresión es el valor en los caminos que llegan al final; `return expr` o `return` termina la función en ese punto.
- `fn nombre(params) -> Tipo ! efectos` con efectos `io`, `alloc`, `panic`, `gpu`, `tpu`.

## Gramática

Los no terminales van en minúsculas. `ε` es la producción vacía. `IDENT`, `INT`, `FLOAT`, `STRING`, `DSTRING` y `FSTRING` son terminales del lexer. Lo demás entre comillas es terminal.

### Programa

```text
program      → item_list
item_list    → item_list item
             | ε
item         → import_def
             | attr_list struct_def
             | enum_def
             | frame_def
             | protocol_def
             | impl_def
             | attr_list fn_def
             | attr_list method_def
             | attr_list static_def
             | attr_list init_def
             | attr_list const_def
             | extern_def
attr_list    → attr_list attr
             | ε
attr         → "@" IDENT ("(" IDENT ")" | ε)

import_def   → "import" path import_as
import_as    → "as" IDENT
             | ε
path         → path "." IDENT
             | IDENT
             | STRING

struct_def   → "struct" IDENT type_params impl_clause suite_fields
suite_fields → NEWLINE INDENT field_list DEDENT
field_list   → field_list field
             | field
field        → IDENT ":" type

frame_def    → "frame" IDENT type_params suite_columns
suite_columns → NEWLINE INDENT column_list DEDENT
column_list  → column_list column
             | column
column       → IDENT ":" column_type
column_type  → "F32" | "F16" | "BF16" | "I8" | "String"

enum_def     → "enum" IDENT type_params impl_clause NEWLINE INDENT variant_list DEDENT
impl_clause  → "impl" protocol_list
             | ε
protocol_list → protocol_list "," protocol_ref
              | protocol_ref
protocol_ref → named_type
impl_def     → "impl" named_type protocol_list NEWLINE
protocol_def → "protocol" IDENT type_params NEWLINE INDENT protocol_method_list DEDENT
protocol_method_list → protocol_method_list protocol_method
                     | protocol_method
protocol_method_sig → "method" IDENT type_params "(" method_params ")" "->" type effect_clause NEWLINE
protocol_static_sig → "static" IDENT "(" param_list ")" "->" type effect_clause NEWLINE
protocol_method → protocol_method_sig
                 | "method" IDENT type_params "(" method_params ")" "->" type effect_clause suite
                 | protocol_static_sig
                 | "static" IDENT "(" param_list ")" "->" type effect_clause suite
variant_list → variant_list variant
             | variant
variant      → IDENT variant_payload
variant_payload → "(" type_list ")"
                | ε
type_list    → type_list "," type
             | type
             | ε

fn_def       → "fn" IDENT type_params "(" param_list ")" "->" type effect_clause suite
method_def   → "method" IDENT "." IDENT "(" method_params ")" "->" type effect_clause suite
method_params → "&" "mut" "self" "," param_list
              | "&" "self" "," param_list
              | "&" "mut" "self"
              | "&" "self"
              | "self" "," param_list
              | "self"
              | param_list
static_def   → "static" IDENT "." IDENT "(" param_list ")" "->" type effect_clause suite
init_def     → "init" IDENT "(" param_list ")" effect_clause suite
extern_def   → "extern" "fn" IDENT "(" param_list ")" "->" type effect_clause NEWLINE
const_def    → IDENT (":" type | ε) "=" expr
suite        → NEWLINE INDENT block DEDENT
type_params  → "[" type_param_list "]"
             | ε
type_param_list → type_param_list "," type_param
                | type_param
type_param   → "'" IDENT
             | IDENT
param_list   → param_list "," param
             | param
             | ε
ident_list   → ident_list "," IDENT
             | IDENT
param        → IDENT ":" type
effect_clause → "!" effect_list
              | ε
effect_list  → effect_list "," effect
             | effect
effect       → "io" | "alloc" | "panic" | "gpu" | "tpu"
```

### Bloque

```text
block        → line_list
line_list    → line_list line
             | ε
line         → attr_list "let" IDENT (":" type | ε) "=" expr
             | "return" (expr | ε)
             | "break"
             | "while" expr suite
             | "for" IDENT ("," IDENT | ε) "in" for_iter suite
             | "inline" "for" IDENT "in" IDENT "." "fields" suite
             | "parallel" suite
             | expr ("=" expr | compound_op expr | "|=" expr | ε)
compound_op  → "+=" | "-=" | "*=" | "/=" | "%="
for_iter     → expr ".." expr
             | expr
```

`inline` y `for` son contextuales: solo forman `inline for` al inicio de una línea de un bloque, y siguen valiendo como nombres. `in` es la palabra clave de los índices de `kernel`, y `fields` solo es una palabra en esa línea; otra en su lugar es `E_PARSE`. `x.[f]` es un postfijo de campo y cuenta como una cadena de campos para el lvalue. Su significado está en «Reflexión».

Si hay `=`, la izquierda tiene que ser un lvalue: `IDENT`, un postfijo que solo sea una cadena de campos, o un prefijo `*` (escribir a través de una referencia). Si no lo es, `E_PARSE`. En un campo (`p.a.b = v`) o en `*r = v` con `r: &mut T`, el valor tiene que ser del tipo del lugar (el del campo, o `T`), como en Rust; si no, `E_TYPE`. La cadena de campos empieza en un local o en una llamada que presta un bloque (una fn `-> &mut T`, `xs.get_mut(i)`): `at_mut(&mut c, i).tag = v` escribe en ese bloque, como en Rust, y suelta antes el valor sustituido. Si la llamada devuelve el struct por valor (`make().tag = v`), la escritura iría a un temporal que se suelta enseguida: es `E_TYPE`. A través de una referencia `&T` es `E_BORROW`. Un `IDENT` sigue la regla de reasignación de «Liberación de locales». La última línea que es una expresión sin `=` es el valor del bloque en los caminos que no terminan con `return`. Sin esa línea el bloque vale `Unit`; si la función no devuelve `Unit`, el error es `E_TYPE`.

`return expr` termina la función con `expr`; el tipo de `expr` tiene que ser el de la función o `E_TYPE`. `return` sin expresión solo si la función devuelve `Unit`. Vale en el cuerpo de la función y, anidado, en `if`, `elsif`, `else`, `while` y `match`. Dentro de `on` o de una lambda es `E_TYPE`. Tras un `return` que siempre se alcanza en el mismo bloque (otra sentencia o la cola) es `E_TYPE`. Un `while` no garantiza el retorno; un `if` sin `else` tampoco. Una rama que retorna no aporta valor al `if`/`match`; el tipo es el de las ramas que sí producen valor, y todas lo comparten (`E_TYPE` si no; `&String` no es `String`, se escribe `s.clone()`). Si todas las ramas retornan, la expresión diverge.

`break` sale del `while` más interno. Es una sentencia del cuerpo de un `while` o de un bloque `if` / `elsif` / `else` dentro de él; en cualquier otro sitio (fuera de un bucle, en un brazo de `match`, en `on`, en una lambda, en el valor de un `let`…) es `E_TYPE`, y también lo es el código que le sigue en el mismo bloque. Tras un `break` la condición del `while` no se vuelve a evaluar. El arranque lo reescribe antes de inferir tipos con una bandera local (`__brkN`); el `fmt` conserva `break`.

`for x in a..b` repite el cuerpo con `x` = `a`, `a + 1`, …, `b - 1`; con `a >= b`, ninguna vez. `a` y `b` son `Int` (si no, `E_TYPE`) y se evalúan una vez, en ese orden, antes de la primera vuelta: cambiar en el cuerpo lo que leían no cambia el número de vueltas. `for x in &xs`, con `xs: List[T]`, presta `xs` hasta que el bucle termina y liga `x` a cada elemento en orden, como `xs.get(i)` (`&T`; un `Copy` se lee por valor, y vale tal cual donde se espera un `&T`: `f(x)`, `let y: &T = x`); mutar o mover `xs` en el cuerpo es `E_BORROW`. `for x in xs` con `xs` que ya es un `&List[T]` (un parámetro) hace lo mismo. `for x in xs` con una `List[T]` propia (un local, un parámetro por valor o un temporal como `xs.clone()` o `d.keys()`) la consume, como `IntoIterator` de `Vec` en Rust: mueve `xs` al bucle (usarla después, también en el cuerpo, es `E_MOVED`) y mueve cada elemento, en orden, a `x: T`, que es su dueño; los que no se visitan (por `break` o `return`) se sueltan con la lista al salir. `for k in d` y `for k in &d`, con `d: Dict[K, V]` (un local, un parámetro `&Dict` o un temporal), **no** consumen `d`, a diferencia de una `List` propia: el bucle presta `d` hasta que termina y liga `k` a cada clave en orden de inserción (el de «Colecciones»), como `&K`, o por valor si `K` es `Int` o `Symbol`; `d` sigue usable después. `for k, v in d.items()` presta `d` igual y liga además `v` al valor de cada entrada, como `&V` o por valor si `V` es `Copy` (`Int`, `Float`, `Bool`, `Symbol`): ni las claves ni los valores se copian. Mientras dura el bucle, mutar o mover `d` en el cuerpo (`put`, `remove`, `clear`, `d[k] = v`, `delete`, moverlo) es `E_BORROW`, y una clave o un valor prestados no sobreviven a `d` (`E_BORROW`); `k.clone()` saca una copia. `d.keys()` y `d.values()` siguen siendo listas propias (una instantánea): `for k in d.keys()` consume la lista, no `d`, y el cuerpo puede cambiar `d`. Un `struct` con `IterableMapping` («Diccionarios») se recorre igual, en su propio orden: `for k in m`, `for k in &m` y `for k, v in m.items()` lo prestan hasta el final del bucle, con las mismas reglas para `k`, `v` y el cuerpo. El bucle tiene los efectos que declaran los métodos del recorrido (`panic` si `key_at` lo declara; en un `Dict`, ninguno), y dentro de una función genérica una clave o un valor cuyo tipo es un parámetro se presta (`&K`, `&V`), sea cual sea la instancia. Un mapa sin ese protocolo es `E_TYPE`. Dos variables (`for k, v in`) solo valen con `x.items()` de un `Dict` o de un mapa con `IterableMapping` como iterable; con otro iterable es `E_TYPE`. Son `E_TYPE` un `&mut List[T]`, un `&mut Dict[K, V]` (o `&mut` de otro mapa) o `&mut xs`, y cualquier otro iterable (`String`, `Bytes`…). El iterable de `&expr` que no es un lugar (un temporal) vive hasta el final del bucle, también el de `for k in f()` con `f() -> Dict`. `x` es una ligadura nueva en cada vuelta: sombrea un nombre de fuera solo en el cuerpo, puede ser de otro tipo, y reasignarla no cambia la vuelta siguiente. `break` sale del `for` más interno y `return`, de la función. `for` es contextual: solo forma un bucle al inicio de una línea de bloque, seguido de `IDENT` y `in` (o de `IDENT`, `,`, `IDENT` y `in`), y sigue valiendo como nombre. `..` solo vale en la cabecera de un `for`: en cualquier otro sitio es `E_PARSE`. `1..2` son dos `Int` y `..`; `1.5` sigue siendo un `Float`. El arranque reescribe el `for` antes de inferir tipos como un `while` dentro de un `if true`, con locales ocultos `__forN`; `for x in xs` y `for x in &xs` deciden su forma por el tipo de `xs` una vez monomorfizado el programa (una `List` propia se vacía con `pop` tras darle la vuelta; un `Dict` se recorre con un cursor de posiciones de su orden de inserción que salta las entradas borradas, y otro mapa, con las llamadas a `first_position`, `next_position`, `key_at` y `value_at`). El `fmt` conserva `for`.

Un `let` sombrea el nombre hasta el final de su bloque: asignar el nombre después, en ese bloque o en uno anidado, escribe la ligadura del `let`, y la de fuera conserva su valor al salir del bloque (también en el cuerpo de un `while`). Un nombre que se asigna por primera vez dentro de un bloque anidado (una rama de `if`, `elsif` o `else`, el cuerpo de un `while`, un brazo de `match`) también acaba con ese bloque, como en Rust: usarlo después es `E_TYPE`. Un nombre ligado antes del bloque y asignado dentro conserva tras él el último valor asignado.

`parallel` es una palabra clave (no vale como nombre) y solo empieza una línea de bloque. Su significado está en «Hilos» (`parallel`).

### Expresiones

```text
expr         → "try" expr
             | lambda
lambda       → or "=>" expr
             | IDENT "=>" suite
             | "(" ident_list ")" "=>" expr
             | "(" ident_list ")" "=>" suite
             | or
or           → or "||" and
             | and
and          → and "&&" cmp
             | cmp
cmp          → cmp "==" bor
             | cmp "!=" bor
             | cmp "<"  bor
             | cmp "<=" bor
             | cmp ">"  bor
             | cmp ">=" bor
             | cmp "in" bor
             | cmp "not" "in" bor
             | bor
bor          → bor "|" bxor
             | bxor
bxor         → bxor "^" band
             | band
band         → band "&" shift
             | shift
shift        → shift "<<" add
             | shift ">>" add
             | add
add          → add "+" mul
             | add "-" mul
             | mul
mul          → mul "*" unary
             | mul "/" unary
             | mul "%" unary
             | unary
unary        → "-" unary
             | "!" unary
             | "to" place unary
             | "&" "mut" unary
             | "&" unary
             | "*" unary
             | "delete" postfix
             | postfix
postfix      → postfix "(" arg_list ")"
             | postfix "(" arg_list ")" IDENT "=>" expr
             | postfix "(" arg_list ")" IDENT "=>" suite
             | postfix "(" arg_list ")" "(" ident_list ")" "=>" expr
             | postfix "(" arg_list ")" "(" ident_list ")" "=>" suite
             | postfix IDENT "=>" expr
             | postfix IDENT "=>" suite
             | postfix "(" ident_list ")" "=>" expr
             | postfix "(" ident_list ")" "=>" suite
             | postfix "[" type_arg_list "]" "(" arg_list ")"
             | postfix "[" expr "]"
             | postfix "." IDENT
             | postfix "." "[" IDENT "]"
             | primary
arg_list     → arg_list "," expr
             | expr
             | ε
type_arg_list → type_arg_list "," type_arg
              | type_arg
type_arg     → type
             | INT
             | "?"
primary      → INT
             | FLOAT
             | "true"
             | "false"
             | STRING
             | DSTRING
             | FSTRING
             | SYMBOL
             | IDENT
             | "(" ")"
             | "(" expr ")"
             | tensor_lit
             | map_lit
             | on_expr
             | match_expr
             | if_expr

tensor_lit   → "tensor" "[" row_list "]"
row_list     → row_list "," row
             | row
row          → "[" elem_list "]"
elem_list    → elem_list "," expr
             | expr
             | ε

map_lit      → "{" map_entries "}"
             | "{" map_entry comp_clauses "}"
comp_clauses → comp_clauses comp_clause
             | comp_for
comp_clause  → comp_for
             | "if" expr
comp_for     → "for" IDENT ("," IDENT | ε) "in" for_iter
map_entries  → map_entry_list ("," | ε)
             | ε
map_entry_list → map_entry_list "," map_entry
             | map_entry
map_entry    → IDENT ":" expr
             | STRING ":" expr
             | SYMBOL ":" expr
             | "[" expr "]" ":" expr
             | "..." expr
             | IDENT

on_expr      → "on" place kernel_head suite
kernel_head  → ε | "kernel" kernel_spec | "kernel"
kernel_spec  → IDENT ("," IDENT)* "in" type
match_expr   → "match" expr NEWLINE INDENT arm_list DEDENT
arm_list     → arm_list arm
             | arm
arm          → pattern "=>" arm_body
arm_body     → expr
             | suite
pattern      → "_"
             | INT
             | STRING
             | RSTRING
             | SYMBOL
             | IDENT "." IDENT "(" pattern_list ")"
             | IDENT "(" pattern_list ")"
             | IDENT
pattern_list → pattern_list "," pattern
             | pattern
             | ε
if_expr      → "if" expr suite elsif_list ("else" suite | ε)
elsif_list   → elsif_list "elsif" expr suite
             | ε
```

`()` es el único valor de tipo `Unit` (como en Rust). Vale donde se espera un `Unit`: el payload de `Ok(())` en un `Result[Unit, E]`, un `let u: Unit = ()` o la cola de una función que devuelve `Unit`. En ejecución es la palabra `0`, el mismo valor que tiene un bloque sin cola. Donde se espera otro tipo es `E_TYPE`. Entre los paréntesis no cabe nada más: `(,)` es `E_PARSE`.

`&&` y `||` son los operadores lógicos. Toman valores de verdad: `Bool`, o `Int` donde distinto de cero es verdadero (como la condición de `if` y `while`), y devuelven `Bool`. Cualquier otro tipo es `E_TYPE`. Cortocircuitan: `a && b` no evalúa `b` si `a` es falso, y `a || b` no evalúa `b` si `a` es verdadero. El valor es siempre `true` o `false`, aunque el operando sea `Int`. Una comparación escalar sigue valiendo `Int` (`0` o `1`).


La lambda acepta `x => expr` y `(x, y) => expr`; el bloque indentado tras `=>` también vale. Puede pasarse a un parámetro `fn(…)` o ligarse a un local como macro; no se guarda en un struct ni se devuelve. Un tipo `fn(…)` solo se admite como tipo de parámetro. La lambda final `xs.map x => x * 2` equivale a `xs.map(x => x * 2)`, y `xs.reduce(0) (a, x) => a + x` equivale a `xs.reduce(0, (a, x) => a + x)`. La lambda final también acepta el bloque indentado tras `=>`, y su valor es la última expresión del bloque. Como la lambda final es el último argumento, el bloque cierra la llamada. Un bloque dentro de paréntesis, como en `xs.map(x =>` seguido de líneas, es `E_PARSE`. No hay lambdas entre llaves. `a + b => c` es `E_PARSE`. Dentro de `match`, `=>` pertenece a `arm`, no a `lambda`: `Some(x) =>` no se parsea como lambda. Dentro de una lambda, `return` y `break` son `E_TYPE`.

Un `match` sobre un escalar distinto de enum elige el **primer** brazo cuyo patrón coincide. `_` coincide siempre. Un `INT` exige escrutado `Int` y `==`. Un `STRING` en el patrón exige escrutado `String` e igualdad exacta (`str_eq`). Un `RSTRING` exige escrutado `String` y encaja si la expresión regular POSIX ERE (como `regexec`, sin anclar salvo `^`/`$` en el patrón) coincide en algún punto; no liga grupos. Mezclar patrones de enteros, cadenas o regex con patrones de variantes de enum en el mismo `match` es `E_TYPE`. Mezclar enteros con cadenas o regex es `E_TYPE`. Un `SYMBOL` exige escrutado `Symbol` y coincide por igualdad; mezclarlo con enteros, cadenas, regex o variantes es `E_TYPE`, y un `SYMBOL` con un escrutado que no es `Symbol` también. Un patrón de variante con payload (`Some(x)`) exige un escrutado de tipo enum: sobre un struct, un `List` o cualquier otro tipo es `E_TYPE`. Un `IDENT` que no nombra variante del enum del escrutado liga el escrutado y coincide siempre. Ese nombre es otra variable que toma el escrutado como un `let`: mueve un valor con dueño, copia uno `Copy` y, si el escrutado es `&T`, es `&T`. Los brazos que van detrás de él o de `_` no se alcanzan. Los patrones se anidan: `Some(Line(n))` coincide si el escrutado es `Some` **y** su payload es `Line`, y entonces liga `n`. Un subpatrón que puede fallar (una variante, también una variante sin campos escrita como `IDENT`, un `INT`, un `STRING`, un `RSTRING` o un `SYMBOL`) se comprueba sobre su campo solo después de que la variante de fuera haya coincidido, en el orden de los campos; un `IDENT` que no es variante y `_` coinciden siempre. Si el patrón de dentro no coincide, el brazo no coincide y se prueba el siguiente: `Some(Line(n)) => n` seguido de `_ => 7` vale `7` con `Some(Box(2, 5))`. Un `match` cubre todos los valores del escrutado, como en Rust; si alguno se queda sin brazo es `E_TYPE`, y el mensaje nombra uno (`Some(Line(_))`). Un enum, también detrás de `&`, se cubre con todas sus variantes y, dentro de cada una, con todos los valores de sus campos mirados a la vez: `Two(A, _)` y `Two(_, B)` dejan fuera `Two(B, A)`. Un literal o una regex cubre solo lo que encaja con él, así que un `Int`, un `String` o un `Symbol` necesita `_` o un nombre. Los literales y regex en el patrón no mueven el `String` del escrutado. Regex inválida: `E_TYPE`. En destino `soso`, un patrón `RSTRING` es `E_TARGET` (no hay `regcomp` en ese runtime).

`map_lit` (también la comprensión `{k: v for … }` y la expansión `...expr`), `postfix "[" expr "]"`, `in`, `not in`, `delete`, `compound_op`, `|=` y `|` entre mapas son la sintaxis de diccionario: su significado y sus límites están en «Diccionarios: literales, índices y operadores». Un `[ … ]` tras un postfijo seguido de `(` es una lista de argumentos de tipo (`load[F32, 4, 4](…)`, `Dict.new[K, V]()`); sin `(` detrás es un índice. `delete` y `not` son contextuales: `delete` solo es operador delante de un postfijo que acaba en índice o en `.IDENT`, y `not` solo forma `not in`; los dos siguen valiendo como nombres (`fn delete(x: Int)`). Dentro de `{ … }` los saltos de línea y la sangría no cuentan, como entre paréntesis.

`load[F32, 4, 4]("w.salt")` es un `postfix`: argumentos de tipo (`F32`, `4`, `4`) y luego la llamada. `4` y `?` son `type_arg`, no un tipo con el número por nombre.

`elsif` va al mismo nivel que el `if` que acaba de cerrar su suite, y la lista crece por la izquierda. Sin `else`, el `if` vale `Unit` aunque haya `elsif`; las suites se ejecutan pero no son el valor. Con `else`, el valor es el de la rama then. El `else` y cada `elsif` se asocian al `if` interno que acaba de cerrar su suite. `to gpu x + 1` es `(to gpu x) + 1`. `try x + 1` es `try (x + 1)`. `x => x * 2` es `x => (x * 2)`.

### Tipos

```text
type         → ref_type
             | fn_type
             | tensor_type
             | named_type
fn_type      → "fn" "(" type_list ")" "->" type effect_clause
ref_type     → "&" lifetime "mut" type
             | "&" lifetime type
             | "&" "mut" type
             | "&" type
lifetime     → "'" IDENT
tensor_type  → "Tensor" "[" tensor_elem dims "]" "on" place
tensor_elem  → "F32" | "F16" | "BF16" | "I8"
dims         → dims "," dim
             | ε
dim          → INT
             | "?"
named_type   → named_type "[" type_list "]"
             | IDENT "." IDENT
             | IDENT
place        → "cpu" | "gpu" | "tpu" | IDENT
```

`Tensor` seguido de `[` es `tensor_type`. Un elemento fuera de `tensor_elem` (por ejemplo `Float`) es `E_TENSOR_ELEM`.

`&T` es una referencia compartida y `&mut T` una referencia exclusiva. El lifetime `'a` va entre `&` y `mut` (`&'a mut T`) o entre `&` y el tipo (`&'a T`). `'a` es el terminal `'` seguido de un `IDENT`. En una firma de función un lifetime que no se escribe se elide (ver «Memoria»). En un campo de `struct` el lifetime es explícito y tiene que ser un parámetro de tipo del struct; si no, `E_TYPE`. `borrow`, `take` y `keep` no son modos: verlos tras un tipo es `E_PARSE`.

### Cadenas

`STRING` es una cadena entre comillas dobles con escapes `\` habituales. No interpola: `{` y `}` son texto.

`DSTRING` es el identificador `d` inmediatamente seguido de `STRING`, sin espacio entre ambos. Es azúcar de `strdup` aplicado a esa cadena: el árbol es una llamada a `Ident("strdup")` con un argumento `STRING`, no un literal. No interpola. Un `d` suelto o seguido de espacio sigue siendo `IDENT`.

`FSTRING` es el identificador `f` inmediatamente seguido de `STRING`, sin espacio entre ambos. Dentro admite `#{IDENT}`; `##{` es la secuencia literal `#{`. Cualquier otro `#{…}` mal formado es `E_PARSE`. Un `f` suelto o seguido de espacio sigue siendo `IDENT`. Antes de la comprobación de tipos, cada `FSTRING` con interpolación se reescribe a una cadena de `+` que concatena literales y variables (`String`).

`SYMBOL` es `:` inmediatamente seguido, sin espacio, de un `IDENT` (`:nombre`) o de un `STRING` (`:"texto"`, con los escapes de `STRING` y sin interpolación). El `:` forma un `SYMBOL` solo si el carácter anterior no es de identificador ni `)`, `]` o `"`: `x:Int`, `fn f(a:Int)` y `let y:Int` siguen siendo anotaciones, y `(:a, :b)`, `= :ok` y `=> :fin` son símbolos. Un `:` suelto donde la gramática no lo espera (`x = : a`) es `E_PARSE`. El árbol de `:nombre` es la llamada interna `__symbol("nombre")`, como `DSTRING` es `strdup`; `:a` y `:"a"` dan el mismo árbol. Ver «Tipos», `Symbol`.

`RSTRING` es el identificador `r` inmediatamente seguido de `STRING`, sin espacio entre ambos. Solo es válido como `pattern` en un `match`; en cualquier otra posición es `E_PARSE`. Un `r` suelto o seguido de espacio sigue siendo `IDENT`. El texto del `STRING` es el patrón regex ya descodificado (mismos escapes que `STRING`).

En `add`, si el operando izquierdo es `String`, `+` concatena con efecto `alloc` y el resultado es `String`. El operando derecho también tiene que ser `String`; si no lo es, es `E_TYPE` (con la pista de usar `str_from_int(...)` o `int_to_str(...)`). Si el derecho es `String` y el izquierdo no, es `E_TYPE`. Un asa `Int` que en realidad es un puntero a cadena se tiende con `str_from_int` (identidad sin coste, como `str_as_int` en sentido contrario). La decisión «es concatenación» la toma el tipo inferido del operando izquierdo —literal, variable, parámetro, campo de `struct`, resultado de una función con `-> String` o de un `if`—, no la forma sintáctica del árbol. La cadena asocia a la izquierda.

Los argumentos de una llamada y los dos operandos de un operador se evalúan de izquierda a derecha, cada uno una vez, como en Rust; el derecho de `&&` y `||`, solo si el izquierdo lo pide. Que un operando sea un temporal que hay que soltar no cambia ese orden: en `f() + g().len()`, `f` corre antes que `g`, y en `n + sube(&mut n).len()` se lee `n` antes de que `sube` lo cambie. El receptor de un método integrado (`xs.push(v)`) se presta al hacer la llamada, después de evaluar sus argumentos.

`+` presta sus dos operandos y da un `String` nuevo: ningún operando cambia (ver «`String`» en «Memoria»). Las hojas de la espina izquierda de una cadena (`((a + b) + c) + d` tiene las hojas `a`, `b`, `c`, `d`) se evalúan de izquierda a derecha, y dos `STRING` seguidos se pliegan en uno al compilar (`x + "a" + "b"` es `x + "ab"`). Bajada: con dos hojas, `str_concat`; con tres o más, una sola `str_concat_n`, que reserva una vez el tamaño total (la suma se comprueba: desbordar es un pánico). Acumulador: en `x = x + …`, cuando el destino es la hoja más a la izquierda y `x` es un `String` con dueño (un local o un parámetro por valor; no una referencia), la asignación **mueve** `x` al `+` y lo reinicializa con el resultado, como `s = s + t` en Rust. Como nadie más puede ver el valor movido, la bajada (`str_append` con una hoja a la derecha, `str_append_n` con varias) puede reutilizar su bloque. Si `x` es una referencia, `x = x + …` es una concatenación normal que liga `x` a un `String` nuevo. Un temporal con dueño de la cadena (un `+` anidado a la derecha, o `int_to_str`, `char_to_str`, `str_slice`, `strdup` o `read_file`) se suelta después de copiarlo («Liberación de locales»), y también el `String` que devuelve una función de usuario, que es del llamante en todos los caminos («Liberación de locales»: lo dice el tipo `-> String`, no el cuerpo); un `str_from_int` (asa opaca, sin dueño) no se suelta ahí. `-` en cadenas no está definido; los demás operadores binarios siguen siendo numéricos.

### Derivación de `1 - 2 - 3`

```text
expr ⇒ lambda ⇒ cmp ⇒ add
     ⇒ add "-" mul
     ⇒ add "-" mul "-" mul
     ⇒ mul "-" mul "-" mul
     ⇒ unary "-" unary "-" unary
     ⇒ 1 - 2 - 3
```

El árbol es `Binary(Sub, Binary(Sub, 1, 2), 3)`.

### Atributos

El arranque admite seis atributos, cada uno en un solo sitio. Pueden ir en líneas propias antes del item o del `let`. Cualquier otro nombre, un atributo en otro sitio, un argumento que no sea el indicado o un `@` suelto es `E_PARSE`.

| Atributo | Va delante de | Regla (la violación es `E_TYPE`) |
|----------|---------------|----------------------------------|
| `@frozen` | `let` | El binding no se reasigna |
| `@stack` | `let` | El tipo es de stack y construirlo no asigna |
| `@no_heap` | `fn` | La función no asigna, no recibe ni devuelve un tipo de heap y no tiene `let` de heap |
| `@arena` | `fn`, `method`, `static`, `init` | El retorno es de stack y no es una referencia. Los parámetros son `Copy` o `&T`, salvo un `&mut List` o `&mut Dict`: lo que se guarda ahí se copia al asignador de ese contenedor. Junto con `@no_heap` es `E_TYPE`. Sigue haciendo falta `! alloc` si el cuerpo asigna |
| `@layout(c)` | `struct` | Los campos son solo `Int`, `Float` o `Bool`; `@layout(otro)` es `E_PARSE` |
| `@deprecated("texto")` | `fn`, `method`, `struct`, `enum`, constante | No es error: cada uso del item emite el aviso `W_DEPRECATED` con el texto y la compilación sigue. El argumento es una cadena; sin ella es `E_PARSE` |

Un tipo es de stack si es `Int`, `Float`, `Bool`, `Unit` o un `struct` sin argumentos de tipo y sin `Drop` («`Drop`») cuyos campos lo son. `String`, `List`, `Dict`, `Tensor`, funciones y genéricos son de heap.

`@deprecated` marca un item para retirarlo. Un uso es una llamada al item (función, método ya resuelto a `T__m`, o constructor), un tipo que lo nombra en una firma, en un `let` o en un campo, o el nombre de una constante en una expresión. Se cuentan los usos desde cualquier módulo del grafo, con alias o sin él, y se miran después de cualificar los nombres. El aviso tiene la forma `warning[W_DEPRECATED]: \`nombre\` is deprecated: texto (fichero:línea:columna)` en stderr. Un aviso no cambia el resultado de la compilación ni el código de salida; `W_DEPRECATED` no es un código de error y no aparece en la lista de errores de compilación.

### Reservado

`@resource`, `@shared`, `@copy`, `@unique` y `@no_gc` usan `attr` pero no forman parte del arranque: el parser que los ve emite `E_PARSE` hasta su fase.

## Tipos

| Tipo | Notas |
|------|--------|
| `Int` | i64 |
| `Float` | f64 (no elemento de tensor) |
| `Bool`, `String`, `Bytes`, `Unit` | |
| `Symbol` | nombre internado (`:nombre`); `Copy`, un `i64`; ver abajo |
| `List[T]` | heap, límites comprobados; `T` ∈ Int, Float, Bool, Symbol, String, struct, enum, `List`, `Dict` o `Bytes` (no `Tensor` ni funciones). La lista posee sus elementos: un elemento contenedor se libera y se clona con la glue de su tipo. `list_push(xs, v)` mueve `v`; `list_set(xs, i, v)` lo pone en la posición `i` (suelta el anterior si es `String`) y devuelve `Unit`; `list_pop(xs)` quita el último y lo mueve al llamador (pánico si está vacía); `list_get` presta el elemento (`String`, struct describible o enum: el mismo puntero). La copia profunda se inserta solo para una segunda dueña (`return` que vive más que la lista, el parámetro mismo guardado o devuelto, `list_push` / `list_set` / `dict_put`, payload de una variante). Recomponer un struct con campos prestados no copia: el resultado es un alias |
| `Dict[K, V]` | heap; `K` ∈ Int, String, Symbol; `V` cualquier tipo salvo `Tensor` y funciones (`String`, struct, enum…). `dict_get` devuelve `Option[V]` (el `Option` del preludio: `None` y `Some`, en ese orden) con una copia del valor (un `String`, un enum, un struct con sus `String` o un contenedor copiado en profundo), de la que el `Some` es dueño; un valor contenedor es del `Dict`, que lo libera al sustituirlo o al soltarse, y `dict_values` copia igual cada valor en la lista nueva; `dict_put` presta la clave (con `&` o sin él: no se mueve) y mueve el valor; el `Dict` guarda su propia copia de una clave nueva (un literal se comparte) y la suelta en `dict_remove` o al soltarse; si la clave ya estaba, conserva la suya y suelta el valor anterior si era `String`; `dict_has(d, k)` es `Bool`; `dict_len(d)` es `Int`; `dict_remove(d, k)` borra la entrada (suelta el valor si es `String`) y devuelve `Bool` (`true` si estaba); `dict_keys(d)` y `dict_values(d)` devuelven una `List[K]` / `List[V]` nueva, con las mismas posiciones, y copian los `String`. El orden es el de inserción, en todos los destinos: `put` de una clave nueva la pone al final; `put` de una clave que ya estaba sustituye el valor y la deja en su sitio; `remove` la quita del orden, y volver a ponerla la pone al final; `clear` lo vacía. Crecer la tabla, `clone` y la copia de `@arena` conservan el orden. Un literal inserta sus entradas de izquierda a derecha, así que una clave repetida se queda en el sitio de su primera entrada con el valor de la última. `get`, `has`, `put` y `remove` siguen siendo O(1) de media. El orden es del `Dict`, no del protocolo `Mapping`: otra implementación (como `TreeMap`, ordenado por clave) fija el suyo. Las claves `Int` (también 0 y negativas) funcionan igual que las `String`. Una clave `Symbol` se guarda como su valor, sin copiarla ni soltarla. Un `Dict` se recorre en ese orden con `for k in d` o `for k, v in d.items()`, que lo prestan sin copiar claves ni valores (ver «Bloque», `for`), o sobre la instantánea propia de `d.keys()` / `d.values()`. Literales (`{a: 1}`), índices (`d[k]`, `d.k`), `in`, `delete` y asignación compuesta: «Diccionarios: literales, índices y operadores» Operaciones de estilo Python: `d.get(k, v)` da una copia del valor de `k` (como `dict_get`), o `v` si no está; `d.pop(k)` quita la entrada y entrega su valor sin copiarlo (si falta, pánico); `d.pop(k, v)` hace lo mismo, o da `v` si falta; `d.popitem()` quita la última entrada en el orden de inserción y la entrega como `Entry[K, V]` del preludio (campos `key` y `value`), con clave y valor movidos; con el `Dict` vacío, pánico; `d.setdefault(k, v)` pone `v` bajo `k` si falta y presta el valor como `&mut V` (un escalar, una `List` o un `Dict`; con otro valor es `E_TYPE`), así que `d.setdefault(k, List.new[Int]()).push(x)` vale, y el préstamo dura como el de `at_mut`; `d.update(other)` consume `other` y pone sus entradas en su orden (una clave que ya estaba conserva su sitio y toma el valor nuevo); `d.copy()` es `d.clone()`. En los tres con valor por defecto, `v` se evalúa siempre, antes de la llamada, y se mueve a ella: si no se usa, se suelta allí. `pop`, `popitem` y `setdefault` necesitan el `Dict` en exclusiva (a través de `&Dict` es `E_BORROW`); `d.update(&other)` es `E_TYPE` (para conservar `other`, `d.update(other.clone())`). De momento son `E_TYPE` con un valor struct o enum, salvo `d.copy()` |
| `Tensor[Elem, dims…] on lugar` | `Elem` ∈ F32, F16, BF16, I8; `?` eje dinámico |
| structs, enums | |
| `any[P]` | heap; `P` es un protocolo; despacho dinámico solo a través de este tipo |
| `Thread[R]`, `Semaphore`, `Mutex[T]`, `Channel[T]` | heap; asas de hilo y de sincronización («Hilos») |
| genéricos | monomorfización («Genéricos») |

`Symbol` es un nombre inmutable e internado, como los símbolos de Ruby. El literal es `SYMBOL` (`:nombre` o `:"texto"`, «Cadenas»), y `:a` y `:"a"` son el mismo símbolo. Su valor es la dirección de los bytes de un `String` de rodata (`cap` 0) que el programa entero comparte: dos lecturas de `:ok`, también en módulos distintos, dan el mismo valor. `Symbol` es `Copy` y no tiene glue de drop. `==` y `!=` entre dos `Symbol` dan `Int` (`0` o `1`) y comparan en tiempo constante. El orden (`<`, `<=`, `>`, `>=`), la aritmética y comparar un `Symbol` con un `String` son `E_TYPE`. `s.to_str()` da el nombre sin `:` como ese mismo `String` de rodata: no reserva, no tiene efecto `alloc` y soltarlo no hace nada. Los símbolos de un programa son los literales de todos sus módulos; no se crean en ejecución. `Symbol.from(&s)` (`s: &String`, efecto `alloc` por la caja del `Some`) devuelve `Some` del símbolo cuyo nombre es `s`, o `None` si ningún módulo lo escribe. Un `Symbol` vale como clave de `Dict`, como patrón de `match` y como constante. Concatenarlo, interpolarlo o pasarlo donde se espera un `String` sin `to_str()` es `E_TYPE`. Vive en `cpu` como `String`: `to gpu` / `to tpu` sobre él, o usarlo dentro de `on gpu` / `on tpu`, es `E_PLACE`. `Symbol` es un nombre de tipo básico.

### Genéricos

Una `fn` con parámetros de tipo (`fn f[T](x: T) -> T`) se comprueba una vez con los parámetros de tipo borrados, y además se **monomorfiza**. Cada llamada cuyos argumentos fijan todos los parámetros de tipo a tipos concretos llama a una copia propia, `f__<tipos>`, con los tipos sustituidos en la firma, en las anotaciones de `let` y en los argumentos de tipo del cuerpo (`List.new[T]()`). Los tipos de la copia van en el orden de los parámetros de tipo y unidos por `_`: `first[A, B]` con `Int` y `String` es `first__Int_String`; `List[Int]` se escribe `List_Int`, `&T` `ref_T` y `&mut T` `mut_T`. El tipo de la llamada es el retorno con los tipos fijados (`pair(d"a", d"b")` con `-> List[T]` es `List[String]`). Una genérica que llama a otra fija los tipos de la segunda en cada copia. La copia se comprueba como cualquier función: si el cuerpo no vale para esos tipos, es el error de esa copia (`x + 1` con `T` = `String` es `E_TYPE`). La genérica original no se baja.

Sigue borrada, con un solo cuerpo para todos los tipos, la genérica que tiene alguna llamada sin todos los tipos fijados (un argumento de tipo desconocido, un tensor).

Entre módulos: el módulo que llama a una genérica de otro hace sus propias copias. Si el módulo que la define ya tiene la copia con esos tipos, la llama a ella. Una copia nueva toma un nombre libre en todo el grafo, añadiendo `_` si hace falta. La genérica original desaparece cuando ningún módulo la llama ya.

Un `struct` genérico (`struct Box[T]`) se construye como cualquier otro, `Box(d"a", 2)`, y los argumentos fijan sus parámetros de tipo a través de los tipos de los campos. El valor es un `Box[String]`. Un parámetro que ningún argumento fija es `E_TYPE`, salvo dentro de una genérica comprobada con los tipos borrados. Cada `Box[tipos concretos]` (en una firma, un `let`, un campo, un payload o una construcción) es un struct propio, `Box__String`, con los campos sustituidos. Se nombra como las copias de función, y `Box[String]` y `Box__String` son el mismo tipo. Va después de monomorfizar las funciones, así que una copia con `-> Box[T]` usa el struct de sus tipos. Un struct así es como cualquier otro: se reparte en registros y tiene su glue de drop. El genérico original desaparece cuando ningún tipo lo nombra ya.

Un `enum` genérico no necesita copias: todas sus instancias comparten representación, porque el payload va siempre en caja. El tipo `Tree[String]` da a cada campo del payload su tipo concreto en un `match`, y un parámetro por valor de ese tipo se libera como el de un enum sin parámetros.

### Protocolos

`protocol` e `impl` son contextuales, como `method`: `protocol` inicia un item; `impl` puede aparecer en la cabecera de un `struct` o un `enum`, o iniciar un item `impl Tipo Protocolo`. La lista de protocolos crece por la izquierda; el texto canónico deja un espacio tras cada coma. Un `struct` que se llame `any` es `E_PARSE`.

Un `protocol P[T]` declara parámetros de tipo y métodos requeridos (sin suite) y provistos (con suite); cada método puede declarar parámetros de tipo propios. El cuerpo de un método provisto se comprueba una vez con un `self` abstracto, así que dentro solo puede llamar los métodos declarados por `P`; esos nombres y los demás del cuerpo se resuelven en el módulo del protocolo. Los métodos genéricos se especializan en cada llamada y no se llaman por `any[P]`.

Un protocolo también declara `static nombre(params) -> R`, requerido o provisto, sin `self` ni parámetros de tipo propios (un `[` tras el nombre es `E_PARSE`). Dentro del protocolo, `Self` es el tipo que lo implementa: vale como tipo en las firmas y en los cuerpos (`-> Self`, `x: &Self`) y como receptor de un static del protocolo (`Self.nombre(args)`). El cuerpo provisto se comprueba con `Self` abstracto: `Self.nombre` tiene que ser un static declarado por `P` (un método de instancia o un nombre que `P` no declara es `E_TYPE`). Fuera de un protocolo, `Self` es un tipo desconocido (`E_TYPE`). El tipo que reclama `P` cumple un static con un `static T.nombre`, y se llama como cualquier static: `T.nombre(args)`; la copia provista sustituye `Self` por `T`. Un static de `P` cumplido con un `method`, o al revés, es `E_TYPE`. Como en Rust, un tipo no tiene un `method` y un `static` con el mismo nombre (`E_TYPE`). Un `impl` de un tipo básico no cumple un protocolo con statics (`E_TYPE`).

La cláusula `impl P, …` en un `struct` o `enum` reclama esos protocolos con sus argumentos concretos. El compilador comprueba que el tipo tiene un `method T.nombre` por cada método requerido o provisto, con la misma aridad, tipos, efectos y receptor tras sustituir los parámetros. Si falta una implementación propia para un método provisto, se añade una copia de su cuerpo; una implementación propia prevalece si su firma coincide. Falta un método requerido o la firma no coincide: `E_TYPE`. Un nombre que no es protocolo, o repetido en la misma cabecera, es `E_TYPE`. El item `impl Tipo P` se declara en el módulo del tipo o en el del protocolo; para tipos básicos, en el del protocolo. Incumplir esta regla de huérfanos es `E_TYPE`. `Drop` es el protocolo del compilador para liberar recursos: ver «`Drop`» en «Memoria». Los tipos básicos que admiten `impl` son `List[T]` y `Mutex[T]`; sus métodos requeridos se cumplen con los métodos builtin de la tabla de «Métodos» (`len`, `get`, `set`, `push`, `pop` de `List`; `enter`, `leave` de `Mutex`). Otro método requerido es `E_TYPE`.

Solo entra en `any[P]` un valor cuyo tipo nominal reclamó `P`. Ponerlo donde se espera `any[P]` lo mete en una caja `{vtable, payload}` y exige `alloc` en la función que coacciona. No hay coerción al revés. Un valor con dueño se **mueve** a la caja en cualquiera de esos sitios: un argumento, un `let` anotado (`let b: any[P] = T(..)`), una asignación, un `return`, la cola de la función y el payload de una variante o el campo de un struct declarados `any[P]`. La caja es entonces la dueña: al soltarla (como cualquier local, o con el enum o el struct que la guarda) se suelta el valor con la glue de su tipo (`drop.<T>`, el bloque de un struct de varios campos o el enum) y después la caja. Un préstamo (`&p` o `&mut p` donde se espera `&any[P]` o `&mut any[P]`) es como `&dyn P` en Rust: la caja apunta al valor de `p` y vive solo durante la llamada que la recibe; al volver se suelta la caja, no el valor, y lo que el método escribió queda en `p`. Por eso un préstamo coaccionado solo vale como argumento: ligarlo en un `let`, asignarlo o devolverlo es `E_TYPE`. `x.m()` con `x: any[P]` llama por la vtable; efectos y préstamos salen de la firma del protocolo. La vtable lleva los métodos no genéricos que no son `static`, en orden de declaración, y luego el drop. Un método que el protocolo no declara, un método genérico, un static, un método cuya firma nombra `Self` o uno que toma `self` por valor (sacaría el valor de la caja, como en `dyn`) llamados por `any`, o un `any[P[…]]` genérico es `E_TYPE`. Dentro del cuerpo provisto de un protocolo, `self` es el valor concreto, así que ahí sí se llaman los métodos con `self` por valor. `@no_heap` y `@stack` rechazan `any[P]` como cualquier tipo de heap. `any[P]` no tiene copia, como `Box<dyn P>` en Rust no es `Clone`: `x.clone()` de un `any[P]` o de un tipo que lo contiene (un campo de struct, un payload de enum, el elemento de una `List` o un `Dict`, a cualquier profundidad) es `E_TYPE`. `Tensor` y `frame` no admiten `impl` en este corte.

Los tipos nominales no se mezclan: `Int`, `String` y un `struct`/`enum` distinto son incompatibles salvo conversión explícita (p. ej. `.campo` en un newtype de un solo campo). `+` con `String` a la izquierda no es una excepción: exige `String` también a la derecha, y un asa `Int` se convierte explícitamente con `str_from_int` (o se formatea con `int_to_str`).

Un `struct` se construye con `Nombre(arg, …)` en el mismo orden que los campos. Un `struct` de un solo campo es un **newtype transparente**: misma representación que el campo en IR/LLVM. Un `struct` de dos o más campos es un **valor que se mueve**: asignarlo, pasarlo o devolverlo no lo clona. `p.x = v` escribe ese valor: en registros sustituye el campo; si `p` es un elemento de lista (un bloque ya reservado), escribe ese hueco, como `xs[i].x = v`. No hay bloque nuevo ni copia de los hijos. Una cadena `p.a.b = v` escribe el campo de dentro: cada nivel en registros se recompone hasta `p`, y en cuanto un nivel es un bloque (un elemento de lista, un parámetro `&mut`, el referente de un campo `&mut`) se escribe ahí. Un nivel que es un struct de un campo es el valor de ese campo. Prestar un campo (`f(&mut p.a)`, o `p.a.m()` con `m(&mut self)`) es como prestar `p`: lo que el llamado escribe queda en `p.a`. Si el campo no tiene bloque propio, va en una celda (ver «Liberación de locales»). Una referencia que se guarda (`q = &mut p.n`, un campo de otro struct, el resultado de una función) es la dirección del campo: `*q = v` se ve en `p.n`, y `p` se queda entonces en un bloque. El compilador lo reparte en un registro por campo (los structs anidados, aplanados), sin reservar memoria: un parámetro struct son sus campos como parámetros, y un resultado struct se escribe en un búfer de pila del llamador. Solo se encajona en el heap (un bloque de `i64`, uno por campo) cuando entra en algo que guarda `i64` sin tipo: contenedores (`List`, `Dict`), el payload de un enum y las funciones del runtime. Leer un campo sin sacarlo sigue prestando (sacarlo por valor de algo prestado es `E_BORROW`, ver «Memoria»). Recomponer un struct con campos sacados de una referencia (`P(p.name, p.n)` con `p: &P`) es `E_BORROW` si un campo no es `Copy`; `p.name.clone()` lo hace válido. Copiar un struct es `x.clone()` (efecto `alloc`); no hay copia implícita. Pasar un struct por valor lo mueve: si el llamador lo usa después es `E_MOVED`. Para leerlo sin moverlo se pasa `&P`. Quedan fuera del reparto los structs genéricos sin monomorfizar («Genéricos») y los que tienen un campo `Tensor` (los `frame`). Un enum se construye con el nombre de variante (`None`, `Some(x)`, …); en ejecución vale un `i64`: una variante sin campos es su tag; una variante con campos (uno o varios) es la dirección de una caja del heap `[tag, campo0, campo1, …]`. El payload va siempre en caja, sea cual sea su tipo. La caja y sus campos con dueño se liberan al salir del ámbito mediante la glue de drop por tipo; los campos prestados no se liberan. Un payload de un parámetro de tipo (`Ok(x)` de `Result[T, E]`) se suelta con la glue del tipo del valor que lo llena: un `Dict`, un struct con glue (describible o no), una lista o un enum son de la caja igual que con un campo declarado de ese tipo.

### Métodos

`method Tipo.nombre(params) -> R ! efectos` define una función `Tipo__nombre` cuyo primer parámetro implícito es `self: &Tipo`. `method` es contextual: solo es palabra clave al inicio de un item (`method` sigue valiendo como nombre de parámetro o variable). `self` no es palabra clave: es el identificador del primer parámetro, y un `self` en otro sitio es un nombre normal. Si se omite el receptor, equivale exactamente a `&self` (préstamo compartido); `&self` explícito sigue siendo válido. `&mut self` declara un préstamo exclusivo y `self` declara un receptor por valor (mueve si no es `Copy`). `self: T` es `E_PARSE`. Esta regla vale también para las firmas requeridas y los cuerpos provistos de `protocol`; no cambia `static`, `init` ni `fn`. El formateador omite `&self` y conserva `self` y `&mut self` explícitos. Es un cambio de semántica respecto de la versión anterior: los métodos que antes omitían el receptor y necesitan consumirlo o modificar su copia local deben migrar a `self` explícito. Los atributos de `fn` valen delante de `method`, `static` e `init` (`@no_heap`, `@arena`).

`expr.nombre(args)` es una llamada de método cuando `expr` no es un calificador de módulo. El compilador la resuelve por el tipo inferido de `expr` (un tipo nominal `T`) y la baja a `T__nombre(expr, args)`; no hay dispatch dinámico. `self` es un valor como cualquier `struct`: `self.x = v` escribe ese valor, y un método que «muta» devuelve el valor nuevo.

El receptor es un `struct`, `enum` o `frame` definido en el mismo módulo y sin parámetros de tipo; el método no los tiene tampoco (`E_PARSE`). Los métodos de un tipo importado se llaman igual (`p.m()`), pero no se pueden definir fuera de su módulo. Son `E_TYPE`: un receptor que no es de este módulo, builtin (`String`, `List`, …) o genérico; un método repetido o que choca con una `fn Tipo__nombre`; `__` en el nombre del tipo o del método; `expr.nombre(…)` sin método `nombre` en el tipo de `expr`; la aridad y los tipos de los argumentos (reglas de `fn`, con `self` como primer argumento); y que un parámetro o `let` con el mismo nombre que un alias de `import … as` sirva de base de `x.f(…)`. Una forma mal construida (`method` sin `Tipo.nombre`) es `E_PARSE`. El nombre `Tipo__nombre` sigue el esquema `modid__nombre` de «Módulos»: si `Tipo` choca entre módulos, el método se llama `modid__Tipo__nombre`.

`static Tipo.nombre(params) -> R` define `Tipo__nombre` sin `self`, y se llama `Tipo.nombre(args)`. `init Tipo(params)` define el constructor `Tipo__new`: el resultado es siempre un `Tipo` (no se escribe `->`; el cuerpo evalúa a un `Tipo`, normalmente `Tipo(…)`), admite efectos, y se llama `Tipo.new(args)`. Solo hay un `init` por tipo, y `static Tipo.new` choca con él (`E_TYPE`). `static` e `init` son contextuales, como `method`. En `T.nombre(args)`, `T` es un nombre de `struct`, `enum` o `frame` que ningún local sombrea; si hay un local con ese nombre, es una llamada de método sobre ese valor. Llamar un estático sobre un valor (`p.make()`), un método de instancia sobre el tipo (`P.get()`), o un estático inexistente es `E_TYPE`. Valen las mismas reglas de receptor, `__` y aridad que en `method`; los parámetros de tipo no se admiten en ninguno (`E_PARSE`).

Los tipos básicos tienen métodos que son el builtin con el receptor como primer argumento: `xs.push(v)` es `list_push(xs, v)`, con sus mismas reglas de tipos, efectos y ownership (`xs.push(s)` mueve `s`). Se resuelven por el tipo inferido del receptor y no se pueden redefinir ni ampliar con `method`.

| Tipo | Métodos (builtin) |
|------|-------------------|
| `String` | `len` (`str_len`), `eq`, `contains`, `slice`, `char`, `hash`, `concat`, `skip`, `dup` (`strdup`), `to_int` (`str_as_int`), `into_raw` (`str_into_raw`), `index_of` (`str_index_of`), `index_from` (`str_index_from`) (`str_*`) |
| `List[T]` | `len`, `push`, `get`, `set`, `pop` (`list_*`) |
| `Dict[K, V]` | `get`, `put`, `has`, `len`, `remove`, `keys`, `values` (`dict_*`); `clear`, `at`, `at_mut` (ver «Diccionarios: literales, índices y operadores»); `get(k, v)`, `pop`, `popitem`, `setdefault`, `update`, `copy` (ver la fila `Dict[K, V]` de «Tipos») |
| `Bytes` | `len`, `get_u8`, `get_u16`, `get_u32`, `get_i64`, `set_u8`, `set_u16`, `set_u32`, `set_i64`, `fill`, `copy`, `ptr` (`bytes_ptr`), `leak` (`bytes_leak`), `to_str` (`bytes_to_str`), `write_str` (`str_bytes_copy`) (`bytes_*`) |
| `Int` | `to_str` (`int_to_str`), `to_float` (`int_to_float`) |
| `Float` | `to_int` (`float_to_int`), `to_str` (`f64_bits_to_str`), y las funciones matemáticas `sqrt`, `abs`, `floor`, `ceil`, `sin`, `cos`, `tan`, `exp`, `log`, `pow` (`float_*`) |
| `Thread[R]` | `join` (`thread_join`) |
| `Semaphore` | `acquire` (`sem_acquire`), `try_acquire` (`sem_try_acquire`), `release` (`sem_release`) |
| `Mutex[T]` | `enter` (`mutex_enter`), `leave` (`mutex_leave`); `lock` es el método provisto de `Lockable` (preludio) |
| `Channel[T]` | `send` (`chan_send`), `recv` (`chan_recv`), `close` (`chan_close`) |

Los constructores de los tipos básicos se llaman sobre el tipo y llevan los argumentos de tipo tras el nombre, como `list_new[Int]()`:

| Llamada | Builtin |
|---------|---------|
| `List.new[T]()` | `list_new[T]()` |
| `Dict.new[K, V]()` | `dict_new[K, V]()` |
| `Bytes.new(n)` | `bytes_new(n)` |
| `Bytes.view_mem(ptr, len)` | `bytes_view_mem(ptr, len)` |
| `String.from_char(c)` | `char_to_str(c)` |
| `Semaphore.new(n)` | `sem_new(n)` |
| `Mutex.new(v)` | `mutex_new(v)` |
| `Channel.new[T]()` | `chan_new[T]()` |

Faltar argumentos de tipo (`List.new()`), sobrar o faltar alguno (`Dict.new[Int]()`) o llamar un estático que no existe (`List.nope[Int]()`) es `E_TYPE`. A diferencia de `list_new()`, que sin argumento de tipo es `List[Int]`, aquí el tipo del elemento siempre es explícito.

Las funciones matemáticas de `Float` (`float_sqrt`, `float_abs`, `float_floor`, `float_ceil`, `float_sin`, `float_cos`, `float_tan`, `float_exp`, `float_log`, `float_pow`) toman y devuelven `Float` (`Int` como argumento es `E_TYPE`) y usan libm, que el destino `soso` no tiene: ahí son `E_TARGET`.

Un método que no está en la tabla es `E_TYPE` (`type String has no method nope`). Las funciones `str_len`, `list_push`… siguen existiendo y generan el mismo IR.

Ningún método de `String` escribe en sus bytes («`String`» en «Memoria»). `concat` es `+` de dos hojas: presta los dos y da uno nuevo. `slice` copia el trozo: el resultado no presta de `s`, no lleva lifetime y sobrevive a `s`. `dup` y `clone` copian entero. No hay `append`: `s.append(t)` es `E_TYPE` (`type String has no method append`) y `str_append(s, t)` también (`unknown function`); se escribe `s = s + t`.

Lugar: `cpu`, `gpu`, `tpu` o parámetro `p`.

### Diccionarios: literales, índices y operadores

La sintaxis de diccionario la elige el tipo nominal del receptor por los protocolos que reclama, no el nombre del tipo ni un método que se llame igual. Los protocolos están en `std/collections/mapping.sal`:

- `Mapping[K, V]`: `len(&self) -> Int`, `has(&self, key: &K) -> Bool` y `at(&self, key: &K) -> &V ! panic`.
- `MutableMapping[K, V]`: `put(&mut self, key: K, value: V) ! alloc`, `remove(&mut self, key: &K) -> Bool`, `at_mut(&mut self, key: &K) -> &mut V ! panic` y `clear(&mut self)`. Un tipo que lo reclama reclama también el `Mapping` con los mismos `K` y `V`.
- `MappingBuilder[K, V]`: `static build_empty() -> Self ! alloc` y `build_insert(self, key: K, value: V) -> Self ! alloc`, que consume el mapa y lo devuelve. Es independiente de `MutableMapping`, así que un mapa inmutable también puede construirse con un literal.
- `IterableMapping[K, V]`: el recorrido del mapa, en el orden que él elija. `first_position(&self) -> Int` y `next_position(&self, position: Int) -> Int` dan las posiciones: un `Int` que elige el mapa, válido mientras está prestado, y negativo cuando no quedan entradas. `key_at(&self, position: Int) -> &K ! panic` y `value_at(&self, position: Int) -> &V ! panic` prestan la entrada de una posición. `into_entries(self) -> List[MapEntry[K, V]] ! alloc` consume el mapa y entrega sus entradas en ese orden (`struct MapEntry[K, V]`, con los campos `key` y `value`). Es opcional; un tipo que lo reclama reclama también el `Mapping` con los mismos `K` y `V` (`E_TYPE` si no). Con él, el mapa vale en un `for`, en una comprensión, a la derecha de `|` y `|=` y en `...m`.

`Dict[K, V]` tiene `Mapping` y `MutableMapping` dados por el compilador (no `MappingBuilder`: un literal sin otro tipo construye un `Dict` directamente; ni `IterableMapping`: un `Dict` lo recorre el compilador, así que una función con `M: IterableMapping[K, V]` no lo admite). Un `struct` los reclama con `impl` como cualquier protocolo («Protocolos»); `std/collections/tree_map.sal` define `TreeMap[K: Ord, V]` con los cuatro, y se recorre por clave ascendente. Un tipo que no los reclama, aunque tenga métodos con esos nombres, no admite esta sintaxis (`E_TYPE`). Cada construcción se baja, antes de comprobar ownership y efectos, a llamadas corrientes a esos métodos (o a los builtins `dict_*` en un `Dict`), así que sus préstamos, movimientos y efectos son los de esas llamadas.

`Dict` añade tres métodos a los de «Tipos». `d.clear()` vacía el diccionario y conserva su capacidad; toma `&mut self` (a través de `&Dict` es `E_BORROW`). `d.at(k)` presta el valor de `k` como `&V` y `d.at_mut(k)` como `&mut V`; los dos tienen efecto `panic` y una clave que falta es un pánico. El préstamo sale del `Dict`, no de la clave, y dura como cualquier otro: mientras vive, `put`, `remove`, `clear`, mover el `Dict` o soltarlo es `E_BORROW`. De momento: `at` admite valores escalares (`Int`, `Float`, `Bool`, `Symbol`), `String`, `Bytes`, `List`, `Dict`, `struct` y `enum`, y los presta sin copiarlos; `at_mut`, solo escalares (otro valor es `E_TYPE`); y el receptor tiene que ser un local con dueño o un campo con dueño de un local: con un parámetro (por valor o `&mut`) o un temporal, es `E_BORROW`. El resultado se liga a un local (`r = d.at(1)`) o se usa directamente dentro de otra expresión (`*d.at(1)`, `f(d.at(k))`): entonces el préstamo dura lo que la expresión, o lo que viva el resultado de una llamada que devuelve la referencia (`r = keep(d.at(k))`).

**Literales.** `{port: 8080}` y `{"port": 8080}` tienen la clave `String` `"port"`: un `IDENT` delante de `:` es texto, nunca lee una variable. `{:ok: 200}` y `{:"un nombre": 1}` tienen claves `Symbol`. `{[expr]: v}` evalúa `expr` una vez y la usa como clave con su tipo (`{[1]: "uno"}` tiene clave `Int`). Una clave numérica sin corchetes (`{1: 2}`) es `E_PARSE`: nunca se convierte a `String`. `{port}` abrevia `{port: port}`. Las entradas se evalúan una vez cada una, clave y luego valor, de izquierda a derecha, y se insertan en ese orden: con una clave repetida queda el valor de la última («Tipos», `Dict`). Un literal anidado vale como valor (`{a: {x: 1}}`). Se admiten la coma final y entradas en varias líneas. Construir tiene efecto `alloc`. El tipo sale del contexto si lo hay: un `let` anotado, una asignación a un local que ya tiene tipo, la cola o el `return` de la función, el valor guardado en una entrada (`d.k = {}`), o el tipo del valor que se espera en un literal anidado. Si ese tipo es un `struct` con `MappingBuilder[K, V]`, el literal es `T.build_empty()` seguido de un `build_insert(clave, valor)` por entrada; si es un tipo sin `Mapping` y `MappingBuilder`, `E_TYPE`. Sin contexto, el literal es un `Dict[K, V]` con `K` y `V` de la primera entrada; un argumento, un operando, el lado derecho de `in` o un campo del constructor de un `struct` no dan contexto. Dentro de una expresión (`count({a: 1})`, `"a" in {a: 1}`, `Cfg({a: 1})`, `peek(&{a: 1})`) el literal se construye donde está escrito: lo que la sentencia evalúa antes corre antes que él (`f(n, {a: bump(&mut n)})` lee `n` primero, y en `{[k()]: f({b: 1})}` la clave corre antes que el valor), y en una parte que quizá no se evalúe o que se evalúa muchas veces (el lado derecho de `&&` o `||`, la condición de un `elsif` o de un `while`, un brazo de `match`, una lambda) se construye solo cuando esa parte corre, y cada vez que corre. El mapa es un temporal de la sentencia: se mueve a quien lo toma o se suelta como cualquier temporal. Un valor que la sentencia ya ha movido no se puede leer en el literal (`dos(s, {a: s.len()})` es `E_MOVED`, como en Rust), y lo que el literal mueve queda movido para el resto (en una condición de `while`, para la vuelta siguiente). Una clave o un valor de otro tipo es `E_TYPE`, y `{}` sin contexto también (`let d: Dict[String, Int] = {}`). Clave y valor pasan al mapa como en `put` (en un `Dict`, el valor se mueve y la clave se presta y el `Dict` guarda su copia) o en `build_insert`. `sal fmt` escribe el literal en una línea, con las claves de texto entre comillas (`{"port": 8080}`), las abreviadas expandidas y sin coma final.

**Comprensiones.** `{[x]: x * x for x in 0..10 if x % 2 == 0}` construye un mapa con una entrada por cada vuelta de sus cláusulas. La primera es un `for` (con la misma forma y los mismos iterables que la sentencia `for`: un rango, `&xs`, una `List` por valor, un `Dict` u otro mapa con `IterableMapping`, `d.items()`) y detrás pueden ir más `for` y filtros `if`, en cualquier orden; se anidan de izquierda a derecha, como bucles y condiciones escritos uno dentro de otro, y cada cláusula ve las variables de las anteriores. La entrada tiene las claves de un literal: un `IDENT` delante de `:` sigue siendo su texto (`{tag: x for x in xs}` tiene la clave `"tag"`), así que una clave `IDENT` que es una variable de un `for` de la comprensión es `E_TYPE` (se escribe `[x]`), y la forma abreviada (`{x for x in xs}`) es `E_PARSE`. En cada vuelta se evalúan, en este orden, los filtros que la alcanzan, la clave y el valor, una vez cada uno, y la entrada se inserta enseguida, así que con una clave repetida queda el valor de la última vuelta en el sitio de la primera. Una comprensión vacía (ninguna vuelta llega a la entrada) es un mapa vacío. El valor pasa al mapa: tiene que ser propio (de un iterable prestado, `v.clone()`; una referencia es `E_TYPE`), y la clave se presta como en `put`. El tipo sale del contexto como en un literal (un `let` anotado, la cola o el `return` de la función): con un `struct` con `MappingBuilder`, la comprensión es `T.build_empty()` y un `build_insert` por vuelta. Sin contexto es un `Dict[K, V]` con los tipos de la entrada, y la clave tiene que ser `Int`, `String` o `Symbol`. Un valor que es otro literal u otra comprensión vale (`{[a]: {[b]: a * b for b in 0..a} for a in 0..4}`) y se construye en cada vuelta. Dentro de una expresión (`count({[x]: x for x in 0..3})`, `{a: {[x]: x for x in 0..3}}`, `for k in f({…})`) se construye donde está escrita, con las reglas de un literal, y es un `Dict`; también en el iterable o en un filtro de otra comprensión. El iterable queda prestado durante toda la comprensión, como en un `for`: cambiarlo desde el valor o un filtro (`{[k]: src.pop(k) for k in &src}`) es `E_BORROW`. Construir tiene efecto `alloc`. `sal fmt` la escribe en una línea, con las claves como en un literal. No hay `Dict.fromkeys(keys, v)`: se escribe `{[k]: v.clone() for k in &keys}`.

**Lectura.** `d[k]` lee el valor de la clave `k` y tiene efecto `panic`: si falta, es un pánico (para no fallar, `d.get(k)` o `k in d`). `d.nombre` es `d["nombre"]` y solo vale si las claves son `String` (con otras, `E_TYPE`: se usa `d[:ok]` o `d[1]`). Un campo físico del `struct` tiene prioridad sobre la clave del mismo nombre, y `d.len()` sigue siendo una llamada de método aunque exista la clave `"len"`; los corchetes eligen siempre la clave. La clave se presta, no se mueve, y se evalúa una vez; una clave de otro tipo que `K`, o una `&mut K`, es `E_TYPE`. Un valor escalar se lee por copia: cambiar después la entrada no cambia lo leído. Un `String`, `Bytes`, `List`, `Dict`, `struct` o `enum` se presta sin copiarlo (como `d.at(k)`), y el `Dict` sigue siendo su dueño: `d.a.x` lee el campo en su sitio, y un `p = d.a` no lo suelta. `s = d["a"]` liga `s` a una referencia al valor, que mantiene prestado el `Dict` mientras se use; para tener uno propio, `d.get(k)` o `.clone()`. La lectura también se usa directamente como operando, argumento o receptor (`d.a + "x"`, `d.a.len()`, `size(d.a)`), y el préstamo acaba con la expresión, como en Rust. Es una `&V`: mutar a través de ella (`d.xs.push(1)`, también al final de una ruta, `d.a.xs.push(1)`) es `E_BORROW`; una `List` o un `Dict` guardados se cambian a través de `d.setdefault(k, v)`, que los presta como `&mut V`, y un escalar con `d.at_mut(k)` o una asignación. En un `struct` con `Mapping`, `m[k]` es `*m.at(&k)` y de momento solo con valores escalares.

**Escritura.** `d[k] = v` y `d.nombre = v` insertan la entrada o sustituyen su valor (`put`): el valor anterior se suelta, la entrada conserva su sitio en el orden y una clave nueva va al final. Necesitan `MutableMapping`; con un `Mapping` solo, `E_TYPE`, y a través de `&Dict`, `E_BORROW`. `v` se mueve al mapa y tiene que ser de tipo `V` (si no, `E_TYPE`). En un `Dict` no tiene efecto `alloc`: hace crecer un mapa que ya existe, como `xs.push(v)` (también `d.put(k, v)`); el `! alloc` de `put` en `MutableMapping` es el de un tipo propio, cuyo `put` reserva (un nodo de `TreeMap`). Como en Rust, primero se evalúa el valor, después la clave (en una ruta anidada, sus claves de la raíz a la hoja) y solo entonces se presta el mapa en exclusiva para escribir: el valor y la clave pueden leer el mismo mapa (`d.b = d.a + 1`, `d[d.len()] = 0`). Un préstamo del mapa que se sigue usando después de la escritura es `E_BORROW`.

**`in` y `not in`.** `k in m` es `m.has(&k)`: `Bool`, sin efectos y sin consumir ni la clave ni el mapa. `k not in m` es su negación. Están al nivel de las comparaciones (asocian por la izquierda) y la clave se evalúa antes que el mapa. Un mapa sin `Mapping` o una clave de otro tipo es `E_TYPE`. En un `struct` con `Mapping`, una clave calculada (que no es un literal ni un local) se liga antes a un local (`E_TYPE`).

**`delete`.** `delete m[k]` y `delete m.nombre` quitan la entrada (`remove`) y valen `Bool`: `true` si estaba, `false` si no. Sueltan la clave y el valor guardados. Necesitan `MutableMapping` (`E_TYPE` si no) y un receptor exclusivo (`E_BORROW` a través de `&`). `delete` sobre un campo físico de un `struct` es `E_TYPE`.

**Asignación compuesta.** `m[k] op= e` y `m.nombre op= e`, con `op=` uno de `+=`, `-=`, `*=`, `/=` y `%=`, aplican la operación al valor guardado. Tienen efecto `panic`: la entrada tiene que existir (si falta, pánico antes de evaluar `e`; no se inserta). El valor y `e` son los dos `Int` o los dos `Float`, y `%=` solo con `Int`; otro tipo, también `String`, es `E_TYPE`. La clave se evalúa una vez, y el valor se presta en exclusiva (`at_mut`) desde antes de evaluar `e` hasta la escritura, así que un `e` que lee o cambia el mismo mapa (`d.a += d.a`) es `E_BORROW`. Solo vale sobre una entrada de un mapa: `x += 1` sobre un local es `E_PARSE` y `p.x += 1` sobre un campo físico, `E_TYPE`. De momento el receptor tiene que ser un local con dueño o un campo con dueño de un local (a través de un parámetro `&mut Dict`, `E_TYPE`; a través de `&`, `E_BORROW`), y una clave calculada que es un valor con dueño se liga antes a un local (`E_TYPE`).

**Unión y expansión.** `a | b` es un mapa nuevo con las entradas de `a` y después las de `b`: una clave de `b` que ya estaba en `a` conserva su sitio y toma el valor de `b`, y las nuevas van al final, en el orden de `b` (`{x: 1, y: 2} | {y: 20, z: 3}` es `{x: 1, y: 20, z: 3}`). Consume los dos operandos, como `d.update(other)`: el resultado reutiliza el almacenamiento de `a`, así que `a | b` es `a.update(b)` seguido del valor de `a`, y no se copia ningún valor (ni, entre dos `Dict`, ninguna clave). Para conservar uno, se pasa una copia (`a.copy() | b`); un operando prestado (`&a | b`) es `E_TYPE`, y usar después un operando movido, `E_MOVED`. Los operandos se evalúan de izquierda a derecha, y el izquierdo se mueve antes de evaluar el derecho (`a | {n: a.len()}` es `E_MOVED`). Las cadenas asocian por la izquierda (`a | b | c` es `(a | b) | c`), y con paréntesis el operando derecho puede ser otra unión (`a | (b | c)`). Dentro de una expresión (`count(a | b)`, `{m: a | b}`, `k in (a | b)`) la unión se construye donde está escrita, con las reglas de un literal («Literales»). El `|` es el de enteros cuando el operando izquierdo es `Int`, y de mapas cuando es un mapa con `MutableMapping`; el derecho es un `Dict[K, V]` o un mapa con `IterableMapping[K, V]`, con las claves y los valores del izquierdo (otro es `E_TYPE`), y el resultado es del tipo del izquierdo. `t |= v` pone las entradas de `v` en `t` como `t.update(v)`: mueve `v` dentro de `t`, que tiene que ser un local o un campo físico de un `struct` local con un mapa con `MutableMapping` (a través de `&Dict`, `E_BORROW`; sobre un `Int`, sobre la entrada de un mapa o sobre otra expresión, `E_TYPE`; `|=` no es una asignación compuesta de enteros). Dentro de un literal, `...m` pone las entradas de `m` en ese punto, en su orden, y mueve `m` (`{...base, port: 8080}`): las entradas y las expansiones se aplican de izquierda a derecha y gana el último valor de cada clave. `...&m` es `E_TYPE`; para conservar `m`, `...m.copy()`. Una expansión como primera entrada puede ser del mismo tipo que el literal (el mapa empieza siendo `m`); en cualquier otro sitio es un `Dict[K, V]` o un mapa con `IterableMapping[K, V]`. Una expansión en una comprensión (`{...m for …}`) es `E_PARSE`. Como todo literal, uno con expansiones tiene efecto `alloc`, también cuando empieza siendo `m` y no reserva un mapa nuevo (`{...m}`, `{...m, port: 1}`); `a | b` y `t |= v` tienen el efecto de `update` (`alloc`). El destino puede ser cualquier mapa: el operando izquierdo de `|` y el de `|=`, un `Dict` o un `struct` con `MutableMapping` (como `TreeMap`); el literal, un `Dict` o un `struct` con `MappingBuilder`. Con un destino que no es `Dict`, las entradas del `Dict` pasan en su orden, cada una con `put` (en `|` y `|=`) o `build_insert` (en el literal), que mueven clave y valor (la clave es la copia de una instantánea de `keys()`, y el `Dict` suelta la suya); el `Dict` vaciado se suelta, y el efecto es el de esas llamadas (`alloc` en `TreeMap`), sin `panic`. Si el lado que se recorre no es un `Dict`, se consume con `into_entries()`, y cada clave y cada valor pasan al destino sin copiarse, en el orden de ese mapa. `sal fmt` escribe `a | b`, `t |= v` y `...m`.

**Rutas anidadas.** En un `Dict` de `Dict`, una ruta de cualquier profundidad con claves de cualquier tipo admitido (`d.server.port`, `d["s"][1][:ok]`) lee, escribe, comprueba con `in`, borra con `delete` y actualiza con `op=` la entrada final, con un solo préstamo de la raíz (compartido para leer, exclusivo para cambiar) y con las claves prestadas. Cada paso intermedio tiene que existir: si falta, es un pánico, también en `in` y `delete`, que por eso tienen efecto `panic` en una ruta. Una clave final que falta da `false` en `in` y `delete`, y un pánico al leer o en `op=`; la escritura la inserta. La entrada final puede ser un escalar o, al leerla, un `String`, `Bytes`, `List` o `Dict` prestado como en la lectura simple. A diferencia de la lectura simple, una entrada final no escalar se puede usar directamente (`d.s.n.len()`, `d.s.n + "x"`). Sustituir una entrada final de esos tipos (`d.server.name = nuevo`, también con un valor calculado, `d.server.name = label(5)`) mueve el nuevo valor y suelta el anterior (una referencia es `E_TYPE`); si la función es `@arena`, el valor pasa al asignador del mapa de destino, así que sobrevive a la arena. Las claves de la ruta se evalúan una vez cada una, de la raíz a la hoja, y todas antes de recorrerla; en una escritura, después del valor («Escritura»). Pueden ser literales, locales o expresiones (`d[key()][2]`, `d[d.len()].p += 1`, `d[nombre()].b`), que pueden leer el mismo mapa; un `String` calculado se suelta después del recorrido, como la clave de `d.get(k)`. La raíz de una operación que cambia la ruta es un local, un parámetro por valor, un `&mut Dict` o un campo físico de uno de ellos (`self.d.server.name = v` con `&mut self`); a través de `&` es `E_BORROW`.

**Límites actuales.** Lo siguiente es `E_TYPE` o `E_BORROW` aunque sería seguro; se irá abriendo en las fases del subplan `docs/subplans/python-dictionaries.md`:

- Una comprensión solo toma el tipo de un `let` anotado, de la cola o del `return`: asignada a un local que ya tiene tipo (`d = {…}` sin `let`), dentro de una expresión o dentro del valor de otra es un `Dict`.
- `len(d)` no existe: se escribe `d.len()`.

Los dos compiladores aplican estas reglas y dan los mismos resultados en los tests de `tests/lang/mapping` (`selfhost_meets_language_conformance`), con el mismo IR en todos los programas válidos de ese directorio (`PARITY_FILES` en `tests/selfhost_ir.rs`).

### Reflexión

`std/reflect/reflect.sal`, fuera del preludio, declara el protocolo `Reflect` y los tipos con los que trabaja. Es un directorio de `std/` como `io`: otro proyecto lo enlaza con `reflect = { std = "reflect" }` en `Sal.toml` e `import "reflect/reflect.sal"`. No importa nada, así que recibe `Option` y `Result` de la tabla de tipos («Módulos»), y quien lo importa los recibe de él: un módulo que lo importa no declara otro `Option` ni otro `Result`.


```sal
enum Value
    VInt(Int)
    VFloat(Float)
    VBool(Bool)
    VStr(String)
    VList(List[Value])
    VDict(Dict[String, Value])

struct Field
    name: String
    ty: String

protocol Reflect
    method type_name(&self) -> String ! alloc
    method fields(&self) -> List[Field] ! alloc
    method get_field(&self, name: &String) -> Option[Value] ! alloc
    method set_field(&mut self, name: &String, v: Value) -> Result[Unit, String] ! alloc
    method to_dict(&self) -> Dict[String, Value] ! alloc
    static from_dict(src: &Dict[String, Value]) -> Result[Self, String] ! alloc
    static default() -> Self ! alloc
```

Un `struct T impl Reflect` recibe, en su módulo y antes de analizarlo, los métodos de `Reflect` que `T` no define; uno propio prevalece si su firma coincide (reglas de «Protocolos»). El compilador reconoce `Reflect` por su nombre en la cláusula `impl` de la cabecera. Los métodos escritos nombran `Value`, `Field` y las funciones de `std/reflect/reflect.sal`, así que el módulo tiene que importarlo; si no, esos nombres son `E_TYPE`. Los métodos se escriben como texto sal y pasan por los mismos pases que el resto del módulo, sin reglas de tipos ni de memoria propias.

Campos admitidos y su `Value`: `Int` (`VInt`), `Float` (`VFloat`), `Bool` (`VBool`), `String` (`VStr`), un struct `S` (`VDict` con `S.to_dict()`), `List[E]` (`VList`) y `Dict[String, E]` (`VDict`), con `E` un escalar de los cuatro anteriores o un struct. `S` es un struct del mismo módulo que también reclama `Reflect`, o un tipo importado que tiene que cumplirlo. Son `E_TYPE`: cualquier otro campo (una referencia, `Tensor`, `any[P]`, un enum, `Bytes`, `Unit`, las asas de hilo, un contenedor de contenedores, un struct del módulo sin `Reflect`), y `impl Reflect` en un struct con parámetros de tipo o en un enum.

- `type_name()` es el nombre del struct. `fields()` da un `Field` por campo en orden de declaración; `ty` es el texto canónico del tipo (`Int`, `List[String]`, `Dict[String, Int]`, `Punto`).
- `get_field(&n)` es `Some` con una copia del campo, o `None` si `T` no tiene `n`. `to_dict()` es un `Dict` con una entrada por campo, también con copias.
- `set_field(&n, v)` mueve `v`. Si `v` cabe en el campo, el valor anterior se suelta, el campo toma el nuevo y el resultado es `Ok(())`. Si no, el campo queda igual y el resultado es `Err` con el texto: `no field n in T`, o `field n: expected K, found V`, donde `K` es el tipo del campo (el del elemento si falla un elemento de una lista o de un dict) y `V` la variante de `v` sin la `V` (`Int`, `String`, `List`, `Dict`…). Una lista o un dict se comprueban entero antes de construir el valor nuevo. Un struct anidado se escribe con un `VDict` que tiene todos sus campos.
- Un nombre con punto, `a.b`, entra en el campo `a`, que tiene que ser un struct: `get_field` y `set_field` delegan en el `get_field(&"b")` o `set_field(&"b", v)` de ese campo. Si `a` no es un campo struct, `set_field` da `no field a in T` (`no field a.b in T` si `T` no tiene ningún campo struct) y `get_field`, `None`.
- `T.from_dict(&d)` construye un `T` copiando cada campo de `d`. Una entrada que falta es `Err("missing field n")`, y una de otro tipo, el mismo error que en `set_field`.
- `T.default()` construye un `T` con cada campo a su cero, como `#[derive(Default)]` en Rust: `0`, `0.0`, `false`, `""`, el contenedor vacío o el `default()` del struct del campo.
- Por `any[Reflect]` se llama todo menos `from_dict` y `default`, que son statics (`T.from_dict`, `T.default()`). `set_field` necesita `&mut any[Reflect]`.

Un `Value` es dueño de lo que lleva: nada de lo que devuelven estos métodos presta de `self`.

#### `inline for`

`inline for f in T.fields` repite su cuerpo una vez por campo de `T`, en orden de declaración, al compilar: no hay bucle en ejecución ni `Value`. `T` es un struct del módulo sin parámetros de tipo. Dentro del cuerpo:

- `f.name` es el nombre del campo y `f.ty` el texto canónico de su tipo, como en `Field` (`"List[Int]"`). Los dos son literales `STRING`.
- `x.[f]` es el campo `f` de `x`, igual que si se hubiera escrito `x.nombre`: se lee, se presta, se mueve y se asigna con las reglas de su tipo.

Cada copia del cuerpo es un bloque propio: sus locales no se ven desde la copia siguiente ni desde fuera, y se sueltan al terminar la copia. Cada copia se comprueba con el tipo de su campo, así que el cuerpo tiene que valer para todos: `t = t + p.[f]` con un campo `String` es `E_TYPE`. La sentencia vale `Unit`. Un `break` en el cuerpo, fuera de un `while` del propio cuerpo, es `E_TYPE`: no diría si sale del `inline for` o del `while` de fuera. Un `return` sí vale.

Son `E_TYPE`: un `T` que no es un struct del módulo (un enum, un tipo importado, `Self`, un parámetro de tipo) o que es genérico; `f` sin `.name`, `.ty` ni `x.[f]`; `f.otro`; `x.[g]` fuera de un `inline for` sobre `g`; repetir la variable de un `inline for` que lo encierra; e `inline for` en el cuerpo de un protocolo, que se comprueba una sola vez con un `Self` abstracto.

## Constantes

Un item `NOMBRE = expr`, con el tipo opcional (`NOMBRE: Tipo = expr`), es una constante del módulo. El nombre cumple `^[A-Z][A-Z0-9_]*$`: una mayúscula ASCII y, detrás, mayúsculas, dígitos o `_`. `max = 1` o `Max = 1` es `E_PARSE`. No es una palabra clave. La mayúscula solo marca este item: un `let` y una `fn` con el mismo aspecto de nombre siguen siendo un local y una función. Una constante y otro item del módulo no pueden llamarse igual (`E_TYPE`).

El tipo se infiere de la expresión, como en un `let`. Si se anota y no coincide, `E_TYPE`. La expresión es constante cuando es un literal `INT`, `FLOAT`, `true`, `false`, `STRING` o `SYMBOL` (no `d"…"`, `f"…"` ni `r"…"`), el nombre de otra constante visible, un paréntesis, `-` sobre `Int` o `Float`, `!` sobre `Bool`, `+ - * / %` sobre `Int` (el mismo wrap que en ejecución; `/` y `%` entre 0 son `E_TYPE`), `&&` y `||` sobre `Bool` o `Int` (resultado `Bool`, con el mismo cortocircuito), `== != < <= > >=` sobre `Int` (resultado `Int`, `0` o `1`, como fuera de una constante) o `+` de dos `String` (un solo literal). Una llamada, un `if`, un `match`, un tensor, una lista, un struct o aritmética de `Float` es `E_TYPE`. Un ciclo (`A = A`, o `A` → `B` → `A`) es `E_TYPE`. Se puede nombrar una constante de más adelante en el mismo módulo, o una importada.

Quien importa recibe el valor ya calculado, junto con el tipo: no se copia el item. Sin `as` el nombre se aplana; con `as` o con el calificador implícito se usa `alias.NOMBRE`. Un uso es un rvalue. Asignar (`MAX = 1`) es `E_TYPE`. Un `let` o un parámetro con el mismo nombre sombrea la constante en ese ámbito. Un `String` constante es un literal de rodata (`cap` 0): se puede usar varias veces y no se mueve ni se libera. `Int`, `Bool`, `Float` y `Symbol` son Copy. `Bool` baja como el entero `0` o `1`. Otro atributo que no sea `@deprecated("…")` es `E_PARSE`.

## Módulos

Un fichero es un módulo. `import path` enlaza las firmas de los módulos alcanzables. No se copia el cuerpo al AST del raíz. El preludio no se inyecta; hace falta `import "std/prelude.sal"` (o la ruta resuelta equivalente) para las primitivas documentadas allí. La excepción son `Option` y `Result` en un fichero sin ningún `import`: si usa `Option[` o `Result[` sin declarar ese `enum`, recibe la declaración de la tabla de tipos (`Option[T]`: `None`, `Some(T)`; `Result[T, E]`: `Ok(T)`, `Err(E)`). Solo cuenta el código: un comentario o una cadena que los nombre no cuenta como uso ni como declaración. Todas las copias de esa declaración en un grafo, la recibida y la que escribe el preludio, son el mismo tipo: un valor que construye un módulo lo recibe otro, e importar dos módulos que las llevan no es un choque de nombres. Un `Option` o un `Result` con otras variantes o parámetros sí choca con ellas. Un fichero con algún `import` no recibe nada: `Option` y `Result` le llegan del preludio, directamente o a través de lo que importa (un segundo `Option` en el grafo renombraría el del preludio, y su `dict_get` dejaría de encontrarlo).

Cada nombre se declara una vez donde se declara: dos items (`fn`, `struct`, `enum`, `frame` o constante) de un módulo, dos campos de un `struct` o `frame`, dos variantes de un `enum` o dos parámetros de una `fn` con el mismo nombre son `E_TYPE` (dos parámetros `_` no). Un `struct`, `enum` o `frame` no se puede llamar como un tipo básico (`Int`, `String`, `List`, `Dict`, `any`…): `E_TYPE`.

`import path as alias` importa ese módulo bajo un calificador: sus `fn`, `struct`, `enum` y constantes solo son accesibles como `alias.nombre` (llamadas, tipos, patrones de variante y constantes). No se aplanan en el entorno del que importa.

Sin `as`, el importado se aplana en transitivo como antes: `fn`, `struct`, `enum` y constantes del importado y de sus imports entran en el entorno del que importa. Además, el último segmento del path (sin `.sal`) es un calificador implícito sobre los items definidos en ese fichero (`import lexer` → `lexer.tokenize`; `import "std/prelude.sal"` → `prelude.Option`). El calificador no cubre items reexportados por transitividad. Un local o parámetro con el mismo nombre sombrea el calificador implícito.

La ruta se resuelve, en orden: desde el directorio del fichero que importa; desde la raíz del proyecto; desde `sal_modules/` en esa raíz; desde los `path` de `[dependencies]` en `Sal.toml`; desde los paquetes bloqueados en `Sal.lock` (directorio en la caché global de paquetes). Un path `nombre/resto` enlaza `sal_modules/nombre/resto`, o un paquete cuya clave en `Sal.toml` o cuyo `name` en `Sal.lock` coincide con `nombre`. El texto del import no cambia si el compilador está instalado en otro sitio: los módulos del proyecto están en `sal_modules/`. `sal install [--update]` hace `fetch` y enlaza (symlink) cada dependencia de `Sal.toml` en `sal_modules/<nombre>`: `path` → ese directorio, `git` + `version` → la caché del lock, `{ std = "io" }` → `std/io` del compilador (`SAL_STD` lo sustituye). Un `sal_modules/<nombre>` que no sea symlink se rechaza. Acepta `IDENT` con `.`, o `STRING`; si falta `.sal`, se prueba añadiéndolo. Tras el path, `as` es contextual (el `IDENT` `as` justo después del path).

`Sal.toml` admite dependencias locales `path = "…"` y dependencias git `git = "…"` con `version = "…"` (requisito semver, semántica caret). `sal fetch` resuelve tags `vX.Y.Z` en el remoto, materializa cada paquete en la caché (`$SAL_PACKAGES` o `~/.sal/packages/<nombre>-<versión>/`) y escribe `Sal.lock` con `name`, `version`, `git` y `rev`. También admite releases de GitHub: `libx = { github = "owner/repo", version = "0.1" }`. `sal fetch`/`sal install` consultan `GET /repos/owner/repo/releases` (con `curl`; `$GITHUB_TOKEN` para repos privados; `$SAL_GITHUB_API` cambia la raíz de la API), eligen la release publicada (sin borradores ni prereleases) de mayor versión semver cuyo tag `vX.Y.Z` cumple el requisito, descargan el tarball del tag y lo extraen en la misma caché. El lock guarda `git = "github:owner/repo"`, `rev` (el tag) y `sha256` del tarball, que se verifica si hay que volver a descargarlo. `sal build` y `sal check` no acceden a la red; si falta un paquete del lock en la caché, la resolución falla con `E_TYPE` («import not found»).

Si el mismo nombre de item choca entre módulos del grafo, el compilador asigna un símbolo de enlace único `modid__nombre` (con `modid` derivado de la ruta del módulo) solo a los items en conflicto; el resto conserva su nombre. Lo mismo vale para una `fn` del programa que se llama como un builtin (`now_ns`, `list_len`, `str_len`…) o como un símbolo interno del compilador o del runtime (`index`, `struct_free`, `sal_…`), con cualquier firma: es un nombre corriente. Una llamada escrita con ese nombre, en su módulo o en uno que lo importa plano, va a la `fn` del programa; en los demás módulos sigue siendo el builtin. Los métodos (`xs.len()`), `for`, `parallel`, los literales y las liberaciones llegan siempre al builtin. Las declaraciones de `std/prelude.sal` son los propios builtins. En `modid`, cada byte de la ruta que no vale en un identificador es `_`. Las referencias calificadas se resuelven a ese símbolo.

Ruta inexistente, choque de nombre entre importados aplanados o con items locales, dos `as` con el mismo alias, un alias que coincide con un item visible, referencia `alias.x` inexistente, calificador implícito ambiguo en uso, o ciclo en el grafo de imports: `E_TYPE` en el span del `import` o de la referencia.

`sal build` del módulo raíz compila cada módulo alcanzado a su objeto y enlaza esos objetos con el runtime.

## Memoria

El modelo de memoria de sal es el de Rust, con `@arena` como única extensión. Cada valor con dueño tiene un solo dueño y se mueve por defecto; se presta con `&T` y `&mut T` (con lifetimes); se copia solo con `clone()` explícito; y se libera al salir de su ámbito con la glue de su tipo. No hay modos de parámetro inferidos (`borrow`/`take`), ni copias implícitas, ni heurísticas de «valor fresco». Si esta sección y la implementación difieren, manda esta sección y la divergencia se cierra en el mismo cambio.

- Stack por defecto; heap para `String`, `List`, `Dict`, `Bytes`, cajas de enum y de struct, y tensores. Un `struct` de varios campos va en registros salvo que se preste: `&p` materializa el valor.
- Move por defecto. `Copy`: `Int`, `Float`, `Bool`, `Symbol`, `Unit` y un struct sin `Drop` cuyos campos lo son. `&T` compartida es `Copy`. `&mut T` no lo es.
- `&T` presta y `&mut T` presta en exclusivo. Pueden vivir en un local, en un campo (`struct V['a]`) y en un retorno. No hay un modo `borrow`/`take`: el tipo lo dice. `borrow`, `take` y `keep` tras un tipo son `E_PARSE`.
- Elisión de lifetimes en una firma, con las tres reglas: cada lifetime elidido de entrada es distinto; si hay exactamente uno, el retorno elidido usa ese; si el receptor es `&self` o `&mut self`, el retorno elidido usa el de `self`. Si el retorno elide un lifetime y ninguna regla aplica, `E_BORROW`. En un campo el lifetime es explícito.
- Un valor con dueño (`String`, `List`, `Dict`, `Bytes`, enum, tensor, struct con algún campo que no sea Copy) se mueve al ligarlo a otro nombre, devolverlo, enviarlo con `to`, pasarlo donde se espera ese tipo por valor, guardarlo con `push`/`set`/`put` o usarlo como argumento de un constructor. Usarlo después es `E_MOVED`. Pasar `&x` no lo mueve. Leer un campo o llamar un método pela referencias. El receptor de un método se autoreferencia (`p.m()` con `&self`); un argumento de función, no. El constructor de un `frame` mueve sus columnas, como el de un struct. Los argumentos de una llamada se evalúan de izquierda a derecha y uno que la llamada mueve queda movido para los siguientes: `P(s, f(&s))` es `E_MOVED`, como en Rust (se calcula antes, `n = f(&s)`, y después `P(s, n)`). Un lugar movido solo en algún camino (una rama, un brazo, el operando derecho de `&&` / `||`) cuenta como movido después de él, y usarlo es `E_MOVED` salvo que todos los caminos lo vuelvan a ligar.
- Leer por valor un campo que no es Copy (`n = p.name`) mueve ese campo: `p` entero pasa a `E_MOVED`, los demás campos siguen usables, y `p.name = v` lo repone (solo con `p` local como base directa). Si el campo está tras una referencia (`r.name` con `r: &P`, `xs.get(i).name`, el campo del resultado de una fn `-> &T`), sacarlo por valor (ligarlo, devolverlo, pasarlo por valor, guardarlo, usarlo en un constructor) es `E_BORROW`, como en Rust: se escribe `&r.name`, un préstamo del campo que no copia ni se suelta, o `r.name.clone()`. Leerlo sin sacarlo presta: `r.name.len()`, `r.name + "x"` o `f(&r.name)`. `&xs.get(i).name` es un lugar del elemento, sin temporal. Un lugar que se mueve solo en algunas ramas se suelta detrás de una bandera `__live`. Mover en un `while` un valor que sigue vivo en el arco de vuelta es `E_MOVED`.
- Un préstamo dura hasta el último uso de la referencia que lo guarda. `&mut` no se solapa con ningún otro préstamo del mismo lugar; dos `&` sí pueden. Mutar o mover un lugar prestado es `E_BORROW`. Una referencia no sobrevive a su referente: devolver `&` de un local, o guardarla en un sitio que vive más, es `E_BORROW`. `*r` de un `Copy` copia; sacar un no-`Copy` de una referencia (ligarlo, devolverlo, pasarlo por valor) es `E_BORROW`. Leer a través de `*r` no saca nada: `(*r).len()`, `*r + "x"` (`+` presta sus operandos) y `*r = v`, que escribe a través de `r: &mut T` y suelta antes el valor sustituido. La copia profunda es `x.clone()` (efecto `alloc`); sin ella no hay copia. `Tensor.clone` es `E_TYPE`.
- `&mut T` vale donde se espera `&T` (se represta compartida); `&T` donde se espera `&mut T` es `E_TYPE`. `&r` con `r` una referencia represta su referente. Mutar a través de una `&T` (asignar un campo, `push`/`set`/`put`, un método `&mut self`) es `E_BORROW`.
- `match` sobre un valor con dueño mueve el valor cuando un brazo liga un payload que no es `Copy`: usarlo después es `E_MOVED`. Un brazo que no liga nada, o que solo liga payloads `Copy`, no lo mueve. Un brazo que mueve ese payload lo saca de la caja, como un movimiento parcial en Rust: cuando el valor del brazo es el payload (`Name(s, k) => s`, también como cola de su bloque), el que recibe el valor del `match` es su dueño; cuando el brazo lo liga a otro nombre (`u = s`) o se lo pasa a quien lo toma por valor (`f(s)`, `xs.push(s)`), lo es ese destino. La caja se suelta al salir del ámbito con lo que aún posee. `try e` hace lo mismo con el payload de `Ok`/`Some`: el resultado es del que lo liga y la caja se suelta. `match` sobre una referencia (`match &x`, un parámetro `&T`, un campo tras una referencia) liga los payloads como referencias: sacar de ahí un no-`Copy` por valor es `E_BORROW` y se escribe `.clone()`. Sobre un `&mut E`, cada payload es un `&mut T`, como en Rust: `*n = v` o `f(n)` con un parámetro `&mut T` escriben en el valor. Sobre un `&E`, cada payload es un `&T`: vale tal cual donde se espera uno (`f(n)` con un parámetro `&T`, `let y: &T = n`, un campo `&T`, el valor que devuelve la función, una rama junto a otra que da `&T`), sin escribir `&n`. Uno que es `Copy` se lee además por valor (`n + 1`, `g(n)` con un parámetro `T`), como el elemento de `xs.get(i)`, y escribir por él (`*n = v`) es `E_TYPE`. Lo que el patrón liga presta el escrutado mientras se usa: escribirlo o moverlo en ese tramo, o devolver el payload de un local, es `E_BORROW`. Una copia (un `Copy` leído por valor) no presta nada.
- `x.clone()` toma `&self`: no mueve `x`. El clon no comparte nada con el original: un struct copia cada campo (sus `String`, `List`, `Dict`, `Bytes`, enums y structs anidados), y una lista o un dict copian cada elemento.
- `for x in &xs` presta `xs` hasta el final del bucle (un préstamo que la vuelta siguiente vuelve a usar vive en todo el cuerpo del `while`): `x` es `&T` como `xs.get(i)`. Un `x` que es `Copy` se lee por valor (`x + 1`) y se pasa sin `&` donde se espera un `&T`; entonces presta `xs`, no el nombre del bucle, así que se puede devolver o guardar mientras viva `xs`. Lo mismo vale para las claves y los valores de un mapa. En `for x in xs` con una lista con dueño, `x` es un `T` propio y se presta con `&x`.
- `for x in xs` con una `List` propia mueve `xs` y entrega cada elemento a `x`, como `xs.pop()`: es de `x`. Lo mismo vale para una lista que llega con dueño (`v = xs`, `xs.clone()`, `d.keys()`, `d.values()`): lo que se saca con `pop` es del que lo liga.
- `for k in d` y `for k, v in d.items()` con un `Dict` no lo mueven: lo prestan hasta el final del bucle, como `for x in &xs` (en Rust, `for (k, v) in &map`). `k` es `&K` y `v` es `&V` (un `Copy` se lee por valor); el bucle no copia ni suelta nada. Un mapa con `IterableMapping` se presta igual, y sus claves y valores salen de él, no de la posición.
- `xs.get(i)` es `&T`, `xs.get_mut(i)` es `&mut T`, `xs.pop()` mueve; `xs.pop()` como sentencia suelta ahí el elemento que quita, también a través de un `&mut List[T]` (como en Rust). Si `T` es `Copy`, `xs.get(i)` da el valor (la copia de `*r`); `xs.get_mut(i)` sigue siendo `&mut T`, y si `T` va en celda (ver más abajo) la celda es la ranura del elemento (`sal_list_slot`): escribir a través de ella cambia el elemento de la lista. `push`, `set` y `put` toman `&mut` del contenedor, mueven el valor y devuelven `Unit`. Un `Dict` posee sus claves `String`. Un contenedor posee siempre sus elementos.
- En `p.m(…)`, `p` es el primer argumento: `&self`, `&mut self` o `self`.
- `print(x)` presta `x`, como `println!` en Rust: no lo mueve ni lo suelta. Un temporal que se le pasa (`print(a + b)`, `print(f())`) se suelta al final de la sentencia.
- Atributos admitidos: `@frozen`, `@stack`, `@no_heap`, `@arena`, `@layout(c)` (ver Atributos). `@resource` y el resto, reservados.
- Un `struct` se mueve. Asignar un campo escribe ese valor: si es un elemento de lista, la lista ve el cambio. Los hijos siguen siendo de quien posee el struct, salvo que ese campo se mueva.

### Funciones `@arena`

Durante la llamada, el heap del host (`String`, `List`, `Dict`, `Bytes`, cajas de enum y de struct) sale de páginas de 64 KiB de una región por hilo. Una `@arena` anidada o recursiva apila otra región; un llamado sin `@arena` usa la región que haya activa. Al salir se ejecuta la liberación de los locales y después se descartan las páginas: un `free` de un puntero interior es un no-op. El retorno es de stack (`Int`, `Float`, `Bool`, `Unit` o un struct cuyos campos lo son) y no es una referencia. Devolver heap o una referencia es `E_TYPE`.

Un parámetro es `Copy` o `&T`. La única escritura permitida sobre un parámetro es un `&mut List` o `&mut Dict`: lo que se guarda ahí (`put`, `push`, `set`) se copia en profundidad al asignador que ya posee ese contenedor (la región en cuya página cae su puntero, o el `malloc` del sistema). La copia de la región se abandona y muere con las páginas. El crecimiento del contenedor reserva en ese mismo asignador. `get` presta. La copia cubre `String`, `List`, `Dict`, `Bytes`, enum y struct describible; un `Tensor` es `E_TYPE`, y también un `&mut List` o `&mut Dict` de parámetro cuyos elementos tienen `Drop` (la copia lo soltaría dos veces). gpu y tpu no entran en las páginas: su `free` sigue siendo el de su lugar. Un pánico puede no ejecutar el descarte: la fuga de esas páginas es aceptable; un uso tras liberar no. `sal_region_begin` / `sal_region_end` (la región fusionada de tensores) es otro mecanismo y no cambia.

### `Drop`

`struct T impl Drop` (o el item `impl T Drop`) da a `T` una liberación propia, como `impl Drop` en Rust: al soltar un valor de `T`, primero se llama a `method T.drop(&mut self) -> Unit` y después se sueltan sus campos, en orden de declaración. Sirve para lo que no es memoria: cerrar un descriptor, soltar un cerrojo, liberar lo que guarda una `extern fn`.

```sal
struct File impl Drop
    fd: Int

method File.drop(&mut self) -> Unit ! io
    syscall(NR_CLOSE, self.fd, 0, 0, 0, 0, 0)
    ()
```

- `Drop` es del compilador: no se importa ni se declara (`protocol Drop` es `E_TYPE`), y `any[Drop]` es `E_TYPE`. En este corte solo lo reclama un `struct` sin parámetros de tipo: en un `enum` es `E_TYPE`, y en un struct genérico, `E_PARSE` como cualquier protocolo. Falta el método, o su firma no es `(&mut self) -> Unit`: `E_TYPE`.
- Un struct con `Drop`, o que lo contiene, no es `Copy` ni de stack: se mueve, y usarlo después es `E_MOVED`.
- `drop` corre una vez por valor, cuando el valor se suelta («Liberación de locales»): al salir del ámbito, en `return`, `break` y en el fallo de `try`, al reasignar el local o sobrescribir el campo que lo guarda, y cuando lo suelta su contenedor (`List`, `Dict`, el payload de un enum o de un `Option`, `any[P]`). Un valor movido lo suelta su nuevo dueño. Los locales se sueltan en orden inverso de declaración.
- `x.drop()` escrito a mano es `E_TYPE`. Para soltar antes de tiempo, `drop(x)`: una función del compilador que mueve `x` y lo suelta (vale para cualquier valor con dueño). Si el módulo define su propia `fn drop`, `drop(x)` es la suya.
- Sacar un campo por valor de un valor con `Drop` (`n = c.name`) es `E_MOVED`: `drop` vería el campo ya movido. Leer un campo `Copy`, prestarlo y `c.name.clone()` valen.
- `x.clone()` de un tipo que tiene o contiene `Drop` (también una `List` o un `Dict` de ellos) es `E_TYPE`: la copia soltaría dos veces el recurso. Quien necesite copiar escribe su método. Lo mismo un tipo que contiene `any[P]` («Protocolos»).
- Efectos: `drop` declara los suyos; `gpu` o `tpu` son `E_EFFECT`. Una función que tiene un valor con dueño de un tipo con `Drop` (lo construye, lo recibe por valor, lo liga o lo recibe de una llamada) necesita los efectos de su `drop`, aunque después lo devuelva o lo mueva; si no los declara, `E_EFFECT`.
- Un pánico aborta el proceso sin ejecutar ningún `drop`: el sistema operativo cierra los descriptores y suelta los cerrojos.
- La biblioteca estándar da `OwnedFd` (`std/io/owned_fd.sal`), un descriptor con dueño que se cierra al soltarse, como el de Rust: `OwnedFd.new(fd)`, `f.as_fd()` presta el `Fd` crudo (que sigue siendo `Copy` y nadie cierra por su cuenta) y `f.into_raw()` lo cede sin cerrarlo.

### Liberación de locales

El runtime usa `malloc`/`free`: lo que se libera vuelve al sistema. Cada tipo con dueño tiene una función de liberación (`drop.<Tipo>`): `String` llama a `sal_free`; `Bytes` a `sal_bytes_free` (una vista solo suelta la cabecera); un tensor a `sal_tensor_free` o, en una región fusionada, a `sal_place_free`; `List[T]` y `Dict[K, V]` recorren sus elementos con la liberación de `T` (y las claves `String`) y luego sueltan el bloque; un struct suelta sus campos en orden de declaración y, si tiene dos o más campos (bloque en el heap), suelta también ese bloque (`sal_struct_free_box`); un enum hace `switch` por tag; `&T`, `&mut T` y un `Copy` no sueltan nada. Un struct de un solo campo es transparente: el valor es el campo, sin bloque propio.

Un parámetro `&mut T` cuyo `T` no tiene bloque propio (`Int`, `Float`, `Bool` o un struct de un solo campo sin parámetros de tipo), o cuyo `T` es `String` (`*s = v` sustituye el bloque entero), recibe una celda. El llamante crea la celda con el valor de `x` (`sal_cell_new`) para el argumento `&mut x` (o para `x` como receptor `&mut self`, o para un parámetro celda que se pasa tal cual), y tras la llamada lee la celda en `x` (`sal_cell_get`) y la suelta (`sal_cell_free`). El llamado lee `*p` una vez al entrar. Cada vez que reasigna `*p = v` o un campo `p.f = v`, escribe el valor nuevo en la celda (`sal_cell_set`); en esa reasignación, el valor viejo se suelta como en cualquier otra. El efecto es el de Rust: lo que el llamado escribe a través de `&mut` lo ve el llamante.

Si `&mut x` se guarda en un local o en un campo, la referencia sigue designando `x`: escribir a través de ella modifica `x`, también al pasarla a otra función o dentro de un bucle. Si el valor carece de bloque propio, puede representarse mediante una celda que se libera al terminar el ámbito del valor. Sobrescribirlo libera antes el valor sustituido, según su tipo.

Una `List[Bool]` (descriptor `b`) guarda un byte por elemento, `0` o `1`; un `Bool` dentro de un struct sigue ocupando una palabra (`i`). `xs.get(i)` lo devuelve como `Bool`, y `push`, `set`, `pop` y `xs.clone()` se comportan igual que en cualquier lista de escalares.

Una lista de structs cuyo descriptor es `S(..)` guarda los campos de cada elemento en su propio bloque, con el paso del descriptor: no hay un bloque por elemento. `xs.get(i)` presta un puntero interior a esos campos; `push` y `set` copian los campos del valor y liberan la caja temporal que construyó el compilador; `pop` devuelve una caja nueva con los campos, que el llamante posee; `xs.clone()` copia cada elemento con `clone.<Struct>` a través de una caja temporal. Soltar la lista libera los campos en el sitio con el descriptor, sin liberar un bloque por elemento. Un struct sin descriptor (tiene `List`, `Dict`, `Bytes` o parámetros de tipo) sigue guardado en un bloque por elemento: la lista guarda `drop.elem.<Struct>`, que llama a `drop.<Struct>` (campos y bloque). Una lista de listas guarda `sal_list_free_elem`.

Cada struct con glue tiene además `clone.<Struct>`: copia cada campo con la copia de su tipo y devuelve un valor nuevo. Si el struct no tiene descriptor de elemento, `x.clone()` la llama, y la lista de esos structs la guarda junto a su glue (`sal_list_set_clone`) para que `xs.clone()` copie cada elemento; el clon de un struct describible es `sal_desc_copy` con su descriptor. La caja de un enum que guarda un struct con glue, describible o no, lo suelta con `drop.<Struct>` y lo copia con `clone.<Struct>` (`sal_enum_set_struct_glue`); un `Dict` en un payload, con `sal_dict_drop_glue` y `sal_dict_clone_glue`; un `Bytes`, con `sal_bytes_drop_glue` y `sal_bytes_clone_glue`.

El compilador inserta esa llamada al salir del ámbito, antes de cada `return` (el valor se calcula antes) y al reasignar un local, en orden inverso de declaración, para cada valor con dueño que en ese camino está inicializado y no se ha movido. Si está movido solo en algunas ramas, la llamada va detrás de la bandera `__live`, que se limpia en el propio movimiento, como la *drop flag* de Rust: también cuando el movimiento está en un brazo de `match` o en una rama de un `if` dentro de una expresión, en el operando derecho de `&&` / `||`, o en un bucle más profundo que la ligadura. Al reasignar, el valor nuevo se calcula primero (puede leer el viejo), después se suelta el viejo y el nombre toma el nuevo. Un contenedor, un `String` o un struct que una función devuelve por valor es del llamante, que lo suelta como cualquier otro local, o al final de la sentencia si no lo liga (`make(1)` como sentencia, también con `Drop`); lo mismo el resultado de `x.clone()`. Un temporal con dueño se suelta al final de la sentencia cuando el destino no se lo quedó; los de una condición `elsif` o del operando derecho de `&&` / `||`, que solo se evalúan si lo anterior lo deja, se crean y se sueltan dentro de esa condición u operando. El cuerpo de un brazo de `match` es su propio ámbito de temporales, como en Rust: lo que crea (`A(v) => (v + w).len()`) se suelta al acabar el brazo, con las ligaduras del patrón aún vivas. Un `if` que es una sentencia descarta su valor: la cola de cada rama es una sentencia de esa rama, y lo que deja con dueño (`if c` / `f()` con `f` que devuelve un `Result` o un `String`) se suelta al final de la rama, como `f();` en Rust. Un builtin que libera (`free`, `list_free`, `dict_free`, `bytes_free`, `enum_free`, `struct_free`, `struct_free_box`, `tensor_free`, `any_free`, `thread_free`, `sem_free`, `mutex_free`, `chan_free`) toma su argumento por valor, como `drop` en Rust: el lugar queda movido, usarlo después es `E_MOVED`, y un `free` escrito a mano no se suelta otra vez. Sacar ese lugar de un `&T` es `E_BORROW`. Un `try` que sale por el fallo suelta antes lo mismo que un `return` en ese punto: lo que la sentencia ya entregó a una llamada que corrió es de esa llamada, pero lo movido a un argumento de una llamada que el fallo deja sin hacer (`f(s, try g())`) sigue siendo del que lo tenía y se suelta, como Rust suelta los argumentos ya evaluados.

Un local guarda valores de un solo tipo: reasignarlo con un valor de otro tipo es `E_TYPE` (`r = Par(d"a", d"b")` y después `r = 3`), porque el valor viejo se suelta con la glue de su tipo. `Int` y `Bool` son intercambiables. Un `Unit` (el valor de una llamada hecha por su efecto) no choca con nada. Un local que tiene un valor suyo no pasa a ser una referencia: `v = xs.get(0).clone()` y después `v = xs.get(1)` (`&String`) es `E_TYPE`, como en Rust; se copia con `.clone()` o se liga a otro local. Al revés sí vale: un local que presta puede ligarse después a un valor nuevo, que es suyo (`x = x + …` con `x: &String`, «Cadenas»). Un nombre que empieza por `_` puede cambiar entre `Int`, `Float` y `String`, pero no desde ni hacia otro tipo.

Un `String` cuyo asa `Int` (`str_as_int`, `s.to_int()`) se guarda como valor de un `Dict`, como elemento de una `List`, como payload de un enum, como valor de `vec_push`/`map_put`, se liga a un local, se pasa a otra llamada, se devuelve, se usa en un operador o se descarta no escapa: el asa es la dirección como un `Int` y no posee el texto —igual que `s.as_ptr() as usize` en Rust—, así que `s` se suelta al salir de su ámbito y el asa deja de valer cuando ese ámbito acaba. Un temporal fresco que se le pasa se suelta al final de la sentencia. Leer el asa después es una vista colgante y queda fuera del modelo: el compilador no lo comprueba. Un programa que no lee un asa fuera de su ámbito no fuga al terminar sin pánico; un pánico puede fugar. Quien necesita que el bloque sobreviva usa `s.into_raw()`: consume el `String`, cede el bloque y nadie lo libera.

#### Frontera de asas

Estas operaciones trabajan con direcciones y quedan fuera de las garantías de propiedad, préstamo e inmutabilidad de esta sección. El compilador no comprueba que su uso sea correcto, y no se usan para alterar un valor que tiene dueño:

| Operación | Qué deja fuera del modelo |
|-----------|----------------------------|
| `str_as_int(s)`, `s.to_int()` | La dirección de los bytes de `s` como `Int`. Solo lee `s`: el asa no posee el texto, así que `s` se suelta en su ámbito como en Rust (`s.as_ptr() as usize`), y un temporal fresco que se le pasa se suelta al final de la sentencia, también si el asa se guarda, se pasa a otra llamada, se devuelve, se usa en un operador o se descarta. Leer el asa después es una vista colgante |
| `str_from_int(h)` | Un `String` que es esa dirección, sin copia y sin dueño propio. Una fn `-> String` entrega siempre uno propio (como en Rust), así que la que lo devuelve lo copia antes (`str_from_int(h).clone()`); el llamante libera esa copia |
| `str_into_raw(s)`, `s.into_raw()` | Consume `s` y devuelve la dirección de su bloque, que ya no suelta nadie: `String::into_raw` en Rust. El texto sigue siendo válido hasta que se libere a mano (`free(str_from_int(h))`) o para siempre |
| `str_share(s)`, `list_push_share` | Un segundo nombre para el mismo bloque |
| `select_str(c, a, b)` | Devuelve uno y suelta el otro, aunque alguien lo siga nombrando |
| `bytes_ptr(b)`, `bytes_view_mem(p, n)` | La dirección de un búfer como `Int`, y una vista escribible sobre cualquier dirección |
| `bytes_leak(b)`, `b.leak()` | Consume `b` y devuelve la dirección de su búfer, que ya no suelta nadie: un bloque que el programa gestiona a mano. `b.ptr()` sobre un temporal (`Bytes.new(n).ptr()`) no sirve para eso, porque el temporal se suelta al acabar la sentencia |
| `vec_*`, `map_*` | Contenedores de asas `Int` sin glue |
| `syscall` | Llamada al sistema con argumentos `Int` |

Un programa que solo usa el resto del lenguaje no puede crear dos dueños de un bloque, ni escribir en los bytes de un `String`, ni usar un valor ya liberado.

### `String`

Un `String` es inmutable: una vez construido, su contenido no cambia. Reasignar la variable está permitido (liga el nombre a otro valor y suelta el viejo); ninguna operación fuera de la «Frontera de asas» escribe en los bytes de un `String` que alguien puede leer. Un `String` se construye entero en un bloque que todavía no tiene dueño (`+`, `strdup`, `str_slice`, `int_to_str`, `bytes_to_str`, `read_file`, `argv`, `getenv`…) y solo después se entrega. Un préstamo `&String` ve siempre el mismo contenido mientras vive.

Bloque alineado a 16: `[cap: i64][len: i64][bytes…][0]`. El valor `String` es un puntero a `bytes` (terminado en NUL, como `char*` en C).

| `cap` | Significado |
|-------|-------------|
| `0` | Literal estático en rodata: nunca se escribe ni se libera; se comparte entre hilos y entre dueños. |
| `> 0` | Heap: un solo dueño (`move`); la base del bloque es `bytes - 16`. El bloque solo se reutiliza para el resultado de un acumulador `x = x + …` («Expresiones»), que mueve `x`: sin otro dueño ni préstamo vivo, el valor viejo ya no lo ve nadie. |

`len` es `*(bytes - 8)` (longitud en bytes, sin contar el NUL). La cadena vacía es un único estático compartido. Una longitud o una capacidad que no cabe en `i64` es un pánico, no un bloque más corto.

`String` vive en `cpu`. `to gpu` / `to tpu` sobre un `String`, o un `String` usado dentro de `on gpu` / `on tpu`, es `E_PLACE`. Para usar bytes en dispositivo: `str_bytes(s) -> Tensor[I8, ?] on cpu` y después `to gpu` (única transferencia).

### `Bytes`

Bloque `{ data: ptr, len: i64 }` en heap. El valor `Bytes` es un puntero al bloque (asa `Int` en IR). Primitivas:

- `bytes_new(n) -> Bytes ! alloc`
- `bytes_len`, `bytes_ptr`, `bytes_leak`
- `bytes_get_u8/u16/u32/i64`, `bytes_set_u8/u16/u32/i64` — solo `Int`; desbordamiento en LLVM llama `sal_panic`
- `bytes_fill`, `bytes_fill_u32`, `bytes_copy`, `str_bytes_copy`
- `bytes_to_str -> String ! alloc`, `bytes_view -> Bytes ! alloc`, `bytes_view_mem -> Bytes ! alloc`

Una vista (`bytes_view`, `bytes_view_mem`) es una cabecera en heap cuyo `data` apunta fuera; liberar la vista no libera ese buffer (solo la cabecera).

`Bytes` es mutable, pero nunca comparte bloque con un `String`: `bytes_to_str` (`b.to_str()`) copia los bytes a un `String` nuevo, y `str_bytes_copy` (`b.write_str(off, s)`) copia los de `s` al búfer de `b`. Escribir después en `b` no cambia ningún `String`. La única forma de apuntar un `Bytes` a los bytes de un `String` es `bytes_view_mem` sobre `str_as_int`, que está en la «Frontera de asas».

`Bytes` vive en `cpu` (misma regla de lugar que `String`).

### Enteros

Precedencia (de menor a mayor): `||`, `&&`, comparación, `|`, `^`, `&`, desplazamiento (`<<` `>>`), suma, producto (incluye `%`). `%` es resto con signo del dividendo (`srem`). `<<` y `>>` son desplazamiento lógico/aritmético sobre `Int` (`shl`/`ashr`); operadores bitwise solo `Int` (`E_TYPE` con `Float`).

### `syscall`

`syscall(n, a0, a1, a2, a3, a4, a5) -> Int ! io` — siete argumentos `Int`. Disponible al compilar para **soso** (kernel) o **`--target linux`** (shim en `runtime/soso/linux_host_syscall.c`); en otros destinos es `E_TARGET`. En enlace baja a `sal_os_syscall`.

Números estables (ABI soso, ver `std/io/abi.sal`): entre otros, `PIPE` 21, `SPAWN_IO` 22, `CHDIR` 23, `GETCWD` 24, `STAT` 6, `WAIT` 11, `CLOCK_GETTIME` 72, `GETRANDOM` 78, `TCP_CONNECT` 29, `DNS_RESOLVE` 40, `FLOCK` 93. `PIPE` devuelve `(escritura << 32) | lectura`. `WAIT` devuelve `(pid << 8) | (código & 0xff)`. En `SpawnIo`, stdio usa `FD_INHERIT_TTY` (-1) o un fd del padre; `FD_CLOSED` (-12) deja el slot vacío. `FLOCK(fd, op)` es el cerrojo consultivo del fichero entero, con los valores de Linux: `LOCK_SH` 1, `LOCK_EX` 2, `LOCK_UN` 8, y `LOCK_NB` 4 para no esperar (`-EAGAIN`, 11, si está cogido); el cerrojo se suelta con `LOCK_UN`, al cerrar el último descriptor que lo sostiene y al salir el proceso. Dos procesos compiten igual en los dos destinos; dentro de un mismo proceso no: en soso el dueño es el proceso (otra apertura del mismo fichero comparte el cerrojo) y en linux es la apertura (`flock(2)`: otra apertura compite con la primera), así que un programa portable coge un solo cerrojo por fichero y proceso.

## Enlace con Rust

Una `extern fn` declara una función que está escrita en Rust y que el programa enlaza. Lleva firma y no lleva cuerpo:

```sal
extern fn rs_hash(x: Int) -> Int
extern fn rs_greet(name: &String) -> String ! alloc

fn main() -> Int ! io, alloc
    print(rs_greet(&d"sal"))
    rs_hash(42)
```

`extern` es contextual: solo es palabra clave cuando le sigue `fn` en posición de item. La declaración no admite parámetros de tipo ni atributos (`E_PARSE`). Es un item como `fn`: se importa, se califica (`alias.rs_hash`) y se llama igual. El símbolo de enlace es el nombre escrito, sin el prefijo `modid__` de «Módulos», y en Rust se exporta con `#[no_mangle] pub extern "C" fn`. Una `extern fn` solo se llama: no puede usarse como valor (pasarla como argumento de función ni lanzarla con `Thread.spawn` o `parallel`). Usarla así es `E_TYPE`.

Tipos que cruzan la frontera (ABI C de x86-64):

| sal | ABI C | Rust (crate `sal-ffi`) | Propiedad |
|-----|-------|------------------------|-----------|
| `Int` | `int64_t` | `i64` | copia |
| `Float` | `double` | `f64` | copia |
| `Bool` | `_Bool` | `bool` | copia |
| `Unit` (solo retorno) | `void` | `()` | — |
| `String` | `char *` | `SalString` | se mueve |
| `&String` | `const char *` | `SalStr<'_>` | préstamo durante la llamada |
| `Bytes` | `SalBytes *` | `SalBytes` | se mueve |
| `&Bytes` / `&mut Bytes` | `SalBytes *` | `SalBytesRef<'_>` / `SalBytesMut<'_>` | préstamo durante la llamada |

Cualquier otro tipo de parámetro o de retorno es `E_TYPE`, también una referencia en el retorno. Eso incluye `List`, `Dict`, structs (también `@layout(c)`), enums, tensores, `any[P]` y funciones.

La propiedad sigue el modelo de «Memoria». Un `String` o un `Bytes` pasado por valor se mueve a Rust: el llamador no lo suelta, y usarlo después es `E_MOVED`. Rust pasa a ser su dueño, y al soltarlo (`Drop` de `SalString` / `SalBytes`) llama a `sal_free` / `sal_bytes_free`. Un `String` o un `Bytes` devuelto por valor es del llamador, que lo suelta con la glue de su tipo. Un préstamo no puede guardarse en Rust más allá de la llamada.

Contrato del asignador: todo bloque que cruza con dueño lo reserva el runtime de sal y lo libera el runtime de sal. Rust nunca entrega a sal memoria de su propio asignador. `SalString::new` / `SalBytes::new` reservan con `sal_ffi_str_new` / `sal_bytes_new`. Esos bloques salen siempre del `malloc` del sistema, también durante una llamada `@arena`. Un `String` o un `Bytes` que se mueve a Rust y está en una región `@arena` se copia antes al `malloc` del sistema (`sal_ffi_own_str` / `sal_ffi_own_bytes`), porque Rust puede guardarlo después de que se descarten las páginas.

Efectos: los que declara la firma, como en una `fn`. El compilador confía en ellos y no puede comprobarlos. Un pánico de Rust aborta el proceso: no se desenrolla a través de la frontera.

Enlace: la sección `[rust]` de `Sal.toml`, en la raíz del proyecto, nombra crates locales:

```toml
[rust]
mi_crate = { path = "rs" }
```

`sal build` y `sal run` compilan cada crate con `cargo rustc --lib --crate-type staticlib` (`--release` si sal compila con `--release`; directorio de salida `target/sal-rust/` del proyecto) y enlazan la biblioteca estática que produce junto con las bibliotecas nativas que `rustc` declara (`--print native-static-libs`). Un fallo de `cargo` se informa con su salida. Antes de enlazar, cada `extern fn` alcanzada tiene que estar definida en alguna de esas bibliotecas. Si no lo está, es `E_TYPE` en la declaración, también cuando no hay sección `[rust]`. En este corte solo cuenta la sección `[rust]` del proyecto raíz, no la de una dependencia.

Destino: `extern fn` con `--target soso` es `E_TARGET`.

## Hilos

Un hilo ejecuta una `fn` con nombre en paralelo con quien lo lanza. El modelo es el de `std::thread::scope` de Rust: un hilo puede prestar valores de quien lo lanza y termina (se une) antes de que esos valores mueran. No hay hilos sueltos ni propiedad compartida (`Arc`).

`Thread.spawn(f, a1, …, an)` tiene tipo `Thread[R]`, donde `f` es una `fn` de nivel superior escrita por su nombre y `R` el tipo de `f(a1, …, an)`. Los argumentos siguen las reglas de la llamada `f(a1, …, an)`: un valor con dueño se mueve al hilo, `&x` presta `x` al hilo y los efectos de `f` son efectos de quien lanza (además de `alloc`). El hilo empieza a ejecutar `f` en ese momento. El primer argumento que no es un nombre (una lambda, un local) es `E_TYPE`; un nombre que no es una `fn` también. `Thread.spawn` no admite argumentos de tipo (`E_TYPE`). En este corte:

- Un argumento `&mut T` es `E_TYPE`: para compartir algo mutable se usa `Mutex[T]`.
- Un argumento o un `R` que es un struct de dos o más campos (o una referencia a uno) es `E_TYPE`, y `R` no puede ser una referencia (`E_TYPE`). Pasan como mucho 8 argumentos (`E_TYPE`).
- Una función `@arena` no lanza hilos (`E_TYPE`): lo que el hilo recibe tiene que sobrevivir a las páginas de la región.

Un `Thread[R]` guarda los préstamos de sus argumentos como un struct con un campo `&'a`: mientras el `Thread` vive, prestar en exclusiva, mutar o mover un valor prestado al hilo es `E_BORROW`, y devolver el `Thread` o guardarlo donde viva más que lo prestado también. `t.join()` espera a que el hilo termine, mueve `t` (usarlo después es `E_MOVED`) y devuelve el `R` del hilo, que pasa a ser de quien llama. Un `Thread` que sale de su ámbito sin `join` hace `join` en su liberación (`drop.Thread`) y suelta `R` con la glue de su tipo. Por eso un `Thread` vive hasta su `join` o, si su bloque no lo une, hasta el final del bloque: un `join` dentro de una rama o un bucle puede no ejecutarse y no acorta los préstamos.

`Semaphore.new(n)` crea un semáforo con `n` permisos (`Int`; negativo es un pánico). `s.acquire()` espera a que haya un permiso y lo toma; `s.try_acquire()` lo toma si lo hay y devuelve `Bool`; `s.release()` devuelve uno. Los tres toman `&self`, así que varios hilos usan el mismo semáforo a través de `&Semaphore`.

`Mutex.new(v)` mueve `v` a un mutex de tipo `Mutex[T]`. `T` no puede ser una referencia ni un struct de dos o más campos (`E_TYPE`). `m.lock(x => …)` toma el candado, ejecuta la lambda con `x: &mut T` y lo suelta; su valor es el de la lambda. Es el método provisto del protocolo `Lockable[T]` del preludio (`impl Mutex[T] Lockable[T]`), así que hace falta importar `std/prelude.sal`. Por debajo usa `m.enter()`, que toma el candado y da el `&mut T`, y `m.leave()`, que lo suelta. El `&mut T` de `enter` es un préstamo exclusivo de `m` hasta su último uso: `m.leave()` (o cualquier otro uso de `m`) mientras se sigue usando es `E_BORROW`. Un `T` sin bloque propio (`Int`, `Float`, `Bool`, struct de un campo de esos) vive en una celda: el `&mut T` es esa celda. Un `String` (o un struct de un campo alrededor de uno) vive en una lista de un elemento y el `&mut T` es la ranura de ese elemento. El mutex suelta su valor al liberarse.

`Channel.new[T]()` crea un canal de tipo `Channel[T]` (sin argumento de tipo es `E_TYPE`). `ch.send(v)` mueve `v` a la cola (usarlo después es `E_MOVED`); enviar a un canal cerrado es un pánico. `ch.recv()` espera a que haya un valor y lo saca, el más antiguo primero, como `Some(v)`; si el canal está cerrado y vacío devuelve `None` (el `Option` del preludio, como `dict_get`). `ch.close()` cierra el canal y despierta a quien espera en `recv`. Los tres toman `&self`. Un valor de tipo distinto de `T` es `E_TYPE`. Al liberarse el canal suelta los valores que siguen en la cola.

### `parallel`

`parallel` seguido de un bloque es una línea de bloque, no una expresión: ejecuta cada línea del bloque en un hilo propio y espera a todos antes de seguir. Cada línea es una llamada `f(a1, …, an)` o `x = f(a1, …, an)`, con `f` una `fn` de nivel superior escrita por su nombre y `x` un `IDENT`. El bloque equivale a lanzar, en el orden de sus líneas, un `Thread.spawn(f, a1, …, an)` por línea y a unirlos después en el mismo orden: `x = t.join()` en una línea con `x`, y `t.join()` en una sin él, que suelta el resultado con la glue de su tipo. Por eso:

- Los argumentos y el resultado siguen las reglas de `Thread.spawn`, también sus límites de este corte, y los efectos de cada `f` son efectos de quien ejecuta el bloque, además de `alloc`. En una función `@arena` es `E_TYPE`.
- Las líneas corren a la vez: varias pueden prestar `&x` del mismo valor, pero mover o prestar en exclusiva un valor que otra línea presta es `E_BORROW`, y moverlo en dos líneas es `E_MOVED`.
- Los nombres que liga el bloque existen desde su final. Dentro del bloque, `x` es el `x` de antes (`E_TYPE` si no lo hay). Ligar el mismo nombre en dos líneas es `E_TYPE`.
- Una línea de otra forma (`let`, `return`, `break`, `while`, otro `parallel`, una asignación a un campo, un método `v.f(…)` o `T.f(…)`, `alias.f(…)`, una llamada con argumentos de tipo o cualquier otra expresión) es `E_TYPE`. `parallel` donde se espera una expresión o un item es `E_PARSE`.

El bloque `parallel` no tiene valor: si es la última línea de un bloque, ese bloque vale `Unit`.

Los hilos existen en los dos destinos, `linux` y `soso`. Cada uno tiene una pila de 64 MiB en linux y de 8 MiB en soso, reservada bajo demanda. Un pánico en cualquier hilo termina el proceso con el mensaje del pánico. El runtime sirve a varios hilos a la vez: el heap del host es el `malloc` del sistema, la región `@arena` y la región fusionada de tensores son de cada hilo, y los heaps de lugar de los tensores y las sondas de `--instrument` están protegidos con un candado.

## Dispositivos

- `to gpu expr`, `to cpu expr`, `to tpu expr` — única transferencia (`E_PLACE` si se mezcla sin `to`).
- `on p` … bloque en dispositivo; `on gpu kernel` rechazado en tpu (`E_DEVICE`).
- `on gpu kernel i, j in Tensor[…] on gpu` (o `in` un binding tensor): `i`, `j` son `Int` sobre la forma estática; el compilador reparte el grid. Sin `kernel_spec`, el kernel escalar sigue siendo válido en gpu.
- `@shared` y barreras de bloque siguen reservados (`E_PARSE`); la memoria compartida de `matmul` en gpu es interna del runtime.

## Modelos

Operaciones: `matmul`, `qmatmul`, `attention`, `map`, `reduce`, `softmax`, `reshape`, `transpose`, `relu`, `silu`, `rms_norm`, `rope`, `tensor_append`, `argmax`, `load`, `str_bytes`, `where`, `tensor[…]`.

`reshape(t, d0, …)` y `transpose(t)` cambian la forma en el tipo (vista si el layout lo permite). `softmax(t, eje)` y `reduce(t, eje)` actúan sobre el eje indicado (recorrido en orden de índice). `attention(q, k, v, causal)` con `q` `[?, H, D]`, `k`/`v` `[?, Hk, D]`, `H` múltiplo de `Hk`; `causal` es `Bool`. `qmatmul(a, w, escala, grupo)`: activación `F16`/`BF16`/`F32`, peso `I8`, escala en el elemento de `a`. `tensor_append(cache, fila)` crece el eje `?`. `argmax(t, eje) -> Int` es el índice, sobre el eje, del primer elemento mayor; `eje` es un literal, y los demás ejes miden 1: si no, `E_SHAPE`, o pánico cuando la longitud es un `?`. El de un tensor entero es `argmax(reshape(t, 1, n), 1)`.

`tensor[[…], …]` es un tensor nuevo cada vez que se evalúa. Cada celda es una expresión `Int` o `Float`, evaluadas en el orden en que se escriben y estrechadas a `F32`; de otro tipo, `E_TYPE`. Todas las filas tienen la misma longitud: si no, `E_SHAPE`.

### Operadores columnares

Si un operando de `+`, `-`, `*`, `/`, `==`, `!=`, `<`, `<=`, `>`, `>=` o el prefijo `-` es un `Tensor`, la operación es elemento a elemento. `String + String` sigue siendo concatenación.

- Mismo lugar en los dos tensores; un escalar `Int` o `Float` se difunde. Dos lugares distintos: `E_PLACE`.
- Mismo elemento; el escalar se estrecha al elemento del tensor. Dos elementos distintos: `E_TENSOR_ELEM`.
- Formas compatibles por difusión desde la derecha: ejes alineados al final, con `1` o `?` en un operando; un operando de menor rango se alinea al final; un escalar se difunde. Incompatibles: `E_SHAPE`.
- Aritmética y `-` unario devuelven el mismo elemento y lugar. Comparaciones devuelven `Tensor[I8, misma forma] on lugar` con `0` o `1`. `!` sobre esa máscara invierte `0` y `1` elemento a elemento.

Dentro de `on`, una cadena de estas operaciones del mismo lugar forma una región fusionada (como el epílogo de `map`/`relu` sobre `matmul`): los intermedios únicos no se materializan y entran en `peak_bytes`. Fuera de `on`, cada operador es un lanzamiento en el lugar del tensor.

### Frame

Un `frame` declara columnas con tipos `F32`, `F16`, `BF16`, `I8` o `String`. Tiene un único eje de fila. Una columna numérica es `Tensor[Elem, ?] on p` donde `p` es el parámetro de lugar del frame (o `cpu` si no hay parámetro). Una columna `String` es `List[String]` en `cpu`. Si el esquema incluye `String`, el frame vive en `cpu` y `to gpu` / `to tpu` sobre el frame entero es `E_PLACE`; las columnas numéricas pasan al dispositivo con `to` columna a columna.

Se construye como un struct: `Nombre(col1, …)` en el orden de las columnas. El frame es dueño de sus columnas y las suelta con su glue, como un struct sus campos. `.col` devuelve la columna. Los operadores columnares actúan sobre cada `Tensor` de columna, no sobre el frame.

`where(tabla, mascara)` filtra filas: la máscara es `Tensor[I8, ?] on p` con la misma longitud de fila (si no, pánico). Presta los dos operandos (`&tabla` vale igual) y da un frame nuevo, con dueño, que conserva el esquema y el orden relativo de las filas que pasan. Efecto `alloc`.

Fusión en bloque `on`; IR publica `peak_bytes` por lugar.
`load` → cpu, efectos `io`, `alloc`.

## Contenedor `.salt`

Little-endian: magic `SALT`, versión u16, elem u8, rank u8, dims u64[], payload.

`load[...]("p.salt")` de un fichero que no existe o que no es un `.salt` legible es un pánico: el programa escribe `sal panic: cannot load tensor from p.salt` en stderr y sale con 1. Nunca da un tensor nulo.

## Errores de compilación

`E_MOVED`, `E_BORROW`, `E_EFFECT`, `E_PLACE`, `E_SHAPE`, `E_TENSOR_ELEM`, `E_DEVICE`, `E_DEVICE_MISSING`, `E_OOM`, `E_PARSE`, `E_TYPE`, `E_TARGET`.

`E_BORROW`: un préstamo que se solapa con una mutación o con otro préstamo exclusivo, una referencia que vive más que su referente, un lifetime elidido que no tiene origen, o sacar un valor no `Copy` de una referencia. `E_MOVED` sigue siendo usar un valor después de moverlo.

`E_TARGET`: la construcción no existe en el destino de compilación (`--target`), p. ej. `syscall` fuera de `soso` y `linux`, o `extern fn` en `soso`. `E_INTERNAL` es un fallo del compilador, no de un programa.

Avisos (no son errores y no paran la compilación): `W_DEPRECATED`, uso de un item marcado con `@deprecated`.

## Instrumentación (`--instrument`)

Eventos: `LEAK`, `OOB`, `USE_AFTER_FREE`, `DOUBLE_FREE`, `BAD_PLACE`, `NAN`, `INF`.

## Autohospedaje

IR idéntica compilando el corpus con bootstrap Rust, stage1 (sal←Rust) y stage2 (sal←sal).
