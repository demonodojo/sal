# SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
# Experimental native Windows gate. Run in an initialized MSVC/Windows SDK
# developer environment with Rust, LLVM clang and llvm-lib on PATH.
# This script is not a release workflow; it must pass on both native CPUs.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
# Explicitly check native exit codes: the language fixture returns 12.
$PSNativeCommandUseErrorActionPreference = $false

function Invoke-Checked {
    param([string]$Program, [string[]]$Arguments)
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program failed (exit $LASTEXITCODE)"
    }
}

function Assert-PeMachine {
    param([string]$Path, [int]$Machine)
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $reader = [System.IO.BinaryReader]::new($stream)
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'not an MZ executable' }
        $stream.Position = 0x3c
        $offset = $reader.ReadUInt32()
        if ($offset -gt ($stream.Length - 6)) { throw 'invalid PE header offset' }
        $stream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x4550) { throw 'not a PE executable' }
        if ($reader.ReadUInt16() -ne $Machine) { throw 'wrong PE architecture' }
    } finally {
        $stream.Dispose()
    }
}

if ($env:OS -ne 'Windows_NT') { throw 'requires a native Windows host' }
$rustHost = ((& rustc -vV | Select-String '^host: ').Line -replace '^host: ', '')
if ($LASTEXITCODE -ne 0) { throw 'rustc -vV failed' }
switch ($rustHost) {
    'x86_64-pc-windows-msvc' {
        $target = 'windows-x86-64'
        $machine = 0x8664
        if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
            throw 'requires an x86-64 native process'
        }
    }
    'aarch64-pc-windows-msvc' {
        $target = 'windows-arm64'
        $machine = 0xaa64
        if ($env:PROCESSOR_ARCHITECTURE -ne 'ARM64') {
            throw 'requires an ARM64 native process'
        }
    }
    default { throw "unsupported Rust host: $rustHost" }
}
# A 64-bit x64 process emulated on ARM64 is not a native x64 test.
if ($env:PROCESSOR_ARCHITEW6432 -and $env:PROCESSOR_ARCHITEW6432 -ne $env:PROCESSOR_ARCHITECTURE) {
    throw 'emulated process is not a native architecture gate'
}
$cc = if ($env:SAL_CC) { $env:SAL_CC } else { 'clang' }
$lib = if ($env:SAL_LIB) { $env:SAL_LIB } else { 'llvm-lib' }
Get-Command $cc, $lib, cargo -ErrorAction Stop | Out-Null
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$cargoTarget = Join-Path $repo 'target'
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('sal native smoke ' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
Push-Location $repo
try {
    Invoke-Checked cargo @('test', '--locked', '--target-dir', $cargoTarget, '--lib', 'target::tests')
    Invoke-Checked cargo @('test', '--locked', '--target-dir', $cargoTarget, '--lib', 'builtin_mapping_link_tests')
    Invoke-Checked cargo @('test', '--locked', '--target-dir', $cargoTarget, '--lib', 'rust_link::portability_tests')
    Invoke-Checked cargo @('test', '--locked', '--target-dir', $cargoTarget, '--lib', 'install::tests')
    Invoke-Checked cargo @('test', '--locked', '--target-dir', $cargoTarget, '--lib', 'packages::tests::install_does_not_replace_real_directory')
    Invoke-Checked cargo @('build', '--locked', '--target-dir', $cargoTarget, '--bin', 'sal', '--bin', 'standard')
    $sal = Join-Path $cargoTarget 'debug/sal.exe'
    Assert-PeMachine $sal $machine

    Push-Location $tmp
    try {
        # Older Clang drivers emit /DEFAULTLIB:libcmt even when compiling
        # with -fms-runtime-lib=dll. Select the matching dynamic CRT at link.
        $common = @("--target=$rustHost", '-D_WIN32_WINNT=0x0A00', '-fms-runtime-lib=dll',
            '-Xlinker', '/NODEFAULTLIB:libcmt', '-lmsvcrt', '-lucrt', '-lvcruntime')
        $libs = @('-lws2_32', '-lbcrypt', '-lshell32')
        $names = @('windows_fs', 'windows_process', 'windows_net', 'windows_fd',
                   'windows_syscall', 'windows_syscall_fs', 'windows_syscall_env',
                   'windows_syscall_process', 'windows_syscall_lock')
        foreach ($name in $names) {
            $source = Join-Path $repo "tests/platform/$name.c"
            $exe = Join-Path $tmp "$name.exe"
            $arguments = $common + @($source)
            if ($name.StartsWith('windows_syscall')) {
                $arguments += (Join-Path $repo 'runtime/windows/host_syscall.c')
            }
            $arguments += $libs + @('-o', $exe)
            Invoke-Checked $cc $arguments
            Assert-PeMachine $exe $machine
            Invoke-Checked $exe @()
        }
        $timeoutTest = Join-Path $tmp 'timeout_budget.exe'
        Invoke-Checked $cc ($common + @('-std=c11', (Join-Path $repo 'tests/platform/timeout_budget.c'), '-o', $timeoutTest))
        Assert-PeMachine $timeoutTest $machine
        Invoke-Checked $timeoutTest @()
        $allocTest = Join-Path $tmp 'alloc_size.exe'
        Invoke-Checked $cc ($common + @('-std=c11', (Join-Path $repo 'tests/platform/alloc_size.c'), '-o', $allocTest))
        Assert-PeMachine $allocTest $machine
        Invoke-Checked $allocTest @()
        $argvTest = Join-Path $tmp 'link_argv.exe'
        Invoke-Checked $cc ($common + @((Join-Path $repo 'tests/platform/link_argv.c'), '-o', $argvTest))
        Invoke-Checked $argvTest @()
        $regexTest = Join-Path $tmp 'windows_regex.exe'
        $regexSources = @('regex.c', 'ere/regcomp.c', 'ere/regexec.c', 'ere/regerror.c',
                          'ere/regfree.c', 'ere/regstrlcpy.c') | ForEach-Object {
            Join-Path $repo "runtime/windows/$_"
        }
        Invoke-Checked $cc ($common + @('-std=c11', (Join-Path $repo 'tests/platform/windows_regex.c')) +
                           $regexSources + @('-o', $regexTest))
        Invoke-Checked $regexTest @()

        @'
fn main() -> Int
    match "native"
        r"^nat" => 12
        _ => 1
'@ | Set-Content -Encoding ascii smoke.sal
        $ir = (& $sal --target $target emit llvm smoke.sal | Out-String)
        if ($LASTEXITCODE -ne 0 -or -not $ir.Contains("target triple = ""$rustHost""")) {
            throw 'wrong native LLVM triple'
        }
        if (-not $ir.Contains('define i32 @main(i32 ')) { throw 'wrong CRT entry signature' }
        Invoke-Checked $sal @('--target', $target, '-o', 'smoke', 'build', 'smoke.sal')
        $exe = Join-Path $tmp 'smoke.exe'
        Assert-PeMachine $exe $machine
        & $exe
        if ($LASTEXITCODE -ne 12) { throw 'native compiled program returned wrong result' }
        & $sal run smoke.sal
        if ($LASTEXITCODE -ne 12) { throw 'default native target returned wrong result' }

        @'
fn main() -> Int
    match "x"
        r"(" => 1
        _ => 0
'@ | Set-Content -Encoding ascii invalid.sal
        $diag = (& $sal check invalid.sal 2>&1 | Out-String)
        if ($LASTEXITCODE -eq 0 -or -not $diag.Contains('E_TYPE')) {
            throw 'invalid regex did not produce E_TYPE'
        }
        $captureChild = Join-Path $tmp 'capture child.exe'
        Invoke-Checked $cc ($common + @((Join-Path $repo 'tests/platform/capture_child.c'), '-o', $captureChild))
        $stage2 = Join-Path $tmp 'selfhost stage2.exe'
        Push-Location $repo
        try {
            $captureBoot = Join-Path $tmp 'capture-bootstrap.exe'
            $captureStage2 = Join-Path $tmp 'capture-stage2.exe'
            Invoke-Checked $sal @('--target', $target, '-o', $captureBoot, 'build', 'tests/platform/capture_stdout.sal')
            Invoke-Checked $captureBoot @($captureChild)
            Invoke-Checked $sal @('--target', $target, 'selfhost', '--out', $stage2)
            $previousRuntime = $env:SAL_RUNTIME
            try {
                $env:SAL_RUNTIME = Join-Path $repo 'runtime'
                Invoke-Checked $stage2 @('tests/platform/capture_stdout.sal', '-o', $captureStage2)
                Invoke-Checked $captureStage2 @($captureChild)
            } finally {
                $env:SAL_RUNTIME = $previousRuntime
            }
        } finally {
            Pop-Location
        }
        Assert-PeMachine $stage2 $machine
        # Explicit CRLF fixture independent of checkout line-ending settings.
        [IO.File]::WriteAllBytes((Join-Path $tmp 'crlf.sal'),
            [Text.Encoding]::ASCII.GetBytes("fn main() -> Int`r`n    if true`r`n        x = 12`r`n  `r`n        # comment`r`n        x`r`n    else`r`n        0`r`n"))
        Invoke-Checked $sal @('--target', $target, '-o', 'crlf-bootstrap.exe', 'build', 'crlf.sal')
        $oldRuntime = $env:SAL_RUNTIME
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            Invoke-Checked $stage2 @('crlf.sal', '-o', 'crlf-stage2.exe')
        } finally {
            $env:SAL_RUNTIME = $oldRuntime
        }
        foreach ($name in @('crlf-bootstrap.exe', 'crlf-stage2.exe')) {
            $bin = Join-Path $tmp $name
            Assert-PeMachine $bin $machine
            & $bin
            if ($LASTEXITCODE -ne 12) { throw 'CRLF layout regression' }
        }
        @'
fn main() -> Int
    12
'@ | Set-Content -Encoding ascii 'single file.sal'
        $oldRuntime = $env:SAL_RUNTIME
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            Invoke-Checked $stage2 @('single file.sal', '-o', 'single binary.exe')
        } finally {
            $env:SAL_RUNTIME = $oldRuntime
        }
        $single = Join-Path $tmp 'single binary.exe'
        Assert-PeMachine $single $machine
        & $single
        if ($LASTEXITCODE -ne 12) { throw 'selfhost single file returned wrong result' }
        @'
fn answer() -> Int
    12
'@ | Set-Content -Encoding ascii helper.sal
        @'
import helper
fn main() -> Int
    answer()
'@ | Set-Content -Encoding ascii graph.sal
        $oldRuntime = $env:SAL_RUNTIME
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            Invoke-Checked $stage2 @('graph.sal', '-o', 'graph binary.exe')
        } finally {
            $env:SAL_RUNTIME = $oldRuntime
        }
        $graph = Join-Path $tmp 'graph binary.exe'
        Assert-PeMachine $graph $machine
        & $graph
        if ($LASTEXITCODE -ne 12) { throw 'selfhost graph returned wrong result' }
        # A Windows CLI backslash path must search the source's sibling
        # directory first, even if a different helper exists in cwd.
        $nested = Join-Path $tmp 'nested path'
        New-Item -ItemType Directory -Path $nested | Out-Null
        @'
