param(
    [Parameter(Mandatory = $true)]
    [string] $DolPath,
    [ValidateRange(1, 2147483647)]
    [int] $InstructionLimit = 1000000,
    [string[]] $Root = @(),
    [string] $FontDirectory,
    [string] $DiscPath,
    [ValidatePattern('^(0x)?[0-9a-fA-F]{1,8}$')]
    [string] $StopAtPc,
    [ValidateRange(0, 32)]
    [int] $DiscoveryPasses = 0
)

$ErrorActionPreference = 'Stop'
$dol = (Get-Item -LiteralPath $DolPath).FullName
$probeArgs = @()
if ($FontDirectory) { $probeArgs += '--fonts', (Resolve-Path -LiteralPath $FontDirectory).Path }
if ($DiscPath) { $probeArgs += '--disc', (Resolve-Path -LiteralPath $DiscPath).Path }
if ($StopAtPc) { $probeArgs += '--stop-at-pc', $StopAtPc }
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$probeRoot = Join-Path $repo 'build/rust-boot-probe'
$work = Join-Path $probeRoot ([Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -Force | Out-Null
$generated = Join-Path $work 'generated.rs'
Write-Host "Local Rust boot probe: $work"

$codegen = Join-Path $PSScriptRoot 'Cargo.toml'
$codegenTarget = Join-Path $probeRoot 'codegen-target'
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
$roots = @($Root)
for ($pass = 0; $pass -le $DiscoveryPasses; $pass++) {
    cargo run --offline --locked --manifest-path $codegen --target-dir $codegenTarget -- --dol-entry $dol $generated @roots
    if ($LASTEXITCODE -ne 0) { throw "DOL translation failed ($LASTEXITCODE)." }

    $observed = Join-Path $work "indirect-target-$pass.txt"
    $argsForPass = @($probeArgs)
    if ($pass -lt $DiscoveryPasses) { $argsForPass += '--discovery-file', $observed }
    cargo run --offline --manifest-path $manifest -- $dol $InstructionLimit @argsForPass
    if ($LASTEXITCODE -ne 0) { throw "Boot probe failed ($LASTEXITCODE)." }
    if (!(Test-Path -LiteralPath $observed -PathType Leaf)) { break }

    $target = (Get-Content -LiteralPath $observed -Raw).Trim()
    if ($target -notmatch '^[0-9a-f]{8}$') { throw "Invalid observed indirect target." }
    if ($roots -contains $target) { break }
    $roots += $target
    Set-Content -LiteralPath (Join-Path $work 'roots.txt') -Value $roots -Encoding Ascii
    Write-Host "Retranslating with observed indirect target 0x$target."
}
