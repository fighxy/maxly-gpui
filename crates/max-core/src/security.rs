//! Account security and privacy settings (`UserSettings`, `CONFIG` 22 and `AUTH` 2FA opcodes).
//!
//! - Privacy options (`SEARCH_BY_PHONE`, `INCOMING_CALL`, `CHATS_INVITE`, `PHONE_NUMBER_PRIVACY`)
//!   use string values `ALL`, `CONTACTS`, `_NONE_` (PyMax `PrivacyAccess`).
//! - `HIDDEN` (`true` = hide presence status) and `CONTENT_LEVEL_ACCESS` (`true` = show only
//!   safe content) are boolean flags, matching PyMax `PrivacySettingsUpdate` and `UserSettings`.
//! - Partial writes go through `CONFIG` (`Opcode::Config`) with `settings.user` holding only
//!   the changed keys (PyMax `change_profile_settings`); the server merges them.
//! - Two-factor password flows follow PyMax `AuthService`: every operation starts with a
//!   fresh track (`CREATE_TRACK` 112, `type: 0`), then `VALIDATE_PASSWORD` (107) or
//!   `CHECK_PASSWORD` (113), optional hint (108) / email verification (109, 110) and
//!   `SET_2FA` (111). `expectedCapabilities` is a list of numeric codes: `SET_PASSWORD` 0,
//!   `UPDATE_PASSWORD` 1, `HINT` 3, `EMAIL` 4, `REMOVE_2FA` 5. Current state, hint and email
//!   come from `DETAILS_2FA` (104) for a fresh track.

use max_proto::Opcode;
use max_proto::schema::packets::auth::one_me::{
    check_email, check_password, create_track, details2_fa, set2_fa, validate_hint,
    validate_password, verify_email,
};
use max_proto::schema::packets::config;
use max_proto::schema::types::{Configuration, UserSettings};
use max_transport::Transport;

use crate::Result;

/// Privacy access levels on the wire (`PrivacyAccess` in PyMax).
/// Access level: everyone.
pub const ACCESS_ALL: &str = "ALL";
/// Access level: only contacts.
pub const ACCESS_CONTACTS: &str = "CONTACTS";
/// Access level: nobody (`_NONE_` on the wire).
pub const ACCESS_NONE: &str = "_NONE_";

/// Numeric `expectedCapabilities` codes (`TwoFactorAction` in PyMax).
/// `SET_PASSWORD` action code.
pub const CAP_SET_PASSWORD: i16 = 0;
/// `UPDATE_PASSWORD` action code.
pub const CAP_UPDATE_PASSWORD: i16 = 1;
/// `HINT` action code.
pub const CAP_HINT: i16 = 3;
/// `EMAIL` action code.
pub const CAP_EMAIL: i16 = 4;
/// `REMOVE_2FA` action code.
pub const CAP_REMOVE_2FA: i16 = 5;

/// `profileOptions` flag that the account has a cloud 2FA password (`ProfileOptions` in PyMax).
/// `profileOptions` value marking 2FA password enabled.
pub const PROFILE_OPT_2FA: i8 = 2;

/// A partial change to a user's privacy settings; only set fields are sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivacyPatch {
    /// `SEARCH_BY_PHONE` access level (`ALL` / `CONTACTS` / `_NONE_`).
    pub search_by_phone: Option<String>,
    /// `INCOMING_CALL` access level.
    pub incoming_call: Option<String>,
    /// `CHATS_INVITE` access level.
    pub chats_invite: Option<String>,
    /// `PHONE_NUMBER_PRIVACY` access level.
    pub phone_number_privacy: Option<String>,
    /// `HIDDEN` flag: `true` hides our online/presence status.
    pub hidden: Option<bool>,
    /// `CONTENT_LEVEL_ACCESS` flag: `true` restricts content to safe only.
    pub content_level_access: Option<bool>,
}

impl PrivacyPatch {
    /// Build the partial `UserSettings` payload carrying only patched keys.
    pub fn to_user_settings(&self) -> UserSettings {
        UserSettings {
            search_by_phone: self.search_by_phone.clone(),
            incoming_call: self.incoming_call.clone(),
            chats_invite: self.chats_invite.clone(),
            phone_number_privacy: self.phone_number_privacy.clone(),
            hidden: self.hidden,
            content_level_access: self.content_level_access,
            ..UserSettings::default()
        }
    }

