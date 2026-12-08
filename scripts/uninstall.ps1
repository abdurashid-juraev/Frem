$installDir = Join-Path $env:LOCALAPPDATA "Frem"
$desktopLnk = Join-Path ([System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::Desktop)) "Frem.lnk"
$startMenuLnk = Join-Path ([System.Environment]::GetFolderPath([System.Environment+SpecialFolder]::Programs)) "Frem.lnk"

Write-Host "Frem tizimdan o'chirilmoqda..." -ForegroundColor Yellow

# Stop running daemon gracefully before removing binary files
$exePath = Join-Path $installDir "frem.exe"
if (Test-Path $exePath) {
    try { & $exePath --quit | Out-Null } catch {}
    Start-Sleep -Milliseconds 350
}
Get-Process -Name "frem" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

# Clean unified HKCU autostart registry value if present
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
if (Get-ItemProperty -Path $runKey -Name "Frem" -ErrorAction SilentlyContinue) {
    Remove-ItemProperty -Path $runKey -Name "Frem" -ErrorAction SilentlyContinue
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

Write-Host "Frem muvaffaqiyatli o'chirildi (Uninstalled)." -ForegroundColor Green
