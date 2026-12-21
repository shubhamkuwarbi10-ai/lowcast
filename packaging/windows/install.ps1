# Installs LowCast for the current user (no admin rights needed):
#   %LOCALAPPDATA%\Programs\LowCast, plus Start menu and desktop shortcuts.
# Run it from the unzipped release folder:
#   powershell -ExecutionPolicy Bypass -File install.ps1
# Remove LowCast again with:
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall
param(
    [string]$Source = $PSScriptRoot,
    [switch]$Uninstall,
    [switch]$NoDesktopShortcut
)
$ErrorActionPreference = 'Stop'

$dest = Join-Path $env:LOCALAPPDATA 'Programs\LowCast'
$startLink = Join-Path ([Environment]::GetFolderPath('Programs')) 'LowCast.lnk'
$deskLink = Join-Path ([Environment]::GetFolderPath('Desktop')) 'LowCast.lnk'

Get-Process lowcast-app, lowcast -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith($dest, [StringComparison]::OrdinalIgnoreCase) } |
    ForEach-Object { Write-Host "Closing the running LowCast (pid $($_.Id))"; $_.CloseMainWindow() | Out-Null; if (-not $_.WaitForExit(5000)) { Stop-Process -Id $_.Id } }

if ($Uninstall) {
    foreach ($p in $startLink, $deskLink, $dest) {
        if (Test-Path $p) { Remove-Item $p -Recurse -Force; Write-Host "Removed $p" }
    }
    Write-Host 'LowCast is uninstalled. Your settings stay in %APPDATA%\LowCast (delete that folder too if you like).'
    return
}

$exe = Join-Path $Source 'lowcast-app.exe'
if (-not (Test-Path $exe)) { throw "lowcast-app.exe not found in $Source" }

New-Item -ItemType Directory -Force $dest | Out-Null
foreach ($f in 'lowcast-app.exe', 'lowcast.exe', 'README.md', 'LICENSE') {
    $p = Join-Path $Source $f
    if (Test-Path $p) { Copy-Item $p $dest -Force }
}
$app = Join-Path $dest 'lowcast-app.exe'
$ico = Join-Path $dest 'LowCast.ico'
Start-Process $app -ArgumentList '--write-icon', "`"$ico`"" -Wait -WindowStyle Hidden

$shell = New-Object -ComObject WScript.Shell
$links = @($startLink)
if (-not $NoDesktopShortcut) { $links += $deskLink }
foreach ($l in $links) {
    $s = $shell.CreateShortcut($l)
    $s.TargetPath = $app
    $s.WorkingDirectory = $dest
    $s.Description = 'Cast this PC''s screen to an Android TV or phone'
    if (Test-Path $ico) { $s.IconLocation = "$ico,0" }
    $s.Save()
    Write-Host "Shortcut: $l"
}

if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) {
    $found = Get-ChildItem (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages') -Filter ffmpeg.exe -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $found) { Write-Host 'Note: FFmpeg is not installed. Install it with:  winget install Gyan.FFmpeg' }
}
Write-Host "Installed LowCast in $dest"
