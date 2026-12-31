; Inno Setup installer script for Openterface KVM Essential (Windows x64).
;
; Build from the repository root with Inno Setup 6 (ISCC.exe):
;   ISCC.exe /DAppVersion=0.1.0 /DSourceDir=C:\path\to\repo /DOutputDir=C:\path\to\repo\dist packaging\windows\installer.iss
;
; The installer is unsigned and installs per-user (PrivilegesRequired=lowest)
; into {autopf}\Openterface KVM Essential, so no administrator rights are needed.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\.."
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#define AppName "Openterface KVM Essential"
#define AppExeName "openterface-kvm-essential.exe"
; VersionInfoVersion accepts only up to 4 dot-separated numbers, so strip any
; pre-release suffix (e.g. "0.2.0-preview.1" -> "0.2.0") for the binary version.
#define AppVersionNumeric (Pos('-', AppVersion) > 0 ? Copy(AppVersion, 1, Pos('-', AppVersion) - 1) : AppVersion)

[Setup]
AppId={{8D2C2A5E-6F1D-4C8B-9E7E-4B6E2B5E0F31}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=TechxArtisan
AppPublisherURL=https://openterface.com/
AppSupportURL=https://github.com/TechxArtisanStudio/Openterface-KVM-Essential/issues
AppUpdatesURL=https://github.com/TechxArtisanStudio/Openterface-KVM-Essential/releases
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
OutputDir={#OutputDir}
OutputBaseFilename=Openterface-KVM-Essential-{#AppVersion}-windows-x64-setup
SetupIconFile={#SourceDir}\crates\app\assets\AppIcon.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupLogging=yes
VersionInfoVersion={#AppVersionNumeric}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} installer

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\target\release\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Parameters: "--preview"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Parameters: "--preview"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Parameters: "--preview"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
