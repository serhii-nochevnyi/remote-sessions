//! Native identity and peer-pin slots. Values are confined to trusted Rust consumers.

use crate::wifi_wire::{PinStatus, noise_builder};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Slot {
    HostStatic,
    PhoneStatic,
    PinnedHost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyStoreError {
    AccessDenied,
    Unavailable,
    InvalidValue,
    IdentityGeneration,
    PinMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Add {
    Stored,
    Duplicate,
}

#[derive(Clone)]
pub struct KeyValue {
    bytes: Zeroizing<[u8; 32]>,
}

impl KeyValue {
    pub fn new(value: [u8; 32]) -> Self {
        Self {
            bytes: Zeroizing::new(value),
        }
    }
}

/// Implementations must preserve Denied versus Missing and never replace an existing value.
pub trait KeyStore {
    fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError>;
    fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError>;
}

/// Secret identity without Debug, Serialize or a plaintext export API.
pub struct StaticIdentity(KeyValue);

impl StaticIdentity {
    pub(crate) fn private_key(&self) -> &[u8] {
        self.0.bytes.as_ref()
    }
}

pub fn load_or_create_identity(
    store: &impl KeyStore,
    slot: Slot,
) -> Result<StaticIdentity, KeyStoreError> {
    if slot == Slot::PinnedHost {
        return Err(KeyStoreError::InvalidValue);
    }
    if let Some(value) = store.read(slot)? {
        return Ok(StaticIdentity(value));
    }
    let builder = noise_builder().map_err(|_| KeyStoreError::IdentityGeneration)?;
    let generated = builder
        .generate_keypair()
        .map_err(|_| KeyStoreError::IdentityGeneration)?;
    let private = Zeroizing::new(generated.private);
    let value = KeyValue::new(
        private
            .as_slice()
            .try_into()
            .map_err(|_| KeyStoreError::IdentityGeneration)?,
    );
    let identity = match store.add(slot, &value)? {
        Add::Stored => value,
        Add::Duplicate => store.read(slot)?.ok_or(KeyStoreError::Unavailable)?,
    };
    Ok(StaticIdentity(identity))
}

pub fn host_pin_status(store: &impl KeyStore, host: &[u8; 32]) -> Result<PinStatus, KeyStoreError> {
    match store.read(Slot::PinnedHost)? {
        None => Ok(PinStatus::NeedsHostPin),
        Some(value) if &*value.bytes == host => Ok(PinStatus::PinnedMatch),
        Some(_) => Err(KeyStoreError::PinMismatch),
    }
}

/// Call only once native pairing approval for this exact host has been received.
pub fn store_host_pin(store: &impl KeyStore, host: &[u8; 32]) -> Result<(), KeyStoreError> {
    match store.add(Slot::PinnedHost, &KeyValue::new(*host))? {
        Add::Stored => Ok(()),
        Add::Duplicate if host_pin_status(store, host)? == PinStatus::PinnedMatch => Ok(()),
        Add::Duplicate => Err(KeyStoreError::Unavailable),
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use apple::AppleKeyStore;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    use super::*;
    #[cfg(target_os = "macos")]
    use core_foundation::array::CFArray;
    use core_foundation::{
        base::{CFType, CFTypeRef, TCFType},
        boolean::CFBoolean,
        data::CFData,
        dictionary::{CFDictionaryRef, CFMutableDictionary},
        string::{CFString, CFStringRef},
    };
    use std::ptr::null_mut;

    const SERVICE: &str = "dev.remotesessions.app.wifi-trial";
    const ITEM_NOT_FOUND: i32 = -25300;
    const DUPLICATE_ITEM: i32 = -25299;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecValueData: CFStringRef;
        static kSecReturnData: CFStringRef;
        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> i32;
        fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> i32;
    }

    #[cfg(target_os = "ios")]
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecAttrAccessible: CFStringRef;
        static kSecAttrAccessibleWhenUnlockedThisDeviceOnly: CFStringRef;
        static kSecAttrSynchronizable: CFStringRef;
        static kSecUseAuthenticationUI: CFStringRef;
        static kSecUseAuthenticationUIFail: CFStringRef;
    }

    #[cfg(target_os = "macos")]
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecMatchSearchList: CFStringRef;
        static kSecUseKeychain: CFStringRef;
        fn SecKeychainOpen(path: *const std::ffi::c_char, keychain: *mut CFTypeRef) -> i32;
        fn SecKeychainSetUserInteractionAllowed(allowed: u8) -> i32;
    }

    /// Synchronous platform operations. Construct and use within a blocking native job.
    pub struct AppleKeyStore {
        #[cfg(target_os = "macos")]
        login: CFType,
    }

    impl AppleKeyStore {
        #[cfg(target_os = "macos")]
        pub fn new() -> Result<Self, KeyStoreError> {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};

            let home = std::env::home_dir().ok_or(KeyStoreError::Unavailable)?;
            let path = home.join("Library/Keychains/login.keychain-db");
            let path = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| KeyStoreError::Unavailable)?;
            let mut login = std::ptr::null();
            // The installed agent never prompts to unlock a file-based keychain or grant an ACL.
            // SAFETY: Both calls use the Darwin ABI and the path and out pointer are valid.
            unsafe {
                check(SecKeychainSetUserInteractionAllowed(0))?;
                check(SecKeychainOpen(path.as_ptr(), &mut login))?;
            }
            Ok(Self {
                login: owned_result(login)?,
            })
        }

        #[cfg(target_os = "ios")]
        pub fn new() -> Self {
            Self {}
        }

        fn query(
            &self,
            slot: Slot,
            adding: bool,
        ) -> Result<CFMutableDictionary<CFString, CFType>, KeyStoreError> {
            let account = match slot {
                #[cfg(target_os = "macos")]
                Slot::HostStatic => "host-static-v1",
                #[cfg(target_os = "ios")]
                Slot::PhoneStatic => "phone-static-v1",
                #[cfg(target_os = "ios")]
                Slot::PinnedHost => "pinned-host-v1",
                _ => return Err(KeyStoreError::InvalidValue),
            };
            let mut query = CFMutableDictionary::new();
            // SAFETY: Security exports these constants as valid, immortal CFString objects.
            unsafe {
                let key = |string| CFString::wrap_under_get_rule(string);
                query.set(key(kSecClass), key(kSecClassGenericPassword).as_CFType());
                query.set(key(kSecAttrService), CFString::new(SERVICE).as_CFType());
                query.set(key(kSecAttrAccount), CFString::new(account).as_CFType());
                #[cfg(target_os = "macos")]
                if adding {
                    query.set(key(kSecUseKeychain), self.login.clone());
                } else {
                    let search = CFArray::from_CFTypes(std::slice::from_ref(&self.login));
                    query.set(key(kSecMatchSearchList), search.as_CFType());
                }
                #[cfg(target_os = "ios")]
                {
                    query.set(
                        key(kSecAttrSynchronizable),
                        CFBoolean::false_value().as_CFType(),
                    );
                    query.set(
                        key(kSecUseAuthenticationUI),
                        key(kSecUseAuthenticationUIFail).as_CFType(),
                    );
                    if adding {
                        query.set(
                            key(kSecAttrAccessible),
                            key(kSecAttrAccessibleWhenUnlockedThisDeviceOnly).as_CFType(),
                        );
                    }
                }
            }
            Ok(query)
        }
    }

    impl KeyStore for AppleKeyStore {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            let mut query = self.query(slot, false)?;
            let mut result = std::ptr::null();
            // SAFETY: The CF dictionary is live and immutable during this synchronous call.
            let status = unsafe {
                query.set(
                    CFString::wrap_under_get_rule(kSecReturnData),
                    CFBoolean::true_value().as_CFType(),
                );
                SecItemCopyMatching(query.as_concrete_TypeRef().cast(), &mut result)
            };
            if status == ITEM_NOT_FOUND {
                return Ok(None);
            }
            check(status)?;
            let data = owned_result(result)?
                .downcast_into::<CFData>()
                .ok_or(KeyStoreError::InvalidValue)?;
            let value = data
                .bytes()
                .try_into()
                .map_err(|_| KeyStoreError::InvalidValue)?;
            Ok(Some(KeyValue::new(value)))
        }

        fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError> {
            let mut query = self.query(slot, true)?;
            // SAFETY: SecItemAdd borrows the live dictionary and no result is requested.
            let status = unsafe {
                query.set(
                    CFString::wrap_under_get_rule(kSecValueData),
                    CFData::from_buffer(value.bytes.as_ref()).as_CFType(),
                );
                SecItemAdd(query.as_concrete_TypeRef().cast(), null_mut())
            };
            if status == DUPLICATE_ITEM {
                return Ok(Add::Duplicate);
            }
            check(status)?;
            Ok(Add::Stored)
        }
    }

    fn check(status: i32) -> Result<(), KeyStoreError> {
        match status {
            0 => Ok(()),
            // errSecUserCanceled, errSecAuthFailed, errSecInteractionNotAllowed, errSecMissingEntitlement.
            -128 | -25293 | -25308 | -34018 => Err(KeyStoreError::AccessDenied),
            _ => Err(KeyStoreError::Unavailable),
        }
    }

    fn owned_result(value: CFTypeRef) -> Result<CFType, KeyStoreError> {
        if value.is_null() {
            return Err(KeyStoreError::Unavailable);
        }
        // SAFETY: The successful SecKeychainOpen or SecItemCopyMatching transferred ownership.
        Ok(unsafe { CFType::wrap_under_create_rule(value) })
    }
}
