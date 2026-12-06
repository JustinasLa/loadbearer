# Install the loadbearer CLI (lb.exe) on Windows from a GitHub release.
#
#   irm https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.ps1 | iex
#
# Downloads the Windows archive, checks it against the release's SHA256SUMS,
# installs lb.exe into %USERPROFILE%\.local\bin (the same place install.sh uses
# in Git Bash) and adds that folder to your user PATH. Works in Windows
# PowerShell 5.1 and PowerShell 7. Windows on Arm runs the x86_64 build.
#
# Settings (environment variables):
#   LB_VERSION         release tag to install, e.g. v0.1.0 (default: the latest release)
#   LB_INSTALL_DIR     where lb.exe goes (default: %USERPROFILE%\.local\bin)
#   LB_NO_MODIFY_PATH  set to 1 to leave your PATH alone
#   LB_REPO            GitHub repo to download from (default: JustinasLa/loadbearer)
#   LB_BASE_URL        download from this URL instead of GitHub (used by the
#                      release workflow's tests)

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'   # the progress bar makes downloads crawl in 5.1

    function Say([string]$msg) { Write-Host "lb-install: $msg" }

    $repo = if ($env:LB_REPO) { $env:LB_REPO } else { 'JustinasLa/loadbearer' }
    $version = if ($env:LB_VERSION) { $env:LB_VERSION } else { 'latest' }
    $installDir = if ($env:LB_INSTALL_DIR) { $env:LB_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }

    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
        throw "lb-install: no prebuilt lb for CPU '$arch'; build from source: cargo install --git https://github.com/$repo"
    }
    $target = 'x86_64-pc-windows-msvc'
    $asset = "lb-$target.zip"

    if ($env:LB_BASE_URL) {
        $base = $env:LB_BASE_URL.TrimEnd('/')
    } elseif ($version -eq 'latest') {
        $base = "https://github.com/$repo/releases/latest/download"
    } else {
        $base = "https://github.com/$repo/releases/download/$version"
    }

    # Windows PowerShell 5.1 may not offer TLS 1.2 by default.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("lb-install-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Say "downloading $asset ($version)"
        $zip = Join-Path $tmp $asset
        $sums = Join-Path $tmp 'SHA256SUMS'
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $zip
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        } catch {
            throw "lb-install: download failed from ${base}: $_"
        }

        $want = $null
        foreach ($line in Get-Content $sums) {
            $parts = $line -split '\s+', 2
            if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $asset) { $want = $parts[0] }
        }
        if (-not $want) { throw "lb-install: $asset is not listed in SHA256SUMS" }
        $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash
        if ($got -ne $want) { throw "lb-install: checksum mismatch for ${asset}: expected $want, got $got" }
        Say 'checksum OK'

        Expand-Archive -Force -LiteralPath $zip -DestinationPath $tmp
        $exe = Join-Path $tmp "lb-$target\lb.exe"
        if (-not (Test-Path -LiteralPath $exe)) { throw "lb-install: archive has no lb-$target\lb.exe" }

        New-Item -ItemType Directory -Force -Path $installDir | Out-Null
        $dest = Join-Path $installDir 'lb.exe'
        $old = Join-Path $installDir '.lb.old.exe'
        Remove-Item -Force -LiteralPath $old -ErrorAction SilentlyContinue
        # Windows can't overwrite a running .exe, but it can rename one.
        if (Test-Path -LiteralPath $dest) { Move-Item -Force -LiteralPath $dest -Destination $old }
        Copy-Item -LiteralPath $exe -Destination $dest
        Remove-Item -Force -LiteralPath $old -ErrorAction SilentlyContinue

        $ver = & $dest --version
        if ($LASTEXITCODE -ne 0) { throw "lb-install: $dest was installed but does not run" }
        Say "installed $ver to $dest"
    } finally {
        Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
    }

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $onPath = ($userPath -split ';') -contains $installDir
    if (-not $onPath) {
        if ($env:LB_NO_MODIFY_PATH -eq '1') {
            Say "note: $installDir is not on your PATH; add it to use lb from any terminal"
        } else {
            $newPath = if ($userPath) { "$userPath;$installDir" } else { $installDir }
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            $env:Path = "$env:Path;$installDir"
            Say "added $installDir to your user PATH (open a new terminal to pick it up)"
        }
    }
    Write-Host ''
    Write-Host 'Next: lb --url http://<daemon>:7878 hosts    # the daemon runs on Linux; see the README'
}
