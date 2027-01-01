# SAL multiplataforma: Windows y macOS

Estado: diseño y preparación de los puertos. No se declaran soportados los destinos nuevos hasta completar los gates nativos.

## Matriz
- Linux x86_64 GNU y Soso x86_64: mantener todos los gates actuales.
- macOS arm64 e Intel x86_64: Mach-O, ABI Darwin, Clang y SDK del sistema.
- Windows x86_64 y ARM64: PE/COFF, ABI MSVC, Clang/LLVM y Windows SDK.
- CPU primero; GPU/TPU requieren validación separada (CUDA/Metal no son equivalentes).

## Secuencia de implementación
1. Separar arquitectura, SO, ABI, formato y descubrimiento de toolchain. Mantener el comportamiento de Target Linux/Soso hasta habilitar cada puerto de extremo a extremo.
2. Auditar el IR: triple, data layout, convenciones de llamada y tipos C (LLP64 en Windows, LP64 en macOS), símbolos, varargs, atomics y alineación. No inferir el destino a partir del SO de ejecución de Clang.
3. Runtime: aislar memoria virtual, hilos, mutex, reloj, RSS, diagnósticos, regex y operaciones de archivos, procesos y red. Mantener semántica y propiedad de memoria. El emulador runtime/soso/linux_host_syscall.c depende de POSIX y de sys/random.h; identificar sus consumidores antes de sustituirlo. Implementar los equivalentes Darwin y Win32 (incluido Winsock y RNG del SO). No usar stubs que devuelvan éxito.
4. Link y herramientas: src/compile.rs, src/rust_link.rs, resolución de ejecutables, archivos temporales, rutas Unicode y con espacios, librerías estáticas y flags de cada SDK. Revisar instrumentación y sanitizadores según disponibilidad real.
5. Selfhost: adaptar las invocaciones de Clang y procesos en runtime/sal_runtime.c, salida IR y resolución de paquetes; validar stage1/stage2, paridad y conformidad. Standard debe compilar y ejecutarse en cada plataforma.
6. CI nativo con pruebas positivas y negativas de lenguaje, runtime, FFI, memoria, I/O, paquetes, Standard y selfhost. Ejecutar los binarios generados, no solo cargo build. Si no hay runner nativo disponible, no publicar como validada esa arquitectura.
7. Release: empaquetar bin/sal y bin/standard (con .exe en Windows), runtime, std, standard, licencia y NOTICE; tar.gz para macOS y zip para Windows. Smoke test desde el paquete extraído fuera del checkout. Publicar desde el mismo SHA validado. No sobrescribir assets existentes ni reducir los gates de Linux/Soso. Documentar dependencias del SDK, firma/notarización y soporte de instalación/VS Code.

## Primer checkpoint
La descripción Platform incluye los seis destinos previstos y pruebas de sus triples, formato y sufijo. Target continúa exponiendo únicamente Linux/Soso; no se confunde descripción con soporte operativo. La versión 0.10.1 permanece sin cambios.

## Segundo checkpoint
`runtime/sal_threads.c` incorpora un backend Win32 con SRWLOCK exclusivo, CONDITION_VARIABLE, _beginthreadex, reserva de pila y join con cierre del HANDLE. Linux/macOS POSIX y Soso conservan sus ramas. Falta integrar los locks internos de sal_runtime.c y compilar/ejecutar las pruebas de hilos en Windows. No es todavía un runtime Windows completo.

## Tercer checkpoint
Se aísla la dependencia de sys/random.h en el emulador POSIX de syscalls de Soso: Darwin usa arc4random_buf y Linux conserva getrandom y sus resultados parciales. Falta validar en el SDK Darwin la compilación del archivo entero y la semántica de I/O y red; el puerto aún no se anuncia como operativo.

## Cuarto checkpoint
Win32: memoria virtual de arenas con VirtualAlloc/VirtualFree, heap CRT compatible con free/realloc (64 bits), reloj monotónico QPC y SRWLOCK en el runtime e instrumentación. Se conserva el backend POSIX/Soso. La pila principal Windows se deberá reservar en el enlazador; siguen pendientes regex, cabeceras/funciones POSIX de archivos y procesos, ABI de syscalls, validación de instrumentación y compilación nativa.

## Quinto checkpoint
Darwin: descubrimiento de ejecutable mediante _NSGetExecutablePath con capacidad dinámica y realpath, copia del ejecutable propio y búsqueda de runtime junto al binario instalado. Se habilitan las extensiones Darwin donde se define _POSIX_C_SOURCE. Todavía quedan las rutas de compilación y los comandos shell de selfhost, y se necesita probar desde un paquete fuera del checkout.

## Sexto checkpoint
Se incorpora `runtime/windows/fs.h` para abrir archivos UTF-8 con la API UTF-16 de Windows, comprobar acceso, crear directorios recursivamente y trabajar con posiciones de 64 bits en la lectura de archivos. `tests/platform/windows_fs.c` cubre rutas Unicode con espacios, directorio existente, rechazo de archivo como directorio, UTF-8 inválido y posición superior a 2 GiB. La prueba requiere ejecución nativa; no se ha habilitado Target Windows. Quedan la emulación de syscalls, las rutas de procesos/selfhost, regex y demás llamadas POSIX.

## Séptimo checkpoint
Resolución de herramientas mediante PATH de Rust y sufijo .exe en Windows, sin ejecutar `which`; se comparte con la identidad de toolchain. Enlace FFI Rust: reconocer .lib MSVC, conservar orden y repetición de flags (pares -framework Darwin), normalizar el prefijo de símbolo Mach-O y evitar el fallback GNU en otros hosts. Se añaden pruebas unitarias. Todavía no se afirma que el enlace FFI MSVC esté completo; falta validar las librerías del SDK y la línea de enlace nativa.

## Octavo checkpoint
Primitivas Win32 de procesos en `runtime/windows/process.h`: CreateProcessW sin shell, quoting de argumentos CRT (incluidos vacíos, comillas y barras finales), cwd por proceso, redirección mediante lista explícita de handles heredables y espera con código de salida. Prueba nativa `tests/platform/windows_process.c` con proceso hijo y pipe; falta integrar estas primitivas en la ABI de syscalls y en selfhost y ejecutarlas en Windows. No se anuncia Target Windows como operativo.

