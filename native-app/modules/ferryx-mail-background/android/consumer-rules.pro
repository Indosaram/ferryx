# Rust, Android and ferryx-push find these by name.
-keep class com.ferryx.mail.MailPush { *; }
-keep class com.ferryx.mobile.Mail* { *; }
-keep class com.ferryx.mobile.PushBridge { *; }
-if class androidx.credentials.CredentialManager
-keep class androidx.credentials.playservices.** { *; }
