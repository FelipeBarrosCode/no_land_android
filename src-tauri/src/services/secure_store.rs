//! Protected FastStore account storage. Existing provider vaults remain separate.
use crate::errors::{AppError, AppResult};

#[cfg(not(target_os = "android"))]
fn entry(service: &str, account: &str) -> AppResult<keyring::Entry> {
    keyring::Entry::new(service, account)
        .map_err(|error| AppError::SecureStorage(error.to_string()))
}

#[cfg(target_os = "android")]
fn android(
    action: &str,
    service: &str,
    account: &str,
    value: Option<&str>,
) -> AppResult<Option<String>> {
    super::android_keystore::account(action, service, account, value)
        .map_err(AppError::SecureStorage)
}

pub(super) fn get(service: &str, account: &str) -> AppResult<Option<String>> {
    #[cfg(target_os = "android")]
    return android("stateRead", service, account, None);
    #[cfg(not(target_os = "android"))]
    match entry(service, account)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(AppError::SecureStorage(error.to_string())),
    }
}

pub(super) fn put(service: &str, account: &str, value: &str) -> AppResult<()> {
    #[cfg(target_os = "android")]
    android("stateWrite", service, account, Some(value))?;
    #[cfg(not(target_os = "android"))]
    entry(service, account)?
        .set_password(value)
        .map_err(|error| AppError::SecureStorage(error.to_string()))?;
    if get(service, account)?.as_deref() != Some(value) {
        return Err(AppError::SecureStorage(
            "Could not verify the protected FastStore credential".into(),
        ));
    }
    Ok(())
}

pub(super) fn delete(service: &str, account: &str) -> AppResult<()> {
    #[cfg(target_os = "android")]
    android("stateDelete", service, account, None)?;
    #[cfg(not(target_os = "android"))]
    match entry(service, account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(error) => return Err(AppError::SecureStorage(error.to_string())),
    }
    if get(service, account)?.is_some() {
        return Err(AppError::SecureStorage(
            "Could not verify removal of the protected FastStore credential".into(),
        ));
    }
    Ok(())
}
