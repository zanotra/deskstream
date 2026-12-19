//! Pure state transitions for the first-run start flow and macOS permissions checklist.
//! Kept free of OS calls so every transition, upgrade migration and restart-resume path is
//! unit-tested on any platform.

use deskstream_client::settings::Settings;
use deskstream_host::engine::MacPermissions;

/// Where the desktop app lands on launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupRoute {
    /// Regular launch onto the paired devices list.
    Normal,
    /// Fresh install: show Step 1 (Role choice).
    FirstRunRole,
    /// macOS restarted deskstream after Screen Recording was enabled: open straight to Step 2
    /// (Permissions), even if `--background` was passed.
    ResumeMacPermissions,
}

/// Why the setup/permissions view is currently open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SetupPurpose {
    /// Full 3-step first-run flow (Role -> Permissions -> Ready to pair).
    #[default]
    FirstRun,
    /// Standalone permissions check opened from the Host page, header pill or Host enable toggle.
    HostPermissions,
}

/// Transition after the user picks a role on Step 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterRole {
    /// Client only: keep hosting off, complete setup and show the Devices list.
    DoneClientOnly,
    /// Host + Client on macOS with missing grants: advance to Step 2 (Permissions).
    AskPermissions,
    /// Host + Client on Windows, or macOS with grants already allowed: enable host and advance to
    /// Step 3 (Ready to pair).
    EnableAndShowReady,
}

/// Transition when the user clicks Continue on Step 2 (Permissions) once all required grants are
/// allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterPermissions {
    /// First-run flow: enable hosting, start pairing PIN and advance to Step 3 (Ready to pair).
    EnableAndShowReady,
    /// Opened from Host page or header pill: enable hosting and return to the Host page.
    EnableAndReturnHost,
}

/// Decides which screen the app should open on startup, migrating upgraded installs so existing
/// hosts stay enabled and existing paired clients skip first-run setup.
///
/// Returns `(route, settings_changed)`. When `settings_changed` is true, the caller saves
/// `settings`.
pub fn startup_route(
    settings: &mut Settings,
    is_macos: bool,
    has_known_hosts: bool,
    has_paired_clients: bool,
) -> (StartupRoute, bool) {
    if is_macos && settings.general.resume_mac_permissions {
        return (StartupRoute::ResumeMacPermissions, false);
    }
    if settings.adopt_existing_host(has_paired_clients) {
        return (StartupRoute::Normal, true);
    }
    if !settings.general.setup_completed && (has_known_hosts || settings.host.enabled) {
        settings.general.setup_completed = true;
        return (StartupRoute::Normal, true);
    }
    if !settings.general.setup_completed {
        return (StartupRoute::FirstRunRole, false);
    }
    (StartupRoute::Normal, false)
}

/// Computes the next step after the user chooses between Connect-only and Host+Client.
pub fn choose_role(share_this_device: bool, is_macos: bool, perms: MacPermissions) -> AfterRole {
    if !share_this_device {
        return AfterRole::DoneClientOnly;
    }
    if is_macos && !perms.all_required() {
        AfterRole::AskPermissions
    } else {
        AfterRole::EnableAndShowReady
    }
}

/// Computes the next step after required macOS permissions are granted.
pub fn continue_after_permissions(purpose: SetupPurpose) -> AfterPermissions {
    match purpose {
        SetupPurpose::FirstRun => AfterPermissions::EnableAndShowReady,
        SetupPurpose::HostPermissions => AfterPermissions::EnableAndReturnHost,
    }
}

/// Human-readable device noun used in setup copy.
pub fn device_noun(is_macos: bool) -> &'static str {
    if is_macos { "Mac" } else { "PC" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_install_opens_first_run_role_step() {
        let mut settings = Settings::default();
        let (route, changed) = startup_route(&mut settings, true, false, false);
        assert_eq!(route, StartupRoute::FirstRunRole);
        assert!(!changed);
        assert!(!settings.general.setup_completed);
    }

    #[test]
    fn resume_mac_permissions_takes_precedence_on_macos() {
        let mut settings = Settings::default();
        settings.general.resume_mac_permissions = true;
        settings.general.setup_completed = true;
        let (route, changed) = startup_route(&mut settings, true, true, true);
        assert_eq!(route, StartupRoute::ResumeMacPermissions);
        assert!(!changed);

        // Ignored on Windows.
        let (win_route, _) = startup_route(&mut settings, false, true, true);
        assert_eq!(win_route, StartupRoute::Normal);
    }

    #[test]
    fn upgraded_host_and_client_installs_skip_first_run() {
        let mut host_settings = Settings::default();
        let (route, changed) = startup_route(&mut host_settings, true, false, true);
        assert_eq!(route, StartupRoute::Normal);
        assert!(changed);
        assert!(host_settings.host.enabled);
        assert!(host_settings.general.setup_completed);

        let mut client_settings = Settings::default();
        let (route, changed) = startup_route(&mut client_settings, false, true, false);
        assert_eq!(route, StartupRoute::Normal);
        assert!(changed);
        assert!(!client_settings.host.enabled);
        assert!(client_settings.general.setup_completed);
    }

    #[test]
    fn role_choice_routes_macos_permissions_and_windows_ready() {
        let missing = MacPermissions {
            screen_recording: false,
            accessibility: true,
            blackhole: false,
        };
        let granted = MacPermissions {
            screen_recording: true,
            accessibility: true,
            blackhole: false,
        };

        assert_eq!(choose_role(false, true, missing), AfterRole::DoneClientOnly);
        assert_eq!(choose_role(true, true, missing), AfterRole::AskPermissions);
        assert_eq!(
            choose_role(true, true, granted),
            AfterRole::EnableAndShowReady
        );
        assert_eq!(
            choose_role(true, false, missing),
            AfterRole::EnableAndShowReady
        );
    }

    #[test]
    fn permissions_continue_respects_setup_purpose() {
        assert_eq!(
            continue_after_permissions(SetupPurpose::FirstRun),
            AfterPermissions::EnableAndShowReady
        );
        assert_eq!(
            continue_after_permissions(SetupPurpose::HostPermissions),
            AfterPermissions::EnableAndReturnHost
        );
    }
}
