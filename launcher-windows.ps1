$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[Windows.Forms.Application]::EnableVisualStyles()

$root = $PSScriptRoot
$game = Get-Content -LiteralPath "$root\game.json" -Raw | ConvertFrom-Json
$settingsPath = Join-Path $root 'settings.json'
$settings = if (Test-Path -LiteralPath $settingsPath) {
  Get-Content -LiteralPath $settingsPath -Raw | ConvertFrom-Json
} else {
  [pscustomobject]@{}
}
$outputLog = Join-Path $root 'build\launcher-setup.log'
$errorLog = Join-Path $root 'build\launcher-setup.err'
$controllers = Join-Path $root 'play\controllers.ini'
$scales = @('1', '3/2', '2', '5/2', '3', '4')
$pointers = @('configured', 'mouse', 'gyro', 'stick')
$state = @{ process = $null; building = $false }

$night = [Drawing.Color]::FromArgb(14, 15, 29)
$navColor = [Drawing.Color]::FromArgb(22, 23, 40)
$panelColor = [Drawing.Color]::FromArgb(30, 31, 52)
$accent = [Drawing.Color]::FromArgb(255, 205, 106)
$white = [Drawing.Color]::FromArgb(246, 242, 255)
$muted = [Drawing.Color]::FromArgb(177, 174, 201)
$form = New-Object Windows.Forms.Form
$form.Text = 'Mario Party 8 | PC'
$form.ClientSize = [Drawing.Size]::new(984, 610)
$form.FormBorderStyle = 'FixedDialog'
$form.MaximizeBox = $false
$form.StartPosition = 'CenterScreen'
$form.AutoScaleMode = 'Dpi'
$form.BackColor = $night
$form.ForeColor = $white
$form.Font = [Drawing.Font]::new('Segoe UI', 10)

function Add-Panel($parent, $x, $y, $width, $height, $color) {
  $panel = New-Object Windows.Forms.Panel
  $panel.BackColor = $color
  $panel.SetBounds($x, $y, $width, $height)
  $parent.Controls.Add($panel)
  return $panel
}

function Add-Label($parent, $text, $x, $y, $width, $height, $size = 11) {
  $label = New-Object Windows.Forms.Label
  $label.Text = $text
  $label.Font = [Drawing.Font]::new('Bahnschrift', $size)
  $label.BackColor = [Drawing.Color]::Transparent
  $label.SetBounds($x, $y, $width, $height)
  $parent.Controls.Add($label)
  return $label
}

function Add-Button($parent, $text, $x, $y, $width, $height = 43) {
  $button = New-Object Windows.Forms.Button
  $button.Text = $text
  $button.BackColor = $panelColor
  $button.ForeColor = $white
  $button.FlatStyle = 'Flat'
  $button.FlatAppearance.BorderSize = 0
  $button.FlatAppearance.MouseOverBackColor = [Drawing.Color]::FromArgb(56, 49, 82)
  $button.Cursor = [Windows.Forms.Cursors]::Hand
  $button.SetBounds($x, $y, $width, $height)
  $parent.Controls.Add($button)
  return $button
}

function Add-Choice($parent, $items, $x, $y, $width) {
  $choice = New-Object Windows.Forms.ComboBox
  $choice.DropDownStyle = 'DropDownList'
  $choice.BackColor = $panelColor
  $choice.ForeColor = $white
  $choice.FlatStyle = 'Flat'
  $choice.SetBounds($x, $y, $width, 30)
  $choice.Items.AddRange($items)
  $parent.Controls.Add($choice)
  return $choice
}

$sidebar = Add-Panel $form 0 0 194 610 $navColor
[void](Add-Label $sidebar 'MARIO PARTY 8' 21 29 168 31 16)
(Add-Label $sidebar 'Windows native build' 21 63 168 25 10).ForeColor = $muted
(Add-Label $sidebar 'PAL REV 1 / RM8P01' 21 562 168 26 9).ForeColor = $muted

