param([Parameter()][string]$Invite)

& {
    param([string]$Invite)
    Write-Output 'No account, no email. Works with Claude Code, Codex and the Antigravity CLI.'
    $ErrorActionPreference = 'Stop'
    if ($Invite -and $Invite -cnotmatch '\A[0-9a-f]{64}\z') { throw 'Invalid invitation token.' }
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') {
        throw 'This installer supports x86-64 Windows.'
    }

    $Version = 'CAIX_VERSION_PLACEHOLDER'
    # CAIX_ARTIFACTS_PLACEHOLDER
    if (!$LauncherHash) { throw 'This release has no Windows downloads.' }

    $Bin = Join-Path $env:LOCALAPPDATA 'Programs\caix'
    $Caix = Join-Path $Bin 'caix.exe'
    $Stage = Join-Path $Bin ('.caix-install-' + [guid]::NewGuid())
    $null = New-Item -ItemType Directory -Path $Stage -Force
    try {
        function Get-CaixFile($Url, $Hash, $Name) {
            $Path = Join-Path $Stage $Name
            Invoke-WebRequest -Uri $Url -OutFile $Path -UseBasicParsing -MaximumRedirection 0 -TimeoutSec 90
            if ((Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash -ne $Hash) {
                throw "$Name SHA-256 mismatch."
            }
            return $Path
        }

        $NewCaix = Get-CaixFile $BinaryUrl $BinaryHash 'caix.exe'
        $NewTick = Get-CaixFile $LauncherUrl $LauncherHash 'caix-tick.exe'
        $Reported = & $NewCaix --version
        if ($LASTEXITCODE -ne 0 -or $Reported -cne "caix $Version") {
            throw 'Binary version differs from the installer release.'
        }
        & $NewCaix selftest
        if ($LASTEXITCODE -ne 0) { throw 'The downloaded CAIX binary failed its self-test.' }

        function Move-CaixFile($Source, $Destination) {
            if (!('Caix.Installer' -as [type])) {
                Add-Type -Namespace Caix -Name Installer -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll", EntryPoint = "MoveFileExW",
    ExactSpelling = true, CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
public static extern bool MoveFileEx(string source, string destination, int flags);
'@
            }
            # Replace an existing destination and request a write-through move.
            if (![Caix.Installer]::MoveFileEx($Source, $Destination, 0x9)) {
                throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error())
            }
        }

        function Save-CaixRollback($Contents) {
            $Record = Join-Path $Stage 'caix.rollback'
            $Bytes = [Text.Encoding]::UTF8.GetBytes($Contents)
            $File = [IO.File]::Open($Record, 'CreateNew', 'Write', 'None')
            try {
                $File.Write($Bytes, 0, $Bytes.Length)
                $File.Flush($true)
            } finally {
                $File.Dispose()
            }
            Move-CaixFile $Record (Join-Path $Bin 'caix.rollback')
        }

        function Install-CaixFile($Source, $Hash, $Name) {
            $Path = Join-Path $Bin "$Name.exe"
            if (!(Test-Path -LiteralPath $Path -PathType Leaf)) {
                Move-CaixFile $Source $Path
                return
            }
            if ((Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash -eq $Hash) { return }

            # Keep the current path runnable while preparing the backup.
            $Previous = Join-Path $Bin "$Name.previous.exe"
            if (Test-Path -LiteralPath $Previous) {
                $Previous = Join-Path $Bin "$Name.previous-$([guid]::NewGuid()).exe"
            }
            $Backup = Join-Path $Stage "$Name.previous.exe"
            [IO.File]::Copy($Path, $Backup)
            $File = [IO.File]::Open($Backup, 'Open', 'Write', 'None')
            try {
                $File.Flush($true)
            } finally {
                $File.Dispose()
            }
            Move-CaixFile $Backup $Previous

            $Record = Join-Path $Bin 'caix.rollback'
            $Saved = $null
            if ($Name -eq 'caix') {
                if ([IO.File]::Exists($Record)) { $Saved = [IO.File]::ReadAllText($Record) }
                Save-CaixRollback ([IO.Path]::GetFileName($Previous) + "`n")
            }
            try {
                Move-CaixFile $Source $Path
            } catch {
                if ($Name -eq 'caix') {
                    if ($null -eq $Saved) { [IO.File]::Delete($Record) }
                    else { Save-CaixRollback $Saved }
                }
                throw
            }
        }

        # Serialize the swaps with the signed updater for every job using this binary.
        $UpdateLock = [IO.File]::Open((Join-Path $Bin '.caix-update.lock'), 'OpenOrCreate', 'ReadWrite', 'ReadWrite')
        try {
            $UpdateLock.Lock(0, 1)
            if (Test-Path -LiteralPath $Caix) {
                $Current = & $Caix --version
                if ($LASTEXITCODE -ne 0 -or $Current -cnotmatch '^caix (\d+\.\d+\.\d+)$') {
                    throw 'Could not read installed CAIX version.'
                }
                if ([version]$Matches[1] -gt [version]$Version) { throw 'The installer would downgrade CAIX.' }
            }
            # The current launcher can use the validated binary while its own file is swapped.
            Install-CaixFile $NewCaix $BinaryHash 'caix'
            Install-CaixFile $NewTick $LauncherHash 'caix-tick'
        } finally {
            $UpdateLock.Dispose()
        }

        function Invoke-Caix {
            & $Caix @args
            if ($LASTEXITCODE -ne 0) { throw "CAIX command failed with exit code $LASTEXITCODE." }
        }

        $State = Invoke-Caix install-state
        if ($State -eq 'local-only') {
            Invoke-Caix report
            Invoke-Caix preview --summary
            if (!$Invite) {
                Write-Output 'Installed for local use. Joining the pilot needs an invite. Request one at https://allowanceindex.tech/join/'
            } else {
                $Answer = ''
                $NonInteractive = [Environment]::GetCommandLineArgs() -match '^[-/]noni\w*$'
                if ([Environment]::UserInteractive -and ![Console]::IsInputRedirected -and
                    ![Console]::IsOutputRedirected -and !$NonInteractive -and
                    !$env:AI_AGENT -and !$env:CODEX_THREAD_ID -and !$env:CLAUDECODE -and !$env:CI) {
                    $Answer = Read-Host 'Join the Allowance Index panel and share these numbers? [y/N]'
                }
                if ($Answer -eq 'y') {
                    if ($Bin -notin ($env:Path -split ';')) { $env:Path += ";$Bin" }
                    Invoke-Caix join --yes --invite $Invite
                    return
                }
                Invoke-Caix store-invite --invite $Invite
                Write-Output 'Installed for local use. To join later, run & "$env:LOCALAPPDATA\Programs\caix\caix.exe" join.'
            }
            Write-Output 'To remove CAIX, run & "$env:LOCALAPPDATA\Programs\caix\caix.exe" uninstall, then delete the caix program folder.'
            return
        } elseif ($State -ne 'enrolled') {
            throw 'Could not determine the CAIX enrollment state.'
        }
        if (!$Invite) {
            Write-Output 'CAIX is already enrolled. Your existing collection jobs continue to run.'
            return
        }
        if ((Get-Command claude -ErrorAction SilentlyContinue) -or
            (Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.local\bin\claude.exe'))) {
            & $Caix connect-claude
            if ($LASTEXITCODE -ne 0) { Write-Warning 'CAIX could not connect the Claude Code status line.' }
        }
        if (Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.gemini\antigravity-cli') -PathType Container) {
            & $Caix connect-antigravity
            if ($LASTEXITCODE -ne 0) { Write-Warning 'CAIX could not connect the Antigravity status line.' }
        }
        Invoke-Caix install-agent
        if ($Bin -notin ($env:Path -split ';')) { $env:Path += ";$Bin" }
        Invoke-Caix tick --report
    } finally {
        Remove-Item -LiteralPath $Stage -Recurse -Force
    }
} $Invite
