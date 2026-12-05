Unicode true
Name "Quireloft"
OutFile "${INSTALLER}"
InstallDir "$LOCALAPPDATA\Programs\Quireloft Native"
InstallDirRegKey HKCU "Software\Quireloft\Native" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "x64.nsh"
!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!include "consent.nsh"
!insertmacro MUI_PAGE_LICENSE "${PAYLOAD}${PATH_SEP}LICENSE.txt"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "TradChinese"

!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\QuireloftNative"
!define PROGID "Quireloft.Native.Document"
!define CLASSES "Software\Classes"

!macro QuireloftAssociations ACTION
  !insertmacro ${ACTION} ".pdf"
  !insertmacro ${ACTION} ".txt"
  !insertmacro ${ACTION} ".md"
  !insertmacro ${ACTION} ".markdown"
  !insertmacro ${ACTION} ".csv"
  !insertmacro ${ACTION} ".tsv"
  !insertmacro ${ACTION} ".tab"
  !insertmacro ${ACTION} ".docx"
  !insertmacro ${ACTION} ".doc"
  !insertmacro ${ACTION} ".xlsx"
  !insertmacro ${ACTION} ".xls"
  !insertmacro ${ACTION} ".pptx"
  !insertmacro ${ACTION} ".ppt"
  !insertmacro ${ACTION} ".odt"
  !insertmacro ${ACTION} ".ods"
  !insertmacro ${ACTION} ".odp"
  !insertmacro ${ACTION} ".epub"
  !insertmacro ${ACTION} ".pages"
  !insertmacro ${ACTION} ".numbers"
  !insertmacro ${ACTION} ".key"
  !insertmacro ${ACTION} ".tif"
  !insertmacro ${ACTION} ".tiff"
  !insertmacro ${ACTION} ".png"
  !insertmacro ${ACTION} ".jpg"
  !insertmacro ${ACTION} ".jpeg"
  !insertmacro ${ACTION} ".webp"
  !insertmacro ${ACTION} ".svg"
  !insertmacro ${ACTION} ".mmd"
  !insertmacro ${ACTION} ".mermaid"
  !insertmacro ${ACTION} ".dwg"
  !insertmacro ${ACTION} ".dxf"
!macroend

!macro AddOpenWith EXT
  WriteRegStr HKCU "${CLASSES}\${EXT}\OpenWithProgids" "${PROGID}" ""
!macroend

!macro RemoveOpenWith EXT
  DeleteRegValue HKCU "${CLASSES}\${EXT}\OpenWithProgids" "${PROGID}"
  DeleteRegKey /ifempty HKCU "${CLASSES}\${EXT}\OpenWithProgids"
  DeleteRegKey /ifempty HKCU "${CLASSES}\${EXT}"
!macroend

Function .onInit
  !insertmacro SelectSystemLanguage
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Quireloft requires Windows x64."
    Abort
  ${EndIf}
  SetShellVarContext current
FunctionEnd

Function un.onInit
  !insertmacro SelectSystemLanguage
  SetShellVarContext current
FunctionEnd

Section "Quireloft"
  SetOutPath "$INSTDIR"
  File "${PAYLOAD}${PATH_SEP}quireloft-native.exe"
  File "${PAYLOAD}${PATH_SEP}LICENSE.txt"
  File "${PAYLOAD}${PATH_SEP}THIRD-PARTY-NOTICES.txt"
  File "${PAYLOAD}${PATH_SEP}README.txt"
  File "${PAYLOAD}${PATH_SEP}Measure-QuireloftMemory.ps1"
  FileOpen $0 "$INSTDIR\.quireloft-delivery" w
  FileWrite $0 "windows-installer$\r$\n"
  FileClose $0
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortCut "$SMPROGRAMS\Quireloft Native.lnk" "$INSTDIR\quireloft-native.exe"
  WriteRegStr HKCU "Software\Quireloft\Native" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Quireloft"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\quireloft-native.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegStr HKCU "${CLASSES}\${PROGID}" "" "Quireloft document"
  WriteRegStr HKCU "${CLASSES}\${PROGID}\DefaultIcon" "" '"$INSTDIR\quireloft-native.exe",0'
  WriteRegStr HKCU "${CLASSES}\${PROGID}\shell\open\command" "" '"$INSTDIR\quireloft-native.exe" "%1"'
  !insertmacro QuireloftAssociations AddOpenWith
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

Section "Uninstall"
  !insertmacro QuireloftAssociations RemoveOpenWith
  DeleteRegKey HKCU "${CLASSES}\${PROGID}"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  Delete "$SMPROGRAMS\Quireloft Native.lnk"
  Delete "$INSTDIR\quireloft-native.exe"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\README.txt"
  Delete "$INSTDIR\Measure-QuireloftMemory.ps1"
  Delete "$INSTDIR\.quireloft-delivery"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Quireloft\Native"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
