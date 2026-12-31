#Requires -Version 5.1
# Run only in a clean, disposable Windows user profile.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Installer,
    [Parameter(Mandatory)][string]$Version
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (![Environment]::Is64BitProcess -or $env:OS -ne 'Windows_NT') {
    throw 'Use 64-bit PowerShell on Windows.'
}
$Installer = (Resolve-Path -LiteralPath $Installer).ProviderPath
$local = [Environment]::GetFolderPath('LocalApplicationData')
$install = Join-Path $local 'Programs\Swirl'
$runtime = Join-Path $local 'ing.ovenl.swirl'
$config = Join-Path ([Environment]::GetFolderPath('ApplicationData')) 'ing.ovenl.swirl'
$main = Join-Path $config 'menus\main.toml'
$cli = Join-Path $install 'swirl.exe'
$launcher = Join-Path $install 'swirl-launcher.exe'
$daemon = Join-Path $install 'swirld.exe'
$editor = Join-Path $install 'swirl-editor.exe'
$gui = Join-Path $install 'swirl_gui.dll'
$uninstall = Join-Path $install 'Uninstall.exe'
$menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Swirl'
$settingsLink = Join-Path ([Environment]::GetFolderPath('Programs')) 'Swirl Settings.lnk'
$desktop = Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'Swirl.lnk'
$entry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ing.ovenl.swirl'
$session = (Get-Process -Id $PID).SessionId

$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
function Get-SignInCommand {
    [Microsoft.Win32.Registry]::GetValue('HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run', 'Ovenling.Swirl', $null)
}

function Wait-Until([scriptblock]$Condition, [string]$Failure) {
    $limit = [DateTime]::UtcNow.AddSeconds(30)
    do {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $limit)
    throw $Failure
}

function Get-TestDaemon {
    Get-Process -Name swirld -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $session -and $_.Path -eq $daemon }
}

# Wait for the command, not the background menu process it may start.
function Invoke-Binary([string]$File, [string]$Arguments, [int]$Expected = 0) {
    $info = [Diagnostics.ProcessStartInfo]::new($File, $Arguments)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $proc = [Diagnostics.Process]::Start($info)
    if (!$proc.WaitForExit(90000)) { throw "Timed out running $File $Arguments" }
    if ($proc.ExitCode -ne $Expected) {
        throw "$File $Arguments exited with $($proc.ExitCode), expected $Expected."
    }
}

function Test-BinaryVersion([string]$File) {
    $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($File)
    $fixed = "$($info.FileMajorPart).$($info.FileMinorPart).$($info.FileBuildPart).$($info.FilePrivatePart)"
    if ($info.FileVersion -cne $Version -or $info.ProductVersion -cne $Version -or
        $fixed -ne "$Version.0" -or $info.ProductName -cne 'Swirl') {
        throw "Unexpected version metadata in $File ($fixed, $($info.ProductVersion))."
    }
}

function Test-Installation {
    foreach ($file in @($cli, $launcher, $daemon, $editor, $gui)) { Test-BinaryVersion $file }
    $registration = Get-ItemProperty -LiteralPath $entry
    if ($registration.InstallLocation -ne $install -or $registration.DisplayVersion -ne $Version -or
        $registration.QuietUninstallString -ne ('"' + $uninstall + '" /S')) {
        throw 'Incorrect per-user installation registration.'
    }
    $notices = Join-Path $install 'THIRD-PARTY-NOTICES.txt'
    foreach ($file in @($uninstall, (Join-Path $install 'LICENSE'), $notices)) {
        if ((Get-Item -LiteralPath $file).Length -eq 0) { throw "Empty file $file" }
    }
    foreach ($notice in @(
        'Lucide icons', 'SDL GameControllerDB', 'egui-winit ', 'Inter Regular',
        'The Inter Project Authors', 'Noto Emoji Regular', 'Emoji Icon Font',
        'Twemoji graphics (CC-BY-4.0)', 'Creative Commons'
    )) {
        if (!(Select-String -LiteralPath $notices -SimpleMatch $notice -Quiet)) {
            throw "Missing dependency notice for $notice"
        }
    }
    $shell = New-Object -ComObject WScript.Shell
    if (Test-Path -LiteralPath $menu) { throw "Unexpected extra Start menu folder: $menu" }
    foreach ($path in @($desktop, $settingsLink)) {
        if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing shortcut $path" }
        $link = $shell.CreateShortcut($path)
        if ($link.TargetPath -ne $editor -or $link.Arguments -ne '') {
            throw "Wrong settings shortcut: $path"
        }
    }
    if (Get-TestDaemon) { throw 'Silent setup unexpectedly started Swirl.' }
    Invoke-Binary $editor '--help'
}

