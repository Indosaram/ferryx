# Expo Modules Core instantiates the module, its views and its Record props by reflection.
-keep class com.ferryx.terminal.FerryxTerminalModule { *; }
-keep class com.ferryx.terminal.TerminalView { <init>(android.content.Context, expo.modules.kotlin.AppContext); }
-keep class com.ferryx.terminal.LineKeys { <init>(android.content.Context, expo.modules.kotlin.AppContext); }
-keep class com.ferryx.terminal.** implements expo.modules.kotlin.records.Record { *; }