## Noveno checkpoint
Primitivas Winsock en `runtime/windows/net.h`: inicialización única, SOCKET sin estrechar a int, TCP IPv4 connect con timeout y vuelta a modo bloqueante, listen/accept no heredables, read con timeout y EOF diferenciado, send parcial. `runtime/windows/random.h` utiliza BCryptGenRandom y fragmenta longitudes superiores a ULONG_MAX. Se añade una prueba nativa de loopback y RNG en `tests/platform/windows_net.c`. Falta integrar tabla de descriptores y traducción de errores de la ABI SAL/Soso; también DNS y multiplexación de pipes/archivos/sockets. Las pruebas aún no se han ejecutado.

## Décimo checkpoint
Tabla de descriptores Win32 en `runtime/windows/fd.h`, compartida por archivos, pipes, directorios y SOCKET de tamaño nativo. IDs monotónicos (hasta el máximo representable por el ABI de pipes), sin límite fijo de entradas; referencias protegidas por SRWLOCK y cierre diferido si hay una operación activa. Los descriptores estándar se duplican al inicializar. Prueba de préstamos, cierre, no reutilización y sockets en `tests/platform/windows_fd.c`. Falta integrar los adaptadores de cada syscall y validar concurrencia real en Windows.

## Undécimo checkpoint
Adaptador inicial de ABI en `runtime/windows/host_syscall.c`: read/write/close, pipes empaquetados, TCP IPv4, accept con sentinel de timeout existente, DNS UTF-16 y CSPRNG. Traducción explícita de errores Win32/Winsock a números de errno Soso en `error.h`. Se añade prueba nativa de ABI. Operaciones aún no implementadas retornan ENOSYS; en particular, faltan open/stat/getdents, locks, cwd/env, tiempo, spawn/wait/kill e I/O con timeout en pipes/consola. El adaptador aún no se selecciona desde el compilador; no se ha ejecutado CI.

## Duodécimo checkpoint
ABI Windows de archivos: open con flags y append, stat con layout de 32 bytes, getdents con layout de 272 bytes y enumeración persistente por descriptor, mkdir/unlink/rename. Se mantiene la propiedad del HANDLE y de la enumeración hasta el último préstamo; los nombres UTF-8 no representables en la ABI devuelven error, no se truncan. Prueba nativa `tests/platform/windows_syscall_fs.c`. Pendientes semántica de bloqueo de archivos, procesos, cwd/env/tiempo, casos de carrera de enumeración y validación nativa.

## Decimotercer checkpoint
Se conectan cwd/chdir, variables de entorno Unicode, reloj de pared UTC, reloj monotónico QPC, uptime y sleep al ABI de Windows. getcwd devuelve separadores `/` compatibles con std/io/fs.sal; no se cambia el directorio global durante spawn. Prueba nativa `tests/platform/windows_syscall_env.c`. Quedan procesos, locks, timeout de pipes/consola y el enlace del runtime completo. CI aún sin ejecutar.

## Decimocuarto checkpoint
Se conectan spawn/wait/kill de la ABI a CreateProcessW, con tabla de procesos propios y handles retenidos hasta wait, argv UTF-8, cwd y redirección de descriptores. No se reabre un PID externo al terminarlo. wait conserva el empaquetado PID/código de salida; kill soporta 0 y 9. Señales POSIX restantes, cadenas legacy de argumentos, envp explícito y log_fd no implementado devuelven ENOSYS; queda por completar resolución PATH para nombres de ejecutable sin ruta. Se añade `tests/platform/windows_syscall_process.c`. Sin ejecución nativa ni CI.

## Decimoquinto checkpoint
Se conecta flock a LockFileEx/UnlockFileEx sobre el rango entero, con LOCK_NB, cierre y repetición idempotente. Windows aplica bloqueos obligatorios, no consultivos; la conversión shared/exclusive no es atómica y devuelve ENOSYS. read_timeout de pipes síncronos comprueba disponibilidad y EOF con PeekNamedPipe; se serializan lectores y accept por descriptor para evitar que otro consumidor drene la disponibilidad. Pendientes timeout estricto durante contención de lectores, consola, validación de bloqueos entre procesos y diferencias de semántica. Nueva prueba `tests/platform/windows_syscall_lock.c`. Sin ejecución nativa ni CI.

## Decimosexto checkpoint
Backend regex experimental MSVC `runtime/windows/regex.cpp` con std::regex en gramática extended (no ECMAScript), ABI C y excepciones contenidas. Bootstrap Windows usa el mismo backend mediante build.rs (SAL_CXX/clang++, SAL_LIB/llvm-lib); POSIX conserva libc y Soso su rechazo E_TARGET. Se añade corpus C++ para anclas, grupos, clases, cuantificadores y patrones inválidos. La equivalencia completa con POSIX regexec (incluidas nuevas líneas, colación, locales y casos extremos) debe probarse antes de habilitar el target. La compilación de programas SAL Windows todavía debe seleccionar y enlazar este objeto C++.

## Decimoséptimo checkpoint
Se exponen los destinos experimentales macos-x86-64/macOS arm64 en Target y selección automática del host Darwin. El bootstrap usa el triple correspondiente en IR, Clang, runtime y enlace; la inferencia sin imports respeta el destino elegido; syscalls pasan por el shim POSIX. Se rechazan cross-builds Darwin sin host coincidente y GPU/TPU. La caché C incorpora SAL_COMPILER_ID para invalidar al cambiar cabeceras incluidas. El target Windows continúa sin habilitar. Esta es una ruta de bootstrap experimental, aún sin ejecución nativa; faltan selfhost, pruebas completas, empaquetado y release. No se ha modificado la versión 0.10.1.

## Decimoctavo checkpoint
Se corrigen las llamadas a Diagnostic::new (el parámetro impl Into<String> no necesita conversión previa), y se conserva el diagnóstico previo de código GPU en Soso. Se añade `scripts/test-native-darwin.sh`: prueba Target y bootstrap, emite el triple LLVM, comprueba Mach-O y arquitectura con lipo, ejecuta el binario y sal run por defecto desde un directorio externo, y verifica E_TYPE de regex inválida. El smoke gate se debe ejecutar en ambos hosts Darwin; no se ha ejecutado CI ni hay release. La prueba exploratoria Linux de 14 patrones comparando std::regex extended y regcomp/regexec coincidió en todos esos casos, pero no valida MSVC.

