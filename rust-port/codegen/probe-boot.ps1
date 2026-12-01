param(
    [Parameter(Mandatory = $true)]
    [string] $DolPath,
    [ValidateRange(1, 2147483647)]
    [int] $InstructionLimit = 1000000,
    [string[]] $Root = @(),
    [string] $FontDirectory,
    [string] $DiscPath
)

$ErrorActionPreference = 'Stop'
$dol = (Get-Item -LiteralPath $DolPath).FullName
$probeArgs = @()
if ($FontDirectory) { $probeArgs += '--fonts', (Resolve-Path -LiteralPath $FontDirectory).Path }
if ($DiscPath) { $probeArgs += '--disc', (Resolve-Path -LiteralPath $DiscPath).Path }
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$probeRoot = Join-Path $repo 'build/rust-boot-probe'
$work = Join-Path $probeRoot ([Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -Force | Out-Null
$generated = Join-Path $work 'generated.rs'
Write-Host "Local Rust boot probe: $work"

$codegen = Join-Path $PSScriptRoot 'Cargo.toml'
$codegenTarget = Join-Path $probeRoot 'codegen-target'
cargo run --offline --locked --manifest-path $codegen --target-dir $codegenTarget -- --dol-entry $dol $generated @Root
if ($LASTEXITCODE -ne 0) { throw "DOL translation failed ($LASTEXITCODE)." }

$manifest = Join-Path $work 'Cargo.toml'
@'
[package]
name = "wii-rust-boot-probe"
version = "0.0.0"
edition = "2024"

[[bin]]
name = "wii-rust-boot-probe"
path = "probe.rs"

[dependencies]
mp8-disc = { path = "../../../rust-port" }
'@ | Set-Content -LiteralPath $manifest -Encoding Ascii
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'probe.rs.txt') -Destination (Join-Path $work 'probe.rs')
cargo run --offline --manifest-path $manifest -- $dol $InstructionLimit @probeArgs
if ($LASTEXITCODE -ne 0) { throw "Boot probe failed ($LASTEXITCODE)." }
