param(
    [Parameter(Mandatory = $true)]
    [string] $DolPath,
    [ValidateRange(1, 2147483647)]
    [int] $InstructionLimit = 1000000,
    [ValidateRange(1, 64)]
    [int] $PpcQuantum = 1,
    [string[]] $Root = @(),
    [System.Collections.IDictionary] $LinkedText,
    [ValidateNotNullOrEmpty()]
    [string] $LinkedTextFrom,
    [string] $FontDirectory,
    [string] $DspRomDirectory,
    [string] $DiscPath,
    [string[]] $BootArgument = @(),
    [string] $SaveDirectory,
    [string] $FrameDumpDirectory,
    [string] $LinkedTextDumpDirectory,
    [ValidateRange(1, 4)]
    [int[]] $VirtualRemoteSlot = @(),
    [ValidatePattern('^(0x)?[0-9a-fA-F]{1,8}$')]
    [string] $StopAtPc,
    [ValidatePattern('^(0x)?[0-9a-fA-F]{1,8}$')]
    [string[]] $WatchPc = @(),
    [ValidatePattern('^(0x)?[0-9a-fA-F]{1,8}$')]
    [string[]] $WatchWord = @(),
    [ValidateRange(1, 256)]
    [int] $TraceInstructions,
    [ValidateRange(0, 32)]
    [int] $DiscoveryPasses = 0,
    [switch] $DiscoverLinkedText,
    [switch] $ReuseBuild,
    [switch] $TranslateAllText,
    [switch] $SoftwareGx,
    [switch] $MeasureFrames,
    [switch] $InstructionClock,
    [ValidateRange(1, 64)]
    [int] $CyclesPerStep = 1,
    [switch] $ProfilePpc,
    [switch] $TraceDspDma,
    [switch] $Present,
    [switch] $PlayAudio,
    [switch] $CompileOnly,
    [ValidateScript({ $_ -eq 0 -or ($_ -ge 30 -and $_ -le 240) })]
    [int] $PresentationFps = 0
)

