$installDir = Join-Path $env:LOCALAPPDATA "LocalShot"
$desktopLnk = Join-Path ([System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::Desktop)) "LocalShot.lnk"
$startMenuLnk = Join-Path ([System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::Programs)) "LocalShot.lnk"

Write-Host "LocalShot tizimdan o'chirilmoqda..." -ForegroundColor Yellow

# Stop running daemon gracefully before removing binary files
$exePath = Join-Path $installDir "localshot.exe"
if (Test-Path $exePath) {
    try { & $exePath --quit | Out-Null } catch {}
    Start-Sleep -Milliseconds 350
}
Get-Process -Name "localshot" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

# Clean unified HKCU autostart registry value if present
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
if (Get-ItemProperty -Path $runKey -Name "LocalShot" -ErrorAction SilentlyContinue) {
    Remove-ItemProperty -Path $runKey -Name "LocalShot" -ErrorAction SilentlyContinue
}

if (Test-Path $desktopLnk) { Remove-Item $desktopLnk -Force }
if (Test-Path $startMenuLnk) { Remove-Item $startMenuLnk -Force }
if (Test-Path $installDir) { Remove-Item $installDir -Recurse -Force }

# Remove from PATH
$userPath = [System.Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -like "*$installDir*") {
    $newPath = ($userPath.Split(';') | Where-Object { $_ -ne $installDir }) -join ';'
    [System.Environment]::SetEnvironmentVariable("Path", $newPath, "User")
}

Write-Host "LocalShot muvaffaqiyatli o'chirildi (Uninstalled)." -ForegroundColor Green
