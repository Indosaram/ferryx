# Named in the manifest of another module.
-keep class * implements com.ferryx.push.MailPushHandler { <init>(); }
-keep class * implements com.ferryx.push.CarPushHandler { <init>(); }
# Firebase makes these by reflection, and its own rule keeps the classes without their constructors.
-keep class * implements com.google.firebase.components.ComponentRegistrar { <init>(); }
# Rust finds it by name.
-keep class com.ferryx.mobile.FcmTokenSource { *; }
