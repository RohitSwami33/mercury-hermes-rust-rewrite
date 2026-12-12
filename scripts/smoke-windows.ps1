# Start the packaged app and require its window.
param([string]$Archive, [string]$Picture)
$ErrorActionPreference = "Stop"
$work = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
Expand-Archive $Archive $work
$env:MERCURY_DATA_DIR = Join-Path $work "data"
$env:ICED_BACKEND = "tiny-skia"
Expand-Archive (Join-Path (Split-Path $Archive) "Hermes-windows-AMD64.zip") "$work/legacy"
$legacy = Start-Process "$work/legacy/Hermes/Hermes.exe" -ArgumentList "gateway", "--help" -WindowStyle Hidden -PassThru -Wait
if ($legacy.ExitCode -ne 0) { throw "Legacy archive launcher failed" }
$app = Start-Process (Join-Path $work "Mercury/Mercury.exe") -PassThru
try {
    foreach ($attempt in 1..60) {
        Start-Sleep -Seconds 1
        $app.Refresh()
        if ($app.HasExited) { throw "Mercury exited ($($app.ExitCode))" }
        if ($app.MainWindowHandle -ne 0) { break }
    }
    if ($app.MainWindowHandle -eq 0) { throw "No window appeared" }
    Start-Sleep -Seconds 8
    $app.Refresh()
    if ($app.HasExited) { throw "Mercury exited after showing its window ($($app.ExitCode))" }
    if (!$app.Responding) { throw "The window does not respond" }
    Write-Host "window: $($app.MainWindowTitle)"
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bitmap = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
    $bitmap.Save((Join-Path $PWD $Picture))
    # The installer, silently, into a folder of its own.
    $setup = Join-Path (Split-Path $Archive) "Mercury-windows-AMD64-setup.exe"
    if (!(Test-Path $setup)) { throw "Missing Windows installer" }
    $oldSetup = Join-Path (Split-Path $Archive) "Hermes-windows-AMD64-setup.exe"
    if ((Get-FileHash $setup).Hash -ne (Get-FileHash $oldSetup).Hash) { throw "Legacy installer mismatch" }
    $target = (New-Item -ItemType Directory -Path "$work/previous install").FullName
    Copy-Item "$work/legacy/Hermes/Hermes.exe" $target
    $run = Start-Process $oldSetup "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER /DIR=`"$target`"" -PassThru -Wait
    if ($run.ExitCode -ne 0) { throw "The installer failed ($($run.ExitCode))" }
    $registration = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{6C0B1F4E-5B1D-4C57-9E0C-6E6F7C1D2A90}_is1'
    if ($registration.InstallLocation.TrimEnd('\') -ne $target) { throw "Installer changed the upgrade identity or install path" }
    if (Test-Path "$target/Hermes.exe") { throw "Previous launcher was left behind" }
    if ((Get-Item 'HKCU:\Software\Classes\mercury\shell\open\command').GetValue('') -ne """$target\Mercury.exe"" ""%1""") { throw "Wrong Mercury protocol handler" }
    foreach ($file in "Mercury.exe", "mercury-python-host.exe", "python/Lib/os.py") { if (!(Test-Path (Join-Path $target $file))) { throw "The installer left out $file" } }
    $run = Start-Process (Join-Path $target "unins000.exe") "/VERYSILENT /NORESTART" -PassThru -Wait
    if ($run.ExitCode -ne 0 -or (Test-Path "$target/Mercury.exe")) { throw "Uninstall failed" }
    Write-Host "installed and uninstalled"
} finally {
    if (!$app.HasExited) { Stop-Process -Id $app.Id -Force }
}
