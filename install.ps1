# Installs Switchyard on Windows.
#
#   irm https://raw.githubusercontent.com/Lamproom/switchyard/main/install.ps1 | iex
#
# Downloads the latest release into %LOCALAPPDATA%\Programs\switchyard, adds
# it to your PATH and runs `yard setup`, which starts the tray app at login.
# Set $env:YARD_VERSION = "v0.2.0" first to pick a release.

$ErrorActionPreference = "Stop"
$repo = "Lamproom/switchyard"
$dir = if ($env:YARD_INSTALL_DIR) { $env:YARD_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\switchyard" }
# The one Windows build there is; Windows on ARM runs it emulated.
$target = "x86_64-pc-windows-msvc"
$version = if ($env:YARD_VERSION) { $env:YARD_VERSION } else { "latest" }
$url = if ($version -eq "latest") {
    "https://github.com/$repo/releases/latest/download/switchyard-$target.zip"
} else {
    "https://github.com/$repo/releases/download/$version/switchyard-$target.zip"
}

# Asks the running daemon to shut down, which saves its state and leaves the
# builds it started going; ends it if it does not answer. The runners of those
# builds are yard.exe too and stay.
function Stop-YardDaemon {
    $port = if ($env:SWITCHYARD_RUNTIME_DIR) { Join-Path $env:SWITCHYARD_RUNTIME_DIR "yard.port" } else { Join-Path $env:LOCALAPPDATA "switchyard\run\yard.port" }
    if (Test-Path $port) {
        try {
            $at, $token = (Get-Content $port -Raw).Trim() -split "\s+"
            $client = New-Object Net.Sockets.TcpClient("127.0.0.1", [int]$at)
            $bytes = [Text.Encoding]::ASCII.GetBytes("AUTH $token`n{`"cmd`":`"shutdown`"}`n")
            $client.GetStream().Write($bytes, 0, $bytes.Length)
            Start-Sleep -Milliseconds 300
            $client.Close()
        } catch {
            # Not answering: a leftover port file, or a daemon that hangs.
        }
    }
    $exe = Join-Path $dir "yard.exe"
    $daemons = {
        Get-CimInstance Win32_Process -Filter "Name = 'yard.exe'" |
            Where-Object { $_.ExecutablePath -eq $exe -and $_.CommandLine -match 'yard(\.exe)?"?\s+daemon\b' }
    }
    for ($i = 0; $i -lt 20 -and (& $daemons); $i++) { Start-Sleep -Milliseconds 250 }
    & $daemons | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

Write-Host "==> downloading $url" -ForegroundColor Cyan
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("switchyard-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $zip = Join-Path $tmp "switchyard.zip"
    Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing
    Expand-Archive -Path $zip -DestinationPath $tmp -Force

    # A running tray app or daemon holds its exe open; stop both so the new
    # ones can land. The tray goes first, since it would start the daemon again.
    Get-Process yard-tray -ErrorAction SilentlyContinue | Stop-Process -Force
    Stop-YardDaemon
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    foreach ($b in "yard.exe", "yard-tray.exe") {
        # A build under way still runs the old yard.exe: Windows will not
        # overwrite it, but lets it be moved aside.
        $old = Join-Path $dir "$b.old"
        Remove-Item "$old*" -Force -ErrorAction SilentlyContinue
        if (Test-Path (Join-Path $dir $b)) {
            if (Test-Path $old) { $old = "$old-" + [guid]::NewGuid() }
            Move-Item (Join-Path $dir $b) $old -Force
        }
        Copy-Item (Join-Path $tmp $b) (Join-Path $dir $b) -Force
        Remove-Item $old -Force -ErrorAction SilentlyContinue
    }
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
Write-Host "==> installed yard and yard-tray to $dir" -ForegroundColor Cyan

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not ($userPath -split ";" | Where-Object { $_ -eq $dir })) {
    [Environment]::SetEnvironmentVariable("Path", "$userPath;$dir", "User")
    $env:Path = "$env:Path;$dir"
    Write-Host "==> added $dir to your PATH (new terminals pick it up)" -ForegroundColor Cyan
}

& (Join-Path $dir "yard.exe") setup