    /// Merge the patch into a local snapshot (used when a `CONFIG` answer has no `user`).
    pub fn apply_to(&self, base: &mut UserSettings) {
        if let Some(v) = &self.search_by_phone {
            base.search_by_phone = Some(v.clone());
        }
        if let Some(v) = &self.incoming_call {
            base.incoming_call = Some(v.clone());
        }
        if let Some(v) = &self.chats_invite {
            base.chats_invite = Some(v.clone());
        }
        if let Some(v) = &self.phone_number_privacy {
            base.phone_number_privacy = Some(v.clone());
        }
        if let Some(v) = self.hidden {
            base.hidden = Some(v);
        }
        if let Some(v) = self.content_level_access {
            base.content_level_access = Some(v);
        }
    }
}

/// Russian value label of an access level for a settings row («могут все», «могут контакты»…).
pub fn privacy_access_label(value: Option<&str>) -> String {
    match value {
        Some(ACCESS_ALL) => "могут все".to_string(),
        Some(ACCESS_CONTACTS) => "могут контакты".to_string(),
        Some(ACCESS_NONE) => "никто".to_string(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "могут все".to_string(),
    }
}

/// Write a partial privacy patch through `CONFIG` (opcode 22).
/// Returns the stored `UserSettings` (server's copy if present, else locally merged) and
/// the new config hash when the server sent one.
pub async fn write_privacy(
    transport: &Transport,
    hash: &str,
    patch: &PrivacyPatch,
) -> Result<(Option<UserSettings>, Option<String>)> {
    let params = config::Parameters {
        settings: Some(Configuration {
            hash: hash.to_string(),
            user: Some(patch.to_user_settings()),
            ..Configuration::default()
        }),
        ..config::Parameters::default()
    };
    let r: config::Response = transport.call(Opcode::Config, &params).await?;
    Ok((r.user, r.hash))
}

/// Current two-factor password details (`Details2FA`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoFactorDetails {
    /// Whether the cloud password is enabled.
    pub enabled: bool,
    /// Password hint, if set.
    pub hint: Option<String>,
    /// Recovery email, if set.
    pub email: Option<String>,
}

/// Fresh auth track id (`CREATE_TRACK` 112 with `type: 0`).
pub async fn create_auth_track(transport: &Transport) -> Result<String> {
    let r: create_track::Response = transport
        .call(Opcode::CreateTrack, &create_track::Parameters { type_: 0 })
        .await?;
    Ok(r.track_id)
}

/// Read cloud password status, hint and recovery email (`DETAILS_2FA` 104).
pub async fn two_factor_details(transport: &Transport) -> Result<TwoFactorDetails> {
    let track_id = create_auth_track(transport).await?;
    let r: details2_fa::Response = transport
        .call(Opcode::Details2FA, &details2_fa::Parameters { track_id })
        .await?;
    Ok(TwoFactorDetails {
        enabled: r.password.enabled,
        hint: r.password.hint.filter(|s| !s.is_empty()),
        email: r.password.email.filter(|s| !s.is_empty()),
    })
}

async fn validate_password_step(
    transport: &Transport,
    track_id: &str,
    password: &str,
) -> Result<()> {
    let _: rmpv::Value = transport
        .call(
            Opcode::ValidatePassword,
            &validate_password::Parameters {
                track_id: track_id.to_string(),
                password: password.to_string(),
            },
        )
        .await?;
    Ok(())
}

async fn check_password_step(transport: &Transport, track_id: &str, password: &str) -> Result<()> {
    let _: check_password::Response = transport
        .call(
            Opcode::CheckPassword,
            &check_password::Parameters {
                track_id: track_id.to_string(),
                password: password.to_string(),
            },
        )
        .await?;
    Ok(())
}

async fn validate_hint_step(transport: &Transport, track_id: &str, hint: &str) -> Result<()> {
    let _: rmpv::Value = transport
        .call(
            Opcode::ValidateHint,
            &validate_hint::Parameters {
                track_id: track_id.to_string(),
                hint: hint.to_string(),
            },
        )
        .await?;
    Ok(())
}

async fn set2fa(
    transport: &Transport,
    track_id: &str,
    password: Option<String>,
    hint: Option<String>,
    remove: bool,
    capabilities: Vec<i16>,
) -> Result<()> {
    let _: rmpv::Value = transport
        .call(
            Opcode::Set2FA,
            &set2_fa::Parameters {
                hint,
                password,
                remove2fa: remove.then_some(true),
                expected_capabilities: capabilities,
                track_id: track_id.to_string(),
            },
        )
        .await?;
    Ok(())
}

