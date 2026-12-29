#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Hosts,
    Pair,
    Settings,
    Section,
    Device,
    Host,
    Setup,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Neutral,
    Ok,
    Warn,
    Error,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Control {
    #[default]
    Toggle,
    Choice,
    Select,
    Number,
    /// The Check now button, which opens the update popup beside it.
    Update,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SetupStep {
    #[default]
    Role,
    Permissions,
    Ready,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Glyph {
    #[default]
    None,
    Play,
    Swap,
    Link,
    LinkBroken,
    Trash,
    Plus,
    Settings,
    Back,
    Close,
    Wifi,
    WifiOff,
    Cast,
    Loader,
    ArrowUp,
    Alert,
    Laptop,
    AllInOne,
    Compact,
    Tower,
    Monitor,
    Forward,
    Down,
    Check,
    Sliders,
    Undo,
    Refresh,
    Power,
    External,
    Copy,
    Update,
    Download,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateStage {
    #[default]
    Checking,
    Latest,
    Available,
    Downloading,
    Ready,
    Installing,
    Installed,
    Failed,
}
/// What the update popup shows, and whether the version carries its icon.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct UpdateView {
    /// A newer version is known or on its way in.
    pub badge: bool,
    pub stage: UpdateStage,
    pub title: String,
    pub detail: String,
    /// The share downloaded, when the size is known.
    pub progress: Option<f32>,
    /// The button's label, or empty for none.
    pub action: String,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PairedClientRow {
    pub name: String,
    pub fingerprint: String,
    pub share_clipboard: bool,
    pub connected: bool,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct HostRow {
    pub name: String,
    pub address: String,
    pub machine: Glyph,
    pub status: String,
    pub glyph: Glyph,
    pub tone: Tone,
    pub detail: String,
    pub reading: f32,
    pub history: String,
    pub footnote: String,
    pub format: String,
    pub action: String,
    pub action_glyph: Glyph,
    pub action_primary: bool,
    pub can_act: bool,
    pub overrides: String,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SettingRow {
    pub id: String,
    pub control: Control,
    pub label: String,
    pub explanation: String,
    pub checked: bool,
    pub options: Vec<String>,
    pub chosen: i32,
    pub value: String,
    pub unit: String,
    pub placeholder: String,
    pub overridden: bool,
    /// A toggle that does nothing while another setting is off: dimmed, and takes no input.
    pub disabled: bool,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SectionLink {
    pub title: String,
    pub summary: String,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct TrayHost {
    pub title: String,
    pub enabled: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ViewState {
    pub hosts: Vec<HostRow>,
    pub selected: i32,
    pub confirming_forget: bool,
    pub page: Page,
    pub notice: String,
    pub pair_address: String,
    pub pair_pin: String,
    pub pairing: bool,
    pub pair_error: String,
    pub version: String,
    pub update: UpdateView,
    pub sections: Vec<SectionLink>,
    pub section_title: String,
    pub section_purpose: String,
    pub section_rows: Vec<SettingRow>,
    pub open_select: String,
    pub page_notice: String,
    pub device_title: String,
    pub device_purpose: String,
    pub device_name: String,
    pub device_nickname: String,
    pub device_rows: Vec<SettingRow>,
    pub host_badge: String,
    pub host_badge_tone: Tone,
    pub host_enabled: bool,
    pub host_running: bool,
    pub host_status: String,
    pub host_status_tone: Tone,
    pub host_detail: String,
    pub host_address: String,
    pub host_copied: bool,
    pub host_session_client: String,
    pub host_pin: String,
    pub host_pin_countdown: String,
    pub host_notice: String,
    pub host_default_name: String,
    pub host_name: String,
    pub paired_clients: Vec<PairedClientRow>,
    pub confirming_unpair: i32,
    pub host_rows: Vec<SettingRow>,
    pub host_return_page: Page,
    pub is_macos: bool,
    pub setup_step: SetupStep,
    pub setup_first_run: bool,
    pub setup_device_noun: String,
    pub perm_screen_recording: bool,
    pub perm_accessibility: bool,
    pub perm_blackhole: bool,
    pub light_theme: bool,
    pub window_active: bool,
    pub reduced_motion: bool,
    pub double_click_ms: u64,
}
impl Default for ViewState {
    fn default() -> Self {
        Self {
            hosts: Default::default(),
            selected: -1,
            confirming_forget: Default::default(),
            page: Default::default(),
            notice: Default::default(),
            pair_address: Default::default(),
            pair_pin: Default::default(),
            pairing: Default::default(),
            pair_error: Default::default(),
            version: Default::default(),
            update: Default::default(),
            sections: Default::default(),
            section_title: Default::default(),
            section_purpose: Default::default(),
            section_rows: Default::default(),
            open_select: Default::default(),
            page_notice: Default::default(),
            device_title: Default::default(),
            device_purpose: Default::default(),
            device_name: Default::default(),
            device_nickname: Default::default(),
            device_rows: Default::default(),
            host_badge: Default::default(),
            host_badge_tone: Default::default(),
            host_enabled: Default::default(),
            host_running: Default::default(),
            host_status: Default::default(),
            host_status_tone: Default::default(),
            host_detail: Default::default(),
            host_address: Default::default(),
            host_copied: Default::default(),
            host_session_client: Default::default(),
            host_pin: Default::default(),
            host_pin_countdown: Default::default(),
            host_notice: Default::default(),
            host_default_name: Default::default(),
            host_name: Default::default(),
            paired_clients: Default::default(),
            confirming_unpair: -1,
            host_rows: Default::default(),
            host_return_page: Default::default(),
            is_macos: Default::default(),
            setup_step: Default::default(),
            setup_first_run: true,
            setup_device_noun: "Mac".into(),
            perm_screen_recording: Default::default(),
            perm_accessibility: Default::default(),
            perm_blackhole: Default::default(),
            light_theme: Default::default(),
            window_active: true,
            reduced_motion: Default::default(),
            double_click_ms: 500,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    Act(usize),
    Forget(usize),
    Pair(String, String),
    OpenSection(usize),
    OpenDeviceSettings(usize),
    OpenHost,
    OpenPermissions,
    HostToggled(bool),
    HostPair,
    HostCancelPair,
    HostDisconnect,
    HostCopyAddress,
    HostClientClipboard(usize, bool),
    HostClientUnpair(usize),
    HostNameEntered(String),
    SetupChooseRole(bool),
    SetupOpenScreenRecording,
    SetupOpenAccessibility,
    SetupPermissionsContinue,
    SetupPermissionsBack,
    SetupSkipHosting,
    SetupDone,
    SettingToggled(String, bool),
    SettingChosen(String, i32),
    SettingEntered(String, String),
    SettingTyped(String, String),
    LeftPage,
    SettingReset(String),
    NicknameEntered(String),
    OpenSettings,
    OpenSettingsFile,
    CheckForUpdates,
    Update,
    OpenReleaseNotes,
    Minimize,
    CloseWindow,
    DragWindow,
    CopyText(String),
    RequestPaste,
}
