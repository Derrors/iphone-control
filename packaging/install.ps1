# Install iphone-control on Windows for the current user, as install.sh does elsewhere.
# packaging/release.py fills in the first four values, from the archive it has just signed, so each release has its own:
#   irm https://github.com/<publisher>/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm <the same>))) -Uninstall      (or -NoService, -Prefix <folder>)
param([string]$Prefix = $env:IPHONE_CONTROL_PREFIX, [switch]$NoService, [switch]$Uninstall)

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'   # Windows PowerShell downloads many times slower with its progress bar
    $PSNativeCommandUseErrorActionPreference = $false   # PowerShell 7: what a program returns is looked at here
    $publisher = ''
    $version = ''
    $sha256 = ''
    $size = 0
    $name = "iphone-control-v$version-windows-x86_64"

    function Invoke-Program {
        & $exe --instance default @args   # whatever IPHONE_CONTROL_INSTANCE says
        if ($LASTEXITCODE) { throw "iphone-control $args failed" }
    }

    # `iex` runs in the user's own window: a failure must be an error, never `exit`
    if (-not $publisher) { throw "Unbound source installer: download install.ps1 from your publisher's GitHub Release" }
    if (-not [Environment]::Is64BitOperatingSystem) { throw 'No release for 32-bit Windows' }
    $me = New-Object Security.Principal.WindowsPrincipal ([Security.Principal.WindowsIdentity]::GetCurrent())
    if ($me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this in a terminal that is not elevated: iphone-control is installed for your user only'
    }

    if (-not $Prefix) { $Prefix = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs' }
    $dir = Join-Path ([IO.Path]::GetFullPath($Prefix)) 'iphone-control'   # a folder of its own: only this user may write there
    if ($dir -match '[%";]') { throw "Unsupported character in the path: $dir" }
    if ($env:XDG_CONFIG_HOME -and -not [IO.Path]::IsPathRooted($env:XDG_CONFIG_HOME)) { throw 'XDG_CONFIG_HOME must be absolute' }
    foreach ($xdg in 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_RUNTIME_DIR') {
        $kept = 'User', 'Machine' | ForEach-Object { [Environment]::GetEnvironmentVariable($xdg, $_) }
        $here = [Environment]::GetEnvironmentVariable($xdg)
        if ($here -and $kept -notcontains $here) { throw "$xdg is only set in this window, where the service won't see it: set it for your user, or clear it" }
    }
    $exe = Join-Path $dir 'iphone-control.exe'
    $state = Join-Path $dir '.iphone-control-update'
    $config = Join-Path $(if ($env:XDG_CONFIG_HOME) { $env:XDG_CONFIG_HOME } else { Join-Path $env:USERPROFILE '.config' }) 'iphone-control'
    $receiptFile = Join-Path $config 'install-receipt.json'

    # What an owner and a mode without 022 are elsewhere: this user's, SYSTEM's or the administrators', and nobody
    # else's to change. The program checks the same (ictl_fs::win_acl)
    function Assert-Mine([string]$Path) {
        $sid = [Security.Principal.SecurityIdentifier]
        $mine = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value, 'S-1-5-18', 'S-1-5-32-544'
        $write = 0x500D0156   # write, append, delete, change permissions or owner, and the generic forms of them
        $acl = Get-Acl -LiteralPath $Path
        $others = $acl.GetAccessRules($true, $true, $sid) | Where-Object {
            $_.AccessControlType -eq 'Allow' -and ([int]$_.FileSystemRights -band $write) -and
            $mine -notcontains $_.IdentityReference.Value -and
            -not ($_.IdentityReference.Value -eq 'S-1-3-0' -and $_.PropagationFlags -band 2)   # CREATOR OWNER, for new files
        }
        if ($others -or $mine -notcontains $acl.GetOwner($sid).Value) {
            throw "Other users can change $Path. Choose a -Prefix that only you can write to, such as the default one"
        }
    }

    # A folder made here goes again when it turns out to be unsafe
    function Initialize-Folder([string]$Path) {
        $made = -not (Test-Path -LiteralPath $Path)
        if ($made) { $null = New-Item -ItemType Directory -Force -Path $Path }
        try { Assert-Mine $Path } catch {
            if ($made) { Remove-Item -LiteralPath $Path }
            throw
        }
    }

    # Moved into place whole, right after the program it is for; UTF-8 without a byte order mark
    function Save-Receipt($Receipt, [string]$Program) {
        [IO.File]::WriteAllText("$receiptFile.new", ($Receipt | ConvertTo-Json))
        if ($Program) {
            try { Move-Item -LiteralPath $Program -Destination $exe -Force } catch {
                Remove-Item -LiteralPath "$receiptFile.new"
                throw "$exe is in use: close what runs it, then try again"
            }
        }
        Move-Item -LiteralPath "$receiptFile.new" -Destination $receiptFile -Force
    }

    # Whose service is set up: 'this' program's, 'another' one's (built from source, say), or none
    function Get-ServiceOwner([string]$Service) {
        $task = Get-ScheduledTask -TaskPath '\' -TaskName "$Service ($env:USERNAME)" -ErrorAction SilentlyContinue
        if (-not $task) { return }
        if ("$($task.Actions.Arguments)".IndexOf("`"$exe`" service run ", [StringComparison]::OrdinalIgnoreCase) -ge 0) { 'this' } else { 'another' }
    }

    # The user's PATH as it is stored, with its %variables%; writing a variable through .NET tells other programs
    function Set-UserPath([bool]$Add) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        $old = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $kind = if ($old) { $key.GetValueKind('Path') } else { 'ExpandString' }
        $there = ($old -split ';') -contains $dir
        $new = if ($Add -and -not $there) { "$($old.TrimEnd(';'));$dir".TrimStart(';') }
               elseif ($there -and -not $Add) { @($old -split ';' | Where-Object { $_ -ne $dir }) -join ';' }
               else { $old }
        if ($new -ne $old) {
            $key.SetValue('Path', $new, $kind)
            [Environment]::SetEnvironmentVariable('IPHONE_CONTROL_PATH_CHANGED', $null, 'User')
        }
        $key.Close()
    }

    $journal = Join-Path $state 'transaction.json'   # an update that was interrupted may have left no program
    if ($Uninstall -and -not ((Test-Path -LiteralPath $receiptFile) -and ((Test-Path -LiteralPath $exe) -or (Test-Path -LiteralPath $journal)))) {
        throw "No installation at $dir"
    }
    Initialize-Folder $dir
    Initialize-Folder $config
    function Lock-File([string]$Path) {
        try { [IO.File]::Open($Path, 'OpenOrCreate', 'ReadWrite', 'None') } catch {
            throw "An update or another installation is running: try again when it has finished ($Path)"
        }
    }
    # one installation at a time, whatever its folder: they share the receipt
    $installing = Lock-File (Join-Path $config 'install.lock')
    $lock = $null
    try {
        # the updater's own lock: it can't open the file while this has it, nor this while an update has it
        $lockFile = Join-Path $dir '.iphone-control-update.lock'
        $lock = Lock-File $lockFile
        $receipt = $null
        if (Test-Path -LiteralPath $journal) {
            throw "Finish the interrupted update first: & '$("$state\recovery.exe".Replace("'", "''"))' update recover"
        }
        if ((Test-Path -LiteralPath $exe) -or (Test-Path -LiteralPath $receiptFile)) {
            if (Test-Path -LiteralPath $receiptFile) {
                Assert-Mine $receiptFile
                $receipt = Get-Content -LiteralPath $receiptFile -Raw -Encoding UTF8 | ConvertFrom-Json
            }
            if (-not $receipt -or $receipt.publisher -ne $publisher -or $receipt.binary_path -ne $exe -or
                -not (Test-Path -LiteralPath $exe) -or
                (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $receipt.sha256) {
                throw "The installation doesn't match its receipt ($receiptFile). Close its clients, remove $exe and the receipt, and run this again"
            }
            Assert-Mine $exe
        }

        if ($Uninstall) {
            # a running program can't be deleted: found out before the services are gone
            $inUse = "$exe is in use: close the AI clients that run it, remove named instances (iphone-control instance remove <name>), then try again"
            $open = Get-CimInstance Win32_Process -Filter "Name = 'iphone-control.exe'" |
                Where-Object { $_.ExecutablePath -eq $exe -and $_.CommandLine -match ' (mcp|--instance)( |$)' }
            if ($open) { throw $inUse }
            Invoke-Program update policy manual
            if ((Get-ServiceOwner 'iphone-control-viewer') -ne 'another') { Invoke-Program service viewer uninstall }
            if ((Get-ServiceOwner 'iphone-control') -ne 'another') { Invoke-Program service uninstall }
            try { Remove-Item -LiteralPath $exe } catch { throw $inUse }
            Remove-Item -LiteralPath $receiptFile
            # only what the updater made; a folder with anything else in it stays
            Get-ChildItem -LiteralPath $state -Force -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^(recovery\.exe|outcome\.json|replaced-.*)$' } | Remove-Item -Force
            foreach ($file in 'archive', 'candidate.exe') { Remove-Item -LiteralPath "$state\stage\$file" -Force -ErrorAction SilentlyContinue }
            $lock.Close()
            Remove-Item -LiteralPath $lockFile
            foreach ($folder in "$state\stage", $state, $dir) { try { [IO.Directory]::Delete($folder) } catch { } }
            Set-UserPath $false
            $env:Path = @($env:Path -split ';' | Where-Object { $_ -ne $dir }) -join ';'
            Write-Host 'Removed iphone-control. Your configuration and device data are preserved.'
            return
        }

        $owner = Get-ServiceOwner 'iphone-control'
        if ($owner -eq 'another' -and -not $NoService) {
            throw "Another copy of iphone-control has its background service set up. Remove that first, with that copy: iphone-control service uninstall"
        }

        if ($receipt -and $receipt.service -eq 'task') {
            if (-not $owner) {
                if ($NoService) {
                    Invoke-Program update policy manual
                    $receipt.service = 'none'
                    Save-Receipt $receipt
                    Write-Host "Keeping iphone-control $($receipt.version) without its background service."
                    return
                }
                Invoke-Program service install
            }
            Invoke-Program update schedule
            if ($receipt.pinned) {
                Write-Host "Keeping pinned iphone-control $($receipt.version)."
                return
            }
            # it fails when the release can't be looked up (offline, rate limit) but prints its report all the same
            $report = (& $exe --instance default update check --json) -join "`n" | ConvertFrom-Json
            if (-not $report) { throw 'iphone-control update check failed' }
            if ($report.error_code) {
                Write-Host "Could not check for a newer release ($($report.error_code)); keeping iphone-control $($receipt.version)."
                return
            }
            if ($report.availability -ne 'available') {
                Write-Host $report.guidance
                return
            }
            if ($report.install_method -ne 'managed') { throw $report.guidance }
            $lock.Close()   # for the updater
            Invoke-Program update apply
            return
        }

        # none yet, or one without the service: the updater doesn't handle that, this does
        $keep = $receipt -and ($receipt.pinned -or [version]$receipt.version -ge [version]$version)
        if ($keep) {
            Write-Host "Keeping iphone-control $($receipt.version) at $exe."
        } else {
            $temp = Join-Path $dir ".install-$([guid]::NewGuid())"   # where only this user may write
            $null = New-Item -ItemType Directory -Path $temp
            try {
                $archive = Join-Path $temp 'archive.tar.gz'
                Invoke-WebRequest -UseBasicParsing "https://github.com/$publisher/releases/download/v$version/$name.tar.gz" -OutFile $archive
                if ((Get-Item -LiteralPath $archive).Length -ne $size -or
                    (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
                    throw 'The release archive does not match its signed size and SHA-256'
                }
                & "$env:SystemRoot\System32\tar.exe" -xf $archive -C $temp "$name/iphone-control.exe" "$name/env.example"
                if ($LASTEXITCODE) { throw "Can't unpack the release archive" }
                $new = Join-Path $temp "$name\iphone-control.exe"
                if ((& $new --instance default --version) -ne "iphone-control $version") { throw "The program doesn't run or is another version" }
                $receipt = [pscustomobject][ordered]@{
                    schema = 1; publisher = $publisher; target = 'windows-x86_64'; version = $version; binary_path = $exe
                    service = 'none'; pinned = $false; sha256 = (Get-FileHash -LiteralPath $new -Algorithm SHA256).Hash.ToLower()
                }
                Save-Receipt $receipt $new
                Copy-Item -LiteralPath (Join-Path $temp "$name\env.example") -Destination $config
            } finally {
                Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
            }
            Write-Host "Installed iphone-control $version at $exe."
        }
        Set-UserPath $true
        if (($env:Path -split ';') -notcontains $dir) { $env:Path += ";$dir" }
        if (-not $NoService) {
            Invoke-Program service install
            Invoke-Program update policy notify   # the default; an uninstall before left `manual`
            # last: until then, running this again does both again
            $receipt.service = 'task'
            Save-Receipt $receipt
        }
    } finally {
        if ($lock) { $lock.Close() }
        $installing.Close()
    }

    # The phone is reached through Apple's own service: the Store app's, or iTunes'. Only a hint: no error of the Appx
    # module, which PowerShell 7 may not load, makes the installation fail
    $apple = try { Get-AppxPackage AppleInc.AppleDevices -ErrorAction Stop } catch { $null }
    if (-not $apple -and -not (Get-Service 'Apple Mobile Device Service' -ErrorAction SilentlyContinue)) {
        Write-Host "One more thing: install Apple's Apple Devices app, which connects the phone:"
        Write-Host '  winget install --id 9NP83LWLPZ9K --source msstore'
    }
}
