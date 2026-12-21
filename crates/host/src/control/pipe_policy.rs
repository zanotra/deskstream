//! Control pipe names, trusted owners and protected access lists.

/// Well-known string SID of `NT AUTHORITY\SYSTEM`.
pub(super) const SYSTEM_SID: &str = "S-1-5-18";

/// Validates a canonical Windows string SID (for example `S-1-5-18` or `S-1-5-21-...-1001`).
/// Rejects empty, malformed, or SDDL-metacharacter input before it reaches a pipe name or SDDL.
pub(crate) fn validate_sid(sid: &str) -> Result<(), String> {
    if sid.len() > 184 {
        return Err("Windows SID is too long".to_owned());
    }
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return Err(format!("invalid Windows SID {sid:?}: must start with S-1-"));
    };
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() < 2 {
        return Err(format!(
            "invalid Windows SID {sid:?}: missing sub-authority"
        ));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid Windows SID {sid:?}: components must be decimal integers"
            ));
        }
        part.parse::<u64>()
            .map_err(|_| format!("invalid Windows SID {sid:?}: component out of range"))?;
    }
    Ok(())
}

/// Named pipe path for a host owned by `sid`: `\\.\pipe\deskstream-host-<SID>`.
pub(super) fn pipe_name_for_sid(sid: &str) -> String {
    format!(r"\\.\pipe\deskstream-host-{sid}")
}

/// Builds a protected SDDL security descriptor for the control pipe.
///
/// The owner is always `owner_sid` (so an Administrator's token does not default ownership to the
/// Administrators group). The DACL grants full access only to `owner_sid` and, when set and
/// distinct, `allowed_user_sid` (used when the SYSTEM service creates the pipe on behalf of the
/// owning user).
pub(super) fn pipe_sddl(owner_sid: &str, allowed_user_sid: Option<&str>) -> Result<String, String> {
    validate_sid(owner_sid)?;
    if let Some(user_sid) = allowed_user_sid {
        validate_sid(user_sid)?;
        if user_sid != owner_sid {
            return Ok(format!(
                "O:{owner_sid}D:P(A;;GA;;;{owner_sid})(A;;GA;;;{user_sid})"
            ));
        }
    }
    Ok(format!("O:{owner_sid}D:P(A;;GA;;;{owner_sid})"))
}

/// Returns whether `actual_owner` is a legitimate owner of the control pipe for `expected_user`
/// when queried by `current_user`.
///
/// Both the owning user themselves and `NT AUTHORITY\SYSTEM` (the Windows Service) are trusted;
/// any other local account is rejected as an impostor.
pub(super) fn is_trusted_pipe_owner(
    actual_owner: &str,
    expected_user: &str,
    current_user: &str,
) -> bool {
    actual_owner == current_user || actual_owner == expected_user || actual_owner == SYSTEM_SID
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sid_validation_accepts_standard_sids_and_rejects_injection() {
        assert_eq!(
            pipe_name_for_sid(SYSTEM_SID),
            r"\\.\pipe\deskstream-host-S-1-5-18"
        );
        assert!(validate_sid(SYSTEM_SID).is_ok());
        assert!(validate_sid("S-1-5-21-3623811015-3361044348-30300820-1013").is_ok());
        assert!(validate_sid("S-1-5-32-544").is_ok());

        for bad in [
            "",
            "S-2-5-18",
            "S-1-5",
            "S-1-5-",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-18;bad",
            "SY",
            "S-1-5-abc",
            "../evil",
        ] {
            assert!(validate_sid(bad).is_err(), "expected {bad:?} to fail");
        }
    }

    #[test]
    fn pipe_sddl_grants_system_and_owner_only() {
        let user = "S-1-5-21-1-2-3-1001";
        assert_eq!(
            pipe_sddl(user, None).unwrap(),
            "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        assert_eq!(
            pipe_sddl(SYSTEM_SID, Some(user)).unwrap(),
            "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
        // Deduplicates when owner and allowed user are the same SID.
        assert_eq!(
            pipe_sddl(SYSTEM_SID, Some(SYSTEM_SID)).unwrap(),
            "O:S-1-5-18D:P(A;;GA;;;S-1-5-18)"
        );
        assert!(pipe_sddl("S-1-5-18)(A;;GA;;;WD", None).is_err());
        assert!(pipe_sddl(SYSTEM_SID, Some("S-1-5-18)(A;;GA;;;WD")).is_err());
    }

    #[test]
    fn pipe_owner_trust_accepts_owner_and_system_but_rejects_third_accounts() {
        let alice = "S-1-5-21-1-2-3-1001";
        let mallory = "S-1-5-21-1-2-3-1009";
        // Alice talking to her own host or the SYSTEM service.
        assert!(is_trusted_pipe_owner(alice, alice, alice));
        assert!(is_trusted_pipe_owner(SYSTEM_SID, alice, alice));
        assert!(!is_trusted_pipe_owner(mallory, alice, alice));

        // SYSTEM checking Alice's pipe when binding.
        assert!(is_trusted_pipe_owner(SYSTEM_SID, alice, SYSTEM_SID));
        assert!(is_trusted_pipe_owner(alice, alice, SYSTEM_SID));
        assert!(!is_trusted_pipe_owner(mallory, alice, SYSTEM_SID));
    }
}