fn answer() -> Int
    23
'@ | Set-Content -Encoding ascii (Join-Path $nested 'helper.sal')
        @'
import helper
fn main() -> Int
    answer()
'@ | Set-Content -Encoding ascii (Join-Path $nested 'main.sal')
        $oldRuntime = $env:SAL_RUNTIME
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            foreach ($entry in @('nested path\main.sal', (Join-Path $nested 'main.sal'))) {
                $bootPath = Join-Path $tmp 'nested bootstrap.exe'
                $stagePath = Join-Path $tmp 'nested stage2.exe'
                Invoke-Checked $sal @('--target', $target, '-o', $bootPath, 'build', $entry)
                Invoke-Checked $stage2 @($entry, '-o', $stagePath)
                foreach ($bin in @($bootPath, $stagePath)) {
                    Assert-PeMachine $bin $machine
                    & $bin
                    if ($LASTEXITCODE -ne 23) { throw 'source-relative import selected wrong helper' }
                }
            }
        } finally {
            $env:SAL_RUNTIME = $oldRuntime
        }
        # Mapping must retain its qualified standard identity on both
        # compilers even when the entry path contains native separators.
        $mappingDir = Join-Path $tmp 'std\collections'
        New-Item -ItemType Directory -Force -Path $mappingDir | Out-Null
        Copy-Item -LiteralPath (Join-Path $repo 'std/collections/mapping.sal') -Destination $mappingDir
        @'
