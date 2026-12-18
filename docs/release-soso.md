# Release de SAL para Soso

El workflow release genera el compilador Linux y el paquete nativo de Soso para
el mismo commit de la etiqueta. No publica la release de GitHub hasta superar
la suite de SAL y el build, validación ELF y prueba offline en QEMU del port.
El catálogo conserva su formato `paquetes/sal/X.Y.Z/{paquete.txt,paquete.pack}`
y se regenera con la herramienta de Soso, sin sobreescribir versiones previas.
La release incluye además los mismos bytes como `sal-X.Y.Z-soso-x86_64.pack`
y `sal-X.Y.Z-soso-x86_64.txt`. Los adjuntos existentes se comprueban byte a
byte; nunca se usa --clobber.

## Operación

En Actions > release > Run workflow, desde main, introducir X.Y.Z. Para una
etiqueta nueva se actualizan Cargo.toml y Cargo.lock, se crea la etiqueta y
se continúa en el mismo run (GITHUB_TOKEN no dispara otro workflow). Un push
manual de una etiqueta también funciona. Para completar los adjuntos de v0.9.0, ejecutar Recover native Soso package
v0.9.0 desde main. El workflow reutiliza el paquete ya validado y comprueba
sus hashes antes de subirlo; no recompila si existe en el catálogo, ni
modifica los binarios Linux publicados.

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

## Standard nativo

El CI compila `standard/main.sal` directamente con `--target soso` (sin
el wrapper Rust de Linux), valida el ELF y prueba check/fix offline en QEMU.
Las nuevas versiones incluyen `bin/standard` dentro del paquete y publican
también `standard-X.Y.Z-soso-x86_64` como adjunto independiente.
Para 0.9.0 se usa Recover native Standard v0.9.0: compila sólo Standard
con el compilador Linux de la etiqueta, no modifica el paquete ya publicado.
