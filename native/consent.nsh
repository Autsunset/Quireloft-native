!define MUI_LICENSEPAGE_CHECKBOX
!define MUI_CUSTOMFUNCTION_GUIINIT CheckUnattendedConsent

; Use the Windows display language. Hong Kong and Macao share the Traditional
; Chinese translation with Taiwan. Other interface languages fall back to English.
!macro SelectSystemLanguage
  Push $0
  Push $1
  System::Call 'kernel32::GetUserDefaultUILanguage() i.r0'
  IntOp $0 $0 & 0xffff
  IntOp $1 $0 & 0x03ff
  StrCpy $LANGUAGE 1033
  ${If} $1 == 4
    ${If} $0 == 1028
    ${OrIf} $0 == 3076
    ${OrIf} $0 == 5124
    ${OrIf} $0 == 31748
      StrCpy $LANGUAGE 1028
    ${Else}
      StrCpy $LANGUAGE 2052
    ${EndIf}
  ${EndIf}
  Pop $1
  Pop $0
!macroend

; Passive and silent installations skip the MUI license page. Require an
; explicit affirmative argument before maintenance pages or payload sections.
Function CheckUnattendedConsent
  Push $R0
  Push $R1
  ${GetParameters} $R0
  ${IfNot} ${Silent}
    ClearErrors
    ${GetOptions} $R0 "/P" $R1
    IfErrors consent_done
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/ACCEPTLICENSE=" $R1
  ${If} ${Errors}
  ${OrIf} $R1 != "1"
    SetErrorLevel 1602
    Quit
  ${EndIf}
  consent_done:
  ClearErrors
  Pop $R1
  Pop $R0
FunctionEnd

Section "-License consent"
  ${If} ${Silent}
    Call CheckUnattendedConsent
  ${EndIf}
SectionEnd
