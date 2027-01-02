# Subplan: ampliación del sistema de efectos tipados

Estado: propuesto (2027-01-02). No amplía todavía la gramática ni promete soporte en ninguno de los compiladores. Se aborda después de estabilizar literales de arrays, colecciones, protocolos y sus préstamos según Rust. Sin versión comprometida.

## Base existente

SAL ya declara efectos con `! efectos` (por ejemplo `! io, alloc`), comprueba el cuerpo con `check_effects` y diagnostica `E_EFFECT`. Véanse [03-semantics.md](03-semantics.md), [14-protocolos-lambdas.md](14-protocolos-lambdas.md), [13-ownership-rust.md](13-ownership-rust.md) y [SPEC.md](../../SPEC.md). Se amplía el sistema existente, no se introduce un segundo sistema incompatible. Inspiración: dependencias tipadas y proveedores de Blood, y polimorfismo de efectos de Koka; no se adopta su sintaxis como especificación.

## Objetivos y fases

- [ ] **E1 — Auditoría y efectos estáticos.** Inventariar efectos, builtins, métodos, drops implícitos, atributos, lambdas, protocolos, FFI y llamadas entre módulos en bootstrap y selfhost. Consolidar conjuntos de efectos, propagación transitiva, ciclos/recursión y diagnósticos con origen y cadena de llamadas. Preservar el significado de `!`, `E_EFFECT`, `@arena`, `@no_heap` y las restricciones de dispositivo. Separar ausencia de efectos modelados de pureza matemática: mutación observable, fallos y FFI requieren un tratamiento explícito antes de prometer pureza. Sin cambios de ABI para esta fase.
- [ ] **E2 — Inferencia de efectos.** Punto fijo determinista sobre el grafo de llamadas (incluidos componentes fuertemente conexos). Diseñar inferencia opt-in en funciones privadas y contratos explícitos/estables en APIs públicas; no reinterpretar silenciosamente la ausencia de anotación. Una anotación explícita es un límite comprobable. Resolver efectos tras tipado y resolución de métodos, conservándolos en especialización, interfaces y cachés. No inferir pureza de una llamada desconocida.
- [ ] **E3 — Capacidades tipadas y proveedores.** Diseñar requisitos nominales vinculados a protocolos (filesystem, network, clock, random, process, device). Separar los efectos intrínsecos existentes de las capacidades provistas; evaluar sintaxis compatible con SAL para declaración y provisión léxica, sin reservar palabras ni cambiar la gramática hasta aprobar la SPEC. El proveedor satisface el requisito, pero sus propios efectos se propagan; no oculta io, alloc, panic ni otras operaciones reales. Bajar a parámetros implícitos tipados, especializar proveedores conocidos y usar despacho explícito cuando sea necesario. Proveedores reales y en memoria para pruebas reproducibles. Sin runtime nuevo obligatorio ni estado global ambiental.
- [ ] **E4 — Polimorfismo de efectos.** Variables de conjunto de efectos, unión y sustitución con genéricos, protocolos, funciones de orden superior, callbacks, lambdas y despacho dinámico; definir límites de subtipado y compatibilidad con los contratos existentes. `Collection.map` y `reduce` propagan efectos del callback y los propios del contenedor (p. ej. alloc si corresponde). Probar callbacks puros, con io y con préstamos; impedir que especialización, clausuras o vtables pierdan efectos. Diseñar la interacción con E3 desde el inicio para evitar una ABI provisional incompatible.
- [ ] **E5 — Integración de std y Soso.** Migrar de forma incremental servicios del sistema, con adaptadores compatibles y proveedores nativos y de prueba en los targets soportados. Los efectos de compilación no sustituyen permisos ni aislamiento del kernel; FFI y código no verificable son fronteras de confianza declaradas, no vías de escape silenciosas.
- [ ] **E6 — Investigación posterior (no requisito de entrega).** Efectos algebraicos generales, handlers reanudables y continuaciones. Requieren diseño independiente de control de flujo, limpieza, recursos lineales, concurrencia, ABI y seguridad de referencias. No implementar continuaciones multishot sin demostrar que no duplican valores únicos ni préstamos exclusivos.

## Invariantes de memoria

Los proveedores y las clausuras siguen exactamente ownership de Rust más `@arena` según SPEC: movimiento por defecto, `&T` y `&mut T`, lifetimes y elisión, préstamos hasta último uso, exclusión de accesos incompatibles, drops y clone explícito. No copiar implícitamente proveedores con dueño ni prolongar su vida por la inyección. Un proveedor prestado no puede escapar de su referente ni sobrevivir a su ámbito; los requisitos de efectos no anulan `E_BORROW` ni `E_MOVED`. Considerar reentrancia, concurrencia, escapes de callbacks y proveedores que contienen referencias.

## Archivos y aceptación

Auditar `src/effects.rs`, inferencia, tipos, protocolos, especialización, resolución de módulos y sus espejos en `selfhost/`; para E3/E4 también IR, LLVM, ABI, runtime solo si procede, formatter, LSP y documentación. Cada fase que cambie el lenguaje actualiza SPEC, subplan, pase dueño y tests en el mismo cambio. No declarar soporte antes de validar ambos compiladores.

- Tests positivos y negativos de efectos directos/transitivos, recursión, módulos, métodos, drops, genéricos, protocolos, callbacks, FFI y proveedores; afirmar `E_EFFECT`, `E_BORROW`, `E_MOVED` según corresponda.
- Paridad bootstrap/selfhost, IR/LLVM, conformidad, sanitizer de memoria cuando se toque ownership o lowering; probar targets soportados y regresiones de código previo.
- Medir tiempo de compilación, tamaño y coste de despacho frente a parámetros explícitos; comprobar ausencia de coste extra en los casos especializados antes de prometerlo.
- Mantener la implementación en una rama/PR independiente de las colecciones y no marcar checkpoints como hechos sin evidencia de pruebas.