$pages = [ordered]@{}
$navigation = [ordered]@{}
$navIcons = @{ 'Play' = 0x25B6; 'Game files' = 0x25C9; 'Display' = 0x25A3; 'Controls' = 0x229E }
$tabY = 126
foreach ($name in 'Play', 'Game files', 'Display', 'Controls') {
  $pages[$name] = Add-Panel $form 194 0 790 610 $night
  $pages[$name].Visible = $false
  $button = Add-Button $sidebar ("{0}  {1}" -f [char]$navIcons[$name], $name) 14 $tabY 166
  $button.AccessibleName = $name
  $button.TextAlign = 'MiddleLeft'
  $button.Padding = [Windows.Forms.Padding]::new(12, 0, 0, 0)
  $button.Tag = $name
  $button.Add_Click({ param($sender, $eventArgs) Show-Page $sender.Tag })
  $navigation[$name] = $button
  $tabY += 49
}
$activeBar = Add-Panel $sidebar 14 135 3 25 $accent
$activeBar.BringToFront()

function Show-Page($name) {
  foreach ($section in $pages.Keys) {
    $active = $section -eq $name
    $pages[$section].Visible = $active
    $navigation[$section].BackColor = if ($active) { $panelColor } else { $navColor }
    $navigation[$section].ForeColor = if ($active) { $accent } else { $white }
  }
  $activeBar.Top = $navigation[$name].Top + 9
  $form.AcceptButton = if ($name -eq 'Play') { $playButton } else { $null }
}

$overview = $pages['Play']
$hero = Add-Panel $overview 0 0 790 311 $panelColor
$artPath = Join-Path $root 'assets\pacific-pier.jpg'
if (Test-Path -LiteralPath $artPath) {
  $sourceArt = [Drawing.Image]::FromFile($artPath)
  $banner = [Drawing.Bitmap]::new($hero.Width, $hero.Height)
  $canvas = [Drawing.Graphics]::FromImage($banner)
  try {
    $canvas.InterpolationMode = 'HighQualityBicubic'
    $scaledHeight = [int]($sourceArt.Height * $hero.Width / $sourceArt.Width)
    $canvas.Clear($night)
    $canvas.DrawImage($sourceArt, 174, 0, $hero.Width, $scaledHeight)
    $fade = [Drawing.Drawing2D.LinearGradientBrush]::new(
      [Drawing.Rectangle]::new(0, 0, $hero.Width, $hero.Height),
      $night, [Drawing.Color]::FromArgb(0, $night), 0.0
    )
    try {
      $blend = [Drawing.Drawing2D.ColorBlend]::new()
      $transparent = [Drawing.Color]::FromArgb(0, $night)
      $blend.Colors = @($night, $night, $transparent, $transparent)
      $blend.Positions = @(0.0, 0.25, 0.69, 1.0)
      $fade.InterpolationColors = $blend
      $canvas.FillRectangle($fade, 0, 0, $hero.Width, $hero.Height)
    } finally { $fade.Dispose() }
    $hero.BackgroundImage = $banner
  } finally {
    $canvas.Dispose()
    $sourceArt.Dispose()
  }
  $hero.BackgroundImageLayout = 'Stretch'
}
$title = Add-Label $hero "Mario`r`nParty 8" 30 55 452 171 51
$title.Font = [Drawing.Font]::new('Bahnschrift', 51, [Drawing.FontStyle]::Bold)
(Add-Label $hero 'Native Windows edition' 37 238 370 31 14).ForeColor = $muted

$playButton = Add-Button $overview ("{0}  PLAY" -f [char]0x25B6) 33 340 246 58
$playButton.AccessibleName = 'Play'
$playButton.BackColor = $accent
$playButton.ForeColor = $night
$playButton.FlatAppearance.MouseOverBackColor = [Drawing.Color]::FromArgb(255, 224, 162)
$playButton.Font = [Drawing.Font]::new('Bahnschrift', 17, [Drawing.FontStyle]::Bold)
$status = Add-Label $overview '' 302 354 449 42 11
$status.ForeColor = $muted
$gameCard = Add-Button $overview "Game files`r`nPAL Rev 1" 33 444 227 87
$displayCard = Add-Button $overview 'Display' 280 444 227 87
$controlsCard = Add-Button $overview 'Controls' 527 444 228 87
foreach ($shortcut in $gameCard, $displayCard, $controlsCard) {
  $shortcut.TextAlign = 'MiddleLeft'
  $shortcut.Padding = [Windows.Forms.Padding]::new(15, 0, 0, 0)
  $shortcut.Font = [Drawing.Font]::new('Bahnschrift', 11)
  $shortcut.FlatAppearance.BorderSize = 1
  $shortcut.FlatAppearance.BorderColor = [Drawing.Color]::FromArgb(54, 52, 80)
}
$gameCard.Add_Click({ Show-Page 'Game files' })
$displayCard.Add_Click({ Show-Page 'Display' })
$controlsCard.Add_Click({ Show-Page 'Controls' })

