#!/usr/bin/env bash
# Ejecuta el test del pase tocado, según la tabla «Verificar» de AGENTS.md.
# Uso: scripts/test-area.sh <área>      (sin área: lista las áreas)
# Con SAL_CARGO_LOCKED=1 (en CI), cargo corre con --locked.
set -euo pipefail

cd "$(dirname "$0")/.."

usage() {
    cat <<'EOF'
Áreas:
  frontend     lexer / parser          cargo test --test frontend --test parse_and_fmt
  semantics    tipos, ownership, efectos, lugares
  drops        drops
  ir           IR / fusión             cargo test --test forward_ir
  kernels      runtime / kernels
  llvm         LLVM / enlace           cargo test --test run_hello
  instrument   instrumentación
  memory       memoria bajo ASan/LSan/UBSan  (serie)
  toolchain    CLI / módulos / caché / paquetes
  toolchain-fast  toolchain sin la compilación end-to-end de stage2
  selfhost-cli    compilación end-to-end de stage2 desde la CLI
  lang         comportamiento del lenguaje (tests/lang)
  builtins     builtins mal usados
  target       destino linux/soso
  std          std/                    cargo run --bin sal -- test
  standard     linter standard         (serie)
  selfhost     selfhost / preludio / corpus  (16 hilos; en CI va repartido en los selfhost-*)
  selfhost-inst-1 … selfhost-inst-4
               selfhost_ir: el stage1 instrumentado sobre programas con imports
  selfhost-corpus
               selfhost_ir: corpus en stage1/stage2
  selfhost-parity-0 … selfhost-parity-7
               selfhost_ir: PARITY_FILES repartidos entre ocho trabajos
  selfhost-conformance-0 … selfhost-conformance-7
               selfhost_ir: conformidad repartida entre ocho trabajos
  selfhost-rest
               selfhost_ir: el resto de sus tests
  rest         tests/*.rs que no son de ningún área, los unitarios de src/ (serie) y los doctests
EOF
}

if [[ $# -lt 1 ]]; then
    usage
    exit 0
fi

LOCKED=()
if [[ "${SAL_CARGO_LOCKED:-}" == 1 ]]; then
    LOCKED=(--locked)
fi

cargo_test() {
    cargo test "${LOCKED[@]}" "$@"
}

# libtest exits successfully for an exact filter that selects no tests.
require_test() {
    local target=$1 name=$2 listed
    listed=$(cargo_test --test "$target" -- --list)
    if ! grep -Fxq -- "$name: test" <<<"$listed"; then
        echo "missing test $target::$name" >&2
        exit 1
    fi
}

# Reparto de selfhost_ir en CI. Los programas con lambdas del preludio tardan minutos en el
# stage1 instrumentado y van cada uno en su job; los demás, segundos. Un test nuevo de
# selfhost_ir cae en selfhost-rest, salvo los de ${INST}, que hay que poner en un grupo.
INST=selfhost_instrumented_clean_on_imports_
INST_1=("${INST}list_each")
INST_2=("${INST}list_map_strings")
INST_3=("${INST}list_prelude_map_reduce")
INST_4=("${INST}channel_producer" "${INST}generic_cross_module"
    "${INST}generic_struct_cross_module" "${INST}const_import" "${INST}method_module")
PARITY=(corpus_ir_matches_bootstrap_stage1_stage2 selfhost_ir_matches_bootstrap_on_parity_files)
CONFORMANCE=selfhost_meets_language_conformance
SHARD_COUNT=8

# Los tests de selfhost_ir pueden correr a la vez (cada uno con su caché; las ejecuciones
# grandes de stage1 se turnan dentro del proceso). SAL_SELFHOST_THREADS cambia el número.
selfhost_ir() {
    cargo_test --test selfhost_ir -- --test-threads="${SAL_SELFHOST_THREADS:-16}" "$@"
}

# Los tests/*.rs que ningún área de este fichero nombra con --test.
rest_tests() {
    local named f b
    named=$(grep -oE -- '--test [a-z0-9_]+' "$0" | awk '{print $2}' | sort -u)
    for f in tests/*.rs; do
        b=$(basename "$f" .rs)
        if ! grep -qx "$b" <<<"$named"; then
            printf -- '--test\n%s\n' "$b"
        fi
    done
}

case "$1" in
    frontend)   cargo_test --test frontend --test parse_and_fmt ;;
    semantics)  cargo_test --test semantics ;;
    drops)      cargo_test --test drops ;;
    ir)         cargo_test --test forward_ir ;;
    kernels)    cargo_test --test kernels --test exec_matmul --test exec_column --test exec_salt ;;
    llvm)       cargo_test --test run_hello ;;
    instrument) cargo_test --test instrument_events --test instrument_leak --test instrument_sal ;;
    memory)     cargo_test --test memory_asan -- --test-threads=1 ;;
    toolchain)  cargo_test --test toolchain --test run_hello ;;
    toolchain-fast) cargo_test --test toolchain --test run_hello -- --skip sal_selfhost_builds_stage2 ;;
    selfhost-cli)
        require_test toolchain sal_selfhost_builds_stage2
        SAL_SELFHOST_TIMING=1 cargo_test --test toolchain -- --nocapture --exact sal_selfhost_builds_stage2
        ;;
    lang)       cargo_test --test lang ;;
    builtins)   cargo_test --test builtin_errors ;;
    target)
        cargo_test --test soso_target --test cli_target --test std_io_linux
        if [[ "$(uname -s)" == Linux ]]; then
            tmp=$(mktemp -d)
            trap 'rm -rf "$tmp"' EXIT
            clang -std=c11 -g -fsanitize=address,undefined tests/platform/linux_runtime_cache.c -o "$tmp/runtime-cache"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/runtime-cache"
            clang -std=c11 -g -fsanitize=address,undefined tests/platform/alloc_size.c -o "$tmp/alloc-size"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/alloc-size"
            clang -std=c11 -g -fsanitize=address,undefined tests/platform/posix_spawn.c runtime/soso/linux_host_syscall.c -o "$tmp/spawn"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/spawn"
            clang -std=c11 -g -fsanitize=address,undefined tests/platform/timeout_budget.c -o "$tmp/timeout-budget"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/timeout-budget"
            clang -std=c11 tests/platform/posix_fd_inheritance.c runtime/soso/linux_host_syscall.c -o "$tmp/fd-inheritance"
            timeout 30 "$tmp/fd-inheritance"
            clang -std=c11 -pthread -g -fsanitize=address,undefined tests/platform/posix_dirs.c runtime/soso/linux_host_syscall.c -o "$tmp/posix-dirs"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/posix-dirs"
            clang -std=c11 -g -fsanitize=address,undefined -DSAL_TEST_SYSTEM_ERE \
                tests/platform/windows_regex.c runtime/windows/regex.c runtime/windows/ere/*.c -o "$tmp/portable-ere"
            ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1 "$tmp/portable-ere"
            clang tests/platform/capture_child.c -o "$tmp/capture child"
            cargo run "${LOCKED[@]}" --bin sal -- -o "$tmp/capture-test" build tests/platform/capture_stdout.sal
            timeout 30 "$tmp/capture-test" "$tmp/capture child"
        fi
        ;;
    std)        cargo run "${LOCKED[@]}" --bin sal -- test ;;
    standard)   cargo_test --test standard -- --test-threads=1 ;;
    selfhost)   selfhost_ir ;;
    selfhost-inst-1) selfhost_ir --exact "${INST_1[@]}" ;;
    selfhost-inst-2) selfhost_ir --exact "${INST_2[@]}" ;;
    selfhost-inst-3) selfhost_ir --exact "${INST_3[@]}" ;;
    selfhost-inst-4) selfhost_ir --exact "${INST_4[@]}" ;;
    selfhost-parity) selfhost_ir --exact "${PARITY[@]}" ;;
    selfhost-corpus)
        require_test selfhost_ir corpus_ir_matches_bootstrap_stage1_stage2
        selfhost_ir --exact corpus_ir_matches_bootstrap_stage1_stage2
        ;;
    selfhost-parity-[0-7])
        require_test selfhost_ir selfhost_ir_matches_bootstrap_on_parity_files
        SAL_SELFHOST_SHARD_INDEX="${1##*-}" SAL_SELFHOST_SHARD_COUNT="$SHARD_COUNT" \
            selfhost_ir --nocapture --exact selfhost_ir_matches_bootstrap_on_parity_files
        ;;
    selfhost-conformance-[0-7])
        require_test selfhost_ir "$CONFORMANCE"
        SAL_SELFHOST_SHARD_INDEX="${1##*-}" SAL_SELFHOST_SHARD_COUNT="$SHARD_COUNT" \
            selfhost_ir --nocapture --exact "$CONFORMANCE"
        ;;
    selfhost-rest)
        # Un test de ${INST} fuera de los grupos no correría en ningún job.
        grouped=$(printf '%s\n' "${INST_1[@]}" "${INST_2[@]}" "${INST_3[@]}" "${INST_4[@]}" | sort)
        listed=$(cargo_test --test selfhost_ir -- --list 2>/dev/null \
            | sed -n "s/^\(${INST}[a-z0-9_]*\): test\$/\1/p" | sort)
        if [[ "$listed" != "$grouped" ]]; then
            echo "selfhost_ir: los tests ${INST}* no coinciden con INST_1…INST_4:" >&2
            diff <(echo "$grouped") <(echo "$listed") >&2 || true
            exit 1
        fi
        skips=()
        for t in "${PARITY[@]}"; do skips+=(--skip "$t"); done
        skips+=(--skip "$CONFORMANCE")
        selfhost_ir --skip "$INST" "${skips[@]}"
        ;;
    rest)
        mapfile -t tests < <(rest_tests)
        cargo_test --lib --bins "${tests[@]}" -- --test-threads=1
        # `cargo test` también corre los doctests; --doc no se mezcla con otros targets.
        cargo_test --doc
        ;;
    *)
        echo "área desconocida: $1" >&2
        usage >&2
        exit 2
        ;;
esac
