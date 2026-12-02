param(
    [Parameter(Mandatory = $true)]
    [string] $DolPath,
    [ValidateRange(1, 2147483647)]
    [int] $InstructionLimit = 1000000,
    [string[]] $Root = @(),
    [string] $FontDirectory,
    [string] $DiscPath,
    [string] $SaveDirectory,
    [ValidateRange(1, 4)]
    [int[]] $VirtualRemoteSlot = @(),
    [ValidatePattern('^(0x)?[0-9a-fA-F]{1,8}$')]
    [string] $StopAtPc,
    [ValidateRange(1, 256)]
    [int] $TraceInstructions,
    [ValidateRange(0, 32)]
    [int] $DiscoveryPasses = 0,
    [switch] $ReuseBuild,
    [switch] $SoftwareGx,
    [switch] $MeasureFrames,
    [switch] $Present,
    [ValidateScript({ $_ -eq 0 -or ($_ -ge 30 -and $_ -le 240) })]
    [int] $PresentationFps = 0
)

$ErrorActionPreference = 'Stop'
$dol = (Get-Item -LiteralPath $DolPath).FullName
$probeArgs = @()
if ($FontDirectory) { $probeArgs += '--fonts', (Resolve-Path -LiteralPath $FontDirectory).Path }
if ($DiscPath) { $probeArgs += '--disc', (Resolve-Path -LiteralPath $DiscPath).Path }
if ($SaveDirectory) { $probeArgs += '--save-directory', (Resolve-Path -LiteralPath $SaveDirectory).Path }
foreach ($slot in $VirtualRemoteSlot) { $probeArgs += '--virtual-remote', $slot.ToString() }
if ($StopAtPc) { $probeArgs += '--stop-at-pc', $StopAtPc }
if ($TraceInstructions) { $probeArgs += '--trace-instructions', $TraceInstructions.ToString() }
if ($SoftwareGx -or $Present) { $probeArgs += '--graphics', 'software' }
if ($MeasureFrames) { $probeArgs += '--timing', 'gx-capture' }
if ($Present) {
    if ($env:OS -ne 'Windows_NT') { throw 'The Rust output window is available on Windows.' }
    $probeArgs += '--window-fps', $PresentationFps.ToString()
} elseif ($PresentationFps -ne 0) {
    throw '-PresentationFps requires -Present.'
}
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$probeRoot = Join-Path $repo 'build/rust-boot-probe'
$runId = [Guid]::NewGuid().ToString('N')
$buildName = $runId
if ($ReuseBuild) {
    $buildName = 'dol-' + (Get-FileHash -LiteralPath $dol -Algorithm SHA256).Hash.ToLowerInvariant()
}
$work = Join-Path $probeRoot $buildName
New-Item -ItemType Directory -Path $work -Force | Out-Null
$lock = [IO.File]::Open((Join-Path $work 'build.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $generated = Join-Path $work 'generated.rs'
    Write-Host "Local Rust boot probe: $work"

    $codegen = Join-Path $PSScriptRoot 'Cargo.toml'
    $codegenTarget = Join-Path $probeRoot 'codegen-target'
    $manifest = Join-Path $work 'Cargo.toml'
    $manifestText = @'
[package]
name = "wii-rust-boot-probe"
version = "0.0.0"
edition = "2024"

[[bin]]
name = "wii-rust-boot-probe"
path = "probe.rs"

[dependencies]
mp8-disc = { path = "../../../rust-port" }
'@
    if ($Present) {
        $manifestText += "`n" + 'mp8-graphics-output = { path = "../../../rust-port/graphics-output" }'
    }
    $manifestText += "`n`n[features]`npresent = []"
    if (!(Test-Path -LiteralPath $manifest) -or (Get-Content -LiteralPath $manifest -Raw).TrimEnd() -cne $manifestText.TrimEnd()) {
        Set-Content -LiteralPath $manifest -Value $manifestText -Encoding Ascii
    }
    $sourceProbe = Join-Path $PSScriptRoot 'probe.rs.txt'
    $localProbe = Join-Path $work 'probe.rs'
    if (!(Test-Path -LiteralPath $localProbe) -or
        (Get-FileHash -LiteralPath $sourceProbe).Hash -ne (Get-FileHash -LiteralPath $localProbe).Hash) {
        Copy-Item -LiteralPath $sourceProbe -Destination $localProbe
    }
    if ($Present) {
        $sourceWindow = Join-Path $PSScriptRoot 'probe-window.rs.txt'
        $localWindow = Join-Path $work 'probe_window.rs'
        if (!(Test-Path -LiteralPath $localWindow) -or
            (Get-FileHash -LiteralPath $sourceWindow).Hash -ne (Get-FileHash -LiteralPath $localWindow).Hash) {
            Copy-Item -LiteralPath $sourceWindow -Destination $localWindow
        }
    }
    $rootFile = Join-Path $work 'roots.txt'
    $roots = @($Root)
    if ($ReuseBuild -and (Test-Path -LiteralPath $rootFile -PathType Leaf)) {
        $roots += Get-Content -LiteralPath $rootFile
    }
    $roots = @($roots | ForEach-Object { $_.Trim().ToLowerInvariant() })
    if (@($roots | Where-Object { $_ -notmatch '^(0x)?[0-9a-f]{1,8}$' }).Count -gt 0) {
        throw 'Invalid DOL root address in command line or reusable build.'
    }
    $roots = @($roots | ForEach-Object { [Convert]::ToUInt32(($_ -replace '^0x', ''), 16).ToString('x8') } | Sort-Object -Unique)
    for ($pass = 0; $pass -le $DiscoveryPasses; $pass++) {
        $outputPath = if ($ReuseBuild) { Join-Path $work 'candidate.rs' } else { $generated }
        cargo run --offline --locked --manifest-path $codegen --target-dir $codegenTarget -- --dol-entry $dol $outputPath @roots
        if ($LASTEXITCODE -ne 0) { throw "DOL translation failed ($LASTEXITCODE)." }
        if ($ReuseBuild) {
            if ((Test-Path -LiteralPath $generated) -and
                (Get-FileHash -LiteralPath $generated).Hash -eq (Get-FileHash -LiteralPath $outputPath).Hash) {
                Remove-Item -LiteralPath $outputPath
            } else {
                Move-Item -LiteralPath $outputPath -Destination $generated -Force
            }
            if ($roots.Length -gt 0) {
                [IO.File]::WriteAllLines($rootFile, [string[]]$roots)
            }
        }

        $observed = Join-Path $work "indirect-$runId-$pass.txt"
        $argsForPass = @($probeArgs)
        if ($pass -lt $DiscoveryPasses) { $argsForPass += '--discovery-file', $observed }
        $cargoFeatures = @()
        if ($Present) { $cargoFeatures = @('--features', 'present') }
        cargo run --offline --manifest-path $manifest @cargoFeatures -- $dol $InstructionLimit @argsForPass
        if ($LASTEXITCODE -ne 0) { throw "Boot probe failed ($LASTEXITCODE)." }
        if (!(Test-Path -LiteralPath $observed -PathType Leaf)) { break }

        $target = (Get-Content -LiteralPath $observed -Raw).Trim()
        if ($target -notmatch '^[0-9a-f]{8}$') { throw "Invalid observed indirect target." }
        if ($roots -contains $target) { break }
        $roots += $target
        Set-Content -LiteralPath $rootFile -Value $roots -Encoding Ascii
        Write-Host "Retranslating with observed indirect target 0x$target."
    }
} finally {
    $lock.Dispose()
}