$ErrorActionPreference = 'Stop'
$dol = (Get-Item -LiteralPath $DolPath).FullName
function Read-LinkedTextSnapshot([string] $Path) {
    $capture = Get-Item -LiteralPath $Path
    if (!$capture.PSIsContainer) { throw 'Expected one REL snapshot directory.' }
    $files = @(Get-ChildItem -LiteralPath $capture.FullName -Force | Sort-Object -Property Name)
    if (!$files.Count) { throw 'The REL snapshot directory is empty.' }
    foreach ($section in $files) {
        if ($section.PSIsContainer -or $section.Name -cnotmatch '^module-(?<id>[0-9a-f]{8})-section-(?<index>0|[1-9][0-9]{0,2})-(?<address>[0-9a-f]{8})\.bin$') {
            throw "Unexpected REL snapshot entry '$($section.Name)'. Select the generated rel-* directory itself."
        }
        $address = $Matches.address
        if ($Matches.id -eq '00000000' -or [int]$Matches.index -ge 256 -or
            ([Convert]::ToUInt32($address, 16) -band 3) -or !$section.Length -or ($section.Length -band 3)) {
            throw "Invalid REL snapshot entry '$($section.Name)'."
        }
        [pscustomobject]@{ Address = $address; File = $section }
    }
}
function Get-LinkedTextKey([string] $Address, [string] $File) {
    $hex = [Convert]::ToUInt32(($Address -replace '^0x', ''), 16).ToString('x8')
    $hash = (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash
    "$hex/$hash"
}

$linkedArgs = @()
if ($LinkedTextFrom) {
    if ($PSBoundParameters.ContainsKey('LinkedText')) { throw 'Use either -LinkedTextFrom or -LinkedText.' }
    foreach ($section in (Read-LinkedTextSnapshot $LinkedTextFrom)) {
        $linkedArgs += '--section', $section.Address, $section.File.FullName
    }
} elseif ($LinkedText.Count) {
    foreach ($entry in $LinkedText.GetEnumerator()) {
        foreach ($path in @($entry.Value)) {
            $section = Get-Item -LiteralPath ([string] $path)
            if ($section.PSIsContainer) { throw 'A linked text snapshot must be a binary file.' }
            $linkedArgs += '--section', ([string] $entry.Key), $section.FullName
        }
    }
}
if ($DiscoverLinkedText -and !$PSBoundParameters.ContainsKey('DiscoveryPasses')) { $DiscoveryPasses = 2 }
$probeArgs = @()
if ($PpcQuantum -ne 1) { $probeArgs += '--ppc-quantum', $PpcQuantum.ToString() }
if ($FontDirectory) { $probeArgs += '--fonts', (Resolve-Path -LiteralPath $FontDirectory).Path }
if ($DspRomDirectory) {
    $directory = Get-Item -LiteralPath $DspRomDirectory
    if (!$directory.PSIsContainer) { throw 'The DSP ROM source must be a directory.' }
    $probeArgs += '--dsp-rom-directory', $directory.FullName
}
if ($DiscPath) { $probeArgs += '--disc', (Resolve-Path -LiteralPath $DiscPath).Path }
foreach ($argument in $BootArgument) { $probeArgs += '--boot-argument', $argument }
if ($SaveDirectory) { $probeArgs += '--save-directory', (Resolve-Path -LiteralPath $SaveDirectory).Path }
$frameDump = if ($FrameDumpDirectory) {
    $directory = Get-Item -LiteralPath $FrameDumpDirectory
    if (!$directory.PSIsContainer) { throw 'The frame dump destination must be a directory.' }
    $directory.FullName
}
foreach ($slot in $VirtualRemoteSlot) { $probeArgs += '--virtual-remote', $slot.ToString() }
if ($StopAtPc) { $probeArgs += '--stop-at-pc', $StopAtPc }
foreach ($address in $WatchPc) { $probeArgs += '--watch-pc', $address }
foreach ($address in $WatchWord) { $probeArgs += '--watch-word', $address }
if ($TraceInstructions) { $probeArgs += '--trace-instructions', $TraceInstructions.ToString() }
if ($SoftwareGx -or $Present) { $probeArgs += '--graphics', 'software' }
if ($MeasureFrames) { $probeArgs += '--timing', 'gx-capture' }
if ($InstructionClock -or $PSBoundParameters.ContainsKey('CyclesPerStep')) {
    $probeArgs += '--clock', "instruction:$CyclesPerStep"
}
if ($ProfilePpc) { $probeArgs += '--profile', 'ppc-pages' }
if ($TraceDspDma) { $probeArgs += '--dsp-dma-trace', 'transfers' }
if ($Present) {
    if ($env:OS -ne 'Windows_NT') { throw 'The Rust output window is available on Windows.' }
    $probeArgs += '--window-fps', $PresentationFps.ToString()
} elseif ($PresentationFps -ne 0) {
    throw '-PresentationFps requires -Present.'
}
if ($PlayAudio) {
    if ($env:OS -ne 'Windows_NT') { throw 'Rust audio playback through WASAPI requires Windows.' }
    $probeArgs += '--audio-output', 'wasapi'
}
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$probeRoot = Join-Path $repo 'build/rust-boot-probe'
$runId = [Guid]::NewGuid().ToString('N')
$linkedDump = if ($LinkedTextDumpDirectory) {
    $directory = Get-Item -LiteralPath $LinkedTextDumpDirectory
    if (!$directory.PSIsContainer) { throw 'The linked text dump destination must be a directory.' }
    $directory.FullName
}
$buildName = $runId
if ($ReuseBuild) {
    $baseBuildName = 'dol-' + (Get-FileHash -LiteralPath $dol -Algorithm SHA256).Hash.ToLowerInvariant()
    $buildName = $baseBuildName
    if ($TranslateAllText) { $buildName += '-all-text' }
    if ($linkedArgs.Count) { $buildName += '-linked-text' }
    if ($DiscoverLinkedText -and !$linkedArgs.Count) { $buildName += '-discover-linked' }
}
$work = Join-Path $probeRoot $buildName
New-Item -ItemType Directory -Path $work -Force | Out-Null
$lock = [IO.File]::Open((Join-Path $work 'build.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $generated = Join-Path $work 'generated.rs'
    Write-Host "Local Rust boot probe: $work"
    $linkedKeys = [Collections.Generic.HashSet[string]]::new()
    if ($DiscoverLinkedText) {
        if (!$linkedDump) {
            $linkedDump = Join-Path $work 'captures'
            New-Item -ItemType Directory -Path $linkedDump -Force | Out-Null
        }
        for ($i = 0; $i -lt $linkedArgs.Count; $i += 3) {
            $null = $linkedKeys.Add((Get-LinkedTextKey $linkedArgs[$i + 1] $linkedArgs[$i + 2]))
        }
    }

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
    if ($PlayAudio) {
        $manifestText += "`n" + 'wii-recomp-audio-output = { path = "../../../rust-port/audio-output" }'
    }
    $manifestText += "`n`n[features]`npresent = []`naudio-output = []`n`n[profile.dev]`ndebug = 0"
    if (!(Test-Path -LiteralPath $manifest) -or (Get-Content -LiteralPath $manifest -Raw).TrimEnd() -cne $manifestText.TrimEnd()) {
        Set-Content -LiteralPath $manifest -Value $manifestText -Encoding Ascii
    }
    $templates = @{ 'probe.rs.txt' = 'probe.rs' }
    if ($Present) { $templates['probe-window.rs.txt'] = 'probe_window.rs' }
    if ($PlayAudio) { $templates['probe-audio.rs.txt'] = 'probe_audio.rs' }
    foreach ($template in $templates.GetEnumerator()) {
        $source = Join-Path $PSScriptRoot $template.Key
        $local = Join-Path $work $template.Value
        if (!(Test-Path -LiteralPath $local) -or
            (Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $local).Hash) {
            Copy-Item -LiteralPath $source -Destination $local
        }
    }
    $cargoFeatures = @()
    $cargoToolchain = @()
    if ($Present) { $cargoFeatures += @('--features', 'present') }
    if ($PlayAudio) {
        $cargoFeatures += @('--features', 'audio-output')
        $cargoToolchain += '+stable-x86_64-pc-windows-msvc'
    }
    $rootFile = Join-Path $work 'roots.txt'
    $roots = @($Root)
    if ($ReuseBuild -and ($linkedArgs.Count -or $DiscoverLinkedText) -and !$TranslateAllText) {
        $baseWork = Join-Path $probeRoot $baseBuildName
        $baseRoots = Join-Path $baseWork 'roots.txt'
        $baseLockPath = Join-Path $baseWork 'build.lock'
        if ((Test-Path -LiteralPath $baseRoots -PathType Leaf) -and (Test-Path -LiteralPath $baseLockPath -PathType Leaf)) {
            $baseLock = $null
            try {
                $baseLock = [IO.File]::Open($baseLockPath, 'Open', 'Read', 'Read')
            } catch [IO.IOException] {
                Write-Warning 'The reusable DOL build is busy or unavailable. Linked translation will use the linked profile and any -Root addresses supplied.'
            }
            if ($baseLock) {
                try { $roots += Get-Content -LiteralPath $baseRoots }
                finally { $baseLock.Dispose() }
            }
        }
    }
    if ($ReuseBuild -and (Test-Path -LiteralPath $rootFile -PathType Leaf)) {
        $roots += Get-Content -LiteralPath $rootFile
    }
    $roots = @($roots | ForEach-Object { $_.Trim().ToLowerInvariant() })
    if (@($roots | Where-Object { $_ -notmatch '^(0x)?[0-9a-f]{1,8}$' }).Count -gt 0) {
        throw 'Invalid DOL root address in command line or reusable build.'
    }
    $roots = @($roots | ForEach-Object { [Convert]::ToUInt32(($_ -replace '^0x', ''), 16).ToString('x8') } | Sort-Object -Unique)
    for ($pass = 0; $pass -le $DiscoveryPasses; $pass++) {
        $translationMode = if ($TranslateAllText) {
            if ($linkedArgs.Count) { '--dol-all-text-linked-text' } else { '--dol-all-text' }
        } elseif ($linkedArgs.Count) {
            '--dol-linked-text'
        } else {
            '--dol-entry'
        }
        $outputPath = if ($ReuseBuild) { Join-Path $work 'candidate.rs' } else { $generated }
        cargo run --offline --locked --manifest-path $codegen --target-dir $codegenTarget -- $translationMode $dol $outputPath @roots @linkedArgs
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

        if ($CompileOnly) {
            cargo @cargoToolchain build --offline --manifest-path $manifest @cargoFeatures
            if ($LASTEXITCODE -ne 0) { throw "Boot probe compilation failed ($LASTEXITCODE)." }
            break
        }
        $observed = Join-Path $work "indirect-$runId-$pass.txt"
        $argsForPass = @($probeArgs)
        $capturePath = if ($linkedDump) { Join-Path $linkedDump "rel-$runId-$pass" }
        if ($capturePath) { $argsForPass += '--linked-text-dump', $capturePath }
        if ($pass -lt $DiscoveryPasses) {
            $argsForPass += '--discovery-file', $observed
            if ($DiscoverLinkedText) { $argsForPass += '--linked-discovery-file', $observed }
        }
        if ($frameDump) {
            $argsForPass += '--frame-bmp', (Join-Path $frameDump "wii-frame-$runId-$pass.bmp")
            $argsForPass += '--first-nonblack-bmp', (Join-Path $frameDump "wii-first-nonblack-$runId-$pass.bmp")
        }
        cargo @cargoToolchain run --offline --manifest-path $manifest @cargoFeatures -- $dol $InstructionLimit @argsForPass
        if ($LASTEXITCODE -ne 0) { throw "Boot probe failed ($LASTEXITCODE)." }
        if (!(Test-Path -LiteralPath $observed -PathType Leaf)) { break }

        $target = (Get-Content -LiteralPath $observed -Raw).Trim()
        if ($DiscoverLinkedText -and $target -cmatch '^linked (?<pc>[0-9a-f]{8})$') {
            $pc = [Convert]::ToUInt32($Matches.pc, 16)
            if ($pc -band 3) { throw 'The observed REL instruction address is unaligned.' }
            $snapshot = @(Read-LinkedTextSnapshot $capturePath)
            $hasTarget = $false
            $added = 0
            foreach ($section in $snapshot) {
                $start = [Convert]::ToUInt32($section.Address, 16)
                if ($pc -ge $start -and [uint64]$pc + 4 -le [uint64]$start + [uint64]$section.File.Length) {
                    $hasTarget = $true
                }
                if ($linkedKeys.Add((Get-LinkedTextKey $section.Address $section.File.FullName))) {
                    $linkedArgs += '--section', $section.Address, $section.File.FullName
                    $added++
                }
            }
            if (!$hasTarget) { throw 'The captured REL text does not contain the observed instruction.' }
            if (!$added) { break }
            Write-Host "Retranslating with $added new linked text section(s) for PC $($pc.ToString('x8'))."
            continue
        }
        if ($target -notmatch '^[0-9a-f]{8}$') { throw "Invalid observed indirect target." }
        if ($roots -contains $target) { break }
        $roots += $target
        Set-Content -LiteralPath $rootFile -Value $roots -Encoding Ascii
        Write-Host "Retranslating with observed indirect target 0x$target."
    }
} finally {
    $lock.Dispose()
}
