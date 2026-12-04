---
name: sal-release
description: >-
  Publica una versión del compilador sal (repo demonodojo/sal): versión en
  Cargo.toml, pruebas, tag vX.Y.Z y GitHub Release. Usar al pedir release,
  publicar, tag o bump de versión de sal. No usar para opencode-sal.
---

# sal — publicar versión

Esto es el compilador **sal** (`demonodojo/sal`). No es opencode-sal: no edites ese repo, su `Sal.toml` ni sus tags.

No hagas `cargo publish`: este paquete no sale a crates.io.

## CI

- **Tests:** [`.github/workflows/ci.yml`](../../../.github/workflows/ci.yml) en `pull_request` y `push` a `main`: jobs por área en paralelo (`scripts/test-area.sh`, con `--locked`; `selfhost_ir` repartido en `selfhost-*` y `rest` para los tests que ningún área nombra) y un job `gate` que solo exige que todas pasen. El release llama a este mismo workflow (`workflow_call`) como puerta del tag. No clona repos hermanos.
- **Release:** [`.github/workflows/release.yml`](../../../.github/workflows/release.yml):
  - Push de tag `vX.Y.Z` → job `verify` (tag = `Cargo.toml`), job `test` (llama a `ci.yml`: las áreas en paralelo y `gate`) y, si pasa, job `release`: `cargo build --locked --release --bin sal --bin standard`, `gh release create` con `sal-X.Y.Z-linux-x86_64` y `standard-X.Y.Z-linux-x86_64`.
  - `workflow_dispatch` (Actions → Release, input `version` = `X.Y.Z`) → bump de `Cargo.toml`/`Cargo.lock`, commit `Release sal X.Y.Z`, tag anotado, push a `main` y del tag; el push del tag dispara el job de release anterior. Si `main` tiene branch protection que bloquea a `github-actions[bot]`, hay que permitir ese actor o usar un PAT en el checkout del job `prepare`.

Si el usuario pide publicar vía CI, preferir el `workflow_dispatch` (o el tag tras un bump local) en lugar de `gh release create` a mano.

## Versión canónica

La versión publicada es el tag git `vX.Y.Z` más alto (`git tag -l 'v*'`). `sal --version` imprime la de [`Cargo.toml`](../../../Cargo.toml) (`version` de clap). Las dos tienen que ser la misma `X.Y.Z` en el commit del tag.

Los tags `v0.1.0` y `v0.2.0` no subieron `Cargo.toml`; desde `v0.3.0` (commit «Release sal 0.3.0.») `Cargo.toml` y el tag coinciden. Comprueba siempre con `git tag -l 'v*'` y `grep '^version' Cargo.toml` antes de decidir: la siguiente versión es posterior al **tag** más alto, y si `Cargo.toml` no coincide con él, algo se ha desincronizado y hay que decírselo al usuario.

`std/io/Sal.toml` es el paquete de E/S, no el compilador. No lo cambies en un release de sal.

## Flujo local

Sigue válido si el usuario pide hacerlo a mano (o sin Actions). El workflow de release cubre los pasos 3–6 al pushear el tag.

### 1. Elegir versión

Desde el último tag:

- **Patch** (0.3.0 → 0.3.1): correcciones.
- **Minor** (0.3.0 → 0.4.0): lenguaje o compilador compatible.
- **Major**: ruptura de SPEC o de un binario ya publicado.

Si el usuario no da número, propone el bump según el diff desde el último tag y confirma antes de editar.

### 2. Fuentes

En el mismo commit, y solo si el usuario pide commit o publicar:

1. [`Cargo.toml`](../../../Cargo.toml) → `version = "X.Y.Z"`.
2. Regenera el lock y comprueba el paquete `sal`:

```bash
cargo update --offline -p sal --precise X.Y.Z
grep -A1 'name = "sal"' Cargo.lock
```

La línea `version` bajo `name = "sal"` en `Cargo.lock` tiene que ser `X.Y.Z`.

