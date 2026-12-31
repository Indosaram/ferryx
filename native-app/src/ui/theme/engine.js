// The desktop app's theme code, used as it is so both apps read a theme file the same way. This file
// is JavaScript with a separate engine.d.ts because ui/ is checked by its own, looser tsconfig.
export { THEME_COLOR_ROLES, contrastRatio, resolveDocumentRoles, themeColorsToFerryxTokens } from "../../../../ui/src/lib/themePalettes";
export { parseThemeColor } from "../../../../ui/src/lib/themeDocument";
export { parseAnyThemeImport } from "../../../../ui/src/lib/vscodeThemeImport";
