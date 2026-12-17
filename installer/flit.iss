#define MyAppName "Flit"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "Flit"
#define MyAppExeName "flit.exe"

[Setup]
AppId={{7E4B0C52-3F6D-4A0B-9D1B-5A8A2B9C6E41}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\Flit
UsePreviousAppDir=no
DisableDirPage=no
DefaultGroupName=Flit
DisableProgramGroupPage=yes
AllowNoIcons=yes
; Offer both install modes: all users (Program Files, UAC) or only me (Local AppData, no UAC).
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
; The native host manifest, startup entry and user data are intentionally per-user even in an
; all-users install; each Windows user can repair/register the browser host from Flit Settings.
UsedUserAreasWarning=no
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist\installer
OutputBaseFilename=Flit-Setup-{#MyAppVersion}
SetupIconFile=..\assets\logo\flit.ico
UninstallDisplayIcon={app}\flit.exe
LicenseFile=..\LICENSE
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
MinVersion=10.0
VersionInfoVersion=0.1.0.0
VersionInfoProductName=Flit
VersionInfoDescription=Flit Setup
VersionInfoCompany=Flit
VersionInfoCopyright=GPL-3.0-or-later

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "startup"; Description: "Start Flit when Windows starts (minimized to the tray)"; GroupDescription: "Startup:"

[Files]
Source: "..\dist\Flit\flit.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\Flit\flit-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\Flit\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\Flit\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\Flit\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\Flit\extension\*"; DestDir: "{app}\extension"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\Flit"; Filename: "{app}\flit.exe"
Name: "{group}\Flit browser extension folder"; Filename: "{app}\extension"
Name: "{group}\Uninstall Flit"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Flit"; Filename: "{app}\flit.exe"; Tasks: desktopicon

[Registry]
; Optional startup task. The in-app Settings toggle writes the same per-user value.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Flit"; ValueData: """{app}\flit.exe"" --tray"; Tasks: startup; Flags: uninsdeletevalue

; Remove native-messaging host registrations on uninstall. These keys are created by
; Flit's Settings > Register browser host button when the user sets up the extension.
Root: HKCU; Subkey: "Software\Google\Chrome\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Chromium\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Microsoft\Edge\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey

[Run]
Filename: "{app}\flit.exe"; Parameters: "--init-defaults --download-dir ""{code:GetDownloadDir}"""; Flags: runhidden waituntilterminated; StatusMsg: "Creating your download folders..."
Filename: "{app}\flit.exe"; Parameters: "--register-browser-host"; Flags: runhidden waituntilterminated; StatusMsg: "Registering browser extension helper..."
Filename: "{app}\flit.exe"; Description: "{cm:LaunchProgram,Flit}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Remove the native-host manifest written by Flit. User data (downloads database, config, logs)
; under %LOCALAPPDATA%\Flit is intentionally left in place on uninstall.
Type: filesandordirs; Name: "{localappdata}\Flit\native-host"

[Code]
var
  DownloadDirPage: TInputDirWizardPage;

function GetDefaultDownloadDir(): String;
var
  ParamValue, UserProfile: String;
begin
  ParamValue := ExpandConstant('{param:DOWNLOADDIR|}');
  if ParamValue <> '' then
    Result := ParamValue
  else
  begin
    UserProfile := GetEnv('USERPROFILE');
    if UserProfile = '' then
      UserProfile := ExpandConstant('{userdocs}');
    Result := AddBackslash(UserProfile) + 'Downloads\Flit';
  end;
end;

procedure InitializeWizard();
begin
  DownloadDirPage := CreateInputDirPage(wpSelectDir,
    'Choose download folder',
    'Where should Flit save downloaded files?',
    'Setup creates category folders for normal downloads (Video, Music, Compressed, Images, Documents, Programs, Other) and a Torrents folder inside this folder. You can change this later in Flit Settings.',
    False,
    'New Folder');
  DownloadDirPage.Add('Download folder:');
  DownloadDirPage.Values[0] := GetDefaultDownloadDir();
end;

function GetDownloadDir(Param: String): String;
begin
  if DownloadDirPage <> nil then
    Result := DownloadDirPage.Values[0]
  else
    Result := GetDefaultDownloadDir();
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Dir, Pf, Pf86: String;
begin
  Result := True;
  if CurPageID = wpSelectDir then
  begin
    if not IsAdminInstallMode then
    begin
      Dir := Uppercase(WizardDirValue);
      Pf := Uppercase(ExpandConstant('{commonpf}'));
      Pf86 := Uppercase(ExpandConstant('{commonpf32}'));
      if ((Length(Dir) >= Length(Pf)) and (Copy(Dir, 1, Length(Pf)) = Pf)) or
         ((Length(Dir) >= Length(Pf86)) and (Copy(Dir, 1, Length(Pf86)) = Pf86)) then
      begin
        MsgBox('That folder needs administrator rights.' + #13#10#13#10 +
               'Choose a folder under your user profile, or go back and choose "Install for all users".',
               mbError, MB_OK);
        Result := False;
      end;
    end;
  end
  else if (DownloadDirPage <> nil) and (CurPageID = DownloadDirPage.ID) then
  begin
    if Trim(DownloadDirPage.Values[0]) = '' then
    begin
      MsgBox('Choose a download folder.', mbError, MB_OK);
      Result := False;
    end
    else if not ForceDirectories(DownloadDirPage.Values[0]) then
    begin
      MsgBox('Setup could not create that download folder. Choose another folder.', mbError, MB_OK);
      Result := False;
    end;
  end;
end;