## Decimonoveno checkpoint
Runtime Windows separado de la implementación POSIX de herramientas: descubre ejecutable, runtime y PATH mediante APIs Unicode, usa argv UTF-8 desde GetCommandLineW, GetTempPathW, GetFinalPathNameByHandleW y CreateProcessW para compilar/enlazar/capturar sin shell. COFF tiene fallback explícito para símbolos débiles en pruebas C. Se prepara el enlace de los cinco objetos C y regex.cpp. Las listas planas de objetos/argumentos de selfhost todavía necesitan migración a vectores (en particular rutas con espacios y redirecciones legacy); por ahora no se interpretan comandos de shell. Sin validación nativa ni CI.

## Vigésimo checkpoint
Se exponen los destinos experimentales windows-x86-64/windows-arm64 (MSVC) y se detecta el host Windows. Bootstrap propaga el triple al IR, Clang y linker, selecciona host_syscall.c y regex.cpp, enlaza Winsock/BCrypt/Shell32/MSVC C++ y reserva 64 MiB de pila. Se añade wrapper de entrada C int main para la ABI CRT y extensión .exe de salida. Se mantienen Linux/Soso/Darwin y se rechazan otros hosts para los nuevos targets, GPU/TPU y sanitizadores Windows no validados. Quedan gates nativos y selfhost/Standard; no se ha ejecutado CI ni publicado release.

## Vigesimoprimer checkpoint
Se añade `scripts/test-native-windows.ps1` para ambos hosts MSVC: tests unitarios Target, build de sal/standard, corpus C/C++ de runtime y syscalls, verificación de arquitectura PE, compilación LLVM y ejecución de SAL, salida .exe, selección por defecto y diagnóstico E_TYPE. Se usa una ruta temporal con espacios. Se armoniza _WIN32_WINNT con las APIs usadas por selfhost, se preserva el error de apertura antes de liberar memoria y se conserva un error de enumeración inesperado para la llamada siguiente. El script está escrito pero no ejecutado; todavía debe ejecutarse en Windows nativo x64 y ARM64 antes de cualquier distribución.

## Vigesimosegundo checkpoint
Selfhost de grafos SAL puros: serialización de rutas de objetos como vector SALARGV1 (longitud UTF-8 en bytes), decodificación con validación y sin límites de tamaño arbitrarios; enlace Windows y POSIX con argumentos individuales. POSIX compila objetos por posix_spawnp en vez de shell. Se conserva la entrada legacy del runtime y el camino FFI Rust para no cambiar aún su semántica. Falta migrar las bibliotecas/flags Rust y la compilación single-file POSIX con caché, además de ejecutar los gates nativos. Se añade `tests/platform/link_argv.c` para el decoder portable.

## Vigesimotercer checkpoint
El driver selfhost respeta Toolchain/target elegido, exige host coincidente y devuelve ruta stage2.exe en Windows (también parity por defecto). Verifica que exista el binario producido. Se incorpora symlink_dir Windows para `sal install`, sin reemplazar directorios reales, y USERPROFILE como fallback de la caché en bootstrap y selfhost. Requiere Developer Mode o permisos de symlink cuando corresponda; todavía falta probar instalación y actualización de dependencias reales. Se amplían los smoke gates Darwin/Windows con decoder portable, stage2, grafo de dos módulos en ruta con espacios y Standard check. No se han ejecutado. FFI selfhost y rutas legacy single-file POSIX permanecen pendientes.

## Vigesimocuarto checkpoint
Se conserva SAL_RUNTIME explícito y, sin override, se prioriza el runtime del árbol fuente al construir stage2 antes del instalado. Validación local Linux del decoder SALARGV1: compilación C11 con `-Wall -Wextra -Werror -fsanitize=address,undefined`, ejecución exitosa. Se verificaron los hashes Git de los dos archivos probados contra el árbol publicado (`094925de9faf939a930fc2c965c40fcd76bb3932`, `ca154dd22cbc648a0ab0d378911f70ef135b2dd3`). No acredita el runtime completo, selfhost ni las plataformas nuevas. CI todavía sin lanzar.

## Vigesimoquinto checkpoint
`exec_capture` acepta SALARGV1 con primer elemento ruta stderr y restantes argumentos individuales. POSIX usa posix_spawnp con stdout en fichero temporal privado y stderr separado; Win32 usa CreateProcessW con pipe y handle stderr. Devuelve stdout solo si el proceso termina correctamente en el protocolo nuevo; se conserva comportamiento legacy. Base para migrar Cargo y nm sin shell. Sin ejecución de CI ni validación nativa.

## Vigesimosexto checkpoint
Migración selfhost FFI: Cargo y nm se invocan por SALARGV1 con stderr separado, sin redirecciones de shell; se parsean mensajes JSON de Cargo usando std/json (incluidas rutas escapadas Windows) y se reconocen .a/.lib, con sidecar .native. Flags nativos conservan orden y repetición, y se normaliza el prefijo Mach-O según rustc -vV. El fallback GNU solo se emplea si se identifica un host Linux GNU; otros hosts sin metadatos reciben diagnóstico. Grafos con y sin FFI y archivo único con FFI usan el mismo vector de enlace. Pendiente acreditar selfhost compilando los módulos std/json, pruebas FFI nativas y tratamiento de flags con espacios que rustc no delimite. Sin CI.

## Vigesimoséptimo checkpoint
Fixture FFI portable sin dependencias externas en `tests/platform/ffi-space` (crate Rust en `rust crate`, programa único y grafo importado). Gates Darwin/Windows copian a un proyecto temporal con espacios, compilan con bootstrap y stage2, verifican código de salida 12 y arquitectura PE en Windows. Los builds consecutivos ejercitan también reutilización de metadatos Cargo. Pruebas preparadas, no ejecutadas; falta validar el parser std/json dentro de selfhost y semántica real del linker MSVC/Darwin. CI sigue desactivada durante desarrollo.

## Vigesimoctavo checkpoint
Workflow opt-in `native-portability.yml`, con workflow_dispatch y workflow_call (SHA explícito), cuatro runners GitHub nativos: macos-15-intel, macos-15, windows-2022 y windows-11-arm. Se comprueba arquitectura del runner y host Rust, se inicializa SDK MSVC, se exige LLVM y se ejecutan los scripts de smoke existentes; gate exige las cuatro plataformas. No se conecta todavía a CI/release para no bloquear la distribución existente antes de acreditar los nuevos destinos. No se ha despachado el workflow; disponibilidad real de herramientas/runners ARM64 pendiente de prueba.