### 3. Verificar antes del tag

Árbol limpio de cosas que no sean este release. Desde la raíz de sal, sin repos hermanos:

```bash
cargo build --locked --release --bin sal --bin standard
target/release/sal --version    # sal X.Y.Z
cargo test --locked
```

`cargo test --locked` es la puerta del tag. Si falla, no etiquetes: el arreglo sigue [sal-verificar](../sal-verificar/SKILL.md). En Actions la release vuelve a correr la suite, repartida en las áreas de `ci.yml` en paralelo, antes de crear la release.

### 4. Commit

Solo si el usuario pide commit o publicar. Mensaje: `Release sal X.Y.Z`.

No incluyas cambios ajenos al release.

### 5. Tag y push

```bash
git tag -a "vX.Y.Z" -m "sal X.Y.Z"
git push origin HEAD
git push origin "vX.Y.Z"
```

El tag apunta al commit que ya tiene `Cargo.toml` en `X.Y.Z`. El push del tag dispara `.github/workflows/release.yml` (tests + binarios + GitHub Release). No hace falta `gh release create` a mano salvo que Actions falle.

### 6. GitHub Release (manual, solo si CI no corre)

En x86_64:

```bash
cp target/release/sal "/tmp/sal-X.Y.Z-linux-x86_64"
cp target/release/standard "/tmp/standard-X.Y.Z-linux-x86_64"
gh release create "vX.Y.Z" --repo demonodojo/sal --title "sal X.Y.Z" --generate-notes \
  "/tmp/sal-X.Y.Z-linux-x86_64" "/tmp/standard-X.Y.Z-linux-x86_64"
```

En otra arquitectura, crea la release sin binarios y dilo.

Comprueba:

```bash
gh release view "vX.Y.Z" --repo demonodojo/sal
```

Tienen que estar el tag, el título `sal X.Y.Z` y, en x86_64, los dos binarios.

### 7. Paquete para soso

Sal publica su propio paquete de soso (compilador nativo, backend LLVM y SDK) en
`paquetes/`, servido por `https://raw.githubusercontent.com/demonodojo/sal/main/paquetes`;
`soso-pkg` (0.4.0 en adelante) lo tiene como origen por defecto. Tras el tag:

```bash
scripts/paquete-soso.sh            # usa vX.Y.Z (la versión de Cargo.toml)
git add paquetes
git commit -m "Paquete soso vX.Y.Z"
git push origin HEAD
```

Compila en un worktree limpio del tag junto a `../soso` con su receta
(`cargo xtask sal-paquete`); necesita el checkout de soso y su toolchain nativa.
No rehace una versión ya publicada (`FORZAR=1` sólo si nadie la ha bajado). Si
el runtime del tag no compila para soso (`SAL_SOSO`, freestanding), arréglalo en
una versión nueva: el paquete nunca sale de cambios sin commitear.

En la máquina: `soso-pkg actualizar sal` (o `soso-pkg instalar sal`).

## Pin de soso

`soso/config/sal-source.lock` fija el commit de sal con el que soso compila. No lo toques al publicar sal. Solo si el usuario pide mover ese pin, en el repo `soso`, con el checkout de sal ya en el commit publicado:

```bash
python3 scripts/sal-source.py --update
```

Ese cambio es un commit aparte en `soso`.

## Errores frecuentes

| Síntoma | Causa |
|---------|--------|
| `sal --version` no es `sal X.Y.Z` | `Cargo.toml` no está en esa versión, o el binario es de antes del bump |
| `cargo test --locked` rechaza el lock | `Cargo.lock` no se regeneró tras cambiar `version` |
| La versión nueva no es posterior al último tag | Se partió de `Cargo.toml` en vez de `git tag -l 'v*'` |
| Release CI: Cargo.toml ≠ tag | Tag pusheado sin bump, o bump en otro commit |
| `cargo publish` | No aplica: este paquete no se publica en crates.io |
| Release de opencode-sal | Skill equivocada; esa publicación no es esta |
