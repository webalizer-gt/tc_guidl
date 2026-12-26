; Inno Setup script for the Windows installer.
; Built by .github/workflows/release.yml:
;   iscc /DAppVersion=2.0.0 installer\tc_guidl.iss
; Expects target\release\tc_guidl.exe, dist\mpv\libmpv-2.dll (+ libmpv-SOURCE.txt)
; and dist\mpv\vulkan\vulkan-1.dll (+ VulkanRT-License.txt).

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{FA059B47-FFAB-4F42-8115-3408FF2F70F2}
AppName=tc_guidl
AppVersion={#AppVersion}
AppVerName=tc_guidl {#AppVersion}
AppPublisher=webalizer-gt
AppPublisherURL=https://github.com/webalizer-gt/tc_guidl
AppSupportURL=https://github.com/webalizer-gt/tc_guidl/issues
AppUpdatesURL=https://github.com/webalizer-gt/tc_guidl/releases
; Per-user installation: no administrator rights needed. The configuration is
; stored in %APPDATA%\tc_guidl and kept on uninstall.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\tc_guidl
DisableProgramGroupPage=yes
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=tc_guidl-{#AppVersion}-windows-setup
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\tc_guidl.exe
UninstallDisplayName=tc_guidl
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "german"; MessagesFile: "compiler:Languages\German.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\tc_guidl.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\mpv\libmpv-2.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\mpv\libmpv-SOURCE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\dist\mpv\VulkanRT-License.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
; Only used when the system has no Vulkan loader (see src/player.rs).
Source: "..\dist\mpv\vulkan\vulkan-1.dll"; DestDir: "{app}\vulkan"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\tc_guidl"; Filename: "{app}\tc_guidl.exe"
Name: "{autodesktop}\tc_guidl"; Filename: "{app}\tc_guidl.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\tc_guidl.exe"; Description: "{cm:LaunchProgram,tc_guidl}"; Flags: nowait postinstall skipifsilent
