<#
.SYNOPSIS
    Packs (and optionally signs) the Windows 11 MSIX sparse package for MeltZip.
.PARAMETER PfxPath
    Path to a code-signing .pfx certificate matching Publisher="CN=DmsLabs".
.PARAMETER PfxPassword
    Password for the .pfx certificate.
.PARAMETER SelfSigned
    Generates an ephemeral self-signed CN=DmsLabs certificate, signs dist\meltzip-shell.msix,
    exports ONLY the public dist\meltzip-shell.cer, and deletes the private key immediately.
    Never commits private keys to the repository.
#>
param(
    [string]$PfxPath,
    [string]$PfxPassword,
    [switch]$SelfSigned
)

$ErrorActionPreference = 'Stop'

function Find-SdkTool([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kits = 'C:\Program Files (x86)\Windows Kits\10\bin'
    if (Test-Path $kits) {
        $found = Get-ChildItem $kits -Directory | Sort-Object Name -Descending | ForEach-Object {
            Join-Path $_.FullName "x64\$Name"
        } | Where-Object { Test-Path $_ } | Select-Object -First 1
        if ($found) { return $found }
    }
    throw "$Name was not found. Install the Windows 10/11 SDK."
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$pkgDir = Join-Path $PSScriptRoot 'win11\pkg'
$distDir = Join-Path $repoRoot 'dist'
New-Item -ItemType Directory -Force -Path $distDir | Out-Null

$msixPath = Join-Path $distDir 'meltzip-shell.msix'
$cerPath = Join-Path $distDir 'meltzip-shell.cer'

$makeappx = Find-SdkTool 'makeappx.exe'
Write-Host "Packing sparse MSIX with $makeappx..."
& $makeappx pack /d $pkgDir /p $msixPath /nv /o
if ($LASTEXITCODE -ne 0) { throw "makeappx failed with exit code $LASTEXITCODE" }

if ($PfxPath) {
    $signtool = Find-SdkTool 'signtool.exe'
    Write-Host "Signing $msixPath with provided certificate..."
    $args = @('sign', '/fd', 'SHA256', '/f', $PfxPath)
    if ($PfxPassword) { $args += @('/p', $PfxPassword) }
    $args += $msixPath
    & $signtool @args
    if ($LASTEXITCODE -ne 0) { throw "signtool failed with exit code $LASTEXITCODE" }
    if (Test-Path $cerPath) { Remove-Item $cerPath -Force }
}
elseif ($SelfSigned) {
    $signtool = Find-SdkTool 'signtool.exe'
    Write-Host "Generating ephemeral self-signed CN=DmsLabs certificate..."
    $cert = New-SelfSignedCertificate `
        -Type Custom `
        -Subject 'CN=DmsLabs' `
        -KeyUsage DigitalSignature `
        -FriendlyName 'MeltZip Ephemeral Shell Package Cert' `
        -CertStoreLocation 'Cert:\CurrentUser\My' `
        -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}')
    try {
        Export-Certificate -Cert $cert -FilePath $cerPath -Force | Out-Null
        Write-Host "Signing $msixPath with thumbprint $($cert.Thumbprint)..."
        & $signtool sign /fd SHA256 /sha1 $cert.Thumbprint /s My $msixPath
        if ($LASTEXITCODE -ne 0) { throw "signtool failed with exit code $LASTEXITCODE" }
    }
    finally {
        # Discard the private key immediately so it cannot be reused.
        Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force -ErrorAction SilentlyContinue
    }
    Write-Host "Exported public certificate to $cerPath (private key discarded)."
}
else {
    Write-Warning "Built unsigned $msixPath. Pass -PfxPath or -SelfSigned to sign before registering."
}

Write-Host "Done: $msixPath"
