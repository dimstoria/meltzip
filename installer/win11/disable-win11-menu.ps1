<#
.SYNOPSIS
    Disables the Windows 11 top-level File Explorer context menu package for MeltZip.
#>
$ErrorActionPreference = 'Stop'

$existing = Get-AppxPackage -Name 'DmsLabs.MeltZip' -ErrorAction SilentlyContinue
if ($existing) {
    Remove-AppxPackage -Package $existing.PackageFullName
    Write-Host "Paket menu Windows 11 DmsLabs.MeltZip berhasil dihapus."
}
else {
    Write-Host "Paket menu Windows 11 DmsLabs.MeltZip tidak sedang terpasang."
}
