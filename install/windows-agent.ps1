$ErrorActionPreference = 'Stop'
$Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$Task = "Allowance Index CAIX ${Sid}$($env:CAIX_TASK_SUFFIX)"
$Watch = "Allowance Index CAIX Watch ${Sid}$($env:CAIX_TASK_SUFFIX)"
if ($env:CAIX_WATCH_MODE) {
    $WatchTask = Get-ScheduledTask -TaskName $Watch -ErrorAction SilentlyContinue
    if ($null -ne $WatchTask) {
        if ($env:CAIX_WATCH_MODE -eq 'state') {
            $WatchTask.State.ToString()
        } elseif ($WatchTask.State -ne 'Running') {
            Start-ScheduledTask -TaskName $Watch
        }
    }
    return
}
if (Get-ScheduledTask -TaskName $Watch -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName $Watch
    Unregister-ScheduledTask -TaskName $Watch -Confirm:$false
}
if ($env:CAIX_TASK_XML) {
    $Start = [DateTimeOffset]::UtcNow.AddMinutes(5).ToString('yyyy-MM-ddTHH:mm:sszzz')
    $Xml = $env:CAIX_TASK_XML.Replace('<UserId>CAIX_USER_SID</UserId>', "<UserId>$Sid</UserId>")
    $Xml = $Xml.Replace('<StartBoundary>CAIX_START_TIME</StartBoundary>', "<StartBoundary>$Start</StartBoundary>")
    Register-ScheduledTask -TaskName $Task -Xml $Xml -Force | Out-Null
    $WatchXml = $env:CAIX_WATCH_XML.Replace('<UserId>CAIX_USER_SID</UserId>', "<UserId>$Sid</UserId>")
    Register-ScheduledTask -TaskName $Watch -Xml $WatchXml -Force | Out-Null
    Start-ScheduledTask -TaskName $Watch
} elseif (Get-ScheduledTask -TaskName $Task -ErrorAction SilentlyContinue) {
    Unregister-ScheduledTask -TaskName $Task -Confirm:$false
    # Allow a running tick to close its files and upload subprocess.
    # The CLI then takes the inbox lock and clears enrollment and the queue.
}

if ($env:CAIX_TASK_SUFFIX) { return }

$Key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
try {
    $Value = $Key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if ($null -eq $Value) {
        if (!$env:CAIX_TASK_XML) { return }
        $Kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        $Entries = @()
    } else {
        $Kind = $Key.GetValueKind('Path')
        $Entries = $Value.Split(';')
    }
    $Directory = $env:CAIX_INSTALL_DIRECTORY.Replace('/', '\').TrimEnd([char]'\')
    $Kept = @($Entries | Where-Object {
        [Environment]::ExpandEnvironmentVariables($_.Trim().Trim('"')).Replace('/', '\').TrimEnd([char]'\') -ine $Directory
    })
    if ($env:CAIX_TASK_XML) {
        if ($Kept.Count -eq $Entries.Count) {
            $Kept += $Directory
            [Environment]::SetEnvironmentVariable('Path', ($Kept -join ';'), 'User')
            $Key.SetValue('Path', ($Kept -join ';'), $Kind)
        }
    } elseif ($Kept.Count -ne $Entries.Count) {
        [Environment]::SetEnvironmentVariable('Path', ($Kept -join ';'), 'User')
        if ($Kept.Count) { $Key.SetValue('Path', ($Kept -join ';'), $Kind) }
    }
} finally {
    $Key.Dispose()
}
