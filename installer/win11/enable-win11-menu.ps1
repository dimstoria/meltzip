<#
.SYNOPSIS
    Enables the Windows 11 top-level File Explorer right-click menu for MeltZip.
.DESCRIPTION
    Registers the MSIX sparse package (DmsLabs.MeltZip) pointing to the MeltZip install
    folder. If the package is signed with an ephemeral self-signed certificate
    (meltzip-shell.cer) that is not yet trusted, requests Administrator privileges once
    ONLY to import the public certificate into LocalMachine\TrustedPeople, then registers
    the sparse package under the current user's session.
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
    $certObj = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2($cer)
    $thumbprint = $certObj.Thumbprint
    $alreadyTrusted = Test-Path "Cert:\LocalMachine\TrustedPeople\$thumbprint"

    if (-not $alreadyTrusted) {
        if (-not $Force) {
            Write-Host "Sertifikat publik yang akan ditambahkan ke LocalMachine\TrustedPeople:"
            Write-Host "  Subject   : $($certObj.Subject)"
            Write-Host "  Thumbprint: $thumbprint"
            $ans = Read-Host "Lanjutkan? (y/N)"
            if ($ans -notin @('y', 'Y')) {
                Write-Host "Dibatalkan."
                exit 0
            }
        }

        $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
            [Security.Principal.WindowsBuiltInRole]::Administrator
        )
        if ($isAdmin) {
            Import-Certificate -FilePath $cer -CertStoreLocation 'Cert:\LocalMachine\TrustedPeople' | Out-Null
            Write-Host "Sertifikat publik berhasil dipercaya."
        }
        else {
            Write-Host "Meminta izin Administrator (1x) untuk mempercayai sertifikat publik meltzip-shell.cer..."
            $escapedCer = $cer.Replace("'", "''")
            $elevatedCmd = "Import-Certificate -FilePath '$escapedCer' -CertStoreLocation 'Cert:\LocalMachine\TrustedPeople' | Out-Null"
            try {
                $proc = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList @(
                    '-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', $elevatedCmd
                )
            }
            catch {
                Write-Warning "Izin Administrator dibatalkan. Menu klasik tetap aktif di 'Show more options' (Shift + Klik Kanan)."
                exit 1223
            }
            if ($proc.ExitCode -ne 0) {
                Write-Error "Gagal mengimpor sertifikat publik (exit code $($proc.ExitCode))."
                exit $proc.ExitCode
            }
            Write-Host "Sertifikat publik berhasil dipercaya."
        }
    }
    else {
        Write-Host "Sertifikat publik sudah dipercaya ($thumbprint)."
    }
}

$existing = Get-AppxPackage -Name 'DmsLabs.MeltZip' -ErrorAction SilentlyContinue
if ($existing) {
    Remove-AppxPackage -Package $existing.PackageFullName
}

Write-Host "Mendaftarkan sparse package MeltZip -> $installDir ..."
Add-AppxPackage -Path $msix -ExternalLocation $installDir
Write-Host ""
Write-Host "Selesai! Menu 'MeltZip (In-Place)' sekarang aktif di menu klik kanan utama Windows 11."
Write-Host "(Jika belum langsung muncul, tutup & buka ulang File Explorer atau restart explorer.exe.)"