$gamePage = $pages['Game files']
[void](Add-Label $gamePage 'Game files' 36 42 713 56 29)
$discStatus = Add-Label $gamePage '' 38 119 711 55 12
$discStatus.ForeColor = $muted
$buildButton = Add-Button $gamePage 'Build from disc...' 38 187 192
$logButton = Add-Button $gamePage 'Build log' 245 187 125

$displayPage = $pages['Display']
[void](Add-Label $displayPage 'Display' 36 42 713 56 29)
[void](Add-Label $displayPage 'Internal resolution' 38 119 700 28 13)
$scale = Add-Choice $displayPage @('1x (Wii)', '1.5x', '2x', '2.5x', '3x', '4x') 38 158 266
$index = [array]::IndexOf($scales, [string]$settings.renderScale)
$scale.SelectedIndex = if ($index -ge 0) { $index } else { 2 }
$fullscreen = New-Object Windows.Forms.CheckBox
$fullscreen.Text = 'Start fullscreen'
$fullscreen.Checked = $settings.displayMode -eq 'fullscreen'
$fullscreen.SetBounds(38, 221, 304, 30)
$displayPage.Controls.Add($fullscreen)
$fps = New-Object Windows.Forms.CheckBox
$fps.Text = 'Log frame rate in the console'
$fps.Checked = $settings.logFrameRate -eq $true
$fps.SetBounds(38, 262, 304, 30)
$displayPage.Controls.Add($fps)
$saveDisplay = Add-Button $displayPage 'Save settings' 38 331 152

$controlsPage = $pages['Controls']
[void](Add-Label $controlsPage 'Controls' 36 42 713 56 29)
[void](Add-Label $controlsPage 'Player 1 pointer' 38 119 700 28 13)
$pointer = Add-Choice $controlsPage @('Controller settings', 'Mouse', 'Controller gyro', 'Right stick') 38 158 266
$index = [array]::IndexOf($pointers, [string]$settings.primaryPointer)
$pointer.SelectedIndex = if ($index -ge 0) { $index } else { 0 }
(Add-Label $controlsPage "Left click or Enter is A.`r`nRight click or Backspace is B.`r`nF11 toggles fullscreen." 38 223 678 85).ForeColor = $muted
$inputButton = Add-Button $controlsPage 'Controller mappings' 38 324 195
$saveControls = Add-Button $controlsPage 'Save settings' 247 324 152

function Update-Summaries {
  $displayMode = if ($fullscreen.Checked) { 'Fullscreen' } else { 'Windowed' }
  $displayCard.Text = "Display`r`n$($scale.SelectedItem)  /  $displayMode"
  $controlsCard.Text = "Controls`r`n$($pointer.SelectedItem)"
  $saveDisplay.Text = $saveControls.Text = 'Save settings'
}
$scale.Add_SelectedIndexChanged({ Update-Summaries })
$fullscreen.Add_CheckedChanged({ Update-Summaries })
$pointer.Add_SelectedIndexChanged({ Update-Summaries })
$fps.Add_CheckedChanged({ Update-Summaries })
Update-Summaries

function Update-Ready {
  $ready = (Test-Path -LiteralPath "$root\play\wii-recomp.exe" -PathType Leaf) -and
           (Test-Path -LiteralPath "$root\play\games\$($game.id).wrd" -PathType Leaf)
  $idle = $null -eq $state.process
  $playButton.Enabled = $ready -and $idle
  $buildButton.Enabled = $idle
  $inputButton.Enabled = Test-Path -LiteralPath $controllers -PathType Leaf
  $logButton.Enabled = Test-Path -LiteralPath $outputLog -PathType Leaf
  if ($idle) {
    $status.Text = if ($ready) { 'Ready to play | PAL Rev 1' } else { 'Choose your PAL Rev 1 disc to get started' }
  }
  $discStatus.Text = $status.Text
}

