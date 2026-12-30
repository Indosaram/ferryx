; Place the 150x57 interior header image on the right edge (matching Horizon Dusk mockup and WiX banner).
!define MUI_HEADERIMAGE_RIGHT

; Lists Ferryx as a mail app in Windows Default Apps. It never changes the user's default.
!macro NSIS_HOOK_POSTINSTALL
  WriteRegStr SHCTX "Software\Classes\Ferryx.mailto" "" "Ferryx Mail URL"
  WriteRegStr SHCTX "Software\Classes\Ferryx.mailto" "URL Protocol" ""
  WriteRegStr SHCTX "Software\Classes\Ferryx.mailto\shell\open\command" "" '"$INSTDIR\${MAINBINARYNAME}.exe" "%1"'
  WriteRegStr SHCTX "Software\Clients\Mail\Ferryx" "" "Ferryx"
  WriteRegStr SHCTX "Software\Clients\Mail\Ferryx\Capabilities" "ApplicationName" "Ferryx"
  WriteRegStr SHCTX "Software\Clients\Mail\Ferryx\Capabilities" "ApplicationDescription" "Ferryx Mail"
  WriteRegStr SHCTX "Software\Clients\Mail\Ferryx\Capabilities\URLAssociations" "mailto" "Ferryx.mailto"
  WriteRegStr SHCTX "Software\RegisteredApplications" "FerryxMail" "Software\Clients\Mail\Ferryx\Capabilities"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  DeleteRegKey SHCTX "Software\Classes\Ferryx.mailto"
  DeleteRegKey SHCTX "Software\Clients\Mail\Ferryx"
  DeleteRegValue SHCTX "Software\RegisteredApplications" "FerryxMail"
!macroend
