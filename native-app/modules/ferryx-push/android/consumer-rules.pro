# Named in the manifest of another module.
-keep class * implements com.ferryx.push.MailPushHandler { <init>(); }
-keep class * implements com.ferryx.push.CarPushHandler { <init>(); }
# Rust finds it by name.
-keep class com.ferryx.mobile.FcmTokenSource { *; }