import "../std/collections/mapping.sal"
fn contains_name[M: Mapping[String, Int]](names: &M, name: &String) -> Bool
    names.has(name)
fn main() -> Int ! alloc
    let names: Dict[String, Int] = {hello: 1}
    if contains_name(&names, &"hello") && !contains_name(&names, &"absent")
        23
    else
        1
'@ | Set-Content -Encoding ascii (Join-Path $nested 'mapping.sal')
        $oldRuntime = $env:SAL_RUNTIME
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            $entry = Join-Path $nested 'mapping.sal'
            $mappingBoot = Join-Path $tmp 'mapping-bootstrap.exe'
            $mappingStage = Join-Path $tmp 'mapping-stage2.exe'
            Invoke-Checked $sal @('--target', $target, '-o', $mappingBoot, 'build', $entry)
            Invoke-Checked $stage2 @($entry, '-o', $mappingStage)
            foreach ($bin in @($mappingBoot, $mappingStage)) {
                Assert-PeMachine $bin $machine
                & $bin
                if ($LASTEXITCODE -ne 23) { throw 'standard Mapping identity regression' }
            }
        } finally {
            $env:SAL_RUNTIME = $oldRuntime
        }
        Invoke-Checked (Join-Path $cargoTarget 'debug/standard.exe') @('check', 'graph.sal')
        $ffi = Join-Path $tmp 'ffi project'
        Copy-Item -LiteralPath (Join-Path $repo 'tests/platform/ffi-space') -Destination $ffi -Recurse
        # Do not depend on checkout's core.autocrlf: exercise explicit CRLF
        # and legal TOML whitespace around the [rust] header and crate key.
        $manifestPath = Join-Path $ffi 'Sal.toml'
        $manifest = [System.IO.File]::ReadAllText($manifestPath).Replace("`r`n", "`n")
        $manifest = $manifest.Replace('[rust]', "`t[rust] `t").Replace('native =', "`tnative`t =")
        [System.IO.File]::WriteAllText($manifestPath, $manifest.Replace("`n", "`r`n"), [System.Text.UTF8Encoding]::new($false))
        $oldRuntime = $env:SAL_RUNTIME
        Push-Location $ffi
        try {
            $env:SAL_RUNTIME = Join-Path $repo 'runtime'
            # First validate both compilers against real Cargo. Cargo may
            # replay native-static-libs diagnostics even for fresh units;
            # never require artificial metadata to survive a real note.
            $nativeSidecar = $null
            $baseline = $null
            $bootFfi = Join-Path $tmp 'ffi bootstrap.exe'
            $selfFfi = Join-Path $tmp 'ffi selfhost.exe'
            foreach ($source in @('main.sal', 'graph.sal')) {
                Invoke-Checked $sal @('--target', $target, '-o', $bootFfi, 'build', $source)
                Assert-PeMachine $bootFfi $machine
                & $bootFfi
                if ($LASTEXITCODE -ne 12) { throw 'bootstrap Rust FFI returned wrong result' }
                if ($null -eq $nativeSidecar) {
                    $notes = @(Get-ChildItem -LiteralPath 'target/sal-rust' -Filter '*.native' -File -Recurse)
                    if ($notes.Count -ne 1) { throw 'expected one Rust FFI native sidecar' }
                    $nativeSidecar = $notes[0].FullName
                    $baseline = (Get-Content -LiteralPath $nativeSidecar -Raw).Trim()
                    if (-not $baseline) { throw 'empty Rust FFI native metadata' }
                } elseif ((Get-Content -LiteralPath $nativeSidecar -Raw).Trim() -cne $baseline) {
                    throw 'bootstrap changed real native link metadata'
                }
                Invoke-Checked $stage2 @($source, '-o', $selfFfi)
                Assert-PeMachine $selfFfi $machine
                & $selfFfi
                if ($LASTEXITCODE -ne 12) { throw 'selfhost Rust FFI returned wrong result' }
                if ((Get-Content -LiteralPath $nativeSidecar -Raw).Trim() -cne $baseline) {
                    throw 'selfhost changed real native link metadata'
                }
            }

            # Deterministically exercise both Cargo responses with the real
            # archive. The fixture supplies only compiler-artifact JSON and
            # optional stderr; SAL still performs the real PE link and run.
            $cargoFixture = Join-Path $tmp 'cargo cache fixture.exe'
            Invoke-Checked $cc ($common + @('-std=c11', (Join-Path $repo 'tests/platform/cargo_cache_fixture.c'), '-o', $cargoFixture))
            Assert-PeMachine $cargoFixture $machine
            $archive = [System.IO.Path]::ChangeExtension($nativeSidecar, '.lib')
            $copy = Join-Path $tmp 'native copy, fixture.lib'
            Copy-Item -LiteralPath $archive -Destination $copy
            $cachedNote = $baseline + ' "' + $copy + '" kernel32.lib kernel32.lib'
            $missing = Join-Path $tmp 'native missing, fixture.lib'
            $oldCargo = $env:CARGO
            $oldArtifact = $env:SAL_TEST_CARGO_ARTIFACT_JSON
            $oldNote = $env:SAL_TEST_CARGO_NOTE
            try {
                $env:CARGO = $cargoFixture
                $env:SAL_TEST_CARGO_ARTIFACT_JSON = (@{
                    reason = 'compiler-artifact'; filenames = @($archive); fresh = $true
                } | ConvertTo-Json -Compress -EscapeHandling EscapeNonAscii)
                foreach ($compiler in @($sal, $stage2)) {
                    $isBootstrap = $compiler -eq $sal
                    $out = if ($isBootstrap) { $bootFfi } else { $selfFfi }
                    $env:SAL_TEST_CARGO_NOTE = $null
                    [System.IO.File]::WriteAllText($nativeSidecar, $cachedNote)
                    foreach ($source in @('main.sal', 'graph.sal')) {
                        $arguments = if ($isBootstrap) {
                            @('--target', $target, '-o', $out, 'build', $source)
                        } else {
                            @($source, '-o', $out)
                        }
                        Invoke-Checked $compiler $arguments
                        Assert-PeMachine $out $machine
                        & $out
                        if ($LASTEXITCODE -ne 12) { throw 'cached Rust FFI returned wrong result' }
                        if ((Get-Content -LiteralPath $nativeSidecar -Raw).Trim() -cne $cachedNote) {
                            throw 'compiler did not preserve native metadata when Cargo emitted no note'
                        }
                    }

                    # A missing quoted archive must fail at the linker: this
                    # proves the additional cached path was actually used.
                    $invalidNote = $baseline + ' "' + $missing + '" kernel32.lib kernel32.lib'
                    [System.IO.File]::WriteAllText($nativeSidecar, $invalidNote)
                    $diag = (& $compiler @arguments 2>&1 | Out-String)
                    if ($LASTEXITCODE -eq 0 -or $diag -notmatch [regex]::Escape('native missing, fixture.lib')) {
                        throw "cached missing archive was not diagnosed by linker: $diag"
                    }
                    if ((Get-Content -LiteralPath $nativeSidecar -Raw).Trim() -cne $invalidNote) {
                        throw 'failed link unexpectedly changed native metadata'
                    }

                    # A real/replayed note is authoritative over a stale
                    # sidecar; refreshing must make the next link succeed.
                    $env:SAL_TEST_CARGO_NOTE = $baseline
                    Invoke-Checked $compiler $arguments
                    Assert-PeMachine $out $machine
                    & $out
                    if ($LASTEXITCODE -ne 12) { throw 'refreshed Rust FFI returned wrong result' }
                    if ((Get-Content -LiteralPath $nativeSidecar -Raw).Trim() -cne $baseline) {
                        throw 'compiler did not refresh native metadata from Cargo note'
                    }
                }
            } finally {
                $env:CARGO = $oldCargo
                $env:SAL_TEST_CARGO_ARTIFACT_JSON = $oldArtifact
                $env:SAL_TEST_CARGO_NOTE = $oldNote
            }
        } finally {
            Pop-Location
            $env:SAL_RUNTIME = $oldRuntime
        }
        Invoke-Checked python @((Join-Path $repo 'scripts/test-native-ownership.py'), $sal, $stage2)
        Write-Host "Native Windows bootstrap, runtime, selfhost, Rust FFI and Standard smoke gate passed ($target)"
    } finally {
        Pop-Location
    }
} finally {
    Pop-Location
    Remove-Item -LiteralPath $tmp -Recurse -Force
}
