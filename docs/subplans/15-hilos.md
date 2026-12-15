# Subplan: hilos y sincronización

La autoridad de la superficie es [SPEC.md](../../SPEC.md) («Hilos»). Este subplan fija archivos, algoritmo y tests. Si diverge de la SPEC, manda la SPEC.

Objetivo: lanzar trabajo en paralelo con `Thread.spawn(f, args…)` y coordinarlo con `Semaphore`, `Mutex[T]` y `Channel[T]` sin salir del modelo de memoria de Rust. El hilo tiene ámbito (`std::thread::scope`): presta `&T` de quien lo lanza y se une antes de que lo prestado muera. No hay clausuras ni `Arc`.

## Decisiones

- **`f` es una `fn` con nombre.** Las lambdas no son valores (subplan 14), así que el hilo no puede llevarse una. `Thread.spawn(f, a…)` se reescribe antes de inferir tipos a `thread_spawn(f(a…))`: la llamada interior es una llamada normal de `f`, y así los pases de tipos, movimientos, préstamos, efectos y liberación tratan los argumentos sin reglas nuevas. Solo la bajada sabe que `thread_spawn` no ejecuta la llamada.
- **Sin trampolín.** Toda `fn` de sal baja a `i64 @sal_u_f(i64…)`. `sal_thread_spawn(lista, @f, argc, a0…a7)` guarda la dirección y los argumentos, y el hilo llama con un despacho por número de argumentos. El resultado `R` va a una `List[R]` dueña creada con la glue de `R`, y así un `Thread` sin `join` suelta `R` al liberarse. Por eso los argumentos y `R` caben en un i64: un struct de varios campos es `E_TYPE` en este corte.
- **Préstamos.** `borrowck::ref_carrying` trata `Thread` como un tipo con lifetime, y `sources` recoge los préstamos de los argumentos de la llamada interior. Un `Thread` que su bloque no une en el nivel superior (fuera de ramas y bucles) se une en su glue al final del bloque: `keep_threads_to_drop` alarga sus préstamos hasta ahí.
- **`Mutex[T]` con `lock(x => …)`.** El método es el provisto de `protocol Lockable[T]` del preludio (`impl Mutex[T] Lockable[T]`), que usa los builtin `enter`/`leave`; la especialización de lambdas del subplan 14 hace el resto. El `&mut T` de `enter` es un préstamo exclusivo de `m` (`param_kind` `Mut` sin evento de mutación), así que no sobrevive a `leave`. Un `T` sin bloque propio vive en una celda (`sal_cell_*`), que es lo que recibe un parámetro `&mut T`; `ir::is_cell_handle` reconoce el resultado de `mutex_enter`. Cualquier otro `T` va en una `List[T]` de un elemento.
- **`Channel[T]`.** Cola `List[T]` dueña bajo un mutex y una variable de condición; `recv` construye el `Some` como `dict_get`.
- **`parallel` es azúcar de `Thread.spawn`.** Cada línea del bloque (`f(a…)` o `x = f(a…)`) pasa a `let __par<n>_<i> = thread_spawn(f(a…))` y, tras la última, a `x = thread_join(__par<n>_<i>)` (o el `thread_join` suelto), en el mismo orden. Así hereda sin reglas nuevas los movimientos, préstamos, efectos y límites de los hilos. La reescritura solo comprueba la forma de cada línea y que ningún nombre se ligue dos veces (`E_TYPE`). `n` cuenta los bloques de cada cuerpo en orden de fuente, igual en los dos compiladores, para que la IR coincida. En el arranque, el borrowck lee los puntos del programa de los desplazamientos de los spans, así que la reescritura no puede inventar posiciones fuera del bloque: un lanzamiento termina donde termina la llamada de su línea, toda unión termina donde termina la de la última línea, y cada nodo nuevo toma un `start` propio de los bytes del texto de `parallel` (`Spans` en `threads.rs`). El selfhost cuenta los puntos con su propio contador y no lo necesita, pero da a cada sentencia nueva un id propio (desde 2^50), porque `drops.sal` asocia los movimientos al id.
- **soso.** `Thread`, `Semaphore`, `Mutex` y `Channel` son el mismo código en los dos destinos; `runtime/sal_threads.c` empieza con una capa de plataforma (hilo, mutex, variable de condición): pthreads en linux, `sal_os_thread_*` y futex (`runtime/soso/sync.h`) en soso. En soso `sal_runtime.c` incluye ese fichero, así que los hilos viajan en el `runtime.o` del SDK y su receta no cambia. La pila es de 8 MiB con guarda, reservada bajo demanda: lo mismo que puede crecer la del hilo principal allí. El kernel de soso acaba por su cuenta un hilo que falla (un desbordamiento de pila, p. ej.) y lo deja unir como a cualquiera; al unirlo falta su resultado, y entonces es un pánico. Necesita un SDK con `sal_os_thread_*`, `sal_os_futex_*` y `sal_os_tls_*`.
- **Estado por hilo.** `SalThreadState` (`runtime/sal_runtime.c`) reúne la pila de arenas, las regiones fusionadas y el slab del lexer. En linux es un `_Thread_local`. En soso los binarios son estáticos y sin `PT_TLS`, así que se llega a él por la ranura de puntero que el SDK guarda por hilo (`sal_os_tls_get`/`sal_os_tls_set`): el principal la fija en `sal_runtime_init` y cada hilo nuevo corre dentro de `sal_thread_state_run`, con un estado a cero en su propia pila; no hereda la arena de quien lo lanza. `SAL_LOCK`/`SAL_UNLOCK` son allí un mutex sobre futex (`runtime/soso/sync.h`). El resto del estado global o no cambia tras el arranque (`g_argc`, `g_argv`) o es atómico (`g_place_launches`). Necesita un SDK con `sal_os_tls_*` y `sal_os_futex_*`.