/// Password + optional hint validated on an existing fresh track, ready for `SET_2FA`.
pub async fn prepare_new_password(
    transport: &Transport,
    track_id: &str,
    password: &str,
    hint: Option<&str>,
) -> Result<()> {
    validate_password_step(transport, track_id, password).await?;
    if let Some(hint) = hint.filter(|s| !s.is_empty()) {
        validate_hint_step(transport, track_id, hint).await?;
    }
    Ok(())
}

/// Finish enabling a cloud password on a track where password (and hint/email if any)
/// were already validated.
pub async fn commit_set_password(
    transport: &Transport,
    track_id: &str,
    password: &str,
    hint: Option<&str>,
    has_email: bool,
) -> Result<()> {
    let hint = hint.filter(|s| !s.is_empty());
    let mut caps = vec![CAP_SET_PASSWORD];
    if hint.is_some() {
        caps.push(CAP_HINT);
    }
    if has_email {
        caps.push(CAP_EMAIL);
    }
    set2fa(
        transport,
        track_id,
        Some(password.to_string()),
        hint.map(str::to_string),
        false,
        caps,
    )
    .await
}

/// Ask for an email verification code (`AUTH_VERIFY_EMAIL` 109). Returns code length.
pub async fn request_email_code(transport: &Transport, track_id: &str, email: &str) -> Result<i32> {
    let r: verify_email::Response = transport
        .call(
            Opcode::VerifyEmail,
            &verify_email::Parameters {
                email: Some(email.to_string()),
                track_id: track_id.to_string(),
            },
        )
        .await?;
    Ok(r.code_length)
}

/// Confirm the emailed code (`AUTH_CHECK_EMAIL` 110).
pub async fn check_email_code(transport: &Transport, track_id: &str, code: &str) -> Result<()> {
    let _: check_email::Response = transport
        .call(
            Opcode::CheckEmail,
            &check_email::Parameters {
                verify_code: code.to_string(),
                track_id: track_id.to_string(),
            },
        )
        .await?;
    Ok(())
}

/// Change the existing cloud password (`CHECK_PASSWORD` -> `VALIDATE_PASSWORD` -> `SET_2FA`
/// with `UPDATE_PASSWORD`).
pub async fn change_password(
    transport: &Transport,
    old_password: &str,
    new_password: &str,
) -> Result<()> {
    let track_id = create_auth_track(transport).await?;
    check_password_step(transport, &track_id, old_password).await?;
    validate_password_step(transport, &track_id, new_password).await?;
    set2fa(
        transport,
        &track_id,
        Some(new_password.to_string()),
        None,
        false,
        vec![CAP_UPDATE_PASSWORD],
    )
    .await
}

/// Remove the cloud password (`CHECK_PASSWORD` -> `SET_2FA` with `remove2fa: true`).
pub async fn remove_2fa(transport: &Transport, password: &str) -> Result<()> {
    let track_id = create_auth_track(transport).await?;
    check_password_step(transport, &track_id, password).await?;
    set2fa(transport, &track_id, None, None, true, vec![CAP_REMOVE_2FA]).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn privacy_patch_only_sets_patched_fields() {
        use max_proto::schema::types::UserSettings;
        let patch = super::PrivacyPatch {
            search_by_phone: Some(super::ACCESS_CONTACTS.to_string()),
            hidden: Some(true),
            ..Default::default()
        };
        let partial = patch.to_user_settings();
        assert_eq!(partial.search_by_phone.as_deref(), Some("CONTACTS"));
        assert_eq!(partial.hidden, Some(true));
        assert!(partial.incoming_call.is_none());
        assert!(partial.chats_invite.is_none());

        let mut base = UserSettings {
            incoming_call: Some(super::ACCESS_ALL.to_string()),
            search_by_phone: Some(super::ACCESS_ALL.to_string()),
            ..Default::default()
        };
        patch.apply_to(&mut base);
        assert_eq!(base.incoming_call.as_deref(), Some("ALL"));
        assert_eq!(base.search_by_phone.as_deref(), Some("CONTACTS"));
        assert_eq!(base.hidden, Some(true));
    }

    #[test]
    fn privacy_access_labels_match_reference() {
        assert_eq!(super::privacy_access_label(Some("ALL")), "могут все");
        assert_eq!(
            super::privacy_access_label(Some("CONTACTS")),
            "могут контакты"
        );
        assert_eq!(super::privacy_access_label(Some("_NONE_")), "никто");
    }
}
