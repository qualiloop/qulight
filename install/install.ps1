# Install Qulight Observability (qulight.exe) on Windows.
#
#   irm https://github.com/qualiloop/qulight/releases/latest/download/install.ps1 | iex
#
# What it does: downloads the Windows release zip and the signed SHA256SUMS file, checks the
# signature (with cosign, or else with a logged-in `gh` through the release's build provenance
# attestation) and the zip's SHA-256 against SHA256SUMS, copies qulight.exe into the install
# folder and adds that folder to your user PATH. With neither tool it checks the SHA-256 only
# and warns loudly; -RequireSignature turns that into a failure. No administrator rights needed.
#
# Settings, as parameters when run as a file (.\install.ps1 -Version v0.1.0) or as
# environment variables when piped into iex:
#   -Version  QULIGHT_VERSION       release tag, e.g. v0.1.0 [default: latest]
#   -Dir      QULIGHT_INSTALL_DIR   install folder [default: %LOCALAPPDATA%\Programs\qulight]
#   -Repo     QULIGHT_REPO          GitHub repository [default: qualiloop/qulight]
#             QULIGHT_DOWNLOAD_URL  base URL holding the release files (mirrors, tests)
#   -NoModifyPath                    do not add the folder to the user PATH
#   -RequireSignature                fail unless the signature is verified
#
# Works in Windows PowerShell 5.1 and PowerShell 7.

