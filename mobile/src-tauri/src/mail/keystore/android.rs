//! Android: a JNI bridge to `com.ferryx.mobile.MailKeystoreBridge`
//! (`mobile/android-templates/MailKeystoreBridge.kt`, installed by `scripts/init-android.mjs`).
//! Each secret is an AES-256-GCM blob wrapped by a non-exportable Android Keystore key. The blobs
//! and the mail directory live in `Context.getNoBackupFilesDir()`, which neither cloud backup nor
//! device transfer copies.

use std::path::{Path, PathBuf};

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JThrowable, JValue};
use jni::{JNIEnv, JavaVM};
use zeroize::Zeroizing;

use super::{KeystoreError, MailPlatform};

const BRIDGE_CLASS: &str = "com.ferryx.mobile.MailKeystoreBridge";
/// The message of the bridge exception for a blob that can never be unwrapped.
const MALFORMED: &str = "MAIL_KEY_MALFORMED";

pub struct AndroidKeystore {
    vm: JavaVM,
    context: GlobalRef,
}

fn unavailable(error: jni::errors::Error) -> KeystoreError {
    KeystoreError::Unavailable(format!("Android keystore bridge: {error}"))
}

impl AndroidKeystore {
    /// For a JNI entry point that has no activity (a push or a periodic job): pass the `Context`
    /// Java handed in.
    pub fn from_context(env: &mut JNIEnv, context: &JObject) -> Result<Self, KeystoreError> {
        // Gmail tokens come from the phone, also in a process that only syncs.
        crate::mail::oauth_android::register_host_tokens(env, context).map_err(unavailable)?;
        Ok(Self {
            vm: env.get_java_vm().map_err(unavailable)?,
            context: env.new_global_ref(context).map_err(unavailable)?,
        })
    }

    /// The context of the running app. Panics in `ndk-context` if no activity ever started.
    pub fn from_app() -> Result<Self, KeystoreError> {
        let android = ndk_context::android_context();
        // SAFETY: ndk-context hands out the process JavaVM and a global reference to the
        // application context, both alive for the whole process.
        let vm = unsafe { JavaVM::from_raw(android.vm().cast()) }.map_err(unavailable)?;
        let context = unsafe { JObject::from_raw(android.context().cast()) };
        let mut guard = vm.attach_current_thread().map_err(unavailable)?;
        Self::from_context(&mut guard, &context)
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
        let mut guard = self.vm.attach_current_thread().map_err(unavailable)?;
        let env: &mut JNIEnv = &mut guard;
        let context = self.context.as_obj();
        let outcome = env.with_local_frame(16, |env| -> jni::errors::Result<T> {
            // A native worker thread sees only the system class loader; app classes come from
            // the context's loader.
            let loader = env
                .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
                .l()?;
            let name = env.new_string(BRIDGE_CLASS)?;
            let class = env
                .call_method(
                    &loader,
                    "loadClass",
                    "(Ljava/lang/String;)Ljava/lang/Class;",
                    &[JValue::Object(&name)],
                )?
                .l()?;
            work(env, &JClass::from(class), context)
        });
        outcome.map_err(|error| match error {
            jni::errors::Error::JavaException => take_exception(env),
            error => unavailable(error),
        })
    }
}

/// The pending Java exception as a typed error, clearing it.
fn take_exception(env: &mut JNIEnv) -> KeystoreError {
    let throwable: Option<JThrowable> = env.exception_occurred().ok();
    let _ = env.exception_clear();
    let message = throwable
        .and_then(|throwable| {
            env.call_method(&throwable, "toString", "()Ljava/lang/String;", &[])
                .and_then(|value| value.l())
                .ok()
        })
        .filter(|object| !object.is_null())
        .and_then(|object| {
            env.get_string(&JString::from(object))
                .ok()
                .map(String::from)
        })
        .unwrap_or_else(|| "Java exception".to_string());
    if message.ends_with(MALFORMED) {
        KeystoreError::Malformed
    } else {
        KeystoreError::Unavailable(message)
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
