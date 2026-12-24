# Publishes the prod Agio Sync release: a signed NSIS installer and app/latest.json in the Agio Vault R2 bucket.
#
# Run it from the repository root through mise: `mise run release`.
# Needs: AGIO_VAULT_URL (the address is embedded in the app) and AGIO_SYNC_SIGNING_KEY in the shell, a clean working
# tree on the prod branch, and a version newer than the one already published. It never writes a key or a URL to
# the output.

[CmdletBinding()]
param(
    # Release notes shown in the update question. Optional.
    [string]$Notes = "",
    # The path of the Tauri updater private key (minisign). Never committed: it comes from AGIO_SYNC_SIGNING_KEY.
    [string]$KeyPath = $env:AGIO_SYNC_SIGNING_KEY
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Bucket = 'agio-vault'
$Channel = 'prod'
$RequiredBranch = 'prod'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$appDir = Join-Path $repoRoot 'app'

function Write-Step([string]$Message) {
    Write-Host "==> $Message"
}

function Invoke-Checked([string]$FilePath, [string[]]$Arguments, [string]$WorkingDirectory) {
    Push-Location $WorkingDirectory
    try {
        & $FilePath @Arguments
        if ($LASTEXITCODE -ne 0) {
            throw "$FilePath $($Arguments -join ' ') exited with code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
}

# Strict x.y.z only: the same rule the app uses to decide that a release is newer.
function ConvertTo-ReleaseVersion([string]$Value, [string]$Source) {
    if ($Value -notmatch '^\d+\.\d+\.\d+$') {
        throw "$Source is not a plain x.y.z version: '$Value'"
    }
    return [version]$Value
}

# The same installer-name rule as the Worker: a plain `*-setup.exe` name, no path
# separators, no `..`, no control characters. Only a name that passes is ever deleted from R2.
function Test-InstallerName([string]$Name) {
    if ([string]::IsNullOrEmpty($Name)) { return $false }
    if ($Name.Contains('..') -or $Name -match '[\x00-\x1f\x7f]') { return $false }
    return $Name -match '^[^/\\]+-setup\.exe$'
}

# ---------------------------------------------------------------- preconditions (nothing is built before these pass)

if ([string]::IsNullOrWhiteSpace($env:AGIO_VAULT_URL)) {
    throw 'AGIO_VAULT_URL is not set. The release build embeds the Agio Vault address: set it in this shell and run again.'
}
if ([string]::IsNullOrWhiteSpace($KeyPath)) {
    throw 'AGIO_SYNC_SIGNING_KEY is not set. Set it to the path of the updater private key file and run again.'
}
if (-not (Test-Path -LiteralPath $KeyPath -PathType Leaf)) {
    throw "The updater private key was not found at '$KeyPath'. Create it with 'cargo tauri signer generate' and keep it out of the repository."
}

$branch = (git -C $repoRoot rev-parse --abbrev-ref HEAD).Trim()
if ($LASTEXITCODE -ne 0) { throw 'git rev-parse failed: is this a git checkout?' }
if ($branch -ne $RequiredBranch) {
    throw "A prod release is made from '$RequiredBranch', not from '$branch'."
}
$dirty = git -C $repoRoot status --porcelain
if ($LASTEXITCODE -ne 0) { throw 'git status failed.' }
if ($dirty) {
    throw "The working tree is not clean. Commit or stash the changes before a release:`n$dirty"
}

$tauriConf = Get-Content -Raw -LiteralPath (Join-Path $appDir 'tauri.conf.json') | ConvertFrom-Json
$version = [string]$tauriConf.version
[void](ConvertTo-ReleaseVersion $version 'tauri.conf.json version')

$cargoToml = Get-Content -Raw -LiteralPath (Join-Path $appDir 'Cargo.toml')
$cargoVersion = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
if ($cargoVersion -ne $version) {
    throw "Cargo.toml version ($cargoVersion) and tauri.conf.json version ($version) differ. The app reads its version from Cargo.toml: make them equal."
}

$keyText = Get-Content -Raw -LiteralPath $KeyPath
if ([string]::IsNullOrWhiteSpace($keyText)) {
    throw "The updater private key file at '$KeyPath' is empty."
}

$workDir = Join-Path ([IO.Path]::GetTempPath()) ("agio-release-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $workDir | Out-Null

try {
    # ------------------------------------------------------------ the version that is already published

    Write-Step 'Installing wrangler from the lock file'
    Invoke-Checked 'pnpm' @('install', '--frozen-lockfile') $repoRoot

    $publishedPath = Join-Path $workDir 'published-latest.json'
    $publishedVersion = $null
    $previousFile = $null
    Write-Step "Reading the published app/latest.json of the $Channel release"
    $getOutput = & pnpm --dir $repoRoot exec wrangler r2 object get "$Bucket/app/latest.json" --remote --file $publishedPath 2>&1
    $getExit = $LASTEXITCODE
    if ($getExit -eq 0) {
        $published = Get-Content -Raw -LiteralPath $publishedPath | ConvertFrom-Json
        $publishedVersion = [string]$published.version
        Write-Host "    published version: $publishedVersion"
        # The installer of the published release: removed after the new one is live (see the end of the script).
        $fileProperty = $published.PSObject.Properties['file']
        if ($fileProperty -and -not [string]::IsNullOrWhiteSpace([string]$fileProperty.Value)) {
            $previousFile = [string]$fileProperty.Value
        }
    }
    elseif (($getOutput | Out-String) -match 'does not exist|not found|10007') {
        Write-Host '    no release is published yet'
    }
    else {
        throw "Could not read app/latest.json from R2 (wrangler exit $getExit): $($getOutput | Out-String)"
    }

    if ($publishedVersion) {
        $newVersion = ConvertTo-ReleaseVersion $version 'tauri.conf.json version'
        $oldVersion = ConvertTo-ReleaseVersion $publishedVersion 'published app/latest.json version'
        if ($newVersion -le $oldVersion) {
            throw "Version $version is not newer than the published $publishedVersion. Raise the version in tauri.conf.json and Cargo.toml first."
        }
    }

    # ------------------------------------------------------------ build the signed installer

    Write-Step "Building the $Channel installer, version $version, with updater artifacts"
    $env:AGIO_SYNC_CHANNEL = $Channel
    $env:TAURI_SIGNING_PRIVATE_KEY = $keyText
    # The signer asks for a password when the variable is not set, so a key without one needs the empty text.
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = "$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD"
    $updaterConfigPath = Join-Path $workDir 'updater.conf.json'
    [IO.File]::WriteAllText($updaterConfigPath, '{"bundle":{"createUpdaterArtifacts":true}}', [Text.UTF8Encoding]::new($false))
    Invoke-Checked 'cargo' @('tauri', 'build', '--bundles', 'nsis', '--config', $updaterConfigPath) $appDir

    $metadata = (& cargo metadata --no-deps --format-version 1 --manifest-path (Join-Path $appDir 'Cargo.toml')) | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed.' }
    $bundleDir = Join-Path $metadata.target_directory 'release\bundle\nsis'

    $productName = [string]$tauriConf.productName
    $installerName = "${productName}_${version}_x64-setup.exe"
    $installerPath = Join-Path $bundleDir $installerName
    $signaturePath = "$installerPath.sig"
    if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
        throw "The installer was not produced at '$installerPath'."
    }
    if (-not (Test-Path -LiteralPath $signaturePath -PathType Leaf)) {
        throw "The updater signature was not produced at '$signaturePath'. Check the signing key."
    }
    $signature = (Get-Content -Raw -LiteralPath $signaturePath).Trim()

    # The URL carries the file name, so the published name has no spaces.
    $publishedFile = $installerName -replace ' ', '-'

    # ------------------------------------------------------------ upload the installer, then the manifest last

    Write-Step "Uploading $publishedFile"
    Invoke-Checked 'pnpm' @(
        'exec', 'wrangler', 'r2', 'object', 'put', "$Bucket/app/$publishedFile",
        '--file', $installerPath, '--remote', '--content-type', 'application/octet-stream'
    ) $repoRoot

    $manifest = [ordered]@{
        version   = $version
        notes     = if ([string]::IsNullOrWhiteSpace($Notes)) { $null } else { $Notes }
        pub_date  = [DateTime]::UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss'Z'", [Globalization.CultureInfo]::InvariantCulture)
        file      = $publishedFile
        signature = $signature
    }
    $manifestPath = Join-Path $workDir 'latest.json'
    [IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 4), [Text.UTF8Encoding]::new($false))

    Write-Step 'Uploading app/latest.json'
    Invoke-Checked 'pnpm' @(
        'exec', 'wrangler', 'r2', 'object', 'put', "$Bucket/app/latest.json",
        '--file', $manifestPath, '--remote', '--content-type', 'application/json'
    ) $repoRoot

    # ------------------------------------------------------------ keep only the latest installer

    # Runs only after the new app/latest.json is live. A failure here does not fail the release: the new version is
    # already published, so the old installer is only left behind and can be removed by hand.
    $removed = '(nothing)'
    if ($previousFile -and $previousFile -ne $publishedFile) {
        if (-not (Test-InstallerName $previousFile)) {
            Write-Warning "The previous installer name '$previousFile' does not pass the installer name rule, so it is not removed."
        }
        else {
            Write-Step "Removing the previous installer app/$previousFile"
            try {
                Invoke-Checked 'pnpm' @(
                    'exec', 'wrangler', 'r2', 'object', 'delete', "$Bucket/app/$previousFile", '--remote', '--force'
                ) $repoRoot
                $removed = "app/$previousFile"
            }
            catch {
                $removed = 'FAILED'
                Write-Warning "The new version is live, but the previous installer app/$previousFile could not be removed: $($_.Exception.Message)"
                Write-Warning "Retry by hand: pnpm exec wrangler r2 object delete `"$Bucket/app/$previousFile`" --remote"
            }
        }
    }

    $sizeMb = [math]::Round((Get-Item -LiteralPath $installerPath).Length / 1MB, 1)
    Write-Step 'Published'
    Write-Host "    channel:   $Channel"
    Write-Host "    version:   $version"
    Write-Host "    file:      app/$publishedFile ($sizeMb MB)"
    Write-Host "    pub_date:  $($manifest.pub_date)"
    Write-Host "    notes:     $(if ($manifest.notes) { $manifest.notes } else { '(none)' })"
    Write-Host "    removed:   $removed"
}
finally {
    Remove-Item Env:\TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:\TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
}
