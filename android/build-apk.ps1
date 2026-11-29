#requires -Version 7.2
[CmdletBinding()]
param(
    [string]$Sdk = $(if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }),
    [string]$Ndk = $env:ANDROID_NDK_HOME,
    [string]$Jdk = $env:JAVA_HOME,
    [string]$BuildTools = '32.0.0',
    [int]$Platform = 33,
    [ValidateSet('arm64-v8a', 'x86_64')][string]$Abi = 'arm64-v8a'
)

$ErrorActionPreference = 'Stop'
if (!$Sdk) { $Sdk = Join-Path $env:LOCALAPPDATA 'Android/Sdk' }
if (!$Ndk) { $Ndk = Join-Path $Sdk 'ndk/28.2.13676358' }

function Invoke-BuildTool([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program exited with code $LASTEXITCODE" }
}

$root = Split-Path -Parent $PSScriptRoot
$target = if ($Abi -eq 'arm64-v8a') { 'aarch64-linux-android' } else { 'x86_64-linux-android' }
$platformJar = Join-Path $Sdk "platforms/android-$Platform/android.jar"
$tools = Join-Path $Sdk "build-tools/$BuildTools"
$clang = Join-Path $Ndk 'toolchains/llvm/prebuilt/windows-x86_64/bin/clang.exe'

foreach ($path in @($platformJar, $clang, "$tools/aapt2.exe", "$tools/lib/d8.jar", "$tools/zipalign.exe", "$tools/lib/apksigner.jar")) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing Android build tool: $path" }
}
if (!$Jdk -or !(Test-Path -LiteralPath "$Jdk/bin/javac.exe")) { throw 'Set JAVA_HOME or pass -Jdk pointing to JDK 17 or newer.' }
$previousTarget = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = Join-Path $root 'target/android-cargo'
$build = Join-Path $root "target/android/$Abi"
$key = Join-Path $root 'target/android/development.p12'
$apk = Join-Path $build 'n120-emulator.apk'
$stage = Join-Path $build ([guid]::NewGuid().ToString('N'))
$classes = Join-Path $stage 'classes'
$dex = Join-Path $stage 'dex'
$assets = Join-Path $stage 'assets'
$libs = Join-Path $stage "lib/$Abi"
$manifest = Join-Path $PSScriptRoot 'AndroidManifest.xml'

Push-Location -LiteralPath $root
try {
    New-Item -ItemType Directory -Force $classes, $dex, $assets, $libs | Out-Null
    Invoke-BuildTool 'cargo' @('build', '--locked', '-p', 'n120-android', '--profile', 'android', '--target', $target)
    $archive = Join-Path $env:CARGO_TARGET_DIR "$target/android/libn120_android.a"
    $bridge = Join-Path $stage 'bridge.o'
    Invoke-BuildTool $clang @("--target=${target}26", '-O2', '-fPIC', '-fvisibility=hidden',
        '-Wall', '-Wextra', '-Wno-unused-parameter', '-Werror', '-c', "$PSScriptRoot/bridge.c", '-o', $bridge)
    Invoke-BuildTool $clang @("--target=${target}26", '-shared',
        '-Wl,--exclude-libs,ALL', '-Wl,--gc-sections', '-Wl,--no-undefined', '-Wl,--strip-all',
        '-Wl,-z,max-page-size=16384', $bridge, $archive,
        '-llog', '-ldl', '-lm', '-o', "$libs/libn120.so")

    $sources = @(Get-ChildItem -LiteralPath "$PSScriptRoot/java/org/n120/rustemulator" -Filter '*.java' |
        ForEach-Object FullName)
    Invoke-BuildTool "$Jdk/bin/javac.exe" (@('--release', '8', '-Xlint:-options', '-encoding', 'UTF-8',
        '-classpath', $platformJar, '-d', $classes) + $sources)
    $bytecode = @(Get-ChildItem -LiteralPath $classes -Recurse -Filter '*.class' | ForEach-Object FullName)
    Invoke-BuildTool "$Jdk/bin/java.exe" (@('-cp', "$tools/lib/d8.jar", 'com.android.tools.r8.D8',
        '--release', '--lib', $platformJar, '--min-api', '26', '--output', $dex) + $bytecode)

    Copy-Item -LiteralPath "$root/numworks/assets/calculator.png" -Destination $assets
    $unsigned = Join-Path $stage 'unsigned.apk'
    $aligned = Join-Path $stage 'aligned.apk'
    Invoke-BuildTool "$tools/aapt2.exe" @('link', '-I', $platformJar, '--manifest', $manifest, '-A', $assets, '-o', $unsigned)
    Invoke-BuildTool "$Jdk/bin/jar.exe" @('uf', $unsigned, '-C', $dex, 'classes.dex', '-C', $stage, "lib/$Abi/libn120.so")
    Invoke-BuildTool "$tools/zipalign.exe" @('-f', '4', $unsigned, $aligned)

    if (!(Test-Path -LiteralPath $key)) {
        Invoke-BuildTool "$Jdk/bin/keytool.exe" @('-genkeypair', '-keystore', $key, '-storetype', 'PKCS12',
            '-storepass', 'android', '-alias', 'n120-development', '-keyalg', 'RSA',
            '-keysize', '2048', '-validity', '10000', '-dname', 'CN=N120 Development')
    }
    $signed = Join-Path $stage 'signed.apk'
    Invoke-BuildTool "$Jdk/bin/java.exe" @('-jar', "$tools/lib/apksigner.jar", 'sign', '--ks', $key, '--ks-pass', 'pass:android',
        '--ks-key-alias', 'n120-development', '--v4-signing-enabled', 'false', '--out', $signed, $aligned)
    Invoke-BuildTool "$Jdk/bin/java.exe" @('-jar', "$tools/lib/apksigner.jar", 'verify', $signed)
    Copy-Item -LiteralPath $signed -Destination $apk -Force
    Write-Output $apk
} finally {
    Pop-Location
    $env:CARGO_TARGET_DIR = $previousTarget
    # The per-build staging directory is a direct child of the workspace build output.
    if ((Test-Path -LiteralPath $stage) -and
        (Resolve-Path -LiteralPath $stage).Path.StartsWith("$build\", [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
}
