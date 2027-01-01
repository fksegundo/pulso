; Instalador NSIS para o Pulso (Windows x86_64) — instalação por usuário sem exigir UAC
!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.3.1"
!endif

Name "Pulso ${VERSION}"
OutFile "dist\Pulso-${VERSION}-x86_64-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Pulso"
InstallDirRegKey HKCU "Software\Pulso" "InstallDir"
RequestExecutionLevel user
Unicode True

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\pulso.exe"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "PortugueseBR"
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Spanish"

Section "Pulso" SecMain
  SetOutPath "$INSTDIR"
  File "dist\win\pulso.exe"
  File "dist\win\pulso-cli.exe"

  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\Pulso" "InstallDir" "$INSTDIR"

  ; Registro em Aplicativos Instalados (Adicionar/Remover Programas)
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "DisplayName" "Pulso"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "Publisher" "Pulso"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso" "NoRepair" 1

  ; Atalhos no Menu Iniciar e Área de Trabalho
  CreateDirectory "$SMPROGRAMS\Pulso"
  CreateShortcut "$SMPROGRAMS\Pulso\Pulso.lnk" "$INSTDIR\pulso.exe"
  CreateShortcut "$SMPROGRAMS\Pulso\Desinstalar Pulso.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortcut "$DESKTOP\Pulso.lnk" "$INSTDIR\pulso.exe"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\pulso.exe"
  Delete "$INSTDIR\pulso.old.exe"
  Delete "$INSTDIR\pulso-cli.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\Pulso\Pulso.lnk"
  Delete "$SMPROGRAMS\Pulso\Desinstalar Pulso.lnk"
  RMDir "$SMPROGRAMS\Pulso"
  Delete "$DESKTOP\Pulso.lnk"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Pulso"
  DeleteRegKey HKCU "Software\Pulso"
SectionEnd
