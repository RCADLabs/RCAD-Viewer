; RCAD Viewer installer. Build with: ISCC installer\rcad-viewer.iss  (output: dist\)
#define AppName "RCAD Viewer"
#define AppVersion "0.1.0"
#define AppExe "RCAD Viewer.exe"

[Setup]
AppId={{964FD64B-87E9-41FC-A5A1-539CA91F1E19}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=RCAD
DefaultDirName={autopf}\RCAD Viewer
DefaultGroupName=RCAD
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
ChangesAssociations=yes
OutputDir=..\dist
OutputBaseFilename=RCAD-Viewer-Setup-{#AppVersion}
SetupIconFile=..\assets\rcad.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "associate"; Description: "Make RCAD Viewer an option for CAD files (DWG, DXF, STEP, STL, SOLIDWORKS, eDrawings, IGES and more)"; GroupDescription: "File types:"
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "..\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "--register"; Flags: runhidden; Tasks: associate; StatusMsg: "Registering file types..."
Filename: "ms-settings:defaultapps"; Description: "Open Default apps to choose RCAD Viewer for each file type"; Flags: shellexec postinstall skipifsilent unchecked; Tasks: associate
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "--unregister"; Flags: runhidden; RunOnceId: "RemoveFileTypes"
