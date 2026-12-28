//! The keychain certificates this Mac trusts for TLS servers, by Apple's own matching rules.

use std::collections::HashMap;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use rustls::pki_types::CertificateDer;
use security_framework::certificate::SecCertificate;
use security_framework::policy::SecPolicy;
use security_framework::trust_settings::{Domain, TrustSettings};
use security_framework_sys::base::{SecPolicyRef, errSecSuccess};
use security_framework_sys::certificate::kSecPolicyAppleSSL;
use security_framework_sys::trust_settings::{
    SecTrustSettingsCopyTrustSettings, SecTrustSettingsResult, kSecTrustSettingsResultDeny as DENY,
    kSecTrustSettingsResultInvalid as INVALID, kSecTrustSettingsResultTrustAsRoot as TRUST_AS_ROOT,
    kSecTrustSettingsResultTrustRoot as TRUST_ROOT,
};
use x509_parser::prelude::{FromDer, X509Certificate};

const POLICY: &str = "kSecTrustSettingsPolicy";
const POLICY_NAME: &str = "kSecTrustSettingsPolicyName";
const RESULT: &str = "kSecTrustSettingsResult";
const ALLOWED_ERROR: &str = "kSecTrustSettingsAllowedError";

type Entry = CFDictionary<CFString, CFType>;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecPolicyOid: CFStringRef;
    fn SecPolicyCopyProperties(policy: SecPolicyRef) -> CFDictionaryRef;
}

/// A user's setting overrides an admin's, then Apple's.
pub(super) fn trusted_certs() -> Vec<CertificateDer<'static>> {
    let mut trusted = HashMap::new();
    for domain in [Domain::User, Domain::Admin, Domain::System] {
        // Settings that can't be read may hold a Deny, so nothing is trusted without them.
        let Ok(certs) = TrustSettings::new(domain).iter() else {
            return Vec::new();
        };
        for cert in certs {
            let der = cert.to_der();
            let opinion = match entries(&cert, domain) {
                Some(entries) => opinion(&entries, is_self_signed(&der)),
                None => Some(false),
            };
            if let Some(trust) = opinion {
                trusted.entry(der).or_insert(trust);
            }
        }
    }
    trusted
        .into_iter()
        .filter(|(_, trust)| *trust)
        .map(|(der, _)| CertificateDer::from(der))
        .collect()
}

// Read directly: `security-framework` reports a setting for another use as if there were none.
fn entries(cert: &SecCertificate, domain: Domain) -> Option<CFArray<Entry>> {
    let mut entries: CFArrayRef = std::ptr::null();
    // SAFETY: on success the call hands over an array of dictionaries, which the wrapper releases.
    unsafe {
        let status = SecTrustSettingsCopyTrustSettings(
            cert.as_concrete_TypeRef(),
            domain.into(),
            &mut entries,
        );
        (status == errSecSuccess && !entries.is_null())
            .then(|| CFArray::wrap_under_create_rule(entries))
    }
}

fn is_self_signed(der: &[u8]) -> bool {
    X509Certificate::from_der(der)
        .is_ok_and(|(_, cert)| cert.subject().as_raw() == cert.issuer().as_raw())
}

/// Whether one domain trusts a certificate for every TLS server; `None` leaves it to the next.
fn opinion(entries: &CFArray<Entry>, self_signed: bool) -> Option<bool> {
    // Apple honors each kind of trust only on its own kind of certificate.
    let trust = match self_signed {
        true => TRUST_ROOT,
        false => TRUST_AS_ROOT,
    };
    if entries.is_empty() {
        return self_signed.then_some(true);
    }
    // Apple stops at the first match; a later Deny still counts here, to be safe.
    let mut first = None;
    for entry in entries.iter().filter(|entry| covers_tls_servers(entry)) {
        match result(&entry) {
            DENY => return Some(false),
            // Trust for one host, app or key use must not become trust for all.
            TRUST_ROOT | TRUST_AS_ROOT if is_limited(&entry) => {}
            result => {
                first.get_or_insert((result == trust).then_some(true));
            }
        }
    }
    first.flatten()
}

fn result(entry: &Entry) -> SecTrustSettingsResult {
    match entry.find(CFString::from_static_string(RESULT)) {
        // Apple's default when an entry names no result.
        None => TRUST_ROOT,
        Some(value) => value
            .downcast::<CFNumber>()
            .and_then(|number| number.to_i64()?.try_into().ok())
            .unwrap_or(INVALID),
    }
}

fn covers_tls_servers(entry: &Entry) -> bool {
    // The name tells servers from clients, which share one policy.
    let name = entry.find(CFString::from_static_string(POLICY_NAME));
    if name.is_some_and(|name| name.downcast::<CFString>().is_none_or(|n| n != "sslServer")) {
        return false;
    }
    entry
        .find(CFString::from_static_string(POLICY))
        .is_none_or(|policy| is_tls(&policy))
}

fn is_tls(policy: &CFType) -> bool {
    if !policy.instance_of::<SecPolicy>() {
        return false;
    }
    // SAFETY: the type was just checked, and the wrapper releases the copied dictionary.
    unsafe {
        let properties = SecPolicyCopyProperties(policy.as_CFTypeRef() as SecPolicyRef);
        if properties.is_null() {
            return false;
        }
        let properties: Entry = CFDictionary::wrap_under_create_rule(properties);
        let tls = CFString::wrap_under_get_rule(kSecPolicyAppleSSL);
        properties
            .find(CFString::wrap_under_get_rule(kSecPolicyOid))
            .and_then(|oid| oid.downcast::<CFString>())
            .is_some_and(|oid| oid == tls)
    }
}

/// An allowed error is no limit: Keychain Access adds one to "Always Trust".
fn is_limited(entry: &Entry) -> bool {
    let known = [POLICY, POLICY_NAME, RESULT, ALLOWED_ERROR];
    entry.get_keys_and_values().0.into_iter().any(|key| {
        // SAFETY: the keys of a trust settings dictionary are strings, owned by the dictionary.
        let key = unsafe { CFString::wrap_under_get_rule(key as CFStringRef) };
        !known.iter().any(|known| key == *known)
    })
}
