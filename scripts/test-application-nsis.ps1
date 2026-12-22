# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

<#
.SYNOPSIS
Installs the application with its Windows installer and checks what it
installs, including offline help and its shortcuts. Checks that the
application runs, setup refuses while the service edition is installed,
and the uninstaller removes the application and its own shortcuts.

.DESCRIPTION
It changes the system it runs on, so CI runs it on a disposable runner. It
needs an elevated PowerShell 7, to stand in for the service edition's MSI in
the machine's registry, Python 3.11 or later, and nothing listening on port 18642:

  scripts\test-application-nsis.ps1 target\nsis\torrplay-setup.exe

Add -Wizard to enter the startup settings in the installer on a logged-in
English-language desktop.
#>

param(
    [Parameter(Mandatory)]
    [string] $Setup,
    [switch] $Wizard,
    [switch] $WithTorrPlayer,
    [switch] $TorrPlayerOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Setup = (Resolve-Path -Path $Setup).Path
$installDirectory = Join-Path $env:LOCALAPPDATA 'TorrPlay'
$application = Join-Path $installDirectory 'torrplay-desktop.exe'
$torrplay = Join-Path $installDirectory 'torrplay.exe'
$uninstaller = Join-Path $installDirectory 'uninstall.exe'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'TorrPlay.lnk'
$helpShortcutNames = @('TorrPlay Help.lnk', 'Справка TorrPlay.lnk')
$helpShortcuts = $helpShortcutNames | ForEach-Object {
    Join-Path ([Environment]::GetFolderPath('Programs')) $_
}
$sharedHelpShortcuts = $helpShortcutNames | ForEach-Object {
    Join-Path ([Environment]::GetFolderPath('CommonPrograms')) $_
}
# A silent install also puts one on the desktop, since it skips the page
# that offers it.
$desktopShortcut = Join-Path ([Environment]::GetFolderPath('Desktop')) 'TorrPlay.lnk'
$license = Join-Path $installDirectory 'LICENSE.txt'
$notices = Join-Path $installDirectory 'THIRD-PARTY-NOTICES.txt'
$installed = @($application, $torrplay, $uninstaller, $shortcut, $desktopShortcut, $license, $notices,
    (Join-Path $installDirectory 'help\index.html'),
    (Join-Path $installDirectory 'help\ru\index.html'),
    (Join-Path $installDirectory 'help\help.ico'))
$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\TorrPlay'
$helpShortcutSubKey = 'Software\org.torrplay.desktop\OfflineHelp'
$helpShortcutKey = "HKCU:\$helpShortcutSubKey"
# Tauri remembers the directory in the default value under its publisher and product name.
$installLocationKey = 'Software\TorrPlay\TorrPlay'
$savedInstallLocation = $null
$restoreInstallLocation = $false
$port = 18642
$running = $null
$data = $null
$testInstallDirectory = $null
$customDirectory = $null
$oldDirectory = $null
$shortcutFixtureDirectory = $null
$settings = Join-Path ([Environment]::GetFolderPath('ApplicationData')) 'org.torrplay.desktop\torrplay.env'
$settingsDirectory = Split-Path -Parent $settings
$settingsDirectoryExisted = Test-Path -LiteralPath $settingsDirectory
$wroteSettings = $false

. (Join-Path $PSScriptRoot 'windows-service-edition.ps1')
. (Join-Path $PSScriptRoot 'windows-offline-help.ps1')

function Fail([string] $Message) {
    throw "FAIL: $Message"
}

function Wait-Until([scriptblock] $Condition, [int] $Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while (-not (& $Condition)) {
        if ((Get-Date) -gt $deadline) {
            return $false
        }
        Start-Sleep -Milliseconds 500
    }
    return $true
}

function Test-Ready {
    try {
        Invoke-WebRequest -Uri "http://127.0.0.1:$port/readyz" -UseBasicParsing -TimeoutSec 2 | Out-Null
        return $true
    } catch {
        return $false
    }
}

function Assert-DownloadDirectory([string] $Log, [string] $Directory) {
    $downloadPathField = '"path":' + (ConvertTo-Json -InputObject $Directory -Compress)
    if (-not (Wait-Until {
        (Test-Path -LiteralPath $Log) -and (Select-String -LiteralPath $Log -Pattern $downloadPathField -SimpleMatch -Quiet)
    } 5)) {
        Fail "the installed application did not log $Directory as its download directory"
    }
}

# A newly installed executable can still be open for scanning when the
# smoke test immediately reinstalls it. Probe without truncating any files.
function Wait-ReinstallFiles([string] $Directory) {
    $files = Get-ChildItem -LiteralPath $Directory -File -Recurse
    if (-not (Wait-Until {
        foreach ($file in $files) {
            try {
                [IO.File]::Open($file.FullName, 'Open', 'Write', 'ReadWrite, Delete').Dispose()
            } catch [IO.IOException] {
                if (($_.Exception.HResult -band 0xffff) -ne 32) { throw }
                Write-Host "Waiting for write access to $($file.FullName)"
                return $false
            }
        }
        return $true
    } 10)) {
        Fail "a sharing violation still prevents reinstalling $Directory"
    }
    $files
}

# Keep the deliberate Start menu lock in place through diagnostics. File
# access after setup exits is a snapshot, not proof of the original failure.
function Invoke-HelpReinstall([string] $Directory) {
    $traceId = [Security.Cryptography.RandomNumberGenerator]::GetInt32(1, [int]::MaxValue)
    $traceFile = Join-Path ([IO.Path]::GetTempPath()) "torrplay-INSTALL-trace-$traceId.log"
    if (Test-Path -LiteralPath $traceFile) { Fail "the setup trace already exists at $traceFile" }
    $files = @(Wait-ReinstallFiles $Directory)
    $previous = $env:TORRPLAY_NSIS_INSTALL_TRACE_ID
    try {
        $env:TORRPLAY_NSIS_INSTALL_TRACE_ID = $traceId.ToString([Globalization.CultureInfo]::InvariantCulture)
        $code = Invoke-Setup $Directory
        if ($code -ne 0) {
            $failures = @(foreach ($file in $files) {
                try {
                    [IO.File]::Open($file.FullName, 'Open', 'Write', 'ReadWrite, Delete').Dispose()
                } catch {
                    $cause = $_.Exception.GetBaseException()
                    '{0} (HRESULT 0x{1:X8})' -f $file.FullName, $cause.HResult
                }
            })
            Write-Host "NSIS reinstall: exit=$code, files inaccessible after exit=$($failures.Count)"
            foreach ($failure in $failures) { Write-Host "NSIS reinstall: $failure" }
            Fail "the install with a read-only Help shortcut handle exited with $code"
        }
    } finally {
        $env:TORRPLAY_NSIS_INSTALL_TRACE_ID = $previous
        $phases = Get-Content -LiteralPath $traceFile -ErrorAction SilentlyContinue
        if (!$phases) { Write-Warning 'No NSIS reinstall hook trace was captured.' }
        foreach ($phase in $phases) { Write-Host "NSIS reinstall: $phase" }
        Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
    }
}

# Runs the installer silently and returns its exit code.
function Invoke-Setup([string] $Directory = '', [switch] $NoShortcuts, [switch] $Update) {
    # NSIS requires /D= last and takes the rest of the command line literally.
    $arguments = '/S'
    if ($NoShortcuts) { $arguments += ' /NS' }
    if ($Update) { $arguments += ' /UPDATE' }
    if ($Directory) { $arguments += " /D=$Directory" }
    (Start-Process -FilePath $Setup -ArgumentList $arguments -Wait -PassThru).ExitCode
}

function Get-SavedInstallLocation {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($installLocationKey)
    if ($null -eq $key) { return }
    try {
        if ($key.GetValueNames() -contains '') {
            return [pscustomobject]@{
                Value = $key.GetValue('', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                Kind = $key.GetValueKind('')
            }
        }
    } finally {
        $key.Dispose()
    }
}

function Set-SavedInstallLocation($Saved) {
    $key = if ($null -eq $Saved) {
        [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($installLocationKey, $true)
    } else {
        [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($installLocationKey)
    }
    if ($null -eq $key) { return }
    try {
        if ($null -eq $Saved) {
            $key.DeleteValue('', $false)
        } else {
            $key.SetValue('', $Saved.Value, $Saved.Kind)
        }
    } finally {
        $key.Dispose()
    }
}

function Assert-NotInstalled([string] $Why, [switch] $KeepHelpShortcuts) {
    if (Test-Path -Path $uninstallKey) { Fail "the application is registered $Why" }
    if (Test-Path -LiteralPath $helpShortcutKey) { Fail "the Help shortcut registry key exists $Why" }
    $paths = $installed + $sharedHelpShortcuts
    if (-not $KeepHelpShortcuts) { $paths += $helpShortcuts }
    foreach ($path in $paths) {
        if (Test-Path -LiteralPath $path) { Fail "$path exists $Why" }
    }
}

function Get-PreferredHelpShortcut {
    Initialize-OfflineHelpInterop
    $primaryLanguage = [TorrPlaySmoke.ShellLink]::GetUserDefaultUILanguage() -band 0x03ff
    if ($primaryLanguage -eq 0x19) { return $helpShortcuts[1] }
    $helpShortcuts[0]
}

function Assert-OfflineHelp([string] $Directory, [string] $Version, [string] $WorkingDirectory, [switch] $NoShortcuts) {
    $helpFile = Join-Path $Directory 'help\index.html'
    & python (Join-Path $PSScriptRoot 'check-reference.py') --nsis-help $helpFile --version $Version
    if ($LASTEXITCODE -ne 0) { Fail "the installed offline reference is invalid at $helpFile" }
    foreach ($path in $sharedHelpShortcuts) {
        if (Test-Path -LiteralPath $path) {
            Fail "the per-user installer added the shared Start menu shortcut $path"
        }
    }
    if ($NoShortcuts) {
        foreach ($path in (@($shortcut, $desktopShortcut) + $helpShortcuts)) {
            if (Test-Path -LiteralPath $path) { Fail "the /NS install created $path" }
        }
    } else {
        $links = @($helpShortcuts | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf })
        if ($links.Count -ne 1) { Fail "expected one per-user Help shortcut, found $($links.Count)" }
        $expected = Get-PreferredHelpShortcut
        if ($links[0] -ne $expected) { Fail "expected the localized Help shortcut $expected, got $($links[0])" }
        Assert-ShortcutTarget $links[0] (Join-Path $Directory 'torrplay-desktop.exe') '--offline-help' `
            -ExpectedIcon (Join-Path $Directory 'help\help.ico') -ExpectedAppUserModelId 'org.torrplay.desktop.help'
    }

    $output = Read-CliHelp (Join-Path $Directory 'torrplay.exe') $WorkingDirectory
    if ("Offline help: $helpFile" -cnotin $output) {
        Fail "the installed CLI did not print the absolute reference path $helpFile"
    }
}

function Invoke-StagedUninstaller(
    [string] $Directory,
    [scriptblock] $AfterStart,
    [int] $Expected = 0,
    [switch] $ExpectHelpLock
) {
    $remove = Join-Path $Directory 'uninstall.exe'
    $staging = [IO.Directory]::CreateTempSubdirectory('torrplay-uninstall-').FullName
    $process = $null
    try {
        # NSIS normally relaunches from a temporary copy and reports only
        # whether that copy started. Run the copy ourselves to get its result.
        $copy = Join-Path $staging 'uninstall.exe'
        Copy-Item -LiteralPath $remove -Destination $copy
        # NSIS requires _?= last and takes the directory literally.
        $process = Start-Process -FilePath $copy -ArgumentList "/S _?=$Directory" -WorkingDirectory $staging -PassThru
        if ($AfterStart) { & $AfterStart $process }
        if (-not $process.WaitForExit(60000)) { Fail "the uninstaller at $remove did not exit" }
        if ($process.ExitCode -ne $Expected) { Fail "the uninstaller at $remove exited with $($process.ExitCode), expected $Expected" }
        if ($ExpectHelpLock) {
            $log = Join-Path $env:TEMP "TorrPlay-help-setup-$($process.Id).log"
            try {
                if (-not (Select-String -LiteralPath $log -SimpleMatch 'Close it in the session where it is open and retry.')) {
                    Fail "the uninstaller did not log why it left $Directory in place"
                }
            } finally {
                Remove-Item -LiteralPath $log -Force -ErrorAction SilentlyContinue
            }
        }
    } finally {
        if ($process) {
            try {
                if (-not $process.HasExited) {
                    Stop-Process -InputObject $process -ErrorAction SilentlyContinue
                    [void] $process.WaitForExit(5000)
                }
            } finally {
                $process.Dispose()
            }
        }
        Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Get-UninstallerProcessEvents([string[]] $Sources) {
    if ($Sources) {
        Get-Event | Where-Object { $_.SourceIdentifier -in $Sources } |
            ForEach-Object { $_.SourceEventArgs.NewEvent }
    }
}

function Get-UninstallerChildStart($Starts, [int] $LauncherId) {
    if ($LauncherId) {
        $Starts | Where-Object {
            $_.ParentProcessId -eq $LauncherId -and $_.ProcessName -eq 'Un.exe'
        } | Sort-Object TIME_CREATED | Select-Object -First 1
    }
}

function Get-UninstallerChildState([int] $ChildId, [long] $ObservedBy) {
    try {
        $process = [Diagnostics.Process]::GetProcessById($ChildId)
    } catch [ArgumentException] {
        return 'exited'
    }
    try {
        # Hold a handle while checking creation time and liveness. A process
        # created after our evidence belongs to a later use of the same PID.
        $null = $process.SafeHandle
        if ($process.HasExited -or $process.StartTime.ToUniversalTime().ToFileTimeUtc() -gt $ObservedBy) {
            return 'exited'
        }
        'running'
    } catch [ComponentModel.Win32Exception], [InvalidOperationException] {
        'unknown'
    } finally {
        $process.Dispose()
    }
}

function Wait-UninstallerChild(
    [string[]] $Sources,
    [string] $TraceFile,
    [int] $LauncherId,
    [Diagnostics.Stopwatch] $Clock,
    [int] $TimeoutMilliseconds
) {
    $childId = 0
    $observedBy = 0L
    do {
        if (-not $childId) {
            $starts = @(Get-UninstallerProcessEvents $Sources | Where-Object {
                $_.CimClass.CimClassName -eq 'Win32_ProcessStartTrace'
            })
            $child = Get-UninstallerChildStart $starts $LauncherId
            if ($child) {
                $childId = $child.ProcessId
                $observedBy = [long] $child.TIME_CREATED
            } elseif (Test-Path -LiteralPath $TraceFile) {
                # A hook record also identifies the child if WMI missed its start.
                $firstPhase = Get-Content -LiteralPath $TraceFile -TotalCount 1 -ErrorAction SilentlyContinue
                if ($firstPhase -match '^pid=([0-9]+) ') {
                    $childId = [int] $Matches[1]
                    $observedBy = (Get-Item -LiteralPath $TraceFile).CreationTimeUtc.ToFileTimeUtc()
                }
            }
        }
        $state = if ($childId) { Get-UninstallerChildState $childId $observedBy }
        if ($state -eq 'exited') {
            # Allow both indication queues to settle after the process exits.
            # A stop can arrive before a start that identifies a reused PID.
            Start-Sleep -Milliseconds 2000
            return $false
        }
        $remaining = $TimeoutMilliseconds - $Clock.ElapsedMilliseconds
        if ($remaining -le 0) { break }
        Start-Sleep -Milliseconds ([Math]::Min(100, $remaining))
    } while ($true)
    Write-Host 'NSIS trace: the uninstall deadline elapsed before the child exit was confirmed'
    return ($state -eq 'running')
}

function Write-UninstallerTrace([string[]] $Sources, [string] $TraceFile, [int] $LauncherId, [int] $WorkerId) {
    $childStart = $null
    $childExit = $null
    if ($Sources -and ($LauncherId -or $WorkerId)) {
        $events = @(Get-UninstallerProcessEvents $Sources)
        $starts = @($events | Where-Object { $_.CimClass.CimClassName -eq 'Win32_ProcessStartTrace' })
        if (-not $LauncherId) {
            $launcherStart = $starts | Where-Object {
                $_.ParentProcessId -eq $WorkerId -and $_.ProcessName -eq 'uninstall.exe'
            } | Sort-Object TIME_CREATED | Select-Object -First 1
            if ($launcherStart) {
                $LauncherId = $launcherStart.ProcessId
                Write-Host "NSIS trace: observed launcher pid=$LauncherId"
            }
        }
        $childStart = Get-UninstallerChildStart $starts $LauncherId
        if ($childStart) {
            # StopTrace can omit the original parent. Match the lifetime of
            # the child so a reused PID cannot supply its exit status.
            $nextStart = $starts | Where-Object {
                $_.ProcessId -eq $childStart.ProcessId -and
                    [uint64] $_.TIME_CREATED -gt [uint64] $childStart.TIME_CREATED
            } | Sort-Object TIME_CREATED | Select-Object -First 1
            $childExit = $events | Where-Object {
                $_.CimClass.CimClassName -eq 'Win32_ProcessStopTrace' -and
                    $_.ProcessId -eq $childStart.ProcessId -and $_.ProcessName -eq $childStart.ProcessName -and
                    [uint64] $_.TIME_CREATED -gt [uint64] $childStart.TIME_CREATED -and
                    (-not $nextStart -or [uint64] $_.TIME_CREATED -lt [uint64] $nextStart.TIME_CREATED)
            } | Sort-Object TIME_CREATED | Select-Object -First 1
        }

        if ($childStart) {
            $eventTime = [DateTime]::FromFileTimeUtc([long] $childStart.TIME_CREATED).ToString('HH:mm:ss.fff')
            $label = "$($childStart.ProcessName) pid=$($childStart.ProcessId) parent=$LauncherId"
            Write-Host "NSIS trace: $eventTime UTC $label started"
            if ($childExit) {
                $eventTime = [DateTime]::FromFileTimeUtc([long] $childExit.TIME_CREATED).ToString('HH:mm:ss.fff')
                Write-Host "NSIS trace: $eventTime UTC $label exited with $($childExit.ExitStatus)"
            } else {
                Write-Host 'NSIS trace: child exit event was not observed in the collection window'
            }
        } else {
            Write-Host 'NSIS trace: no child process start observed in the collection window'
        }
    }
    $phases = @()
    if (Test-Path -LiteralPath $TraceFile) {
        $phases = @(Get-Content -LiteralPath $TraceFile)
        $phases | ForEach-Object { Write-Host "NSIS trace: $_" }
    } else {
        Write-Host 'NSIS trace: no uninstall hook record observed'
    }
    [pscustomobject]@{
        LauncherId = $LauncherId
        ChildStart = $childStart
        ChildExit = $childExit
        Phases = $phases
    }
}

function Assert-UninstallerTrace($Trace) {
    if (-not $Trace -or -not $Trace.LauncherId) { Fail 'the uninstall trace control did not capture the launcher' }
    if (-not $Trace.ChildStart) { Fail 'the uninstall trace control did not capture the child start' }
    if (-not $Trace.ChildExit) { Fail 'the uninstall trace control did not capture the matching child exit' }
    if ($null -eq $Trace.ChildExit.ExitStatus -or $Trace.ChildExit.ExitStatus -ne 0) {
        Fail "the uninstall trace control expected child exit code 0, got $($Trace.ChildExit.ExitStatus)"
    }
    $prefix = "pid=$($Trace.ChildStart.ProcessId) "
    $expected = @(
        'entered pre-uninstall'
        'passed help gate'
        'leaving pre-uninstall for Tauri cleanup'
        'entered post-uninstall'
        'leaving post-uninstall'
    ) | ForEach-Object { "$prefix$_" }
    $phases = @($Trace.Phases | Where-Object { $_.StartsWith($prefix) })
    if (($phases -join "`n") -cne ($expected -join "`n")) {
        Fail "the uninstall trace control did not capture the expected hook sequence for child $($Trace.ChildStart.ProcessId)"
    }
}

function Invoke-Uninstaller([string] $Directory) {
    $remove = Join-Path $Directory 'uninstall.exe'
    $traceId = [Security.Cryptography.RandomNumberGenerator]::GetInt32(1, [int]::MaxValue)
    $traceName = "torrplay-UNINSTALL-trace-$traceId"
    $traceFile = Join-Path ([IO.Path]::GetTempPath()) "$traceName.log"
    if (Test-Path -LiteralPath $traceFile) { Fail "the uninstall trace file already exists at $traceFile" }
    $sources = @()
    $job = $null
    $launcherId = 0
    $workerId = 0
    $trace = $null
    $launcherSucceeded = $false
    $childTimedOut = $false
    $uninstallTimeoutSeconds = 60
    try {
        foreach ($kind in 'Start', 'Stop') {
            $source = "$traceName-$kind"
            try {
                $query = "SELECT * FROM Win32_Process${kind}Trace"
                # A PID can be reused in another session, and the stop
                # provider can omit the original parent or session.
                Register-CimIndicationEvent -Query $query -SourceIdentifier $source | Out-Null
                $sources += $source
            } catch {
                Write-Warning "NSIS process $kind tracing unavailable: $_"
            }
        }

        # The native launcher can exit before Start-Process attaches its job.
        # Keep tracing independently of how long the launcher wait lasts.
        $job = Start-Job -ArgumentList $remove, $traceId -ScriptBlock {
            $ErrorActionPreference = 'Stop'
            $env:TORRPLAY_NSIS_UNINSTALL_TRACE_ID = $args[1].ToString([Globalization.CultureInfo]::InvariantCulture)
            $PID
            # An immediate uninstall can catch a scanner reading the new
            # executable. Probe here, after tracing and job startup. Cleanup
            # after a partial uninstall may only have uninstall.exe left.
            $executable = Join-Path (Split-Path -Parent $args[0]) 'torrplay-desktop.exe'
            $clock = [Diagnostics.Stopwatch]::StartNew()
            while (Test-Path -LiteralPath $executable) {
                try {
                    [IO.File]::Open($executable, 'Open', 'Read', 'None').Dispose()
                    break
                } catch [IO.IOException] {
                    if (($_.Exception.HResult -band 0xffff) -ne 32 -or $clock.Elapsed.TotalSeconds -ge 10) {
                        throw
                    }
                    Write-Host "Waiting for exclusive access to $executable"
                    Start-Sleep -Milliseconds 500
                }
            }
            $launcher = Start-Process -FilePath $args[0] -ArgumentList '/S' -Wait -PassThru
            [pscustomobject]@{ Id = $launcher.Id; ExitCode = $launcher.ExitCode }
        }
        $uninstallClock = [Diagnostics.Stopwatch]::StartNew()
        if (-not (Wait-Job -Job $job -Timeout $uninstallTimeoutSeconds)) { Fail "the uninstaller at $remove did not exit" }
        $workerId, $launcher = Receive-Job -Job $job -Keep
        $launcherId = $launcher.Id
        Write-Host "NSIS trace: launcher pid=$launcherId exited with $($launcher.ExitCode), install=$Directory"
        if ($launcher.ExitCode -ne 0) { Fail "the uninstaller launcher at $remove exited with $($launcher.ExitCode)" }
        $launcherSucceeded = $true
    } finally {
        try {
            if ($job -and -not $workerId) {
                $workerId = Receive-Job -Job $job -Keep -ErrorAction SilentlyContinue | Select-Object -First 1
            }
            if ($launcherSucceeded) {
                $childTimedOut = Wait-UninstallerChild $sources $traceFile $launcherId $uninstallClock ($uninstallTimeoutSeconds * 1000)
            }
        } catch {
            Write-Warning "Could not wait for the NSIS uninstall child: $_"
        }
        try {
            $trace = Write-UninstallerTrace $sources $traceFile $launcherId $workerId
        } catch {
            Write-Warning "Could not read NSIS uninstall trace: $_"
        } finally {
            if ($job) { Remove-Job -Job $job -Force -ErrorAction SilentlyContinue }
            foreach ($source in $sources) {
                Unregister-Event -SourceIdentifier $source -ErrorAction SilentlyContinue
                Remove-Event -SourceIdentifier $source -ErrorAction SilentlyContinue
            }
            Remove-Item -LiteralPath $traceFile -Force -ErrorAction SilentlyContinue
        }
    }
    if ($childTimedOut) { Fail "the uninstaller child for $Directory did not exit within $uninstallTimeoutSeconds seconds" }
    $trace
}

function Uninstall-TestApplication(
    [string] $Directory = $installDirectory,
    [switch] $KeepHelpShortcuts,
    [scriptblock] $AfterStart,
    [switch] $CaptureTrace
) {
    $trace = $null
    $executable = Join-Path $Directory 'torrplay-desktop.exe'
    if ($AfterStart) {
        Invoke-StagedUninstaller $Directory $AfterStart
    } else {
        $trace = Invoke-Uninstaller $Directory
    }
    if (-not (Wait-Until { -not (Test-Path -Path $uninstallKey) -and -not (Test-Path -LiteralPath $executable) } 60)) {
        $registered = Test-Path -Path $uninstallKey
        $executableExists = Test-Path -LiteralPath $executable
        $failure = "uninstall of $Directory left registration=$registered, desktop executable=$executableExists"
        $remove = Join-Path $Directory 'uninstall.exe'
        if (-not $AfterStart -and $registered -and $executableExists -and
            (Test-Path -LiteralPath $remove -PathType Leaf) -and
            (Get-ItemPropertyValue -LiteralPath $uninstallKey -Name InstallLocation -ErrorAction SilentlyContinue) -eq ('"{0}"' -f $Directory)) {
            # Diagnose the apparent no-op uninstall without passing the original test.
            try {
                Invoke-StagedUninstaller $Directory
                $failure += ". Staged uninstaller exited with 0 and left registration=$(Test-Path -Path $uninstallKey), desktop executable=$(Test-Path -LiteralPath $executable)"
            } catch {
                $failure += ". Staged uninstaller diagnostic: $($_.Exception.Message)"
            }
        }
        Fail $failure
    }
    $removedShortcuts = $sharedHelpShortcuts
    if (-not $KeepHelpShortcuts) { $removedShortcuts += $helpShortcuts }
    if (-not (Wait-Until {
        -not (Test-Path -LiteralPath $Directory) -and
            -not ($removedShortcuts | Where-Object { Test-Path -LiteralPath $_ })
    } 30)) {
        Fail "the uninstaller left $Directory or a Help shortcut"
    }
    Assert-NotInstalled 'after the uninstall' -KeepHelpShortcuts:$KeepHelpShortcuts
    if ($CaptureTrace) { $trace }
}

function Remove-TestShortcuts {
    # Preflight verified these paths were empty before setup ran. Remove links
    # left by a failed test even if their stored targets are invalid.
    foreach ($path in (@($shortcut, $desktopShortcut) + $helpShortcuts + $sharedHelpShortcuts)) {
        try {
            if (Test-Path -LiteralPath $path -PathType Leaf) {
                Remove-Item -LiteralPath $path
            }
        } catch {
            Write-Warning "Could not clean up the test shortcut at ${path}: $_"
        }
    }
}

function Assert-TorrPlayer([bool] $Expected) {
    $directory = Join-Path $installDirectory 'TorrPlayer'
    if (-not $Expected) {
        if (Test-Path -LiteralPath $directory) { Fail 'the omitted TorrPlayer component left files behind' }
        return
    }
    foreach ($file in 'torrplayer.exe', 'torrplay-mpv-surface.exe', 'libmpv-2.dll', 'LICENSE.LGPL', 'NATIVE-NOTICES.txt') {
        if (-not (Test-Path -LiteralPath (Join-Path $directory $file) -PathType Leaf)) {
            Fail "the TorrPlayer component is missing $file"
        }
    }
    $process = Start-Process -FilePath (Join-Path $directory 'torrplayer.exe') `
        -ArgumentList '--surface-version' -NoNewWindow -PassThru
    if (-not $process.WaitForExit(15000)) {
        $process.Kill($true)
        Fail 'the installed TorrPlayer renderer check timed out'
    }
    if ($process.ExitCode -ne 0) { Fail 'the installed TorrPlayer could not load its private renderer' }
}

$previousDownloadDirectory = $env:TORRPLAY_DOWNLOAD_DIR
try {
    $env:TORRPLAY_DOWNLOAD_DIR = $null
    Assert-NotInstalled 'before the test'
    if (Test-Path -LiteralPath $settings) { Fail 'desktop startup settings already exist before the test' }
    $savedInstallLocation = Get-SavedInstallLocation
    $restoreInstallLocation = $true
    Set-SavedInstallLocation $null

    if ($TorrPlayerOnly) {
        $testInstallDirectory = $installDirectory
        $wizardScript = Join-Path $PSScriptRoot 'test-windows-installer-wizard.ps1'
        $arguments = @{
            Edition = 'Application'
            Installer = $Setup
            DownloadDirectory = $env:TEMP
            AllowedHosts = 'example.invalid'
            UseDefaults = $true
        }
        Write-Host '== fresh install and quiet update with TorrPlayer omitted'
        & $wizardScript @arguments -TorrPlayerChoice Omit
        Assert-TorrPlayer $false
        if ((Invoke-Setup -Update) -ne 0) { Fail 'the quiet update without TorrPlayer failed' }
        Assert-TorrPlayer $false
        Uninstall-TestApplication $installDirectory

        Write-Host '== fresh install and quiet update with TorrPlayer selected'
        & $wizardScript @arguments -TorrPlayerChoice Add
        Assert-TorrPlayer $true
        $player = Join-Path $installDirectory 'TorrPlayer/torrplayer.exe'
        $fixture = Join-Path $PSScriptRoot '../client/e2e/fixtures/test-pattern.webm'
        & python (Join-Path $PSScriptRoot 'check-torrplayer-playback.py') $player $fixture
        if ($LASTEXITCODE -ne 0) { Fail 'the installed TorrPlayer did not play the local fixture' }

        Write-Host '== preserve the installation when a component file is in use'
        $dll = Join-Path $installDirectory 'TorrPlayer/libmpv-2.dll'
        $lock = [IO.File]::Open($dll, 'Open', 'Read', 'Read')
        try {
            if ((Invoke-Setup -Update) -ne 1) { Fail 'setup did not refuse the locked component' }
            Invoke-StagedUninstaller $installDirectory -Expected 1
            foreach ($path in $application, $uninstaller, $uninstallKey, $player, $dll) {
                if (-not (Test-Path -LiteralPath $path)) { Fail "the locked operation removed $path" }
            }
        } finally {
            $lock.Dispose()
        }
        if ((Invoke-Setup -Update) -ne 0) { Fail 'the quiet update with TorrPlayer failed' }
        Assert-TorrPlayer $true
        Write-Host '== remove TorrPlayer in the installer'
        & $wizardScript @arguments -TorrPlayerChoice Remove
        Assert-TorrPlayer $false
        Uninstall-TestApplication $installDirectory

        Write-Host '== uninstall the application with TorrPlayer selected'
        & $wizardScript @arguments -TorrPlayerChoice Add
        Assert-TorrPlayer $true
        Uninstall-TestApplication $installDirectory
        Assert-TorrPlayer $false
        Write-Host 'Optional TorrPlayer component tests passed.'
        return
    }

    Write-Host '== refusal while the service edition is installed'
    # From the client's configuration, so the hook's packed copy of its upgrade
    # code cannot drift from what the MSI registers.
    $serviceKey = Get-ServiceEditionKey
    if (Test-Path -Path $serviceKey) { Fail 'the service edition is installed on this computer' }
    # The installer's WebView2 step, which runs before the hook, also aborts
    # with exit code 2 when it cannot install the runtime, so the refusal
    # counts only where the runtime is already installed.
    $webView = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
    $runtime = @("HKLM:\SOFTWARE\WOW6432Node\$webView", "HKLM:\SOFTWARE\$webView", "HKCU:\SOFTWARE\$webView") |
        Where-Object {
            # Strict mode makes a missing key or value an error, not $null.
            try { [bool](Get-ItemPropertyValue -Path $_ -Name pv) } catch { $false }
        }
    if (-not $runtime) { Fail 'the WebView2 runtime is not installed, so a refusal would not show the hook ran' }
    try {
        # A packed product code, as Windows Installer records under it.
        New-Item -Path $serviceKey -Force | Out-Null
        New-ItemProperty -Path $serviceKey -Name '00000000000000000000000000000001' -Value '' -PropertyType String | Out-Null
        $testInstallDirectory = $installDirectory
        $code = Invoke-Setup
        if ($code -ne 2) { Fail "the installer exited with $code beside the service edition, not 2" }
        Assert-NotInstalled 'after a refused install'
    } finally {
        Remove-Item -Path $serviceKey -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Host '== install'
    $code = Invoke-Setup
    if ($code -ne 0) { Fail "the installer exited with $code" }
    if (Test-Path -LiteralPath $settings) { Fail 'the silent installer wrote desktop startup settings' }
    foreach ($path in $installed) {
        if (-not (Test-Path -Path $path)) { Fail "the installer installed no $path" }
    }
    if ((Get-FileHash -Path $license).Hash -ne (Get-FileHash -Path (Join-Path $PSScriptRoot '../LICENSES/MIT.txt')).Hash) {
        Fail "the installer's LICENSE.txt is not TorrPlay's license"
    }
    if (-not (Select-String -Path $notices -Pattern '^GNU Lesser General Public License, version 2\.1$' -Quiet)) {
        Fail 'the third-party notices lack FFmpeg''s license'
    }
    $registered = Get-ItemProperty -Path $uninstallKey
    if ($registered.DisplayName -cne 'TorrPlay') { Fail "the application is registered as $($registered.DisplayName)" }
    $version = $registered.DisplayVersion
    $printed = & $torrplay --version
    if ($LASTEXITCODE -ne 0 -or $printed -cne "torrplay $version") { Fail "torrplay.exe is not version ${version}: $printed" }
    $product = (Get-Item -Path $application).VersionInfo.ProductVersion
    if ($product -notlike "$version*") { Fail "torrplay-desktop.exe is version $product, not $version" }

    $data = (New-Item -ItemType Directory -Path (Join-Path ([System.IO.Path]::GetTempPath()) "torrplay-nsis-$PID")).FullName
    Assert-OfflineHelp $installDirectory $version $data
    $downloads = Join-Path $data 'Média 雪 Downloads'
    New-Item -ItemType Directory -Path $downloads | Out-Null
    $relative = 'Relative Downloads'
    $hostname = 'torrplay.home.arpa'
    $wroteSettings = $true
    if ($Wizard) {
        Uninstall-TestApplication
        $wizardScript = Join-Path $PSScriptRoot 'test-windows-installer-wizard.ps1'
        $wizardArguments = @{
            Edition = 'Application'
            Installer = $Setup
            DownloadDirectory = $downloads
            AllowedHosts = $hostname
        }
        if ($WithTorrPlayer) { $wizardArguments.TorrPlayerChoice = 'Omit' }
        Write-Host '== blank wizard fields check the default download folder without saving settings'
        $defaultData = Join-Path ([Environment]::GetFolderPath('ApplicationData')) 'torrplay\data'
        $defaultDownloads = Join-Path $defaultData 'downloads'
        $newDirectories = @($defaultDownloads, $defaultData, (Split-Path -Parent $defaultData)) |
            Where-Object { -not (Test-Path -LiteralPath $_) }
        $collision = Join-Path $defaultDownloads 'trr_aaaaaaaaaaaaaaaaaaaaaaaaaa.have'
        $collisionCreated = $false
        try {
            New-Item -ItemType Directory -Path $defaultDownloads -Force | Out-Null
            New-Item -ItemType File -Path $collision -Value 'existing TorrPlay resume data' | Out-Null
            $collisionCreated = $true
            & $wizardScript @wizardArguments -UseDefaults -DownloadCollision $collision
            if (Test-Path -LiteralPath $settings) { Fail 'the blank wizard wrote desktop startup settings' }
            Uninstall-TestApplication
        } finally {
            if ($collisionCreated -and (Test-Path -LiteralPath $collision)) {
                Remove-Item -LiteralPath $collision
            }
            foreach ($directory in $newDirectories) {
                if ((Test-Path -LiteralPath $directory -PathType Container) -and
                    -not (Get-ChildItem -LiteralPath $directory -Force | Select-Object -First 1)) {
                    [IO.Directory]::Delete($directory)
                }
            }
        }
        Write-Host '== blank wizard fields check the environment override without saving settings'
        $overrideDownloads = (New-Item -ItemType Directory -Path (Join-Path $data 'Environment Downloads')).FullName
        $collision = Join-Path $overrideDownloads 'trr_aaaaaaaaaaaaaaaaaaaaaaaaaa.have'
        try {
            New-Item -ItemType File -Path $collision -Value 'existing TorrPlay resume data' | Out-Null
            $env:TORRPLAY_DOWNLOAD_DIR = $overrideDownloads
            & $wizardScript @wizardArguments -UseDefaults -DownloadCollision $collision
            if (Test-Path -LiteralPath $settings) { Fail 'the environment override wizard wrote desktop startup settings' }
        } finally {
            $env:TORRPLAY_DOWNLOAD_DIR = $null
            if (Test-Path -LiteralPath $collision) { Remove-Item -LiteralPath $collision }
        }
        Uninstall-TestApplication

        if ($settingsDirectoryExisted) {
            Write-Host '== skipping the settings path collision because the settings directory already exists'
        } else {
            Write-Host '== a failed settings save leaves the installation retryable'
            New-Item -ItemType File -Path $settingsDirectory | Out-Null
            try {
                & $wizardScript @wizardArguments -ApplicationFailure Settings
                Assert-NotInstalled 'after a failed settings save'
            } finally {
                Remove-Item -LiteralPath $settingsDirectory
            }
        }
        Write-Host '== a failed application copy rolls back the initial settings'
        New-Item -ItemType Directory -Path $application | Out-Null
        try {
            & $wizardScript @wizardArguments -ApplicationFailure Copy
            if (Test-Path -LiteralPath $settings) { Fail 'a failed copy left behind the wizard settings' }
        } finally {
            Remove-Item -LiteralPath $application
        }
        Assert-NotInstalled 'after a failed application copy'
        Write-Host '== reject an unwritable download folder and finish setup with a writable one'
        $unwritable = (New-Item -ItemType Directory -Path (Join-Path $data 'Média 雪 Read Only')).FullName
        $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
        $denyWrite = [System.Security.AccessControl.FileSystemAccessRule]::new($identity, 'Write', 'Deny')
        $acl = Get-Acl -LiteralPath $unwritable
        $acl.AddAccessRule($denyWrite)
        Set-Acl -LiteralPath $unwritable -AclObject $acl
        & $wizardScript @wizardArguments -UnwritableDownloadDirectory $unwritable
        if (-not (Test-Path -LiteralPath $settings)) { Fail 'the wizard did not write desktop startup settings' }
    } else {
        $setupSettings = Join-Path $data 'setup.env'
        Set-Content -LiteralPath $setupSettings -Encoding unicode -Value @(
            "TORRPLAY_DOWNLOAD_DIR=$downloads", "TORRPLAY_ALLOWED_HOSTS=$hostname")
        & $torrplay validate-installer-settings $setupSettings $settings
        if ($LASTEXITCODE -ne 0) { Fail 'the installed settings helper refused valid settings' }
    }

    Write-Host '== the installed application uses both startup settings'
    $start = [System.Diagnostics.ProcessStartInfo]::new($application)
    $start.UseShellExecute = $false
    foreach ($argument in @('--data-dir', $data, '--listen', "127.0.0.1:$port", '--log-level', 'info')) {
        $start.ArgumentList.Add($argument)
    }
    [void] $start.Environment.Remove('TORRPLAY_ALLOWED_HOSTS')
    $running = [System.Diagnostics.Process]::Start($start)
    if (-not (Wait-Until { Test-Ready } 60)) { Fail 'the installed application did not become ready' }
    $listeners = @(Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue |
            Select-Object -ExpandProperty OwningProcess -Unique)
    if ($listeners.Count -ne 1 -or $listeners[0] -ne $running.Id) {
        Fail "the API's listener is not the installed application's process: $listeners"
    }
    $log = Join-Path $data 'logs\torrplay.jsonl'
    Assert-DownloadDirectory $log $downloads
    foreach ($requestHost in @($hostname, 'other.example')) {
        $status = & curl.exe -sS -o NUL -w '%{http_code}' --max-time 2 `
            -H "Host: ${requestHost}:$port" "http://127.0.0.1:$port/api/v1"
        $expected = $requestHost -eq $hostname ? '200' : '421'
        if ($LASTEXITCODE -ne 0 -or $status -ne $expected) {
            Fail "the installed application returned $status for $requestHost, expected $expected"
        }
    }
    Stop-Process -Id $running.Id
    $running.WaitForExit()
    $running = $null

    Write-Host '== relative environment overrides stay relative to the working directory'
    $start.WorkingDirectory = $data
    $start.Environment['TORRPLAY_DOWNLOAD_DIR'] = $relative
    $running = [System.Diagnostics.Process]::Start($start)
    if (-not (Wait-Until { Test-Ready } 60)) { Fail 'the application did not start with a relative download directory' }
    Assert-DownloadDirectory $log $relative
    Stop-Process -Id $running.Id
    $running.WaitForExit()
    $running = $null

    Write-Host '== uninstall'
    $uninstallTrace = Uninstall-TestApplication -CaptureTrace

    Write-Host '== offline help in a custom installation'
    $customDirectory = Join-Path $data 'TorrPlay Média 雪'
    $testInstallDirectory = $customDirectory
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the custom install exited with $code" }
    Assert-OfflineHelp $customDirectory $version $data

    Write-Host '== reinstall keeps the existing Help shortcut when its icon cannot be written'
    $protectedLink = Get-PreferredHelpShortcut
    $shortcutHash = (Get-FileHash -LiteralPath $protectedLink).Hash
    $linkReader = [IO.File]::Open($protectedLink, 'Open', 'Read', 'Read')
    try {
        Invoke-HelpReinstall $customDirectory
    } finally {
        $linkReader.Dispose()
    }
    Assert-OfflineHelp $customDirectory $version $data
    if ((Get-FileHash -LiteralPath $protectedLink).Hash -ne $shortcutHash) {
        Fail 'setup replaced the Help shortcut while another process denied writes'
    }

    Write-Host '== uninstall refuses while Help cannot close'
    $viewerExecutable = Join-Path $customDirectory 'torrplay-desktop.exe'
    # If the Help gate fails, Restart Manager can terminate the process holding
    # the executable open. Keep the lock outside the smoke test process.
    $lockJob = Start-Job -ArgumentList $viewerExecutable -ScriptBlock {
        param($Executable)
        $ErrorActionPreference = 'Stop'
        # Hold the same read-only handle as Help. A scanner can still deny
        # access after setup exits, so retry the actual acquisition here.
        $clock = [Diagnostics.Stopwatch]::StartNew()
        $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
        while ($true) {
            $lease = $null
            try {
                $lease = [IO.File]::Open($Executable, 'Open', 'Read', $share)
                $lease.Lock(0, 1)
                break
            } catch [IO.IOException] {
                if ($lease) { $lease.Dispose() }
                $code = $_.Exception.GetBaseException().HResult -band 0xffff
                if ($code -notin 32, 33 -or $clock.Elapsed.TotalSeconds -ge 10) { throw }
                Start-Sleep -Milliseconds 200
            }
        }
        try {
            Write-Output 'locked'
            Start-Sleep -Seconds 90
        } finally {
            $lease.Dispose()
        }
    }
    try {
        if (-not (Wait-Until {
            $lockJob.State -notin @('NotStarted', 'Running') -or
                (Receive-Job -Job $lockJob -Keep) -eq 'locked'
        } 15) -or (Receive-Job -Job $lockJob) -ne 'locked' -or $lockJob.State -ne 'Running') {
            Fail "the Help lock worker did not lock the executable (job state: $($lockJob.State))"
        }
        Invoke-StagedUninstaller $customDirectory -Expected 1 -ExpectHelpLock
        if ($lockJob.State -ne 'Running') { Fail 'the uninstaller terminated the Help lock worker' }
    } finally {
        Remove-Job -Job $lockJob -Force
    }
    Assert-OfflineHelp $customDirectory $version $data
    if (Test-Path -LiteralPath (Join-Path $customDirectory 'torrplay-help.nsis-update')) {
        Fail 'the failed NSIS uninstall left the Help launch marker'
    }

    $loose = Join-Path $data 'loose'
    New-Item -ItemType Directory -Path $loose | Out-Null
    Copy-Item -LiteralPath (Join-Path $customDirectory 'torrplay.exe') -Destination $loose
    $output = Read-CliHelp (Join-Path $loose 'torrplay.exe') $customDirectory
    if ($output -clike 'Offline help:*') { Fail 'a loose CLI used the help file in its working directory' }

    Write-Host '== update the Help shortcut after reinstalling in a new directory'
    $oldDirectory = $customDirectory
    $customDirectory = Join-Path $data 'TorrPlay moved 雪'
    $testInstallDirectory = $customDirectory
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the setup in the new directory exited with $code" }
    Assert-OfflineHelp $customDirectory $version $data

    $null = Invoke-Uninstaller $oldDirectory
    if (Test-Path -LiteralPath $oldDirectory) { Fail "the old uninstaller left $oldDirectory" }
    $oldDirectory = $null
    Assert-OfflineHelp $customDirectory $version $data
    Uninstall-TestApplication $customDirectory

    Write-Host '== relocate the owned shortcut when the preferred name is occupied'
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the install for the language change test exited with $code" }
    $preferredLink = Get-PreferredHelpShortcut
    $alternateLink = $helpShortcuts | Where-Object { $_ -ne $preferredLink }
    $preferredName = [IO.Path]::GetFileNameWithoutExtension($preferredLink)
    $alternateName = [IO.Path]::GetFileNameWithoutExtension($alternateLink)

    # Model an installation created under the other display language without
    # changing the Windows runner's settings. The rename keeps the file ID.
    Move-Item -LiteralPath $preferredLink -Destination $alternateLink
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($helpShortcutSubKey, $true)
    if ($null -eq $key) { Fail 'the installed application is missing its Help shortcut registration' }
    try {
        $key.SetValue($alternateName, $key.GetValue($preferredName))
        $key.DeleteValue($preferredName)
    } finally {
        $key.Dispose()
    }
    $otherTarget = Join-Path $env:SystemRoot 'explorer.exe'
    [TorrPlaySmoke.ShellLink]::Write($preferredLink, $otherTarget)
    $preferredHash = (Get-FileHash -LiteralPath $preferredLink).Hash

    $newDirectory = Join-Path $data 'TorrPlay alternate 雪'
    Move-Item -LiteralPath $customDirectory -Destination $newDirectory
    $customDirectory = $newDirectory
    $testInstallDirectory = $customDirectory
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the setup with an occupied shortcut name exited with $code" }
    Assert-ShortcutTarget $alternateLink (Join-Path $customDirectory 'torrplay-desktop.exe') '--offline-help'
    Uninstall-TestApplication $customDirectory -KeepHelpShortcuts
    if (Test-Path -LiteralPath $alternateLink) { Fail "uninstall left the owned shortcut $alternateLink" }
    if ((Get-FileHash -LiteralPath $preferredLink).Hash -ne $preferredHash) { Fail "setup or uninstall changed $preferredLink" }
    Remove-Item -LiteralPath $preferredLink

    $programs = [Environment]::GetFolderPath('Programs')
    $fixture = New-Item -ItemType Directory -Path (Join-Path $programs "torrplay-nsis-$PID")
    $shortcutFixtureDirectory = $fixture.FullName
    foreach ($replacement in 'copy', 'symbolic link', 'hard link') {
        Write-Host "== preserve a $replacement used to replace the installed Help shortcut"
        $code = Invoke-Setup $customDirectory
        if ($code -ne 0) { Fail "the install for the replacement test exited with $code" }
        $replacedLink = $helpShortcuts | Where-Object { Test-Path -LiteralPath $_ }
        $originalLink = Join-Path $shortcutFixtureDirectory "original-help-$replacement.lnk"
        Move-Item -LiteralPath $replacedLink -Destination $originalLink
        if ($replacement -eq 'symbolic link') {
            New-Item -ItemType SymbolicLink -Path $replacedLink -Target $originalLink | Out-Null
        } elseif ($replacement -eq 'hard link') {
            New-Item -ItemType HardLink -Path $replacedLink -Target $originalLink | Out-Null
        } else {
            Copy-Item -LiteralPath $originalLink -Destination $replacedLink
        }
        Uninstall-TestApplication $customDirectory -KeepHelpShortcuts
        if ((Get-FileHash -LiteralPath $replacedLink).Hash -ne (Get-FileHash -LiteralPath $originalLink).Hash) {
            Fail "uninstall changed the replacement shortcut $replacedLink"
        }
        Remove-Item -LiteralPath $replacedLink
    }

    Write-Host '== use the alternate Start menu shortcut when the preferred name is occupied'
    [TorrPlaySmoke.ShellLink]::Write($preferredLink, $otherTarget)
    $preferredHash = (Get-FileHash -LiteralPath $preferredLink).Hash
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the install with an existing shortcut exited with $code" }
    Assert-ShortcutTarget $alternateLink (Join-Path $customDirectory 'torrplay-desktop.exe') '--offline-help'
    Uninstall-TestApplication $customDirectory -KeepHelpShortcuts
    if (Test-Path -LiteralPath $alternateLink) { Fail "uninstall left the owned shortcut $alternateLink" }
    if ((Get-FileHash -LiteralPath $preferredLink).Hash -ne $preferredHash) { Fail "setup or uninstall changed $preferredLink" }
    Remove-Item -LiteralPath $preferredLink

    foreach ($reinstall in $false, $true) {
        Write-Host "== preserve a Help shortcut repurposed in place (reinstall first: $reinstall)"
        $code = Invoke-Setup $customDirectory
        if ($code -ne 0) { Fail "the install for the repurposed shortcut test exited with $code" }
        $viewerExecutable = Join-Path $customDirectory 'torrplay-desktop.exe'
        Assert-ShortcutTarget $preferredLink $viewerExecutable '--offline-help'
        $regularLink = Join-Path $data 'regular-app.lnk'
        [TorrPlaySmoke.ShellLink]::Write($regularLink, $viewerExecutable)
        # Truncate in place so the registry's file identity still matches.
        [IO.File]::WriteAllBytes($preferredLink, [IO.File]::ReadAllBytes($regularLink))
        Assert-ShortcutTarget $preferredLink $viewerExecutable
        $repurposedHash = (Get-FileHash -LiteralPath $preferredLink).Hash

        if ($reinstall) {
            $code = Invoke-Setup $customDirectory
            if ($code -ne 0) { Fail "reinstall with the repurposed shortcut exited with $code" }
            Assert-ShortcutTarget $alternateLink $viewerExecutable '--offline-help' `
                -ExpectedAppUserModelId 'org.torrplay.desktop.help'
            if ((Get-FileHash -LiteralPath $preferredLink).Hash -ne $repurposedHash) {
                Fail 'reinstall changed the repurposed Help shortcut'
            }
        }
        Uninstall-TestApplication $customDirectory -KeepHelpShortcuts
        if (Test-Path -LiteralPath $alternateLink) { Fail "uninstall left the owned shortcut $alternateLink" }
        if ((Get-FileHash -LiteralPath $preferredLink).Hash -ne $repurposedHash) {
            Fail 'uninstall changed the repurposed Help shortcut'
        }
        Remove-Item -LiteralPath $preferredLink
    }

    Write-Host '== offline help without shortcuts'
    $code = Invoke-Setup $customDirectory -NoShortcuts
    if ($code -ne 0) { Fail "the /NS install exited with $code" }
    Assert-OfflineHelp $customDirectory $version $data -NoShortcuts
    $originalLinks = @{}
    foreach ($path in $helpShortcuts) {
        [TorrPlaySmoke.ShellLink]::Write($path, (Join-Path $customDirectory 'help\index.html'))
        $originalLinks[$path] = (Get-FileHash -LiteralPath $path).Hash
    }
    Uninstall-TestApplication $customDirectory -KeepHelpShortcuts
    foreach ($path in $helpShortcuts) {
        if ((Get-FileHash -LiteralPath $path).Hash -ne $originalLinks[$path]) { Fail "uninstall changed $path" }
        Remove-Item -LiteralPath $path
    }

    Write-Host '== retry cleanup of an owned shortcut that was locked during uninstall'
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the install for the locked shortcut test exited with $code" }
    $lockedLink = [IO.File]::Open($preferredLink, 'Open', 'Read', 'Read')
    try {
        $null = Invoke-Uninstaller $customDirectory
        # The uninstaller removes its directory before writing the retired state.
        if (-not (Wait-Until {
            -not (Test-Path -LiteralPath $customDirectory) -and
                -not (Test-Path -LiteralPath $uninstallKey) -and
                (Get-ItemPropertyValue -LiteralPath $helpShortcutKey -Name $preferredName -ErrorAction SilentlyContinue) -like '*|retired'
        } 30)) {
            Fail "uninstall did not remove $customDirectory and retire its locked Help shortcut"
        }
        if (-not (Test-Path -LiteralPath $preferredLink)) { Fail 'the test lock did not prevent shortcut deletion' }
        $customDirectory = Join-Path $data 'TorrPlay after locked shortcut 雪'
        $testInstallDirectory = $customDirectory
        $code = Invoke-Setup $customDirectory
        if ($code -ne 0) { Fail "the install while the shortcut was locked exited with $code" }
        Assert-ShortcutTarget $alternateLink (Join-Path $customDirectory 'torrplay-desktop.exe') '--offline-help'
    } finally {
        $lockedLink.Dispose()
    }
    Uninstall-TestApplication $customDirectory

    Write-Host '== retry removal of an executable that was temporarily protected from deletion'
    $code = Invoke-Setup $customDirectory
    if ($code -ne 0) { Fail "the install for the protected executable test exited with $code" }
    $executable = Join-Path $customDirectory 'torrplay-desktop.exe'
    $executableAcl = Get-Acl -LiteralPath $executable
    $owner = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $denyAttributeWrites = [System.Security.AccessControl.FileSystemAccessRule]::new($owner, 'WriteAttributes', 'Deny')
    $executableAcl.AddAccessRule($denyAttributeWrites)
    $restoreAttributeWrites = {
        $executableAcl.RemoveAccessRuleSpecific($denyAttributeWrites)
        Set-Acl -LiteralPath $executable -AclObject $executableAcl
    }
    try {
        # A handle would make Restart Manager shut down the test process.
        # NSIS deletes read-only files by clearing the attribute first.
        (Get-Item -LiteralPath $executable).IsReadOnly = $true
        Set-Acl -LiteralPath $executable -AclObject $executableAcl
        Uninstall-TestApplication $customDirectory -AfterStart {
            param($uninstallerProcess)

            # Tauri deletes the executable before it removes its registration.
            if (-not (Wait-Until { $uninstallerProcess.HasExited -or -not (Test-Path -Path $uninstallKey) } 30)) {
                Fail 'the uninstaller did not reach executable cleanup'
            }
            if ($uninstallerProcess.HasExited) {
                Fail "the uninstaller exited with $($uninstallerProcess.ExitCode) before the test released protection"
            }
            & $restoreAttributeWrites
        }
    } finally {
        if (Test-Path -LiteralPath $executable) {
            & $restoreAttributeWrites
            (Get-Item -LiteralPath $executable).IsReadOnly = $false
        }
    }

} finally {
    $env:TORRPLAY_DOWNLOAD_DIR = $previousDownloadDirectory
    if ($running) {
        Stop-Process -Id $running.Id -ErrorAction SilentlyContinue
    }
    if ($testInstallDirectory) {
        Remove-TestShortcuts
        foreach ($directory in @($oldDirectory, $testInstallDirectory)) {
            if (-not $directory -or -not (Test-Path -LiteralPath (Join-Path $directory 'uninstall.exe'))) { continue }
            try {
                $null = Invoke-Uninstaller $directory
            } catch {
                Write-Warning "Could not uninstall the test installation at ${directory}: $_"
            }
        }
        Remove-TestShortcuts
        if (Test-Path -LiteralPath $helpShortcutKey) {
            Remove-Item -LiteralPath $helpShortcutKey -ErrorAction SilentlyContinue
        }
    }
    if ($restoreInstallLocation) { Set-SavedInstallLocation $savedInstallLocation }
    if ($shortcutFixtureDirectory) {
        Remove-Item -LiteralPath $shortcutFixtureDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
    $keepTestData = ($customDirectory -and (Test-Path -LiteralPath $customDirectory)) -or
        ($oldDirectory -and (Test-Path -LiteralPath $oldDirectory))
    if ($data -and -not $keepTestData) {
        Remove-Item -Recurse -Force -Path $data -ErrorAction SilentlyContinue
    }
    if ($wroteSettings) {
        Remove-Item -LiteralPath $settings -ErrorAction SilentlyContinue
        if (-not $settingsDirectoryExisted -and (Test-Path -LiteralPath $settingsDirectory -PathType Container)) {
            try {
                [IO.Directory]::Delete($settingsDirectory)
            } catch [IO.IOException] {
                Write-Warning "Could not remove the test settings directory $settingsDirectory"
            }
        }
    }
}
if (Test-Path -LiteralPath $settings) { Fail 'desktop startup settings remained after the test' }
# Check the known-success trace after all functional assertions so missing
# telemetry cannot hide an uninstall or cleanup failure.
Write-Host '== verify the normal NSIS uninstall trace'
Assert-UninstallerTrace $uninstallTrace
Write-Host 'all installer tests passed'
