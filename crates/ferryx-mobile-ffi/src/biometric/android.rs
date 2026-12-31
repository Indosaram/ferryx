//! Android backend: a JNI bridge to `com.ferryx.mobile.BiometricSecretBridge`
//! (`mobile/android-templates/BiometricSecretBridge.kt`, copied into the generated project by
//! `mobile/scripts/init-android.mjs`). Each secret is an AES-256-GCM blob in app-private
//! no-backup storage whose Android Keystore key requires `BIOMETRIC_STRONG` authentication for
//! every use (`setUserAuthenticationRequired(true)`, `setUserAuthenticationParameters(0,
//! AUTH_BIOMETRIC_STRONG)`), unlocked through a `BiometricPrompt` crypto object.
//!
//! The Kotlin side reports a refusal by throwing `BiometricBridgeException` whose message is one
//! of the codes in [`BiometricError::code`].
use jni::objects::{JByteArray, JClass, JObject, JString, JValue};
use jni::JNIEnv;
use zeroize::Zeroizing;

use crate::android::{with_class, BridgeCallError};

use super::{BiometricError, BiometricSecretBackend, UnlockPrompt};

const BRIDGE_CLASS: &str = "com.ferryx.mobile.BiometricSecretBridge";

pub struct KeystoreBackend;

impl From<BridgeCallError> for BiometricError {
    fn from(error: BridgeCallError) -> Self {
        let BridgeCallError::Exception { message, .. } = error else {
            return match error {
                BridgeCallError::NotInitialized => Self::Unavailable,
                _ => Self::StoreFailed,
            };
        };
        match message.as_deref() {
            Some("USER_CANCELLED") => Self::UserCancelled,
            Some("BIOMETRY_LOCKED") => Self::BiometryLocked,
            Some("SECRET_NOT_FOUND") => Self::NotFound,
            Some("BIOMETRIC_UNAVAILABLE") => Self::Unavailable,
            Some("INVALID_SECRET_NAME") => Self::InvalidName,
            _ => Self::StoreFailed,
        }
    }
}

fn with_bridge<T>(
    work: impl for<'local> FnOnce(
        &mut JNIEnv<'local>,
        &JClass<'local>,
        &JObject<'static>,
    ) -> jni::errors::Result<T>,
) -> Result<T, BiometricError> {
    Ok(with_class(BRIDGE_CLASS, work)?)
}

impl BiometricSecretBackend for KeystoreBackend {
    fn list_names(&self) -> Result<Vec<String>, BiometricError> {
        let json = with_bridge(|env, class, context| {
            let names = env
                .call_static_method(
                    class,
                    "listNames",
                    "(Landroid/content/Context;)Ljava/lang/String;",
                    &[JValue::Object(context)],
                )?
                .l()?;
            Ok(String::from(env.get_string(&JString::from(names))?))
        })?;
        let names: Vec<String> =
            serde_json::from_str(&json).map_err(|_| BiometricError::StoreFailed)?;
        Ok(names
            .into_iter()
            .filter(|name| super::valid_secret_name(name))
            .collect())
    }

    fn save_secret(&self, name: &str, value: &[u8]) -> Result<(), BiometricError> {
        with_bridge(|env, class, context| {
            let name = env.new_string(name)?;
            let value = env.byte_array_from_slice(value)?;
            env.call_static_method(
                class,
                "save",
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

    fn delete_secret(&self, name: &str) -> Result<(), BiometricError> {
        with_bridge(|env, class, context| {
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

    fn read_for_sealing(
        &self,
        name: &str,
        prompt: &UnlockPrompt<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, BiometricError> {
        let reason = prompt.reason();
        with_bridge(|env, class, context| {
            let name = env.new_string(name)?;
            let reason = env.new_string(&reason)?;
            let array = JByteArray::from(
                env.call_static_method(
                    class,
                    "readForSealing",
                    "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)[B",
                    &[
                        JValue::Object(context),
                        JValue::Object(&name),
                        JValue::Object(&reason),
                    ],
                )?
                .l()?,
            );
            let plaintext = Zeroizing::new(env.convert_byte_array(&array)?);
            // Wipe the Java copy before it is left to the garbage collector.
            let zeros = vec![0i8; plaintext.len()];
            env.set_byte_array_region(&array, 0, &zeros)?;
            Ok(plaintext)
        })
    }
}
