<#
.SYNOPSIS
    Registers a Windows Task Scheduler task that runs Blocker's privileged session
    recovery once per boot.

.DESCRIPTION
    The recovery entry point is the installed desktop binary in its headless
    helper mode:

        Blocker.exe --elevated resume

    `resume` reconciles an interrupted transaction, migrates legacy state,
    restarts a missing unlock watcher and republishes the public status. It
    writes the hosts file and / or ProgramData\Blocker, so it must actually run
    with administrator rights.

    -RunLevel Highest does NOT grant administrator rights to an ordinary user
    account: it only asks for "as high as this token can go", so a standard user
    would still fail (silently, from Task Scheduler). The task is therefore
    registered to run as SYSTEM, which Task Scheduler only allows when this
    script itself runs from an elevated prompt.

    There is no `blocker.exe` in PATH from any installer, so the path is
    explicit and must be absolute.

.PARAMETER BlockerPath
    Absolute path to Blocker.exe. Defaults to the usual per-machine install
    location.

.PARAMETER TaskName
    Scheduled task name.

.EXAMPLE
    # From an elevated PowerShell prompt:
    .\blocker-resume-task.ps1 -BlockerPath 'C:\Program Files\Blocker\Blocker.exe'

.NOTES
    Requires Windows 10/11 or Windows Server 2016+, and an elevated shell.
    To remove: Unregister-ScheduledTask -TaskName BlockerSessionRecovery -Confirm:$false
#>

param(
    [string]$BlockerPath = "$env:ProgramFiles\Blocker\Blocker.exe",
    [string]$TaskName = "BlockerSessionRecovery",
    [string]$Description = "Restores an active Blocker session and its unlock watcher after reboot"
)

$isAdmin = ([Security.Principal.WindowsPrincipal] `
    [Security.Principal.WindowsIdentity]::GetCurrent()
).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    Write-Error "Run this script from an elevated PowerShell prompt; recovery needs administrator rights."
    exit 1
}

if (-not [System.IO.Path]::IsPathRooted($BlockerPath)) {
    Write-Error "BlockerPath must be an absolute path to Blocker.exe (no PATH lookup)."
    exit 1
}

$fullPath = [System.IO.Path]::GetFullPath($BlockerPath)
if (-not (Test-Path -LiteralPath $fullPath -PathType Leaf)) {
    Write-Error "No executable found at '$fullPath'."
    exit 1
}

$workingDirectory = Split-Path -Parent $fullPath

# The desktop binary only starts its privileged helper behind --elevated; any
# other invocation would try to open the GUI instead of recovering the session.
$action = New-ScheduledTaskAction -Execute $fullPath -Argument "--elevated resume" `
    -WorkingDirectory $workingDirectory

$trigger = New-ScheduledTaskTrigger -AtStartup

$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -ExecutionTimeLimit (New-TimeSpan -Minutes 10) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 5) `
    -MultipleInstances IgnoreNew

# SYSTEM, not the interactive user: this is the only principal Task Scheduler
# can start with administrator rights without a UAC prompt at boot.
$principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest

try {
    Register-ScheduledTask `
        -TaskName $TaskName `
        -Action $action `
        -Trigger $trigger `
        -Settings $settings `
        -Principal $principal `
        -Description $Description `
        -Force | Out-Null
    Write-Host "Registered task '$TaskName' as SYSTEM: '$fullPath --elevated resume'."
} catch {
    Write-Error "Failed to register task: $_"
    exit 1
}