## Archivos (arranque)

| Pase | Archivo | Qué |
|------|---------|-----|
| Reescritura | `src/threads.rs` | `Thread.spawn(f, a…)` → `thread_spawn(f(a…))`, junto a `desugar_break` (`compile.rs`, `modules.rs`, `main.rs`); antes, `parallel` (`desugar_parallel`) |
| Frontend de `parallel` | `src/ast.rs` (`Stmt::Parallel`, `schema_version` 9), `src/parser.rs`, `src/fmt.rs` | línea de bloque; `E_PARSE` como expresión o item; `fmt` la conserva |
| Tipos | `src/infer.rs` (`infer_sync_builtin`), `src/methods.rs` | tipos `Thread`, `Semaphore`, `Mutex`, `Channel`; métodos y constructores |
| Protocolos | `src/protocols.rs` | `impl Mutex[T] P` con `enter`/`leave` builtin |
| Atributos | `src/attrs.rs` | `@arena` no lanza hilos |
| Efectos | `src/effects.rs` | `alloc` |
| Movimientos | `src/ownership.rs` | `join` mueve `t`, `send` mueve `v`, `Mutex.new` mueve `v` |
| Préstamos | `src/borrowck.rs` | `Thread` lleva préstamos; `enter` presta en exclusiva |
| Liberación | `src/drops.rs` | `thread_free`, `sem_free`, `mutex_free`, `chan_free`; resultado de `join` y de `recv` |
| Bajada | `src/ir.rs`, `src/llvm.rs` | `thread_spawn`, `chan_new`, `mutex_new`; declaraciones i64 |
| Runtime | `runtime/sal_threads.c` (hilos, semáforos, mutex, canales), `runtime/sal_runtime.c`, `runtime/instrument.c`, `src/compile.rs` | primitivas en su fichero sobre pthreads o sobre el futex de soso, enlazado por el arranque y por el selfhost (`sal_link_objs`); regiones y slab del lexer por hilo; candado en heaps de lugar e instrumentación; `sal_panic` vuelca stdout/stderr y sale con `_exit(1)` (en soso, `exit(1)`), así que el pánico de un hilo acaba el proceso sin correr destructores de otros hilos; `-pthread` |
| Preludio | `std/prelude.sal` | `protocol Lockable[T]`, `impl Mutex[T] Lockable[T]` |

## Archivos (selfhost)

