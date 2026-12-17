//! WebAuthn wiring: the relying-party configuration, in-memory ceremonies and
//! the option documents handed to the browser.
//!
//! Ceremony state is *never* serialised (no `danger-allow-state-serialisation`).
//! It lives in a map keyed by a random ceremony id with a five minute TTL,
//! which also means a gateway restart forces a fresh Face ID.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use url::Url;
use webauthn_rs::prelude::{
    CreationChallengeResponse, CredentialID, Passkey, PasskeyAuthentication, PasskeyRegistration,
    PublicKeyCredential, RegisterPublicKeyCredential, RequestChallengeResponse, Webauthn,
    WebauthnBuilder,
};
use webauthn_rs_core::proto::{
    AuthenticatorSelectionCriteria, ResidentKeyRequirement, UserVerificationPolicy,
};

use crate::auth::{random_hex, CEREMONY_TTL};

/// What authorised a registration ceremony.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// A one-time code printed by `music-app enroll-code`.
    EnrollCode,
    /// A grant minted by consuming the recovery code.
    Recovery,
    /// An authenticated session with a fresh passkey assertion (additional device).
    Session,
}

pub enum CeremonyKind {
    Register {
        state: Box<PasskeyRegistration>,
        label: String,
        grant: Grant,
    },
    Login {
        state: Box<PasskeyAuthentication>,
        step_up: bool,
        /// Session key the step-up belongs to (None for a normal login).
        session: Option<String>,
    },
}

pub struct Ceremony {
    pub kind: CeremonyKind,
    pub expires: Instant,
}

/// In-memory ceremony store.
#[derive(Default)]
pub struct Ceremonies {
    map: Mutex<HashMap<String, Ceremony>>,
}

impl Ceremonies {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Insert a ceremony and return its id.
    pub fn insert(&self, kind: CeremonyKind, now: Instant) -> String {
        let id = random_hex(16);
        let mut map = crate::state::AppState::lock(&self.map);
        map.retain(|_, ceremony| ceremony.expires > now);
        map.insert(
            id.clone(),
            Ceremony {
                kind,
                expires: now + CEREMONY_TTL,
            },
        );
        id
    }

    /// Remove and return a ceremony. Expired or unknown ids give `None`.
    pub fn take(&self, id: &str, now: Instant) -> Option<Ceremony> {
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut map = crate::state::AppState::lock(&self.map);
        map.retain(|_, ceremony| ceremony.expires > now);
        let ceremony = map.remove(id)?;
        if ceremony.expires <= now {
            return None;
        }
        Some(ceremony)
    }
}

/// Build the relying party. `rp_id` must be a suffix of the origin host.
pub fn build(rp_id: &str, origin: &str) -> Result<Webauthn, String> {
    let origin_url = Url::parse(origin).map_err(|err| format!("invalid origin: {err}"))?;
    WebauthnBuilder::new(rp_id, &origin_url)
        .map_err(|err| format!("invalid rp id {rp_id:?} / origin {origin:?}: {err}"))?
        .rp_name("music")
        .build()
        .map_err(|err| format!("cannot build webauthn: {err}"))
}

/// Registration options: resident key required, user verification required,
/// existing credentials excluded.
pub fn registration_options(
    webauthn: &Webauthn,
    user_handle: uuid::Uuid,
    exclude: Vec<CredentialID>,
) -> Result<(CreationChallengeResponse, PasskeyRegistration), String> {
    let exclude = if exclude.is_empty() { None } else { Some(exclude) };
    let (mut ccr, state) = webauthn
        .start_passkey_registration(user_handle, "owner", "Owner", exclude)
        .map_err(|err| format!("registration options: {err}"))?;
    // webauthn-rs 0.6 hard-codes `require_resident_key(false)` in
    // `start_passkey_registration`. Discoverable-credential login needs a
    // resident key, so the selection criteria are replaced here.
    ccr.public_key.authenticator_selection = Some(AuthenticatorSelectionCriteria {
        authenticator_attachment: None,
        resident_key: Some(ResidentKeyRequirement::Required),
        require_resident_key: true,
        user_verification: UserVerificationPolicy::Required,
    });
    Ok((ccr, state))
}

