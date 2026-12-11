; The p0undUI installer (Inno Setup 6). Build it with scripts\build-installer.ps1,
; which passes the version, the folder of the built programs and the icon.
;
; It installs to the same folder as the earlier install script, so running it
; over an older copy upgrades that copy in place. Settings and the record of
; applied changes live in the user's profile and are not touched.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\target\release"
#endif
#ifndef IconFile
  #define IconFile "..\target\p0undui.ico"
#endif

[Setup]
AppId={{43B4A07B-BDAF-48AD-8894-B28A6E73D501}
AppName=p0undUI
AppVersion={#AppVersion}
AppVerName=p0undUI {#AppVersion}
AppPublisher=p0undUI (open source)
AppPublisherURL=https://p0undtweaks.dev
AppSupportURL=https://github.com/Li4mB/p0und-tweaks/issues
AppUpdatesURL=https://p0undtweaks.dev/#download
AppCopyright=Copyright (c) 2026 Li4mB. MIT licence.
VersionInfoVersion={#AppVersion}
VersionInfoProductName=p0undUI
VersionInfoDescription=p0undUI setup
VersionInfoCopyright=Copyright (c) 2026 Li4mB. MIT licence.
; Program Files: only an administrator can change what is in there, which the
; background part insists on because it runs with administrator rights.
DefaultDirName={autopf}\p0und
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=admin
OutputDir=..\target\installer
OutputBaseFilename=p0undUI-setup-{#AppVersion}
SetupIconFile={#IconFile}
UninstallDisplayIcon={app}\p0und-ui.exe
UninstallDisplayName=p0undUI
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 11.
MinVersion=10.0.22000
; The running programs are stopped by PrepareToInstall below, not by asking
; them to close: closing the background part normally undoes every tweak.
CloseApplications=no

[Files]
Source: "{#SourceDir}\p0und-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\p0und-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\p0und.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\p0undUI"; Filename: "{app}\p0und-ui.exe"

[Run]
Filename: "{app}\p0und-ui.exe"; Description: "Open p0undUI"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
; Every setting has been put back by InitializeUninstall below. Stop what is
; running, put back anything that slipped in meanwhile, remove the logon task.
Filename: "{sys}\schtasks.exe"; Parameters: "/End /TN p0und-agent"; Flags: runhidden; RunOnceId: "p0undEnd"
Filename: "{sys}\taskkill.exe"; Parameters: "/IM p0und-agent.exe /F"; Flags: runhidden; RunOnceId: "p0undKillAgent"
Filename: "{app}\p0und.exe"; Parameters: "revert --all"; Flags: runhidden; RunOnceId: "p0undRevertAgain"
Filename: "{app}\p0und.exe"; Parameters: "uninstall --yes"; Flags: runhidden; RunOnceId: "p0undTask"

[Code]
// Stop the running programs so their files can be replaced. The background
// part is ended, not asked to quit: quitting undoes every tweak. Ended, the
// always-on tweaks stay on and stay recorded; anything set only for a game
// that is open is put back when the new background part starts.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\schtasks.exe'), '/End /TN p0und-agent', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM p0und-ui.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM p0und-agent.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(700);
  Result := '';
end;

// Register the logon task for the background part and start it. If that
// fails the person is told what to run, rather than left with an app whose
// switch does nothing.
procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
  Ok: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    Ok := Exec(ExpandConstant('{app}\p0und.exe'), 'install --yes', '', SW_HIDE, ewWaitUntilTerminated, Code);
    if Ok and (Code = 0) then
    begin
      Ok := Exec(ExpandConstant('{sys}\schtasks.exe'), '/Run /TN p0und-agent', '', SW_HIDE, ewWaitUntilTerminated, Code);
      if (not Ok) or (Code <> 0) then
        MsgBox('p0undUI was installed, but its background part did not start.' + #13#10 + #13#10 +
          'Restart the PC, or press START IT in p0undUI. If that does not help, the Windows account ' +
          'that plays must be the one that installs, and it must be an administrator.', mbInformation, MB_OK);
    end
    else
      MsgBox('p0undUI was installed, but its background part could not be set up (code ' + IntToStr(Code) + ').' + #13#10 + #13#10 +
        'Open a terminal as administrator and run:' + #13#10 +
        '"' + ExpandConstant('{app}') + '\p0und.exe" install --yes', mbError, MB_OK);
  end;
end;

// Put every setting back before anything is removed, and say so if that did
// not work: once the programs are gone, installing again is the only way to
// finish putting things back.
function InitializeUninstall(): Boolean;
var
  Code: Integer;
  Ran: Boolean;
begin
  // The window first: with its switch on it would turn the tweaks back on.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM p0und-ui.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Ran := Exec(ExpandConstant('{app}\p0und.exe'), 'revert --all', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := True;
  if (not Ran) or (Code <> 0) then
    Result := MsgBox('Not every setting could be put back.' + #13#10 + #13#10 +
      'Close your games and try again. If you remove p0undUI now, some of its changes stay on this PC ' +
      'until you install it again and use UNDO EVERYTHING.' + #13#10 + #13#10 +
      'Remove p0undUI anyway?', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
end;
