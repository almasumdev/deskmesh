; Builds dist\DeskMesh-<version>-windows-setup.exe with Inno Setup:
;   cargo build --release -p deskmesh-app
;   ISCC packaging\windows\deskmesh.iss
#define AppVersion GetEnv("DESKMESH_VERSION")
#if AppVersion == ""
  #define AppVersion "0.1.14"
#endif

[Setup]
AppId=DeskMesh
AppName=DeskMesh
AppVersion={#AppVersion}
AppPublisher=Masum
DefaultDirName={autopf}\DeskMesh
DefaultGroupName=DeskMesh
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesInstallIn64BitMode=x64compatible
ArchitecturesAllowed=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=DeskMesh-{#AppVersion}-windows-setup
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\icon.ico
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=no

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "..\..\target\release\deskmesh.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\deskmesh-start.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\crates\deskmesh-app\ui\fonts\OFL.txt"; DestDir: "{app}"; DestName: "Figtree-OFL.txt"; Flags: ignoreversion

[Icons]
Name: "{group}\DeskMesh"; Filename: "{app}\deskmesh-start.exe"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\DeskMesh"; Filename: "{app}\deskmesh-start.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon

[Run]
; Rule names aren't unique and netsh ignores case, so these always name the
; program too, to leave rules for anything else alone.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""DeskMesh"" program=""{app}\deskmesh.exe"""; Flags: runhidden; StatusMsg: "Setting up the firewall..."
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""DeskMesh"" dir=in action=allow protocol=UDP program=""{app}\deskmesh.exe"" profile=any enable=yes"; Flags: runhidden; StatusMsg: "Setting up the firewall..."
Filename: "{app}\deskmesh-start.exe"; Description: "Open DeskMesh"; Flags: postinstall nowait skipifsilent
; After the app updated itself, as it was ended to replace it.
Filename: "{app}\deskmesh-start.exe"; Flags: nowait runasoriginaluser; Check: SelfUpdating

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM deskmesh.exe"; Flags: runhidden; RunOnceId: "StopApp"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""DeskMesh"" program=""{app}\deskmesh.exe"""; Flags: runhidden; RunOnceId: "RemoveRule"

[Code]
function SelfUpdating: Boolean;
begin
  Result := ExpandConstant('{param:SELFUPDATE|0}') = '1';
end;

// An upgrade can't replace the program while it is running.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM deskmesh.exe', '', SW_HIDE,
    ewWaitUntilTerminated, ResultCode);
  Result := '';
end;