## Vigesimonoveno checkpoint
Empaquetado portable `scripts/package-native.py`: ZIP Windows y tar.gz Darwin por arquitectura, verifica cabeceras PE/Mach-O, incluye bin/sal y standard, runtime/std/standard/selfhost rastreados en Git, licencia/NOTICE y SHA-256. `test-native-package.py` verifica checksum, extrae y ejecuta bootstrap/Standard desde una instalación separada sin overrides de fuentes. El workflow nativo compila release-mode después de smoke, empaqueta, prueba y sube solo candidatos verificados; no publica releases. Pruebas de paquete aún no ejecutadas; pendiente acreditar matriz y conectar publicación a un SHA etiquetado.

## Trigésimo checkpoint
Se corrige el flag stage2 de los smoke gates a `--output`. Cada artefacto nativo registra el SHA real probado. Workflow manual `release-native-hosts.yml`, solo main, resuelve una release no draft existente, verifica etiqueta/ancestro/version y llama a la matriz nativa sobre el SHA exacto. Publicador verifica las cuatro parejas archivo/checksum y el SHA de cada una, vuelve a comprobar etiqueta y compara por SHA-256 cualquier asset existente; solo sube assets ausentes sin clobber. No altera workflow Linux/Soso ni dispara release automática. Los workflows y publicador no se han ejecutado. La subida GitHub no es atómica; un reintento con archivos ya publicados debe conservar sus bytes.

## Trigesimoprimer checkpoint
Corrección del checkpoint 30: Selfhost tiene `--out` propio (no `--output` global), se restaura en ambos gates. El verificador exige exactamente los cuatro directorios esperados y archivos regulares; se añade suite offline `test-publish-native-hosts.py` con seis casos (matriz completa, SHA erróneo, archivo alterado, plataforma ausente, archivo extra y rechazo antes de red). Se ejecutará antes de cualquier publicación nativa. Pruebas aún no ejecutadas; CI no lanzada.

## Trigesimosegundo checkpoint
Ruta single-file POSIX de selfhost usa enlace directo por argv en Darwin, sin shell y sin truncar rutas; se conserva temporalmente la caché Linux existente para no alterar su rendimiento antes de medirlo. exec_compile POSIX pasa bin/src/output como argumentos separados. Se añaden casos de archivo SAL individual y salida con espacios a ambos gates nativos. Falta sustituir caché Linux legacy y validar tiempos/RSS, ejecutar pruebas y acreditar la distribución. CI sin lanzar.

## Trigesimotercer checkpoint
Se corrige el YAML dañado del workflow native-portability: el bloque de verificación del SHA contenía una duplicación del gate y una expresión PowerShell truncada. Se restaura un único gate y se exige igualdad exacta del HEAD con el SHA solicitado antes de subir cada candidato. En release-native-hosts se elimina el fetch redundante sin credenciales tras checkout de profundidad completa. Verificación por inspección del texto publicado; todavía no se ha ejecutado Actions ni validado en runners nativos. Se mantiene la publicación manual.

## Trigesimocuarto checkpoint
Se reemplaza la caché Linux de objetos del runtime basada en shell y mtime/tamaño por `runtime/posix_cache.inc`: argv directo, directorio privado de usuario, fingerprint del árbol runtime (incluye headers/inc) y del compilador, publicación por rename desde mkstemp y comprobación de fingerprint antes de publicar. Si la caché no es utilizable, se recurre al enlace directo; no se ocultan errores del linker. Se conserva la reutilización entre procesos. Se elimina el shell del camino single-file Linux, pero los entrypoints legacy de link_objs/exec_capture siguen por compatibilidad. Queda medir rendimiento/RSS, ejecutar pruebas y verificar el comportamiento de caché en frío y caliente. No se ha ejecutado CI.

## Trigesimoquinto checkpoint
Se extrae la ruta del directorio de caché como parámetro interno para test aislado. `tests/platform/linux_runtime_cache.c` comprueba misses/hits, cambio de una cabecera con igual longitud, rechazo de permisos inseguros y rutas con espacios/metacaracteres, usando un compilador simulado para contar compilaciones sin depender de un árbol real. Se integra en el área target existente con ASan/UBSan. El test está preparado, no ejecutado; quedan pruebas de compilación real y rendimiento/RSS. No se activa CI.

## Trigesimosexto checkpoint
Se corrige el timeout bajo contención de lectores/accept Win32: el descriptor reserva una plaza de lector mediante SRWLOCK y CONDITION_VARIABLE, sin retener el lock durante I/O; el tiempo de espera de plaza se descuenta del presupuesto de la operación. Timeout de lectura devuelve EAGAIN y accept conserva el sentinel del listener. Lecturas de longitud cero no adquieren plaza. Prueba determinista de contención y reutilización en windows_fd.c. Quedan timeout máximo representable por el adaptador int, consolas y validación nativa; no se ha ejecutado CI.

## Trigesimoséptimo checkpoint
Se centralizan números y layouts de la ABI de syscalls host en `runtime/host_syscall_abi.h`, compartido por los adaptadores POSIX y Windows. Se conservan exactamente los valores existentes y se añaden comprobaciones C11 de tamaño/offset de stat, dirent, sockaddr, spawn y argv; no se usan tipos de longitud dependiente del host en el wire format. Se eliminan las copias de estas estructuras en Windows y los números literales de mkdir/unlink. Los asserts se ejecutarán al compilar ambos adaptadores (incluido ARM64); no se ha ejecutado CI ni compilación nativa.

## Trigesimoctavo checkpoint
Windows admite envp explícito de spawn: pares puntero/longitud confirmados en el kernel Soso (`read_spawn_env`), entradas NAME=VALUE UTF-8 convertidas a bloque UTF-16 ordenado con doble NUL. Tabla no vacía reemplaza el entorno del hijo; count=0 mantiene herencia. Se rechazan nombres inválidos y duplicados sin distinguir mayúsculas; no se modifica el entorno del padre. Se conserva sal_win_spawn como wrapper para usuarios existentes. Prueba de valores Unicode/vacíos, aislamiento y duplicados en windows_syscall_process.c. El shim POSIX actual ignora envp; falta armonizarlo, y todavía no se ha ejecutado validación nativa ni CI.

## Trigesimonoveno checkpoint
Revisión de memoria LP64/LLP64: se detecta que `(n + 15u) & ~15u` pierde los bits superiores a 32 en un size_t de 64 bits. Se centraliza el redondeo comprobado en `runtime/alloc_size.h`, se evita overflow de `used+n` en arenas y de conversión a i64 en instrumentación. No se impone límite adicional al tamaño representable. `tests/platform/alloc_size.c` cubre 4 GiB, SIZE_MAX y capacidad restante sin asignar grandes bloques; se añade a gates Linux (ASan/UBSan), Darwin y Windows. Pruebas preparadas, CI sin ejecutar.

