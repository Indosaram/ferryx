//! In-process lookup seam for provider secrets.
//!
//! The hook is installed only by the daemon after it owns the broker. An agent
//! request cannot install a hook or read the global directly; cloud-host reads
//! resolve through [`resolve`] as the daemon process itself.

use std::sync::{Arc, RwLock};

use super::provider_for_key;

/// Read-only lookup used by cloud-host key loading.
pub trait CloudSecretLookup: Send + Sync {
    fn secret(&self, key: &str) -> Option<String>;
}

impl<F> CloudSecretLookup for F
where
    F: Fn(&str) -> Option<String> + Send + Sync,
{
    fn secret(&self, key: &str) -> Option<String> {
        self(key)
    }
}

/// Scoped lookup override. Restores the previous hook on drop.
pub struct ScopedCloudLookup {
    previous: Option<Arc<dyn CloudSecretLookup>>,
}

impl Drop for ScopedCloudLookup {
    fn drop(&mut self) {
        *hook().write().expect("cloud lookup hook poisoned") = self.previous.take();
    }
}

/// Installs a lookup hook for the lifetime of the returned guard.
#[must_use]
pub fn scoped(lookup: Arc<dyn CloudSecretLookup>) -> ScopedCloudLookup {
    let previous = std::mem::replace(
        &mut *hook().write().expect("cloud lookup hook poisoned"),
        Some(lookup),
    );
    ScopedCloudLookup { previous }
}

/// Replaces the process lookup. Called once by the daemon when the broker starts.
pub fn install(lookup: Arc<dyn CloudSecretLookup>) {
    *hook().write().expect("cloud lookup hook poisoned") = Some(lookup);
}

/// Resolves one allowed key from the installed lookup, then the provided fallback.
pub fn resolve(key: &str, fallback: &dyn CloudSecretLookup) -> Option<String> {
    if provider_for_key(key).is_none() {
        return None;
    }
    let installed = hook()
        .read()
        .expect("cloud lookup hook poisoned")
        .as_ref()
        .cloned();
    if let Some(value) = installed.and_then(|lookup| lookup.secret(key)) {
        return Some(value);
    }
    fallback.secret(key)
}

fn hook() -> &'static RwLock<Option<Arc<dyn CloudSecretLookup>>> {
    static HOOK: RwLock<Option<Arc<dyn CloudSecretLookup>>> = RwLock::new(None);
    &HOOK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_hook_restores_the_previous_lookup() {
        let first = Arc::new(|key: &str| Some(format!("first:{key}")));
        install(Arc::clone(&first) as Arc<dyn CloudSecretLookup>);
        let guard = scoped(Arc::new(|_: &str| Some("second".to_owned())));
        assert_eq!(resolve("DAYTONA_API_KEY", &|_: &str| None).as_deref(), Some("second"));
        drop(guard);
        assert_eq!(
            resolve("DAYTONA_API_KEY", &|_: &str| None).as_deref(),
            Some("first:DAYTONA_API_KEY")
        );
        install(Arc::new(|_: &str| None));
    }

    #[test]
    fn rejected_keys_never_reach_a_lookup() {
        let mut calls = 0;
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = resolve("SECRET_VALUE", &|key: &str| {
            let _ = key;
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some("leak".to_owned())
        });
        assert_eq!(result, None);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
