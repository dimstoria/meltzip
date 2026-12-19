<#
.SYNOPSIS
    Enables the Windows 11 top-level File Explorer right-click menu for MeltZip.
.DESCRIPTION
    Registers the MSIX sparse package (DmsLabs.MeltZip) pointing to the MeltZip install
    folder. If the package is signed with an ephemeral self-signed certificate
    (meltzip-shell.cer), imports its public certificate into LocalMachine\TrustedPeople
    (requires Administrator privileges once).
#>
param(
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

$build = [System.Environment]::OSVersion.Version.Build
if ($build -lt 22000) {
    Write-Host "Menu level atas MSIX hanya dibutuhkan di Windows 11 (build Anda: $build)."
    exit 0
}

$win11Dir = $PSScriptRoot
$installDir = Split-Path -Parent $win11Dir
$msix = Join-Path $win11Dir 'meltzip-shell.msix'
$cer = Join-Path $win11Dir 'meltzip-shell.cer'

if (-not (Test-Path $msix)) {
    Write-Error "File $msix tidak ditemukan. Jalankan installer rilis lengkap atau installer\build-win11-msix.ps1."
    exit 1
}

if (Test-Path $cer) {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator
    )
    if (-not $isAdmin) {
        Write-Host "Meminta izin Administrator untuk mempercayai sertifikat publik meltzip-shell.cer..."
        $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"")
        if ($Force) { $argList += '-Force' }
        $proc = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -ArgumentList $argList
        exit $proc.ExitCode
    }

    $certObj = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2($cer)
    if (-not $Force) {
        Write-Host "Sertifikat publik yang akan ditambahkan ke LocalMachine\TrustedPeople:"
        Write-Host "  Subject   : $($certObj.Subject)"
        Write-Host "  Thumbprint: $($certObj.Thumbprint)"
        $ans = Read-Host "Lanjutkan? (y/N)"
        if ($ans -notin @('y', 'Y')) {
            Write-Host "Dibatalkan."
            exit 0
        }
    }
    Import-Certificate -FilePath $cer -CertStoreLocation 'Cert:\LocalMachine\TrustedPeople' | Out-Null
    Write-Host "Sertifikat publik berhasil dipercaya."
}

$existing = Get-AppxPackage -Name 'DmsLabs.MeltZip' -ErrorAction SilentlyContinue
if ($existing) {
    Remove-AppxPackage -Package $existing.PackageFullName
}

Write-Host "Mendaftarkan sparse package MeltZip -> $installDir ..."
Add-AppxPackage -Path $msix -ExternalLocation $installDir
Write-Host ""
Write-Host "Selesai! Menu 'MeltZip (In-Place)' sekarang aktif di level teratas klik kanan Windows 11."
Write-Host "(Jika belum langsung muncul, tutup & buka ulang File Explorer atau restart explorer.exe.)"