Validación local del checkpoint 39 (Linux x86-64, Clang 17.0.0): los blobs `386375cc3dae727eda8b24248a66c584aff4adfd` (alloc_size.h) y `3a7f3b869c6cd9c42a12ed4517492efbb2720e3a` (alloc_size.c) coinciden con `git hash-object` de los archivos compilados. Compilación C11 con `-Wall -Wextra -Werror -fsanitize=address,undefined` y ejecución con detección de fugas y halt_on_error: exit 0. Solo se valida la aritmética del helper; no la reserva física, runtime completo ni ARM64/Windows. CI no lanzada.

## Cuadragésimo checkpoint
Se armoniza envp en POSIX: vectores propios del lanzamiento (sin slots estáticos compartidos ni límite de 256 argumentos), pares SosoArg, validación NAME=VALUE y duplicados exactos, herencia si count=0 y reemplazo si count>0. `posix_spawnp` configura cwd y stdio mediante acciones; las fuentes de dup2 se duplican antes de aplicarlas para soportar intercambios. Se mantiene la tokenización legacy por espacios/tabuladores; errores de creación ahora se devuelven directamente en vez de un hijo que sale 127. Ficheros y pipes nuevos usan CLOEXEC (pipe2 atómico Linux, fcntl Darwin). No se implementa todavía log_fd en POSIX ni el cierre de todos los demás tipos de fd. Requiere APIs addchdir_np de los SDK/hosts previstos; falta validación nativa/CI.

## Cuadragésimo primer checkpoint
`spawn_capture_stdout` lee hasta EOF antes de esperar al hijo, usando bloques de 16 KiB sin límite total de 64 KiB; conserva la API de lectura acotada existente y comprueba fallo de creación del pipe. Fixture portable de 262147 bytes y prueba SAL de longitud y marcador final, añadida a los gates Linux y Windows/Darwin (bootstrap y stage2 en los nativos). Prueba C de spawn POSIX cubre 302 argv, entorno Unicode/vacío, duplicados, cwd, herencia y estado de salida. Las pruebas están preparadas, pendientes de ejecución; el shim de pipes y las llamadas a Standard aún necesitan pruebas en los nuevos hosts. CI sin lanzar.

## Cuadragésimo segundo checkpoint
Presupuesto de timeout i64 común (`runtime/timeout_budget.h`), sin recortar el plazo total a INT_MAX: select Winsock, contención de lector y poll POSIX usan fragmentos de espera y reloj monotónico; poll reintenta EINTR sin reiniciar el plazo. Sleep POSIX usa nanosleep sin multiplicación desbordante. Se mantienen los sentinels de timeout e infinito; las operaciones sobre consola y la carrera poll/read POSIX bajo múltiples consumidores siguen pendientes. Pruebas aritméticas y de espera larga con datos ya disponibles; falta ejecutar y conectar el test portable a gates. Sin CI.

## Cuadragésimo tercer checkpoint
Sockets POSIX nuevos, aceptados y duplicados para enumeración usan CLOEXEC; Linux lo establece atómicamente (SOCK_CLOEXEC/accept4), Darwin mediante fcntl antes de devolver el descriptor. Se preserva errno al cerrar por fallo y se comprueba cambio/restauración de modo no bloqueante. Prueba POSIX de no herencia en exec y TCP local con plazos INT64_MAX, y test aritmético timeout integrado en gates Linux/Darwin/Windows. Pendiente cerrar la ventana de creación/fcntl en Darwin frente a spawn concurrente, y ejecutar pruebas. No se toca CI ni release.

Validación local de timeout_budget: Linux x86-64, Clang 17.0.0, C11, `-Wall -Wextra -Werror -fsanitize=address,undefined`, ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 y UBSAN_OPTIONS=halt_on_error=1, exit 0. `git hash-object` coincide con los blobs publicados `296d8e0f92661273c1c3497dedc29abc95723382` y `d1a999207d6459cb231413278805c4488a23468c`. Solo se acredita el helper aritmético, no las esperas reales ni las pruebas POSIX/Windows/Darwin. CI no lanzada.

## Cuadragésimo cuarto checkpoint
Darwin usa POSIX_SPAWN_CLOEXEC_DEFAULT en spawn y las rutas de herramientas estructuradas, con herencia explícita de stdio no redirigido. Se evita la ventana de socket/pipe + fcntl frente a estos lanzamientos; las entradas legacy con shell y código externo quedan fuera. Se sustituye DIR_SLOTS por streams DIR persistentes dinámicos y mutex compartido con close, sin límite artificial y con EOF/error separados; se añade prueba de 96 enumeraciones y reapertura. Gates Linux/Darwin actualizados, aún sin ejecución nativa.

## Cuadragésimo quinto checkpoint
Empaquetado reproducible para los mismos bytes de entrada: SOURCE_DATE_EPOCH o fecha del commit, ZIP con tiempo UTC y modos explícitos, tar con uid/gid/mtime normalizados, gzip sin nombre variable y checksum LF. Se añade test de igualdad binaria pese a cambios de mtime/modos y gate nativo. No se afirma reproducibilidad de los propios binarios PE/Mach-O ni entre versiones distintas de herramientas de compresión; falta ejecución del gate.

## Cuadragésimo sexto checkpoint
Se amplía el fixture FFI real con ownership de Bytes además de String: Rust conserva ambos fuera de una arena SAL, verifica su contenido/longitud y libera explícitamente los propietarios. El gate `test-native-ownership.py` copia el proyecto y sal-ffi a una ruta temporal, compila tres casos con bootstrap y stage2, verifica salidas contra oráculo independiente y compara ambos compiladores. Se integra en los cuatro runners (Python configurado antes). No se ha ejecutado aún la prueba; no equivale a certificar memoria con sanitizadores en los cuatro hosts.

## Cuadragésimo séptimo checkpoint
Se centralizan números errno de la ABI host, se traducen errores Darwin (incluido EAGAIN=35 nativo a 11 SAL, errores de red y ENOSYS) en rutas que retornan errno y en spawn. Se conserva el comportamiento legacy de las syscalls POSIX que devolvían -1 directamente. El test TCP comprueba el número de la ABI, no el del host. En Windows append+truncate usa ReOpenFile sobre el mismo handle en vez de resolver dos veces la ruta, evitando que un rename redirija el append. Se añade regresión append+truncate. Validación nativa pendiente.


