# ML Kit creates these by name at the start of the app. Its own rule keeps the class but not the constructor,
# and without that the scanner refuses to open.
-keep class * implements com.google.firebase.components.ComponentRegistrar { <init>(); }
