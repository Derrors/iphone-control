# Install iphone-control on Windows for the current user, as install.sh does elsewhere.
# packaging/release.py fills in the first four values, from the archive it has just signed, so each release has its own:
#   irm https://github.com/<publisher>/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm <the same>))) -Uninstall      (or -NoService, -Prefix <folder>)
param([string]$Prefix = $env:IPHONE_CONTROL_PREFIX, [switch]$NoService, [switch]$Uninstall)

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'   # Windows PowerShell downloads many times slower with its progress bar
    $publisher = ''
    $version = ''
    $sha256 = ''
    $size = 0
    $name = "iphone-control-v$version-windows-x86_64"

    function Invoke-Program {
        & $exe @args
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
    if ($dir -match '[%"]') { throw "Unsupported character in the path: $dir" }
    $exe = Join-Path $dir 'iphone-control.exe'
    $state = Join-Path $dir '.iphone-control-update'
    $config = if ($env:XDG_CONFIG_HOME) { $env:XDG_CONFIG_HOME } else { Join-Path $HOME '.config' }
    $receiptFile = Join-Path $config 'iphone-control\install-receipt.json'

    $receipt = $null
    if ((Test-Path -LiteralPath $exe) -or (Test-Path -LiteralPath $receiptFile)) {
        if (Test-Path -LiteralPath $receiptFile) {
            $receipt = Get-Content -LiteralPath $receiptFile -Raw -Encoding UTF8 | ConvertFrom-Json
        }
        if (-not $receipt -or $receipt.publisher -ne $publisher -or $receipt.binary_path -ne $exe -or
            -not (Test-Path -LiteralPath $exe) -or
            (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $receipt.sha256) {
            throw "The installation doesn't match its receipt ($receiptFile). Close its clients, remove $exe and the receipt, and run this again"
        }
        if (Test-Path -LiteralPath (Join-Path $state 'transaction.json')) {
            throw "Finish the interrupted update first: & '$state\recovery.exe' update recover"
        }
    }

    # The user's PATH as it is stored, with its %variables%; writing a variable through .NET tells other programs
    function Set-UserPath([bool]$Add) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        $old = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $new = @($old -split ';' | Where-Object { $_ -ne $dir }) -join ';'
        if ($Add) { $new = "$($new.TrimEnd(';'));$dir".TrimStart(';') }
        if ($new -ne $old) {
            $key.SetValue('Path', $new, 'ExpandString')
            [Environment]::SetEnvironmentVariable('IPHONE_CONTROL_PATH_CHANGED', $null, 'User')
        }
        $key.Close()
    }

    if ($Uninstall) {
        if (-not $receipt) { throw "No installation at $dir" }
        Invoke-Program update policy manual
        Invoke-Program service viewer uninstall
        Invoke-Program service uninstall
        # a running program can't be deleted: an AI client still has it open
        try { Remove-Item -LiteralPath $exe } catch { throw "$exe is in use: close the AI clients that run it, then try again" }
        Remove-Item -LiteralPath $receiptFile
        Remove-Item -LiteralPath $state -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath (Join-Path $dir '.iphone-control-update.lock') -ErrorAction SilentlyContinue
        if (-not (Get-ChildItem -LiteralPath $dir -Force)) { Remove-Item -LiteralPath $dir }
        Set-UserPath $false
        Write-Host 'Removed iphone-control. Your configuration and device data are preserved.'
        return
    }

    if ($receipt) {
        Write-Host "iphone-control $($receipt.version) is installed at $exe."
        if (-not $NoService -and $receipt.service -eq 'task') {
            Invoke-Program service install
            Invoke-Program update schedule
        }
        Invoke-Program update --yes
        return
    }

    $temp = Join-Path ([IO.Path]::GetTempPath()) "iphone-control-$([guid]::NewGuid())"
    $null = New-Item -ItemType Directory -Path $temp
    try {
        $archive = Join-Path $temp 'archive.tar.gz'
        Invoke-WebRequest -UseBasicParsing "https://github.com/$publisher/releases/download/v$version/$name.tar.gz" -OutFile $archive
        if ((Get-Item -LiteralPath $archive).Length -ne $size -or
            (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
            throw 'The release archive does not match its signed size and SHA-256'
        }
        & "$env:SystemRoot\System32\tar.exe" -xf $archive -C $temp "$name/iphone-control.exe"
        if ($LASTEXITCODE) { throw "Can't unpack the release archive" }
        $new = Join-Path $temp "$name\iphone-control.exe"
        if ((& $new --version) -ne "iphone-control $version") { throw "The program doesn't run or is another version" }
        $null = New-Item -ItemType Directory -Force -Path $dir, (Split-Path $receiptFile)
        Copy-Item -LiteralPath $new -Destination $exe
    } finally {
        Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
    }
    function Save-Receipt([string]$Service) {
        $json = [ordered]@{
            schema = 1; publisher = $publisher; target = 'windows-x86_64'; version = $version; binary_path = $exe
            service = $Service; pinned = $false; sha256 = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLower()
        } | ConvertTo-Json
        [IO.File]::WriteAllText($receiptFile, $json)   # UTF-8 without a byte order mark
    }
    Save-Receipt 'none'
    Set-UserPath $true
    $env:Path += ";$dir"
    if (-not $NoService) {
        Invoke-Program service install
        Save-Receipt 'task'
        Invoke-Program update policy notify   # the default; an uninstall before left `manual`
    }
    Write-Host "Installed iphone-control $version at $exe."

    # The phone is reached through Apple's own service: the Store app's, or iTunes'
    if (-not (Get-AppxPackage AppleInc.AppleDevices) -and -not (Get-Service 'Apple Mobile Device Service' -ErrorAction SilentlyContinue)) {
        Write-Host "One more thing: install Apple's Apple Devices app, which connects the phone:"
        Write-Host '  winget install --id 9NP83LWLPZ9K --source msstore'
    }
}