## Cuadragésimo octavo checkpoint: candidato de desarrollo y gate de aceptación

Prueba local ejecutada en Linux, Python 3.13.5: los blobs de `scripts/package-native.py` y `scripts/test-native-reproducibility.py` coinciden con git hash-object (7a7fb573985326f2bf7d7a023838882c7b93e714 y 15def5d5243258aaa8a751eaa9e41e17ed439e75); 2 tests pasados, incluyendo ZIP y tar.gz idénticos con metadatos de entrada alterados y rechazo de epoch inválido. Esto no prueba binarios nativos.

Se documentan los cuatro targets, dependencias, restricciones y comandos en README/LEEME. El workflow native-portability permite PR contra main además de dispatch/reuso; todos los commits de desarrollo siguen [skip ci]. Cuando se autorice una ejecución, un commit normal en el PR puede validar el HEAD exacto antes de fusionar, sin depender de que el workflow esté en la rama por defecto.

### Criterio de aceptación (todavía pendiente)

- CI Linux/Soso completo en el SHA candidato, incluida memoria/ASan/UBSan, selfhost, IR/LLVM, Standard, paridad y RSS existente; no reducir gates.
- Gate native-portability verde en macOS Intel, macOS ARM64, Windows x64 y Windows ARM64. Sin emulación ni omitir casos por fallo.
- Revisar los fallos de build, runtime, regex, I/O, ownership/FFI y stage2 que aparezcan, corregirlos y repetir.
- Verificar instalación reubicada y SHA de los cuatro artefactos; no publicar builds sin validar.
- Fusionar/versionar/publicar únicamente con autorización. release-native-hosts sigue manual, exige tag publicado y gate de los cuatro hosts.

Limitaciones a verificar o resolver: espera POSIX poll/read bajo consumidores concurrentes; timeout consola Windows; señales Windows distintas de 0/9, log_fd y semántica de flock; equivalencia completa ERE; sanitizadores/medición RSS nativos; rutas/flags FFI extremos; firma/notarización y distribución de toolchain. Los entrypoints legacy de shell no se declaran aislados. No se puede afirmar soporte estable ni dar la fase por validada sin resultados de CI. No se ha activado CI ni creado release.

## Cuadragésimo noveno checkpoint: primera estabilización tras CI
CI 52625397647: area-target falla en tests/soso_target.rs:48, el resto de jobs consultados (memoria, LLVM, IR, Standard, selfhost) pasan. Causa: resolve_tool descarta un archivo explícito no ejecutable y Toolchain::identity deja de hashear sus bytes; se restaura hashing de archivo regular sin relajar resolución de ejecutables. Native 52625397757: Intel Darwin construye smoke Mach-O pero invocación lipo en orden incorrecto; Windows ARM64 pasa tests C/C++ y ejecuta smoke/capture-bootstrap, falla al parsear stage1 con indentación; checkout CRLF es una causa reproducible por inspección del lexer de líneas vacías (se corrige en ambos lexers y se añade regresión Rust); Windows x64 falla LNK2019 CRT, Clang 17 local -### confirma que -fms-runtime-lib=dll emite dependencia msvcrt en objeto pero el driver agrega /DEFAULTLIB:libcmt. Se excluye libcmt y seleccionan explícitamente import libs msvcrt/ucrt/vcruntime en enlaces nativos y gate. macOS ARM64 cancelado. Cambios aún pendientes de validar en segunda oleada.

Se aplica el tratamiento de líneas vacías CRLF al lexer de Standard y se añade fixture CRLF explícito a los gates de Windows/Darwin, compilado y ejecutado por bootstrap y stage2 con resultado esperado 12. Se conserva el contenido original y los offsets; no se fuerza LF en checkout para ocultar el problema. No se han ejecutado aún estas regresiones.

## Quincuagésimo checkpoint: enlace Mach-O
CI 52705486681 termina verde (41/41). Native 52705486717 macOS ARM64 supera smoke, syscalls y capture-bootstrap; falla al construir stage2 por símbolos como `sal_argv` sin prefijo `_`, debido a asm labels literales en el emisor C. Se emite macro SAL_ASM_NAME que añade `_` exclusivamente bajo __APPLE__, y se aplica a los cinco puntos de alias del emisor (runtime y glue). No se cambia el ABI ELF/COFF. Se mantiene la prueba stage2 completa como gate. Pendiente acreditar enlace y ejecución.

## Quincuagésimo primer checkpoint: segunda estabilización Windows
Native 52705486717: Windows x64 llega al corpus ERE tras corregir CRT; MSVC 14.44 (VS 17.14) implementa ^/$ como multilínea incluso en extended, confirmado en su código fuente, mientras 14.52 supera ese corpus. Se sustituye std::regex por el motor POSIX C de LLVM llvmorg-20.1.8, con avisos de licencia y procedencia por blob en runtime/windows/ere/README.md, sin dependencia C++ ni descarga durante el build; mismos flags REG_EXTENDED|REG_NOSUB en bootstrap y runtime, offsets pointer-sized y namespace privado. Se conserva/amplía el corpus con diagnóstico exacto, y se añade comparación con libc y ASan/UBSan en Linux. Windows ARM64 llega más allá de CRLF y de capture-bootstrap, pero sal.exe desborda pila durante selfhost. Se reserva stack de 64 MiB en binarios Rust MSVC (misma reserva virtual que los ejecutables SAL); todavía no acredita solución del desbordamiento ni RSS.
Prueba local de la macro Mach-O: Clang 17 en Linux, compilación aislada a LLVM IR con arm64/x86_64-apple-darwin, x86_64-linux y aarch64-windows-msvc; ambos Darwin producen alias literal \01_sal_probe y ELF/COFF sal_probe. No es una prueba de enlace stage2. No se han ejecutado los fuentes vendorizados localmente; la próxima matriz los compilará y probará. Se documenta eliminación del requisito clang++.

## Quincuagésimo segundo checkpoint: resolución de módulos Windows
Native 52709907923: ambos Windows pasan regex y smoke/capture-bootstrap, y stage1 ya llega al resolver de módulos, pero rechaza el primer import `pkg/result.sal` de selfhost/main.sal. Este import relativo ya utiliza barras /. El candidato se comprueba mediante path_readable(path) y !path_readable(path + "/."); Win32 puede normalizar el sufijo /. y aceptar un archivo como directorio. Se preserva la semántica POSIX en sal_win_access_read para sufijos de directorio /, \\ y /., consultando los atributos del objeto sin ese sufijo. Se añade prueba nativa de archivos/directorios, Unicode y ambos separadores. Es una causa identificada por inspección, pendiente de acreditar en los runners; no se elimina el rechazo de imports de directorios.

