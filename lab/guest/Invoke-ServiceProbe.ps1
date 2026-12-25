<#
    .SYNOPSIS
    Reads the test services of a machine as the Service Control Manager holds
    them, and the logs they wrote, as one JSON document — after doing what
    -Do names, if anything.

    .DESCRIPTION
    Runs in a TigerWinLab guest beside the installers
    (lab\Invoke-ServiceRows.ps1). -Do script-install registers the server the
    way an installer's own script would; -Do operator makes the choices an
    administrator might; -Do hold-open keeps a handle to the server open, as the
    Services console does, until ten seconds after the setup log -Until names
    says that a service is being waited for, or was started; -Do
    reboot-recovery makes the server's failure restart the computer; -Do wait lets time pass in which a
    recovery action would act.
#>
[CmdletBinding()]
param(
    [ValidateSet('', 'script-install', 'operator', 'reboot-recovery', 'hold-open', 'wait')] [string] $Do = '',
    [string] $Until = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$logs = Join-Path $env:ProgramData 'TigerSetupServiceTest'

switch ($Do) {
    'script-install' {
        $program = Join-Path $env:ProgramFiles 'TigerSetupTestService\bin\server.exe'
        $null = New-Service -Name TigerSetupTestServer -DisplayName 'Registered by a script' -StartupType Automatic `
            -BinaryPathName "`"$program`" --service TigerSetupTestServer --log `"$logs\adopted.log`""
        Start-Service TigerSetupTestServer
    }
    'operator' {
        & sc.exe config TigerSetupTestWorker start= demand | Out-Null
        & sc.exe failure TigerSetupTestWorker reset= 60 actions= restart/5000 | Out-Null
        Stop-Service TigerSetupTestWorker
    }
    'hold-open' {
        $hold = @'
$null = New-Item -ItemType Directory -Path (Split-Path -Parent '@HOLDING@') -Force
try {
    $api = Add-Type -Name Services -Namespace Hold -PassThru -MemberDefinition @"
[DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr OpenSCManagerW(string machine, string database, uint access);
[DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr OpenServiceW(IntPtr manager, string name, uint access);
"@
    # SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS: enough to keep a service listed.
    $service = $api::OpenServiceW($api::OpenSCManagerW([NullString]::Value, [NullString]::Value, 1), 'TigerSetupTestServer', 4)
    if ($service -eq [IntPtr]::Zero) { throw "OpenService: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
    Set-Content -LiteralPath '@HOLDING@' -Value "held by $PID"
}
catch { Set-Content -LiteralPath '@HOLDING@' -Value "failed: $_"; exit 1 }
$end = (Get-Date).AddMinutes(5)
while ((Get-Date) -lt $end) {
    if ((Test-Path -LiteralPath '@UNTIL@') -and (Select-String -Quiet -SimpleMatch -LiteralPath '@UNTIL@' -Pattern 'service_waited_for', 'service_started')) { break }
    Start-Sleep -Milliseconds 500
}
Start-Sleep 10
'@.Replace('@HOLDING@', "$logs\holding.txt").Replace('@UNTIL@', $Until)
        Start-Process powershell.exe -WindowStyle Hidden -ArgumentList '-NoProfile', '-EncodedCommand', ([Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($hold)))
        while (-not (Test-Path -LiteralPath "$logs\holding.txt")) { Start-Sleep -Milliseconds 200 }
        Start-Sleep -Milliseconds 200
        $held = Get-Content -LiteralPath "$logs\holding.txt" -Raw
        if ($held -notlike 'held by*') { throw "The server's handle: $held" }
    }
    # A recovery only a caller with the shutdown privilege in effect can write.
    'reboot-recovery' { & sc.exe failure TigerSetupTestServer reset= 60 reboot= 'server down' actions= reboot/600000 | Out-Null }
    'wait' { Start-Sleep 6 }
}

$services = [ordered]@{}
foreach ($name in @('TigerSetupTestServer', 'TigerSetupTestWorker')) {
    $service = Get-CimInstance Win32_Service -Filter "Name='$name'"
    if ($null -eq $service) { continue }
    $key = Get-ItemProperty -LiteralPath "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
    $failure = $(if ($null -ne $key.PSObject.Properties['FailureActions']) { ($key.FailureActions | ForEach-Object { $_.ToString('x2') }) -join '' } else { '' })
    $services[$name] = [ordered]@{
        state = [string] $service.State; processId = [int] $service.ProcessId; start = [string] $service.StartMode
        delayed = [bool] $service.DelayedAutoStart; account = [string] $service.StartName; command = [string] $service.PathName
        displayName = [string] $service.DisplayName; description = [string] $service.Description
        # The number of actions is the fourth DWORD of the structure.
        recoveryActions = $(if ($failure.Length -ge 32) { [Convert]::ToInt32($failure.Substring(24, 2), 16) } else { 0 })
    }
}
$written = [ordered]@{}
foreach ($file in @(Get-ChildItem -LiteralPath $logs -Filter *.log -ErrorAction SilentlyContinue)) {
    $written[$file.BaseName] = @(Get-Content -LiteralPath $file.FullName | ForEach-Object { [string] $_ })
}
[ordered]@{
    bootUtc = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('o')
    services = $services
    logs = $written
} | ConvertTo-Json -Depth 5