function Show-LauncherError($message) {
  [void][Windows.Forms.MessageBox]::Show($form, $message, $form.Text, 'OK', 'Error')
}

function Save-Settings {
  $settings | Add-Member NoteProperty renderScale $scales[$scale.SelectedIndex] -Force
  $display = if ($fullscreen.Checked) { 'fullscreen' } else { 'windowed' }
  $settings | Add-Member NoteProperty displayMode $display -Force
  $settings | Add-Member NoteProperty logFrameRate $fps.Checked -Force
  $settings | Add-Member NoteProperty primaryPointer $pointers[$pointer.SelectedIndex] -Force
  $json = $settings | ConvertTo-Json -Depth 16
  [IO.File]::WriteAllText($settingsPath, $json)
  $saveDisplay.Text = $saveControls.Text = 'Saved'
}
$saveDisplay.Add_Click({ try { Save-Settings } catch { Show-LauncherError $_.Exception.Message } })
$saveControls.Add_Click({ try { Save-Settings } catch { Show-LauncherError $_.Exception.Message } })

$timer = New-Object Windows.Forms.Timer
$timer.Interval = 1000
$timer.Add_Tick({
  if ($null -eq $state.process -or -not $state.process.HasExited) { return }
  $code = $state.process.ExitCode
  $state.process.Dispose()
  $state.process = $null
  Update-Ready
  if ($code -ne 0) {
    $status.Text = if ($state.building) { 'Build stopped. Open the build log for details.' } else { "The game stopped (exit code $code)." }
    $discStatus.Text = $status.Text
  }
  $state.building = $false
})

$inputButton.Add_Click({ Start-Process notepad.exe -ArgumentList ('"{0}"' -f $controllers) })
$logButton.Add_Click({
  $file = if ($status.Text -like 'Build stopped*' -and (Get-Item -LiteralPath $errorLog -ErrorAction SilentlyContinue).Length) { $errorLog } else { $outputLog }
  Start-Process notepad.exe -ArgumentList ('"{0}"' -f $file)
})
$buildButton.Add_Click({
  $picker = New-Object Windows.Forms.OpenFileDialog
  $picker.Title = 'Choose the Mario Party 8 PAL Rev 1 disc'
  $picker.Filter = 'Wii disc images|*.rvz;*.iso;*.wbfs;*.wia;*.gcz;*.ciso'
  try {
    if ($picker.ShowDialog($form) -ne 'OK') { return }
    New-Item -ItemType Directory -Force "$root\build" | Out-Null
    $arguments = '-NoProfile -ExecutionPolicy Bypass -File "{0}\setup-windows.ps1" -Disc "{1}"' -f $root, $picker.FileName
    $state.process = Start-Process powershell.exe -ArgumentList $arguments -WorkingDirectory $root -WindowStyle Hidden -RedirectStandardOutput $outputLog -RedirectStandardError $errorLog -PassThru
    $state.building = $true
    $status.Text = 'Building from your disc. This can take several minutes.'
    Update-Ready
  } catch {
    Show-LauncherError $_.Exception.Message
  } finally {
    $picker.Dispose()
  }
})
$playButton.Add_Click({
  try {
    Save-Settings
    $arguments = '-NoProfile -ExecutionPolicy Bypass -File "{0}\play-windows.ps1"' -f $root
    $style = if ($fps.Checked) { 'Normal' } else { 'Hidden' }
    $state.process = Start-Process powershell.exe -ArgumentList $arguments -WorkingDirectory $root -WindowStyle $style -PassThru
    $status.Text = 'Game running'
    Update-Ready
  } catch {
    Show-LauncherError $_.Exception.Message
  }
})

Update-Ready
Show-Page 'Play'
$timer.Start()
try {
  [void]$form.ShowDialog()
} finally {
  $timer.Dispose()
  if ($hero.BackgroundImage) { $hero.BackgroundImage.Dispose() }
  $form.Dispose()
}