Se normaliza la grafía de rutas de entrada y bases de dependencias con backslash en el resolver de selfhost: realpath identifica una ruta nativa DOS/UNC, pero se sustituyen separadores en la ruta léxica original para conservar el padre de un symlink. POSIX conserva nombres con backslash literal. Prueba Windows con rutas relativa y absoluta con espacios/backslash y un helper homónimo en cwd; bootstrap y stage2 deben elegir el sibling correcto (exit 23). Falta validación en CI.

## Quincuagésimo tercer checkpoint: identidad de Mapping en Windows
CI 52713472044 verde 41/41; native 52713472055 verde en ambos Darwin (incluidos empaquetado y FFI). Ambos Windows superan stage2, CRLF e imports (rutas relativas y absolutas); fallan al compilar Standard: `type argument for M does not implement protocol Mapping`. Causa por inspección: modid_from_path convertía / en __, pero \\ en _; el contrato std__collections__mapping__Mapping no se reconoce y Dict pierde evidencia nominal. Bootstrap usa std::path::is_separator y considera raíz canónica cuando la grafía DOS/verbatim difiere. Selfhost normaliza rutas y raíces Windows según la clave realpath del grafo, sin alterar backslash literal POSIX ni aceptar Mapping homónimos. Se añaden tests de identidad Rust (incluido root canonical) y fixture de Dict bajo límite Mapping compilado por bootstrap y stage2 con ruta Windows absoluta, antes del gate Standard. Falta ejecutar la nueva matriz; no se ha relajado el chequeo de evidencia.

## Quincuagésimo cuarto checkpoint: bibliotecas nativas Rust MSVC

Quinta ronda: Linux/Soso 52735486260 verde (41/41); native 52735486210 canceló ambos Darwin (la ronda anterior los acreditó, incluido FFI y paquete). Logs 163215400187 y 163215400612 confirman que ambos Windows pasan stage2, CRLF, imports, Mapping y Standard y llegan al primer enlace FFI bootstrap. Clang rechaza kernel32.lib, ntdll.lib, userenv.lib, ws2_32.lib, dbghelp.lib, synchronization.lib y /defaultlib:msvcrt como entradas locales.

Se adapta el vector de argumentos de rustc exclusivamente para MSVC: cada token nativo pasa por -Xlinker, preservando orden, repetición, nombres, opciones /DEFAULTLIB y rutas con espacios/comas. Bootstrap lo aplica al construir el comando Clang; selfhost al serializar SALARGV1, con detección del host rustc MSVC. El runtime Windows ya conserva argumentos estructurados sin shell, por lo que no se cambia. Se conserva el formato original de sidecar, el parser Unix y las parejas -framework Darwin. Se reconocen comillas delimitadoras en metadatos Windows; los espacios de rutas que rustc emita sin delimitación siguen siendo ambiguos en el protocolo textual y no se afirma resolverlos.

Commits de desarrollo: 4756ee09909ff69d7d5772782f19b5c805b651f6 (adaptador y tests Rust), 5a492b2064039ebd897696d88ddc30f02e6a2b91 (bootstrap), 49d252fcf0259b531af934af9d53b38bbc42b823 (selfhost), d876f78fa82c3c5fcec3ecbe0be8e2f23dafe62d (gate Windows). Se ejecutarán los tests unitarios Rust de portabilidad en Windows y los FFI reales existentes, ampliados con sidecar cacheado que añade una copia de la biblioteca con espacios/coma y dos referencias repetidas a kernel32.lib. Se exige conservar el sidecar en las compilaciones consecutivas para acreditar ese camino.

Validación exploratoria local Linux: Clang 17 -### para x86_64-pc-windows-msvc y aarch64-pc-windows-msvc transmite los argumentos individuales al linker en orden. Con Clang 17, llvm-ar y lld-link se han enlazado dos PE32+ (x86-64 y ARM64) a partir de objetos COFF C mínimos, con /LIBPATH con espacios, kernel32.lib repetida, /defaultlib:msvcrt y una ruta de archivo con espacios/coma; exit 0 en ambos enlaces. Las bibliotecas de esa prueba son archivos sintéticos, no el SDK ni Rust; no se ejecutaron los PE. El entorno local no dispone de cargo/rustc ni PowerShell, por lo que aún no acredita los cambios Rust/SAL o el gate nativo.

Siguiente ronda: ejecutar CI completa Linux/Soso y las cuatro plataformas nativas sobre el nuevo SHA. Confirmar FFI bootstrap y stage2, ownership String/Bytes, arena/memoria y empaquetado/instalación reubicada; investigar cualquier fallo sin reducir gates. No fusionar ni publicar.

Se activa la sexta ronda con un commit normal de este roadmap; el resultado queda pendiente y se documentará después de verificar los jobs del SHA exacto.

## Quincuagésimo quinto checkpoint: manifiesto Rust CRLF en selfhost

Sexta ronda sobre a8d7c510f8fec231ef1aa14cddb23f288bf50153: CI 52781075768 completada con success (30 jobs devueltos, todos correctos); native 52781075738 macOS Intel y ARM64 correctos, incluido empaquetado. Windows x64 y ARM64 (jobs 163369864374 y 163369864366) ya enlazan y ejecutan el fixture Rust FFI de bootstrap. Stage2 falla antes de invocar el linker con E_TYPE: Sal.toml has no [rust] crate.

Causa identificada por inspección: rust_crates divide por LF pero ts_trim solo elimina espacio ASCII al final; [rust] seguido de CR no coincide con la cabecera esperada. Se introduce rust_text_trim para texto de manifiestos, salida de nm y metadatos de rustc, sin modificar la semántica de trim de tipos. Conserva espacios internos y separadores de las rutas. Commit 54ff6d68e550a5140a93ee4ab5f72991c632a603. El gate Windows escribe explícitamente Sal.toml con CRLF, tabulaciones y espacios alrededor de la cabecera y la clave Rust; mantiene las pruebas anteriores de bootstrap/stage2, rutas con espacios/comas y sidecar cacheado (63dadae302f0063065340f17809a205259c3a2a2).