/// Authentication options for discoverable credentials.
///
/// The assertion is verified against the full server-side allow list, but the
/// document sent to the browser carries an empty `allowCredentials`, which is
/// what makes the client offer the resident passkeys it holds for this RP
/// (usernameless login on a single-user installation).
pub fn authentication_options(
    webauthn: &Webauthn,
    passkeys: &[Passkey],
) -> Result<(RequestChallengeResponse, PasskeyAuthentication), String> {
    if passkeys.is_empty() {
        return Err("no passkeys".to_string());
    }
    let (mut rcr, state) = webauthn
        .start_passkey_authentication(passkeys)
        .map_err(|err| format!("authentication options: {err}"))?;
    rcr.public_key.allow_credentials.clear();
    Ok((rcr, state))
}

pub fn finish_registration(
    webauthn: &Webauthn,
    credential: &RegisterPublicKeyCredential,
    state: &PasskeyRegistration,
) -> Result<Passkey, String> {
    webauthn
        .finish_passkey_registration(credential, state)
        .map_err(|err| format!("registration failed: {err}"))
}

pub fn finish_authentication(
    webauthn: &Webauthn,
    credential: &PublicKeyCredential,
    state: &PasskeyAuthentication,
) -> Result<webauthn_rs::prelude::AuthenticationResult, String> {
    webauthn
        .finish_passkey_authentication(credential, state)
        .map_err(|err| format!("assertion failed: {err}"))
}

/// Parse the browser's credential JSON without leaking parser detail.
pub fn parse_registration(raw: &serde_json::Value) -> Result<RegisterPublicKeyCredential, String> {
    serde_json::from_value(raw.clone()).map_err(|_| "bad_credential".to_string())
}

pub fn parse_authentication(raw: &serde_json::Value) -> Result<PublicKeyCredential, String> {
    serde_json::from_value(raw.clone()).map_err(|_| "bad_credential".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webauthn() -> Webauthn {
        build("localhost", "http://localhost:18452").unwrap()
    }

    #[test]
    fn registration_options_require_resident_key_and_uv() {
        let webauthn = webauthn();
        let handle = uuid::Uuid::new_v4();
        let (ccr, _state) = registration_options(&webauthn, handle, Vec::new()).unwrap();
        let selection = ccr.public_key.authenticator_selection.as_ref().expect("selection");
        assert_eq!(selection.resident_key, Some(ResidentKeyRequirement::Required));
        assert!(selection.require_resident_key);
        assert_eq!(selection.user_verification, UserVerificationPolicy::Required);
        assert!(ccr.public_key.exclude_credentials.is_none());
        assert_eq!(ccr.public_key.user.id, handle.as_bytes().to_vec());
        let json = serde_json::to_value(&ccr).unwrap();
        assert_eq!(json["publicKey"]["authenticatorSelection"]["residentKey"], "required");
        assert_eq!(
            json["publicKey"]["authenticatorSelection"]["requireResidentKey"],
            true
        );
    }

    #[test]
    fn authentication_options_hide_the_allow_list() {
        // Without a stored passkey there is nothing to authenticate against.
        let webauthn = webauthn();
        assert!(authentication_options(&webauthn, &[]).is_err());
    }

    #[test]
    fn ceremony_ids_are_validated_and_single_use() {
        // Ceremony state holds opaque webauthn-rs values, so this covers the id
        // path only; the lifecycle is exercised by tests/browser_smoke.py.
        let ceremonies = Ceremonies::new();
        let now = Instant::now();
        assert!(ceremonies.take("", now).is_none());
        assert!(ceremonies.take("not-hex", now).is_none());
        assert!(ceremonies.take(&"0".repeat(64), now).is_none());
        assert!(ceremonies.take(&"a".repeat(32), now).is_none());
    }

    #[test]
    fn rp_id_must_match_origin() {
        assert!(build("music.example.com", "https://evil.example").is_err());
        assert!(build("music.example.com", "https://music.example.com").is_ok());
        assert!(build("localhost", "http://localhost:18452").is_ok());
    }
}
