# Release de SAL para Soso

El workflow release genera el compilador Linux y el paquete nativo de Soso para
el mismo commit de la etiqueta. No publica la release de GitHub hasta superar
la suite de SAL y el build, validación ELF y prueba offline en QEMU del port.
El catálogo conserva su formato `paquetes/sal/X.Y.Z/{paquete.txt,paquete.pack}`
y se regenera con la herramienta de Soso, sin sobreescribir versiones previas.

## Operación

En Actions > release > Run workflow, desde main, introducir X.Y.Z. Para una
etiqueta nueva se actualizan Cargo.toml y Cargo.lock, se crea la etiqueta y
se continúa en el mismo run (GITHUB_TOKEN no dispara otro workflow). Un push
manual de una etiqueta también funciona. Para completar v0.9.0, introducir
0.9.0: se usa la etiqueta existente, no se cambian ni se sobrescriben los
binarios Linux publicados. La primera ejecución real debe validar la receta
de bootstrap en un runner limpio.

La receta de Soso y el checkout upstream de Rust están fijados por SHA en
release-soso-native.yml. El sysroot se cachea por ambos SHA, OS y arquitectura;
no hay fallback a otra revisión. LLVM 19 y Wild son dependencias del host.
El pin inicial de Rust corresponde al compilador CI citado por Soso en
scripts/soso-rust-bootstrap.sh; la compatibilidad exacta del bootstrap debe
confirmarse ejecutando el workflow. Si cambia el port o la receta, actualizar
los pins y la clave de caché y validar nuevamente.

Los logs del bootstrap y QEMU se guardan como artefactos. Un fallo impide la
publicación; el catálogo se escribe mediante push normal a main (sin force).
Si ya existe el paquete, sólo se acepta una coincidencia byte a byte; si main
cambia mientras se genera el índice, el push falla sin pisar cambios. Un
administrador debe permitir el push de GITHUB_TOKEN a main o adaptar el flujo
a las reglas de protección de la rama.

La versión consumida por Soso sigue fijada independientemente en
config/sal-version de su repositorio. Sólo debe actualizarse cuando existan
los dos artefactos de la versión: binario Linux y paquete nativo.
