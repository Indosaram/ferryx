//! Android: a JNI bridge to `com.ferryx.mobile.MailKeystoreBridge`
//! (`mobile/android-templates/MailKeystoreBridge.kt`, installed by `scripts/init-android.mjs`).
//! Each secret is an AES-256-GCM blob wrapped by a non-exportable Android Keystore key. The blobs
//! and the mail directory live in `Context.getNoBackupFilesDir()`, which neither cloud backup nor
//! device transfer copies.

use std::path::{Path, PathBuf};

use jni::objects::{JByteArray, JClass, JObject, JString, JValue};
use jni::JNIEnv;
use zeroize::Zeroizing;

use super::{KeystoreError, MailPlatform};
use crate::android::{with_class, with_context, BridgeCallError};

const BRIDGE_CLASS: &str = "com.ferryx.mobile.MailKeystoreBridge";
/// The message of the bridge exception for a blob that can never be unwrapped.
const MALFORMED: &str = "MAIL_KEY_MALFORMED";

/// Usable only once [`crate::android`] has the application context.
pub struct AndroidKeystore(());

impl From<BridgeCallError> for KeystoreError {
    fn from(error: BridgeCallError) -> Self {
        match error {
            BridgeCallError::Exception { text, .. } if text.ends_with(MALFORMED) => Self::Malformed,
            BridgeCallError::Exception { text, .. } => Self::Unavailable(text),
            error => Self::Unavailable(format!("Android keystore bridge: {error}")),
        }
    }
}

impl AndroidKeystore {
    /// For a JNI entry point that has no activity (a push or a periodic job): pass the `Context`
    /// Java handed in.
    pub fn from_context(env: &mut JNIEnv, context: &JObject) -> Result<Self, KeystoreError> {
        crate::android::remember(env, context)?;
        Ok(Self::ready())
    }

    /// For a process whose context was already passed in.
    pub fn from_app() -> Result<Self, KeystoreError> {
        with_context(|_, _| Ok(()))?;
        Ok(Self::ready())
    }

    fn ready() -> Self {
        // Gmail tokens come from the phone, also in a process that only syncs.
        crate::mail::oauth_android::register_host_tokens();
        Self(())
    }

    /// Runs `work` with the bridge class and the application context on an attached thread.
    fn with_bridge<T>(
        &self,
        work: impl for<'local> FnOnce(
            &mut JNIEnv<'local>,
            &JClass<'local>,
            &JObject<'static>,
        ) -> jni::errors::Result<T>,
    ) -> Result<T, KeystoreError> {
        Ok(with_class(BRIDGE_CLASS, work)?)
    }
}

impl MailPlatform for AndroidKeystore {
    fn data_dir(&self) -> Result<PathBuf, KeystoreError> {
        self.with_bridge(|env, class, context| {
            let path = env
                .call_static_method(
                    class,
                    "dataDir",
                    "(Landroid/content/Context;)Ljava/lang/String;",
                    &[JValue::Object(context)],
                )?
                .l()?;
            Ok(PathBuf::from(String::from(
                env.get_string(&JString::from(path))?,
            )))
        })
    }

    /// Nothing to set: the mail directory is inside [`Self::data_dir`], the no-backup directory.
    fn exclude_from_backup(&self, _mail_dir: &Path) -> Result<(), KeystoreError> {
        Ok(())
    }

    fn load(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, KeystoreError> {
        self.with_bridge(|env, class, context| {
            let name = env.new_string(name)?;
            let value = env
                .call_static_method(
                    class,
                    "load",
                    "(Landroid/content/Context;Ljava/lang/String;)[B",
                    &[JValue::Object(context), JValue::Object(&name)],
                )?
                .l()?;
            if value.is_null() {
                return Ok(None);
            }
            let array = JByteArray::from(value);
            let secret = Zeroizing::new(env.convert_byte_array(&array)?);
            // Wipe the Java copy before it is left to the garbage collector.
            env.set_byte_array_region(&array, 0, &vec![0i8; secret.len()])?;
            Ok(Some(secret))
        })
    }

    fn store(&self, name: &str, secret: &[u8; 32]) -> Result<(), KeystoreError> {
        self.with_bridge(|env, class, context| {
            let name = env.new_string(name)?;
            let value = env.byte_array_from_slice(secret)?;
            env.call_static_method(
                class,
                "store",
                "(Landroid/content/Context;Ljava/lang/String;[B)V",
                &[
                    JValue::Object(context),
                    JValue::Object(&name),
                    JValue::Object(&value),
                ],
            )?;
            Ok(())
        })
    }

    fn delete(&self, name: &str) -> Result<(), KeystoreError> {
        self.with_bridge(|env, class, context| {
            let name = env.new_string(name)?;
            env.call_static_method(
                class,
                "delete",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(context), JValue::Object(&name)],
            )?;
            Ok(())
        })
    }
}
