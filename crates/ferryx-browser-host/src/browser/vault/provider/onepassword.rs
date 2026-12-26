use super::*;

pub struct OnePassword;

pub async fn detect() -> Result<ProviderAvailability, ProviderError> {
    ferryx_foundation::blocking::run_blocking(|| {
        probe("op", EffectivePasswordProvider::OnePassword)
    })
    .await
    .map_err(|error| ProviderError::Discovery(error.to_string()))
}

#[async_trait::async_trait]
impl CredentialSource for OnePassword {
    async fn list_for_origin(
        &self,
        _origin: &str,
    ) -> Result<Vec<VaultCredentialHandle>, ProviderError> {
        Err(refusal(detect().await?))
    }
    async fn fill_script(
        &self,
        _handle: &str,
        _origin: &str,
    ) -> Result<Zeroizing<String>, ProviderError> {
        Err(refusal(detect().await?))
    }
}
