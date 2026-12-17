# Installs diptych-core from its latest release, or updates it:
#
#   irm https://raw.githubusercontent.com/Anfractus/diptych-core/main/install.ps1 | iex
#
# It downloads the program for this computer, checks it against the release's
# SHA256SUMS, puts it in %LOCALAPPDATA%\Programs\diptych-core and adds that
# folder to your PATH. Set DIPTYCH_CORE_INSTALL_DIR to install it elsewhere,
# and DIPTYCH_CORE_NO_PATH=1 to leave your PATH as it is.
#
# To uninstall, run `diptych-core server stop --all` (it ends your terminals),
# then delete the folder and take it off your PATH (Settings > System > About >
# Advanced system settings > Environment Variables).

& {
    $ErrorActionPreference = 'Stop'
    # Downloads are far slower with Windows PowerShell's progress bar.
    $ProgressPreference = 'SilentlyContinue'
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    } catch {
        # Newer PowerShell picks TLS 1.2 or later on its own.
    }

    $from = 'https://github.com/Anfractus/diptych-core/releases/latest/download'
    if ($env:DIPTYCH_CORE_LATEST) { $from = $env:DIPTYCH_CORE_LATEST.TrimEnd('/') }

    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
        throw "diptych-core needs 64-bit Windows; this computer is $arch."
    }
    # Windows on Arm runs the x86_64 program.
    $asset = 'diptych-core-x86_64-pc-windows-msvc.exe'

    $dir = if ($env:DIPTYCH_CORE_INSTALL_DIR) { $env:DIPTYCH_CORE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\diptych-core' }
    $dir = [IO.Path]::GetFullPath($dir)
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $target = Join-Path $dir 'diptych-core.exe'
    $download = Join-Path $dir ".download-$PID.exe"
    $sums = Join-Path $dir ".SHA256SUMS-$PID"

    try {
        Write-Host "Downloading diptych-core for Windows..."
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$from/SHA256SUMS" -OutFile $sums
        } catch {
            throw "Could not download diptych-core's latest release: $($_.Exception.Message)"
        }
        $expected = $null
        foreach ($line in Get-Content -LiteralPath $sums) {
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?(\S+)\s*$' -and $Matches[2] -eq $asset) {
                $expected = $Matches[1].ToLowerInvariant()
            }
        }
        if (-not $expected) { throw "The latest release has no $asset." }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$from/$asset" -OutFile $download
        } catch {
            throw "Could not download $($asset): $($_.Exception.Message)"
        }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $download).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { throw 'The download did not match its checksum. Nothing was installed.' }

        $updated = Test-Path -LiteralPath $target
        if ($updated) {
            # A running program can be moved aside, not overwritten. Copies set
            # aside before go now if nothing runs them any more.
            Get-ChildItem -LiteralPath $dir -Filter 'diptych-core.exe.old*' | Remove-Item -Force -ErrorAction SilentlyContinue
            Rename-Item -LiteralPath $target -NewName "diptych-core.exe.old-$PID"
        }
        Move-Item -LiteralPath $download -Destination $target
        Get-ChildItem -LiteralPath $dir -Filter 'diptych-core.exe.old*' | Remove-Item -Force -ErrorAction SilentlyContinue
    } finally {
        Remove-Item -LiteralPath $download, $sums -Force -ErrorAction SilentlyContinue
    }

    # On the PATH of programs started from now on, and of this window.
    $onPath = $false
    if ($env:DIPTYCH_CORE_NO_PATH) {
        $onPath = @($env:Path -split ';') -contains $dir
    } else {
        try {
            $key = Get-Item -LiteralPath 'HKCU:\Environment'
            # Read as saved, so entries such as %USERPROFILE%\bin stay as they are.
            $saved = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            $parts = @($saved -split ';' | Where-Object { $_ -ne '' })
            if ($parts -notcontains $dir) {
                Set-ItemProperty -LiteralPath 'HKCU:\Environment' -Name Path -Value (($parts + $dir) -join ';') -Type ExpandString
                # Changing a variable tells running programs, such as Explorer, to read them again.
                [Environment]::SetEnvironmentVariable('DIPTYCH_CORE_INSTALLING', '1', 'User')
                [Environment]::SetEnvironmentVariable('DIPTYCH_CORE_INSTALLING', $null, 'User')
            }
            $onPath = $true
        } catch {
            $onPath = $false
        }
        if (@($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
    }

    $version = $null
    try {
        $version = (& $target --version 2>$null | Select-Object -First 1)
    } catch {
        $version = $null
    }
    if (-not $version) {
        Write-Warning ("diptych-core is in $dir, but Windows did not let it start. " +
            'If Smart App Control is on, it blocks diptych-core, which is not code-signed yet.')
        return
    }

    if ($updated) {
        Write-Host "Updated to $version in $dir."
        Write-Host 'Terminals keep running. `diptych-core server stop` moves the server to the new version, and they keep running then too.'
    } else {
        Write-Host "Installed $version in $dir."
    }
    if (-not $onPath) {
        Write-Host "Add $dir to your PATH to run diptych-core from any terminal."
    } elseif (-not $updated) {
        Write-Host 'Run `diptych-core --help` to see what it does. Terminals opened from now on find it on the PATH.'
    }
}
