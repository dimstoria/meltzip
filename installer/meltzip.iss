; Inno Setup 6 installer script for meltzip (Windows x64, zero-Admin per-user install)

#define MyAppName "MeltZip"
#define MyAppVersion "0.2.2"
#define MyAppPublisher "DmsLabs"
#define MyAppExeName "meltzip-gui.exe"

[Setup]
AppId={{4A8C3E12-7D5B-4F90-A261-8E3B5C1D904F}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableWelcomePage=no
WizardStyle=modern
SetupIconFile=..\crates\meltzip-gui\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName} (In-Place Archive Extractor)
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes
OutputDir=..\dist
OutputBaseFilename=meltzip-setup-{#MyAppVersion}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
WelcomeLabel1=Selamat datang di Installer {#MyAppName}
WelcomeLabel2=Installer ini akan memasang {#MyAppName} {#MyAppVersion} (ekstraktor arsip in-place untuk ZIP, 7z, TAR, dan RAR) serta menu klik kanan Windows Explorer.%n%nDi Windows 11, installer dapat langsung menampilkan MeltZip di menu klik kanan utama (seperti WinRAR) dengan persetujuan Administrator 1x.
FinishedHeadingLabel=Pemasangan {#MyAppName} selesai
FinishedLabelNoIcons={#MyAppName} siap digunakan. Klik kanan file arsip di Windows Explorer lalu pilih 'MeltZip (In-Place)'.
FinishedLabel={#MyAppName} siap digunakan. Klik kanan file arsip di Windows Explorer lalu pilih 'MeltZip (In-Place)'.
ButtonInstall=&Install
ButtonFinish=&Selesai
ButtonNext=&Lanjut >
ButtonBack=< &Kembali
ButtonCancel=Batal

[Tasks]
Name: "win11menu"; Description: "Tampilkan langsung di menu klik kanan utama Windows 11 (seperti WinRAR, minta UAC 1x)"; GroupDescription: "Integrasi Windows:"; MinVersion: 10.0.22000
Name: "contextmenu"; Description: "Pasang juga menu klasik / Windows 10 ('Show more options')"; GroupDescription: "Integrasi Windows:"
Name: "desktopicon"; Description: "Buat shortcut di Desktop"; GroupDescription: "Shortcut:"; Flags: unchecked

[Files]
Source: "..\target\release\meltzip-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\meltzip.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\meltzip_shell.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\dist\meltzip-shell.msix"; DestDir: "{app}\win11"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\dist\meltzip-shell.cer"; DestDir: "{app}\win11"; Flags: ignoreversion skipifsourcedoesntexist
Source: "win11\enable-win11-menu.ps1"; DestDir: "{app}\win11"; Flags: ignoreversion
Source: "win11\disable-win11-menu.ps1"; DestDir: "{app}\win11"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "In-Place Archive Extractor"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon; Comment: "In-Place Archive Extractor"

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--install-menu"; Flags: runhidden waituntilterminated; Tasks: contextmenu; StatusMsg: "Memasang menu klik kanan Windows Explorer..."
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\win11\enable-win11-menu.ps1"" -Force"; Flags: runhidden waituntilterminated skipifsilent; Tasks: win11menu; StatusMsg: "Mengaktifkan menu klik kanan utama Windows 11 (seperti WinRAR)..."
Filename: "{app}\{#MyAppExeName}"; Description: "Buka {#MyAppName} sekarang"; Flags: nowait postinstall skipifsilent unchecked

[UninstallRun]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--uninstall-menu"; RunOnceId: "RemoveMeltzipContextMenu"; Flags: runhidden waituntilterminated
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -Command ""Get-AppxPackage -Name DmsLabs.MeltZip -ErrorAction SilentlyContinue | Remove-AppxPackage -ErrorAction SilentlyContinue"""; RunOnceId: "RemoveMeltzipWin11Menu"; Flags: runhidden waituntilterminated
