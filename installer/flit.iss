#if VER < EncodeVer(6,3,0)
  #error "Inno Setup 6.3 or newer is required (runasoriginaluser support)."
#endif

#define MyAppName "Flit"
; build-installer.ps1 passes /DMyAppVersion=<workspace version> from Cargo.toml.
; The fallback keeps manual ISCC compiles working.
#ifndef MyAppVersion
  #define MyAppVersion "0.1.5"
#endif
#define MyAppPublisher "Flit"
#define MyAppExeName "flit.exe"

[Setup]
AppId={{7E4B0C52-3F6D-4A0B-9D1B-5A8A2B9C6E41}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\Flit
UsePreviousAppDir=yes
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
; Flit hides to the tray on WM_CLOSE, so Inno's automatic Restart Manager close would leave the
; process running. We ask Flit to exit gracefully through --exit in PrepareToInstall instead.
CloseApplications=no
RestartApplications=no
MinVersion=10.0
VersionInfoVersion={#MyAppVersion}.0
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
; Remove native-messaging host registrations on uninstall. These keys are created by
; Flit's Settings > Register browser host button when the user sets up the extension.
Root: HKCU; Subkey: "Software\Google\Chrome\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Chromium\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Microsoft\Edge\NativeMessagingHosts\com.flit.host"; ValueType: none; Flags: uninsdeletekey
; Machine-wide default downloads root for all-users installs. New Windows users without their
; own config.toml pick this up on first launch; per-user Settings can still override it.
Root: HKLM; Subkey: "Software\Flit"; ValueType: string; ValueName: "DefaultDownloadDir"; ValueData: "{code:GetDownloadDir}"; Flags: uninsdeletekey; Check: ShouldWriteMachineDownloadRoot

[Run]
Filename: "{app}\flit.exe"; Description: "{cm:LaunchProgram,Flit}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\reg.exe"; Parameters: "delete ""HKCU\Software\Microsoft\Windows\CurrentVersion\Run"" /v ""Flit"" /f"; Flags: runhidden; RunOnceId: "FlitRemoveStartup"

[UninstallDelete]
; Remove the native-host manifest written by Flit. User data (downloads database, config, logs)
; under %LOCALAPPDATA%\Flit is intentionally left in place on uninstall.
Type: filesandordirs; Name: "{localappdata}\Flit\native-host"

[Code]
var
  DownloadDirPage: TInputDirWizardPage;
  HelperWarnings: String;

function ShouldWriteMachineDownloadRoot(): Boolean;
var
  Existing: String;
begin
  // Preserve a custom machine-wide download root selected on the original all-users install
  // when a silent in-app update upgrades Flit. Fresh installs have no value yet.
  Result := IsAdminInstallMode and
    not RegQueryStringValue(HKLM, 'Software\Flit', 'DefaultDownloadDir', Existing);
end;

function FlitIsRunning(): Boolean;
begin
  Result := CheckForMutexes('Local\Flit-SingleInstance');
end;

procedure RequestFlitShutdown();
var
  ResultCode: Integer;
  Exe: String;
begin
  Exe := ExpandConstant('{app}\flit.exe');
  if FileExists(Exe) then
  begin
    try
      ExecAsOriginalUser(Exe, '--exit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    except
      Log('Could not request Flit shutdown through --exit.');
    end;
  end;
end;

function WaitForFlitExit(TimeoutMs: Integer): Boolean;
var
  I: Integer;
begin
  for I := 1 to (TimeoutMs div 100) do
  begin
    if not FlitIsRunning() then
    begin
      Result := True;
      Exit;
    end;
    Sleep(100);
  end;
  Result := not FlitIsRunning();
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  while FlitIsRunning() do
  begin
    RequestFlitShutdown();
    if WaitForFlitExit(8000) then
      Exit;
    if WizardSilent then
    begin
      Result := 'Flit is still running. Exit Flit from the tray before running a silent install.';
      Exit;
    end;
    if MsgBox('Flit is still running.' + #13#10#13#10 +
              'Right-click the Flit icon in the notification area (tray), choose Exit, then click Retry.' + #13#10#13#10 +
              'Click Cancel to abort Setup.', mbError, MB_RETRYCANCEL) = IDCANCEL then
    begin
      Result := 'Flit is still running. Exit Flit from the tray and run Setup again.';
      Exit;
    end;
  end;
end;

procedure AddHelperWarning(const Msg: String);
begin
  Log('Warning: ' + Msg);
  if HelperWarnings <> '' then
    HelperWarnings := HelperWarnings + #13#10 + Msg
  else
    HelperWarnings := Msg;
end;

function RunFlitHelper(const Params, StatusMsg: String): Boolean;
var
  ResultCode: Integer;
  Started: Boolean;
begin
  Result := True;
  if WizardForm <> nil then
    WizardForm.StatusLabel.Caption := StatusMsg;
  ResultCode := -1;
  Started := False;
  try
    Started := ExecAsOriginalUser(ExpandConstant('{app}\flit.exe'), Params,
      ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode);
  except
    Log('ExecAsOriginalUser raised an exception for flit.exe ' + Params);
    Started := False;
  end;
  if not Started then
  begin
    AddHelperWarning('Could not start flit.exe ' + Params + '.');
    Result := False;
  end
  else if ResultCode <> 0 then
  begin
    AddHelperWarning('flit.exe ' + Params + ' failed with exit code ' + IntToStr(ResultCode) + '.');
    Result := False;
  end
  else
    Log('flit.exe ' + Params + ' succeeded.');
end;

function GetDefaultDownloadDir(): String;
var
  ParamValue, UserProfile: String;
begin
  ParamValue := ExpandConstant('{param:DOWNLOADDIR|}');
  if ParamValue <> '' then
    Result := ParamValue
  else if IsAdminInstallMode then
  begin
    // Shared location writable by every local user; corresponds to C:\Users\Public\Downloads\Flit
    // on a default Windows install while following a relocated Public profile.
    Result := AddBackslash(ExtractFileDir(ExpandConstant('{commondocs}'))) + 'Downloads\Flit';
  end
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
    'Setup creates category folders for normal downloads (Video, Music, Compressed, Images, Documents, Programs, Other) and a Torrents folder inside this folder. With "Install for all users" the default is a shared Public Downloads folder; you can change it later in Flit Settings.',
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

function PrepareSharedDownloadDir(const Dir: String): Boolean;
var
  ResultCode: Integer;
  Folders: array[0..7] of String;
  I: Integer;
begin
  Result := ForceDirectories(Dir);
  if not Result then Exit;
  Folders[0] := 'Video';
  Folders[1] := 'Music';
  Folders[2] := 'Compressed';
  Folders[3] := 'Images';
  Folders[4] := 'Documents';
  Folders[5] := 'Programs';
  Folders[6] := 'Other';
  Folders[7] := 'Torrents';
  for I := 0 to 7 do
    ForceDirectories(AddBackslash(Dir) + Folders[I]);
  // Grant Builtin\Users modify rights (SID form works on localized Windows too) on this root
  // only. Do not use /T: recursively changing ACLs on a user-selected parent tree would grant
  // broad write access to unrelated existing files.
  Result := Exec('icacls.exe',
    '"' + Dir + '" /grant *S-1-5-32-545:(OI)(CI)M /Q', '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    if FlitIsRunning() then
    begin
      RequestFlitShutdown();
      if not WaitForFlitExit(10000) and FlitIsRunning() then
      begin
        if not WizardSilent then
          MsgBox('Flit is still running. Exit Flit from the tray and run the uninstaller again.',
                 mbError, MB_OK);
        Abort;
      end;
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Params, DownloadDir: String;
  Failed: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    HelperWarnings := '';
    Failed := False;
    DownloadDir := GetDownloadDir('');
    if IsAdminInstallMode and not PrepareSharedDownloadDir(DownloadDir) then
    begin
      AddHelperWarning('Could not prepare the shared download folder ' + DownloadDir + '.');
      Failed := True;
    end;
    Params := '--init-defaults --download-dir ' + AddQuotes(DownloadDir);
    if not RunFlitHelper(Params, 'Creating your download folders...') then
      Failed := True;
    if not RunFlitHelper('--register-browser-host', 'Registering browser extension helper...') then
      Failed := True;
    if WizardIsTaskSelected('startup') then
    begin
      if not RunFlitHelper('--set-startup', 'Adding Flit to Windows startup...') then
        Failed := True;
    end;
    if Failed then
    begin
      Log('Setup finished, but one or more helper steps failed:' + #13#10 + HelperWarnings);
      if not WizardSilent then
        MsgBox('Flit was installed, but one or more setup steps did not complete:' + #13#10#13#10 +
               HelperWarnings + #13#10#13#10 +
               'You can retry browser host registration from Flit Settings, or run the helper ' +
               'from the installed folder.',
               mbInformation, MB_OK);
    end;
  end;
end;

function IsWithinDir(const Dir, Base: String): Boolean;
begin
  Result := (Dir = Base) or
    ((Length(Dir) > Length(Base)) and (Copy(Dir, 1, Length(Base) + 1) = Base + '\'));
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Dir, Parent, Pf, Pf86, WinDir, Target, Probe, Stamp: String;
  NewDirs: array[0..63] of String;
  NewDirCount, I: Integer;
begin
  Result := True;
  if CurPageID = wpSelectDir then
  begin
    if not IsAdminInstallMode then
    begin
      Dir := Uppercase(WizardDirValue);
      while (Length(Dir) > 0) and (Copy(Dir, Length(Dir), 1) = '\') do
        Delete(Dir, Length(Dir), 1);
      Pf := Uppercase(ExpandConstant('{commonpf}'));
      Pf86 := Uppercase(ExpandConstant('{commonpf32}'));
      WinDir := Uppercase(ExpandConstant('{win}'));
      if IsWithinDir(Dir, Pf) or IsWithinDir(Dir, Pf86) or IsWithinDir(Dir, WinDir) then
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
    Target := Trim(DownloadDirPage.Values[0]);
    if Target = '' then
    begin
      MsgBox('Choose a download folder.', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    if not (((Length(Target) >= 3) and (Target[2] = ':') and (Target[3] = '\')) or
            (Copy(Target, 1, 2) = '\\')) then
    begin
      MsgBox('Enter a full folder path, for example C:\Users\You\Downloads\Flit.', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    // Probe writability with a temporary subfolder and clean up; real creation is left to
    // --init-defaults / first launch so cancelling Setup leaves no folders behind. Record
    // which ancestor directories did not exist beforehand so all newly created folders can be
    // removed bottom-up, and only those.
    NewDirCount := 0;
    Dir := Target;
    while (Length(Dir) > 1) and (Copy(Dir, Length(Dir), 1) = '\') and
          not ((Length(Dir) = 3) and (Dir[2] = ':')) do
      Delete(Dir, Length(Dir), 1);
    while (Dir <> '') and not DirExists(Dir) do
    begin
      if NewDirCount < 64 then
      begin
        NewDirs[NewDirCount] := Dir;
        NewDirCount := NewDirCount + 1;
      end;
      Parent := ExtractFileDir(Dir);
      if (Parent = '') or (Parent = Dir) then
        Break;
      Dir := Parent;
    end;
    Stamp := GetDateTimeString('yyyymmddhhnnss', #0, #0);
    Probe := AddBackslash(Target) + '.flit-setup-probe-' + Stamp;
    if not ForceDirectories(Probe) then
    begin
      RemoveDir(Probe);
      for I := 0 to NewDirCount - 1 do
        RemoveDir(NewDirs[I]);
      MsgBox('Setup could not write to that download folder. Choose another folder.', mbError, MB_OK);
      Result := False;
      Exit;
    end;
    RemoveDir(Probe);
    for I := 0 to NewDirCount - 1 do
      RemoveDir(NewDirs[I]);
  end;
end;