Validación local limitada: Python tomllib acepta el manifiesto con CRLF y tabulaciones y conserva la ruta de crate con espacio; se reproduce mediante modelo textual la diferencia entre trim de espacio y trim de CRLF. No se ha compilado ni ejecutado el código SAL modificado localmente: no hay cargo/rustc ni PowerShell disponibles. Pendiente acreditar la causa y la corrección mediante la séptima ronda nativa, y completar ownership, arenas, empaquetado e instalación Windows. No se relajan gates.

Se activa la séptima ronda con commit normal; los resultados nativos y Linux/Soso quedan pendientes de comprobar sobre ese SHA.

## Quincuagésimo sexto checkpoint: distinguir caché de Cargo y replay de diagnósticos

Séptima ronda sobre 8175c974c0d0e767fbf8b184736440cc6dfe0a91: CI 52831145005 completada con success (30 jobs devueltos, todos correctos); native 52831145033: Darwin Intel correcto, Darwin ARM64 cancelado (sexta ronda correcta). Windows x64 y ARM64 (163540904375 y 163540904118) compilan y ejecutan el primer fixture Rust con bootstrap y stage2; ya no aparece el error de sección [rust]. Fallan exclusivamente en la nueva aserción de igualdad del sidecar artificial modificado: selfhost did not preserve cached native link metadata.

La aserción anterior presuponía que una crate reutilizada no volvería a emitir la nota. Cargo puede reproducir diagnósticos de unidades fresh (documentación de cargo::compiler::replay_output_cache y OutputOptions). Los logs no permiten distinguir si hubo recompilación o replay. En ambos casos una nota real debe sustituir los metadatos antiguos; no se convierte el sidecar interno en override de usuario ni se cambia la semántica de producción para satisfacer el test.

Se conserva el gate con Cargo real, ambos compiladores y ambos programas (single-file y grafo), y se exige igualdad de metadatos reales. Se añade fixture de protocolo controlado que utiliza una biblioteca real previamente construida: emite compiler-artifact JSON y opcionalmente la nota en stderr. Con cada compilador, se exige reutilizar el sidecar sin nota, enlazar y ejecutar los dos programas con una ruta adicional entrecomillada con espacios/coma y bibliotecas repetidas, fallar explícitamente al sustituirla por un archivo inexistente y recuperar el enlace al recibir una nota real/reproducida. Se comprueba preservación y renovación de sidecar por separado, sin omitir FFI ni permitir éxito sin enlace. Commits bd6236203e52663266073cc34187068cc69c1d21 y af707e61484f55cb4c6f958449a56e18381d9de1.

Validación local del fixture C: blob d10584abf06e1c9716c485796b81dea694baa8c0 coincide con git hash-object; Clang, C11, -Wall -Wextra -Werror -fsanitize=address,undefined, ASAN_OPTIONS=detect_leaks=1:halt_on_error=1, UBSAN_OPTIONS=halt_on_error=1; tres casos correctos (sin nota, con nota, invocación inválida). No acredita ejecución PowerShell, SAL ni enlace MSVC de la prueba integrada.

Se amplía el gate de instalación reubicada de las cuatro plataformas (65c9dd1fbd2857ea2843a3885e23015c3c348a31): sal install offline con dependencia path y std, verificación de symlinks a los destinos reales (incluido std del paquete y no del checkout), compilación/ejecución, reinstalación idempotente, cambio de destino preservando el original y rechazo de colisión con directorio real. Si Windows carece de privilegio para crear symlinks, el gate fallará explícitamente. Aún no ejecutado con los binarios nativos.

Siguiente ronda: matriz completa, incluido Darwin ARM64; terminar FFI cacheado, ownership, memoria/arenas y paquete Windows. No se relajan gates ni se publica o fusiona.

Se activa la octava ronda con commit normal; se comprobará la matriz sobre el SHA exacto antes de declarar estabilizado el puerto.

## Quincuagésimo séptimo checkpoint: instalación reubicada Windows

Octava ronda sobre 64ab8de3e5d0be800c5b3ad3818cca5e85268450: CI 52850444703 completada con success (30 jobs devueltos, todos correctos); native 52850444779: ambos Darwin correctos, incluida instalación de dependencias. Windows ARM64 y x64 (163606456379 y 163606456707) completan el smoke gate íntegro, FFI de bootstrap y stage2 single-file/grafo, caché controlada (ausencia/replay de nota, archivo inexistente y recuperación), ownership/arena parity, Standard, reproducibilidad del empaquetado y construcción release. Ambos fallan en Test relocated installation, antes de instalar dependencias, al compilar smoke.sal: Clang abre el runtime desde \\?\C:\...\runtime\sal_runtime.c pero no encuentra windows/fs.h.

El árbol Git contiene las 11 cabeceras/fuentes runtime comprobadas; package-native.py copia los archivos tracked de runtime. Aún no se ha inspeccionado el ZIP de los jobs fallidos (no se sube si falla el smoke). Hipótesis concreta: la grafía verbatim de canonicalize() no es compatible con el procesamiento de includes de Clang Windows. Se corrige la frontera de instalación en src/install.rs (88edea65d09d4319095bbd78c957d1b7af520f28): solo prefijos VerbatimDisk y VerbatimUNC se convierten a DOS/UNC ordinario, sin perder UTF-16 y únicamente cuando canonicalizar el candidato devuelve exactamente la misma ruta. Se mantienen los otros espacios de nombres, los casos no equivalentes y POSIX. Se conserva la resolución del ejecutable real antes de identificar la instalación.

Se añaden regresiones Windows de ruta instalada con espacios y conservación de namespace de dispositivo, y se ejecutan explícitamente junto a la prueba de colisión de directorio real (b8ea5cd66a40ee17dba0c34a6f258a3101f17293). El smoke del ZIP/TAR comprueba además la presencia de cabeceras y fuentes necesarias antes de invocar el compilador (27526582ccafd4404d9ef2f66f01952074a0590f), para distinguir empaquetado incompleto de resolución de includes. No se elimina ninguna prueba previa ni se usa SAL_RUNTIME para ocultar el defecto.

Verificación disponible: árbol Git exacto sin truncar contiene los 11 archivos runtime enumerados; inspección estática de las modificaciones y logs. No hay Rust ni SDK Windows locales; pendiente acreditar la hipótesis, las regresiones Rust, build reubicado y sal install local/std en ambos Windows. Activar novena ronda completa sobre SHA exacto. Sin merge ni release.

Se activa la novena ronda con commit normal; los resultados quedarán pendientes hasta comprobar el SHA exacto y los cuatro paquetes.
