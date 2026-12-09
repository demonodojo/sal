# Subplan: herramientas

## Entrada

Un módulo que ya recorre los pases de [04-ir-runtime.md](04-ir-runtime.md) y, si se pide, el de [05-instrument.md](05-instrument.md).

## Salida

CLI `sal`, manifiesto `Sal.toml`, resolución de módulos y caché incremental en `target/`.

## Archivos

`src/main.rs`, `src/compile.rs`, `src/incremental.rs`, `src/lib.rs`, `Sal.toml`.

Tests: `tests/toolchain.rs`, `tests/run_hello.rs`.

## CLI

```text
sal check  <fichero>
sal build  <fichero>
sal run    <fichero>
sal fmt    <fichero>
sal emit   ast|typed|ir|llvm  <fichero>
sal fetch  [--update]
sal add    <nombre> --git URL [--version REQ]
```

Flags de `build` y `run`: `--release`, `--device cpu|gpu|tpu`, `--instrument`, `--instrument-out FICHERO`. `check` y los diagnósticos de cualquier comando aceptan `--error-format json`: una línea de stderr por diagnóstico, con `code`, `message`, `span` (`start`, `end` en bytes UTF-8; `line` y `col` 1-based) y `hint`.

`fmt` escribe la fuente canónica por stdout y sale 0 solo si el parseo ha ido bien. Si no parsea, no imprime una reescritura y sale distinto de cero.

`emit ast` imprime el JSON del esquema vigente (`schema_version` 6, con `Type::Ref` y `Item::Const`). `emit typed` añade tipos, lugares y `borrow`/`take`/`keep`. `emit ir` imprime la región fusionada y `peak_bytes`. `emit llvm` imprime el IR textual que se le pasa a Clang.

`sal build --device gpu` o `--device tpu` elige el controlador compilado dentro de `sal`. Si el dispositivo o su toolchain no están, `E_DEVICE_MISSING`. `sal check` sigue aceptando el programa.

## Módulos

Un fichero, un módulo. `import` sigue la gramática: `IDENT` separado por `.`, o un `STRING` con ruta. La ruta se resuelve desde el directorio del fichero que importa, la raíz del proyecto, `sal_modules/` en esa raíz, los `path` de `[dependencies]` en `Sal.toml` y los paquetes de `Sal.lock` en la caché global (`$SAL_PACKAGES` o `~/.sal/packages`). El import no lleva la ruta de instalación del compilador. Dependencias locales por `path`; dependencias git con `version` semver en el manifiesto y `rev` fijado en `Sal.lock`. `sal fetch` clona o actualiza la caché y escribe el lock; `sal add` añade una entrada git al manifiesto y ejecuta `fetch`. `build`/`check` no usan red. `sal install` ejecuta `fetch` y deja cada dependencia (`path`, `git` o `{ std = "io" }`) enlazada en `sal_modules/<nombre>`; vuelve a ejecutarse sin error. Sin registro central ni macros.

El grafo de imports es el de reachability del módulo raíz. Un ciclo es `E_TYPE` con el span del `import`; no se sigue recursivamente sin límite. Ruta que no resuelve o choque de nombre entre módulos: `E_TYPE` en ese span. Las copias de `Option`/`Result` de la tabla de tipos (SPEC «Módulos») no chocan entre sí ni se renombran: `interp::is_table_enum` las reconoce, y `qualify.rs` (`compute_clashing_names`, `compute_clashing_variant_names`, `check_flat_import_export_clashes`) y `merge_exports` en `modules.rs` cuentan una sola. `with_prelude_enums` decide la inyección sobre el código sin comentarios ni cadenas (`code_only`). En el selfhost, `TEnum.is_table` (`ast/tast.sal`), `check_flat_dep_exports` (`pkg/qualify.sal`, que ahora también comprueba los enums) y `code_has_word` (`front/lexer.sal`). Tests: `tests/lang/modules/result_shared_*.sal`, `err_result_not_table_clash.sal` y `tests/lang/enums/result_mentioned_in_comment.sal`.

`sal build` del fichero raíz compila cada módulo alcanzado a su `.o` (caché por módulo) y enlaza todos esos objetos con el runtime en un solo binario.

## Caché

`target/` guarda, por módulo, el objeto ya compilado y la región fusionada. La clave es el hash del AST tipado, la versión del compilador y las flags que cambian el binario: `--release`, `--instrument`, `--device`. Si el módulo importa, la clave lleva además el hash de la ruta y del fuente de cada módulo alcanzable por `import` (`import_graph_digest`). Así no hace falta volver a resolver ni tipar el grafo por cada import.

La resolución de imports reutiliza dentro del proceso `Sal.toml` y `Sal.lock` ya parseados mientras no cambien su fecha de modificación ni su tamaño, y la ruta canónica de cada módulo (`path_key`). `sal fetch` e `sal install` vacían esta última al tocar enlaces o paquetes.

Un segundo `compile` de la misma clave reutiliza el `.o`. No lo regenera. Marca `cache_hit`. Tocar el módulo, o un módulo del que importa, invalida esa clave y las de quienes lo importan.

## Hecho cuando

- La segunda compilación del mismo módulo, sin tocar el fuente, tiene `cache_hit` y el `.o` conserva su mtime.
- Un `import` de otro fichero del proyecto resuelve y entra en el grafo.
- `sal fetch` con un repo git (incl. `file://` en tests) escribe `Sal.lock` y deja el paquete en la caché; un `import` al módulo del paquete compila sin red.
- `import "io/io.sal"` resuelve a `sal_modules/io/io.sal` en un proyecto ajeno al árbol del compilador, sin variable de instalación.
- `--error-format json` emite un diagnóstico estable, el que consume [08-vscode.md](08-vscode.md).

## Consumidor

La extensión de VS Code usa `sal check --error-format json` y `sal fmt`. No se implementa aquí.