[CmdletBinding()]
param(
    [string]$Version = $(if ($env:QULIGHT_VERSION) { $env:QULIGHT_VERSION } else { 'latest' }),
    [string]$Dir = $(if ($env:QULIGHT_INSTALL_DIR) { $env:QULIGHT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\qulight' }),
    [string]$Repo = $(if ($env:QULIGHT_REPO) { $env:QULIGHT_REPO } else { 'qualiloop/qulight' }),
    [switch]$NoModifyPath,
    [switch]$RequireSignature
)

# Everything is inside a function called on the last line, so a download cut short runs nothing.
function Install-Qulight {
    param([string]$Version, [string]$Dir, [string]$Repo, [bool]$NoModifyPath, [bool]$RequireSignature)

    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest is far slower with the bar
    # Windows PowerShell 5.1 may default to TLS 1.0; GitHub needs 1.2 or newer.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    function Write-Step([string]$Message) { Write-Host "qulight-install: $Message" }

    # Prebuilt for x86_64; Windows on Arm runs it through its x64 emulation.
    $target = 'x86_64-pc-windows-msvc'
    $archive = "qulight-$target.zip"

    $base = $env:QULIGHT_DOWNLOAD_URL
    if (-not $base) {
        if ($Version -eq 'latest') {
            $base = "https://github.com/$Repo/releases/latest/download"
        } else {
            if (-not $Version.StartsWith('v')) { $Version = "v$Version" }
            $base = "https://github.com/$Repo/releases/download/$Version"
        }
    }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("qulight-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $sums = Join-Path $tmp 'SHA256SUMS'
        Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        if ($Version -eq 'latest' -and -not $env:QULIGHT_DOWNLOAD_URL) {
            foreach ($line in Get-Content -LiteralPath $sums) {
                if ($line -match "^[0-9a-f]{64}  qulight-$target\.fallback-(v[0-9]+\.[0-9]+\.[0-9]+)$") {
                    $Version = $Matches[1]
                    Write-Step "no new build for $target, installing $Version"
                    $base = "https://github.com/$Repo/releases/download/$Version"
                    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
                    break
                }
            }
        }
        Write-Step "downloading $archive ($Version) from $base"
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile (Join-Path $tmp $archive)

        $cosign = Get-Command cosign -ErrorAction SilentlyContinue
        if ($cosign) {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS.sigstore.json" -OutFile (Join-Path $tmp 'SHA256SUMS.sigstore.json')
            $identity = '^https://github\.com/' + [Regex]::Escape($Repo) + '/\.github/workflows/release\.yml@refs/tags/v'
            & $cosign.Source verify-blob `
                --bundle (Join-Path $tmp 'SHA256SUMS.sigstore.json') `
                --certificate-oidc-issuer 'https://token.actions.githubusercontent.com' `
                --certificate-identity-regexp $identity `
                (Join-Path $tmp 'SHA256SUMS') 2>&1 | Out-Null
            if ($LASTEXITCODE -ne 0) { throw 'the signature on SHA256SUMS does not verify; not installing' }
            Write-Step 'signature on SHA256SUMS verified (cosign)'
        } elseif (($gh = Get-Command gh -ErrorAction SilentlyContinue) -and (& { & $gh.Source auth status 2>&1 | Out-Null; $LASTEXITCODE -eq 0 })) {
            # The build provenance attestation of the zip, made by the release workflow.
            & $gh.Source attestation verify (Join-Path $tmp $archive) --repo $Repo `
                --signer-workflow "$Repo/.github/workflows/release.yml" 2>&1 | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "the build provenance attestation of $archive does not verify (gh attestation verify); not installing" }
            Write-Step "signature on $archive verified (gh attestation verify)"
        } elseif ($RequireSignature) {
            throw '-RequireSignature given but neither cosign nor a logged-in gh is available'
        } else {
            foreach ($line in @(
                    '****************************************************************',
                    'the signature was NOT checked: neither cosign nor a logged-in gh',
                    '(GitHub CLI) is available. Only the SHA-256 is checked, and it comes',
                    'from the same place as the archive: it shows the download is whole,',
                    'not that it is genuine. Install cosign or run `gh auth login` and',
                    'run this again, or pass -RequireSignature to refuse to install.',
                    '****************************************************************')) {
                Write-Warning $line
            }
        }

        $expected = $null
        foreach ($line in Get-Content -LiteralPath (Join-Path $tmp 'SHA256SUMS')) {
            $parts = $line -split '\s+', 2
            if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $archive) { $expected = $parts[0].ToLowerInvariant(); break }
        }
        if (-not $expected) { throw "$archive is not listed in SHA256SUMS" }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $tmp $archive)).Hash.ToLowerInvariant()
        if ($expected -ne $actual) { throw "SHA-256 mismatch for $archive (expected $expected, got $actual)" }
        Write-Step 'SHA-256 matches SHA256SUMS'

        Expand-Archive -LiteralPath (Join-Path $tmp $archive) -DestinationPath $tmp -Force
        $exe = Join-Path $tmp "qulight-$target\qulight.exe"
        if (-not (Test-Path -LiteralPath $exe)) { throw "archive does not contain qulight-$target\qulight.exe" }

        # Check the staged program before moving an existing installation.
        $installed = & $exe --version
        if ($LASTEXITCODE -ne 0 -or -not $installed) { throw 'qulight --version failed. Kept the existing installation.' }

        New-Item -ItemType Directory -Force -Path $Dir | Out-Null
        $dest = Join-Path $Dir 'qulight.exe'
        # A running qulight.exe cannot be overwritten, but it can be renamed out of the way.
        $old = $null
        if (Test-Path -LiteralPath $dest) {
            $old = "$dest.old"
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
            Move-Item -LiteralPath $dest -Destination $old -Force
        }
        try {
            Copy-Item -LiteralPath $exe -Destination $dest -ErrorAction Stop
        } catch {
            if ($old) { Move-Item -LiteralPath $old -Destination $dest -Force }
            throw
        }
        if ($old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }

        Write-Step "installed $installed to $dest"

        if (-not $NoModifyPath) {
            $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
            $entries = @($userPath -split ';' | Where-Object { $_ })
            if ($entries -notcontains $Dir) {
                [Environment]::SetEnvironmentVariable('Path', (($entries + $Dir) -join ';'), 'User')
                $env:Path = "$env:Path;$Dir"
                Write-Step "added $Dir to your user PATH (open a new terminal to pick it up)"
            }
        }
        Write-Step 'start it with: qulight serve'
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Qulight -Version $Version -Dir $Dir -Repo $Repo -NoModifyPath $NoModifyPath.IsPresent -RequireSignature $RequireSignature.IsPresent
