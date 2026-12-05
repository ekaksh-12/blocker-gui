<#
.SYNOPSIS
    Registers a Windows Task Scheduler task to run Blocker session recovery at user logon.

.DESCRIPTION
    This script creates a scheduled task that runs "blocker --elevated resume" when the
    current user logs on. The task runs with the user's privileges and uses UAC elevation
    for the privileged helper operation.

    Run this script once per user (e.g., from the installer or first-launch setup).

.NOTES
    Requires Windows 10/11 or Windows Server 2016+.
    The blocker executable must be in PATH or provide full path via -BlockerPath.
#>

param(
    [string]$BlockerPath = "blocker.exe",
    [string]$TaskName = "BlockerSessionRecovery",
    [string]$Description = "Restores active Blocker sessions and their watchers after reboot/logon"
)

# Resolve full path to blocker.exe
$fullPath = (Get-Command $BlockerPath -ErrorAction SilentlyContinue).Source
if (-not $fullPath) {
    Write-Error "Could not find '$BlockerPath' in PATH. Specify full path with -BlockerPath."
    exit 1
}

# Define the action: run blocker --elevated resume
$action = New-ScheduledTaskAction -Execute $fullPath -Argument "--elevated resume"

# Trigger: at user logon
$trigger = New-ScheduledTaskTrigger -AtLogOn

# Settings: run only if network available, allow demand start, don't stop on idle
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -StartWhenAvailable `
    -RunOnlyIfNetworkAvailable `
    -ExecutionTimeLimit (New-TimeSpan -Hours 1) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 5)

# Principal: run as the current user (interactive)
$principal = New-ScheduledTaskPrincipal -UserId (whoami) -LogonType Interactive -RunLevel Highest

# Register the task
try {
    Register-ScheduledTask `
        -TaskName $TaskName `
        -Action $action `
        -Trigger $trigger `
        -Settings $settings `
        -Principal $principal `
        -Description $Description `
        -Force
    Write-Host "Registered task '$TaskName' successfully."
} catch {
    Write-Error "Failed to register task: $_"
    exit 1
}