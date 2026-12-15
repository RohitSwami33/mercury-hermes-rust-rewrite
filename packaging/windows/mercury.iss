; Per-user installer: no administrator rights. Built by scripts/package-windows.ps1 with Inno Setup 6.
#ifndef SourceDir
  #error Pass /DSourceDir=<folder holding Mercury.exe>
#endif
[Setup]
AppId={{6C0B1F4E-5B1D-4C57-9E0C-6E6F7C1D2A90}
AppName=Mercury
AppVersion={#AppVersion}
AppPublisher=Mercury community build
DefaultDirName={localappdata}\Programs\Mercury
; Keep the installed folder and shortcut selection when the previous AppId is found.
UsePreviousAppDir=yes
UsePreviousTasks=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=Mercury-windows-AMD64-setup
SetupIconFile={#SourceDir}\Mercury.ico
UninstallDisplayIcon={app}\Mercury.ico
LicenseFile={#SourceDir}\Notices\Mercury-LICENSE
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
; Use the Windows UI language when available. /LANG=zhHans or /LANG=zhHant overrides it.
ShowLanguageDialog=auto

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "zhHans"; MessagesFile: "compiler:Default.isl,zh-Hans.isl"
Name: "zhHant"; MessagesFile: "compiler:Default.isl,zh-Hant.isl"

[CustomMessages]
english.MercuryDesktopShortcut=Create a desktop shortcut
english.MercuryStart=Start Mercury

[InstallDelete]
; Retire the previous launchers and shortcuts when upgrading in place.
Type: files; Name: "{app}\Hermes.exe"
Type: files; Name: "{app}\Hermes.ico"
Type: files; Name: "{app}\hermes-python-host.exe"
Type: files; Name: "{autoprograms}\Hermes (Rust).lnk"
Type: files; Name: "{autodesktop}\Hermes (Rust).lnk"
; The bundled runtime of an earlier version. User data is elsewhere.
Type: filesandordirs; Name: "{app}\python"
[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: recursesubdirs ignoreversion
[Tasks]
Name: desktopicon; Description: "{cm:MercuryDesktopShortcut}"; Flags: unchecked
[Icons]
Name: "{autoprograms}\Mercury"; Filename: "{app}\Mercury.exe"; IconFilename: "{app}\Mercury.ico"
Name: "{autodesktop}\Mercury"; Filename: "{app}\Mercury.exe"; IconFilename: "{app}\Mercury.ico"; Tasks: desktopicon
[Run]
Filename: "{app}\Mercury.exe"; Description: "{cm:MercuryStart}"; Flags: nowait postinstall skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\Classes\mercury"; ValueType: string; ValueName: ""; ValueData: "URL:Mercury sign-in"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\mercury"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\mercury\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\Mercury.exe"" ""%1"""