| Pase | Archivo | Qué |
|------|---------|-----|
| Reescritura | `selfhost/front/threads.sal`, `selfhost/front/parser.sal` (`desugar_spawn`) | la misma reescritura, tras `desugar_break`; antes, `parallel` (`desugar_parallel`, `pl_*`) |
| Frontend de `parallel` | `selfhost/front/lexer.sal` (`TK_PARALLEL`), `selfhost/front/parser.sal` (`parse_parallel`: sentencia de tipo 6 con el cuerpo en un `XBlock`) | línea de bloque; error de parse como expresión o item |
| Tipos | `selfhost/sem/infer.sal` (`mth_sync_builtin`, `infer_t_sync`, `infer_spawn_target`), `selfhost/ast/ttypes.sal` (`tt_sync_type`) | tipos, métodos, constructores y las restricciones del corte |
| Protocolos | `selfhost/sem/protocols.sal` (`check_mutex_builtin`) | `impl Mutex[T] P` |
| Lambdas | `selfhost/sem/lambda_specialize.sal` (`lambda_guess_sync_type`, `lambda_subst_bound`) | tipo de `Mutex.new(v)` para especializar `lock`; los argumentos ya ligados tipan los parámetros de la lambda |
| Atributos | `selfhost/sem/attrs.sal` (`at_spawns_block`) | `@arena` no lanza hilos |
| Efectos | `selfhost/sem/effects.sal` (`fx_sync_alloc`) | `alloc` |
| Movimientos | `selfhost/sem/ownership.sal` (`call_moves_arg`) | `join`, `send`, `Mutex.new` |
| Préstamos | `selfhost/sem/borrowck.sal` (`bk_bind_thread`, `bk_keep_threads`, `bk_enter_place`, `bk_recv_loan`) | `Thread` (tipo 4) lleva los préstamos; `enter` presta en exclusiva; el receptor de un builtin que muta (`mutates_container`) se presta `&mut` y el de una primitiva de hilos `&` |
| Liberación | `selfhost/ir/drops.sal` (`dr_sync_kind`, `dr_joined_kind`, `dr_note_spawns`) | glue de cada tipo; resultado de `join` y de `recv` |
| Bajada | `selfhost/ir/fuse.sal` (`lower_thread_spawn`, `lower_chan_new`, `lower_mutex_new`, `mutex_enter_cell`), `selfhost/emit/cir.sal`, `selfhost/emit/emit.sal` | la IR del arranque; la dirección de `f` en C |

## Tests

- `tests/lang/threads/parallel_*.sal` (`parallel_sum_halves`, `parallel_moves_strings`, `parallel_rebinds_name`, `parallel_in_loop`, `parallel_unit_block`) y `err_parallel_*` (`E_TYPE`, `E_MOVED`, `E_BORROW`, `E_EFFECT`), más `tests/lang/syntax/err_parallel_expression.sal` (`E_PARSE`); `tests/parse_and_fmt.rs` (`fmt_parallel_block`); `tests/soso_target.rs` (`soso_compiles_parallel`). Los válidos están en `PARITY_FILES`.
- `tests/lang/threads/*.sal`: ejecución (`spawn_join_sum`, `spawn_lends_list`, `spawn_moves_string`, `thread_drop_joins`, `thread_join_ends_loan`, `semaphore_*`, `mutex_*`, `channel_*`) y errores (`err_*`: `E_TYPE`, `E_BORROW`, `E_MOVED`, `E_EFFECT`). Los dos compiladores los cumplen sin `xfail` ni `selfhost-xfail`.
- `tests/selfhost_ir.rs` (`PARITY_FILES`): IR idéntica en los programas válidos de `tests/lang/threads` (incluidos `channel_producer`, `channel_recv_match_temp`, `mutex_string` y `thread_panic_ends_process`).
- `mutex_string` (`Mutex[String]`: la ranura de la lista es la celda de `&mut String`), `channel_recv_match_temp` (`match ch.recv()` suelta el `Some`), `thread_panic_ends_process` (`exit: 1`, `stdout` vaciado antes de salir).
- `tests/memory_asan.rs` incluye el área `threads`.
- `tests/runtime_str_threads.rs`: arnés TSan del runtime (`tests/support/sal_sync_threads.c`). `soso_thread_arenas_*`: el runtime de soso compilado para el host sobre una capa `sal_os_*` de prueba (`tests/support/soso_host_shim.c`), con TSan y con ASan: arenas simultáneas, anidadas, una que se cierra con otra abierta, un valor que sale de la región y 10 000 hilos en serie sin bloques vivos de más.
- `tests/soso_target.rs` (`soso_compiles_threads`, `soso_compiles_parallel`, `soso_compiles_sync_primitives`): compilan para soso. `soso_sync_threads_*` (`tests/runtime_str_threads.rs`): las primitivas sobre el futex, con TSan y con ASan.

## Estado

| Parte | Arranque | Selfhost |
|-------|----------|----------|
| Runtime | Hecho | (comparte el runtime) |
| `Thread`, `Semaphore`, `Channel`, `Mutex` | Hecho | Hecho |
| `parallel` | Hecho | Hecho |

## Pendiente

- Structs de varios campos como argumento o resultado de un hilo, y como `T` de `Mutex`.
- `&mut T` como argumento de `Thread.spawn`.