function Stop-TestDaemon {
    if (Get-TestDaemon) {
        Invoke-Binary $launcher 'quit'
        Wait-Until { !(Get-TestDaemon) } 'The installed daemon did not exit.'
    }
}

function Test-Menu {
    Invoke-Binary $launcher ''
    Wait-Until { Get-TestDaemon } 'No daemon after opening the default menu.'
    Wait-Until { Test-Path -LiteralPath $main -PathType Leaf } 'Missing starter menu.'
    Invoke-Binary $cli 'status'
    Invoke-Binary $cli 'cancel current'
    Invoke-Binary $daemon '--check'
    if (@(Get-TestDaemon).Count -ne 1) { throw 'Expected one daemon.' }
}

Test-BinaryVersion $Installer
$signIn = '"' + $daemon + '"'
if ($null -ne (Get-SignInCommand)) { throw 'Use a clean test account without Swirl startup.' }
foreach ($path in @($install, $menu, $settingsLink, $desktop, $entry, $runtime, $config)) {
    if (Test-Path -LiteralPath $path) { throw "Use a clean test account. Found $path" }
}
if ($env:LOCALAPPDATA -ne $local -or $env:APPDATA -ne [Environment]::GetFolderPath('ApplicationData') -or
    (Get-Process -Name swirld,swirl-editor -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $session })) {
    throw 'Use a fresh Windows user session.'
}

try {
    Invoke-Binary $Installer '/S'
    Test-Installation
    if ((Get-SignInCommand) -cne $signIn) { throw 'Expected sign-in enabled by default.' }
    $listener = Start-Process -FilePath $daemon -PassThru
    Wait-Until {
        if ($listener.HasExited) { throw 'The sign-in listener exited.' }
        try { $status = & $cli status 2>$null } catch { return $false }
        return $LASTEXITCODE -eq 0 -and $status -match '^phase=idle invocation=none menu=none '
    } 'Expected a background listener with no open wheel at sign-in.'
    Stop-TestDaemon
    Test-Menu
    Invoke-Binary $Installer '/S' 2
    if (!(Get-TestDaemon)) { throw 'Upgrade stopped the active daemon.' }
    Stop-TestDaemon
    Write-Host 'Install, shortcuts, CLI, menu startup, cancel, quit and busy-file checks passed.'

    # The first run creates this menu. A user edit must survive upgrade and removal.
    [IO.File]::AppendAllText($main, [Environment]::NewLine + '# ' + [guid]::NewGuid().ToString('N'))
    $saved = (Get-FileHash -LiteralPath $main -Algorithm SHA256).Hash
    Set-ItemProperty -LiteralPath $entry -Name DisplayVersion -Value '0.0.0'
    Invoke-Binary $Installer '/S'
    Test-Installation
    if ((Get-SignInCommand) -cne $signIn) { throw 'Upgrade lost the sign-in preference.' }
    Test-Menu
    Stop-TestDaemon
    if ((Get-FileHash -LiteralPath $main -Algorithm SHA256).Hash -ne $saved) {
        throw 'The in-place upgrade or relaunch changed a user menu.'
    }
    # An upgrade must restore a missing startup entry.
    Remove-ItemProperty -LiteralPath $runKey -Name 'Ovenling.Swirl'
    Invoke-Binary $Installer '/S'
    Test-Installation
    if ((Get-SignInCommand) -cne $signIn) { throw 'Upgrade did not restore sign-in startup.' }
    Write-Host 'In-place upgrade, startup recovery and persistence checks passed.'

    Invoke-Binary $uninstall '/S'
    Wait-Until {
        !(Test-Path -LiteralPath $install) -and !(Test-Path -LiteralPath $entry)
    } 'Uninstaller did not finish.'
    if ($null -ne (Get-SignInCommand)) { throw 'Uninstaller left a sign-in command.' }
    foreach ($path in @($menu, $settingsLink, $desktop)) {
        if (Test-Path -LiteralPath $path) { throw "Uninstaller left $path" }
    }
    if ((Get-FileHash -LiteralPath $main -Algorithm SHA256).Hash -ne $saved) {
        throw 'Uninstall changed a user menu.'
    }
    Write-Host "Swirl $Version uninstalled. Menu preserved."
} finally {
    Stop-TestDaemon
    if (Test-Path -LiteralPath $uninstall) { Invoke-Binary $uninstall '/S' }
}

# Only remove the disposable profile's test data after checking preservation.
foreach ($path in @($runtime, $config)) {
    if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force }
}
