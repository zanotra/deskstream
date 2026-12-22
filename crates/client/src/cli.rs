use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use deskstream_proto::control::{Codec, MAX_FPS, VideoFormat};

use crate::displays::Choice;

/// Remote desktop to a device running DeskStream Host.
#[derive(Debug, Parser)]
#[command(name = "deskstream", version)]
pub struct Cli {
    /// Where to keep this client's identity and paired hosts, instead of the per-user default.
    #[arg(long, global = true, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Pair with a host using the PIN it shows under "Pair a Device".
    Pair {
        /// The host's name or IP address, with an optional port.
        address: String,
        /// The six digits, with or without the space the device shows them with.
        #[arg(required = true, num_args = 1..)]
        pin: Vec<String>,
    },
    /// Open a session with a paired host.
    Connect {
        /// The address used to pair, or the host's name.
        host: String,
        /// Start with the stats overlay showing, whatever Settings say; Ctrl+Alt+Shift+S
        /// (Control+Option+Shift+S on a Mac) toggles it.
        #[arg(long)]
        stats: bool,
        #[arg(long, value_name = "FORMAT", help = FORMAT_HELP)]
        format: Option<VideoFormat>,
        /// Print how the session ended as one line of JSON on standard output, for the launcher.
        #[arg(long, hide = true)]
        report: bool,
        /// End the session, as Ctrl+Alt+Shift+Q does, once standard input closes: how the
        /// launcher's Disconnect asks.
        #[arg(long, hide = true)]
        end_with_stdin: bool,
        #[arg(long, value_name = "DISPLAY", help = DISPLAY_HELP)]
        display: Option<Choice>,
    },
    /// Stream from a paired host for a while, then report where each frame's time went. Keep
    /// the same thing moving on the device between runs, such as a video playing full screen,
    /// so runs compare. It runs with the default settings, whatever Settings say.
    Bench {
        /// The address used to pair, or the host's name.
        host: String,
        #[arg(long, default_value_t = 30)]
        seconds: u32,
        /// Also write the report as JSON here.
        #[arg(long, value_name = "FILE")]
        json: Option<PathBuf>,
        #[arg(long, value_name = "FORMAT", help = FORMAT_HELP)]
        format: Option<VideoFormat>,
        #[arg(long, value_name = "DISPLAY", help = DISPLAY_HELP)]
        display: Option<Choice>,
        /// Tell the host the decoder takes frames of at most this many bytes, instead of what
        /// the GPU says, to try how the host handles frames too large.
        #[arg(long, value_name = "BYTES", hide = true)]
        max_frame_bytes: Option<u32>,
        /// Request up to this many frames per second within both displays' refresh rates.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_FPS)))]
        fps: Option<u32>,
        /// Present on the display's refresh instead of as soon as a frame is drawn, as the
        /// vsync setting does.
        #[arg(long)]
        display_sync: bool,
    },
    /// List paired hosts.
    Hosts,
    /// List a paired host's displays, numbered as `--display` and Ctrl+Alt+Shift+1 to 9 count
    /// them.
    Displays {
        /// The address used to pair, or the host's name.
        host: String,
    },
    /// Show whether sessions play the device's sound, or turn it on or off for the sessions
    /// after this. Ctrl+Alt+Shift+M (Control+Option+Shift+M on a Mac) mutes the session that is
    /// open.
    Sound { state: Option<OnOff> },
    /// Show whether sessions send this computer's microphone to the device, or turn it on or off
    /// for the sessions after this. A Mac needs BlackHole to take it. Ctrl+Alt+Shift+N mutes it
    /// in the session that is open.
    #[command(hide = cfg!(target_os = "macos"))]
    Microphone { state: Option<OnOff> },
    /// Show whether sessions share the clipboard, or turn it on or off for the sessions after
    /// this. Ctrl+Alt+Shift+C (Control+Option+Shift+C on a Mac) turns it on or off in the session
    /// that is open.
    Clipboard { state: Option<OnOff> },
    /// Show where the settings file is and every setting in it, defaults included.
    Settings,
    /// Decode an Annex B file through the session's decoder without a window.
    #[command(hide = true)]
    DecodeTest {
        file: PathBuf,
        /// The file's codec; guessed from its extension when left out.
        #[arg(long)]
        codec: Option<CodecArg>,
        /// The source pictures, raw RGBA at the stream's size one after another, to measure how
        /// closely the decoded pictures match them after conversion to RGB.
        #[arg(long, value_name = "FILE")]
        reference: Option<PathBuf>,
    },
}

const DISPLAY_HELP: &str = "Show this display of the host instead of its main one: its number, from 1 left to right as \
     `deskstream displays` lists them, or its name. `virtual` asks the host to make a display for \
     the session sized to this PC's monitor, and `virtual=1280x720@120,hidpi` one of that size in \
     points, at that rate, at two pixels per point or not";

const FORMAT_HELP: &str = "Ask for this video format only, instead of the best both machines can do: hevc-444-10, \
     hevc-444, hevc or h264";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CodecArg {
    Hevc,
    H264,
}

impl From<CodecArg> for Codec {
    fn from(codec: CodecArg) -> Self {
        match codec {
            CodecArg::Hevc => Codec::Hevc,
            CodecArg::H264 => Codec::H264,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl std::str::FromStr for Size {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (width, height) = text.split_once('x').ok_or("expected WIDTHxHEIGHT")?;
        let parse = |part: &str| part.parse::<u32>().ok().filter(|value| *value > 0);
        match (parse(width), parse(height)) {
            (Some(width), Some(height)) => Ok(Self { width, height }),
            _ => Err("expected WIDTHxHEIGHT with positive numbers".to_owned()),
        }
    }
}

/// The arguments the launcher runs `deskstream` with for a session, passing through `--data-dir`
/// only when overridden so both launcher and child resolve the same unified identity, paired hosts
/// and settings.
pub fn launcher_session(data_dir: Option<&Path>, host: &str) -> Vec<OsString> {
    let mut args = Vec::with_capacity(7);
    if let Some(dir) = data_dir {
        args.push("--data-dir".into());
        args.push(dir.into());
    }
    args.extend([
        "connect".into(),
        host.into(),
        "--report".into(),
        "--end-with-stdin".into(),
    ]);
    args
}

/// The codec a raw bitstream file holds, from its extension.
pub fn codec_from_extension(file: &Path) -> Option<Codec> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "h265" | "hevc" | "265" => Some(Codec::Hevc),
        "h264" | "avc" | "264" => Some(Codec::H264),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launchers_session_arguments_parse() {
        let program = std::iter::once(OsString::from("deskstream"));
        let arguments = launcher_session(Some(Path::new(r"C:\data")), "10.0.0.5");
        let cli = Cli::try_parse_from(program.chain(arguments)).unwrap();
        assert_eq!(cli.data_dir, Some(PathBuf::from(r"C:\data")));
        assert!(matches!(
            cli.command,
            Command::Connect {
                host,
                stats: false,
                format: None,
                report: true,
                end_with_stdin: true,
                display: None,
            } if host == "10.0.0.5"
        ));

        let program = std::iter::once(OsString::from("deskstream"));
        let arguments = launcher_session(None, "10.0.0.5");
        let cli = Cli::try_parse_from(program.chain(arguments)).unwrap();
        assert_eq!(cli.data_dir, None);
    }

    #[test]
    fn commands_parse() {
        let cli = Cli::parse_from(["deskstream", "pair", "10.0.0.5", "123", "456"]);
        assert!(
            matches!(cli.command, Command::Pair { address, pin } if address == "10.0.0.5" && pin == ["123", "456"])
        );
        assert!(Cli::try_parse_from(["deskstream", "pair", "10.0.0.5"]).is_err());
        let cli = Cli::parse_from(["deskstream", "--data-dir", "x", "connect", "Studio"]);
        assert_eq!(cli.data_dir, Some(PathBuf::from("x")));
        assert!(matches!(
            cli.command,
            Command::Connect {
                host,
                stats: false,
                format: None,
                report: false,
                end_with_stdin: false,
                display: None,
            } if host == "Studio"
        ));
        let cli = Cli::parse_from(["deskstream", "connect", "Studio", "--display", "2"]);
        assert!(matches!(
            cli.command,
            Command::Connect {
                display: Some(Choice::Number(2)),
                ..
            }
        ));
        let cli = Cli::parse_from(["deskstream", "bench", "Studio", "--display", "Virtual 1"]);
        assert!(matches!(
            cli.command,
            Command::Bench {
                display: Some(Choice::Name(name)),
                ..
            } if name == "Virtual 1"
        ));
        let cli = Cli::parse_from(["deskstream", "displays", "Studio"]);
        assert!(matches!(cli.command, Command::Displays { host } if host == "Studio"));
        let cli = Cli::parse_from([
            "deskstream",
            "bench",
            "Studio",
            "--format",
            "hevc-444",
            "--fps",
            "120",
            "--display-sync",
        ]);
        assert!(matches!(
            cli.command,
            Command::Bench {
                format: Some(VideoFormat::HevcMain444),
                fps: Some(120),
                display_sync: true,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["deskstream", "connect", "Studio", "--format", "av1"]).is_err()
        );
        let cli = Cli::parse_from(["deskstream", "decode-test", "a.bin", "--codec", "h264"]);
        assert!(matches!(
            cli.command,
            Command::DecodeTest {
                codec: Some(CodecArg::H264),
                ..
            }
        ));
        let cli = Cli::parse_from([
            "deskstream",
            "decode-test",
            "a.bin",
            "--reference",
            "a.rgba",
        ]);
        assert!(matches!(
            cli.command,
            Command::DecodeTest {
                reference: Some(path),
                ..
            } if path == Path::new("a.rgba")
        ));
        assert_eq!(
            "2560x1440".parse(),
            Ok(Size {
                width: 2560,
                height: 1440
            })
        );
        assert!("0x5".parse::<Size>().is_err());
        let cli = Cli::parse_from(["deskstream", "sound", "off"]);
        assert!(matches!(
            cli.command,
            Command::Sound {
                state: Some(OnOff::Off)
            }
        ));
        let cli = Cli::parse_from(["deskstream", "sound"]);
        assert!(matches!(cli.command, Command::Sound { state: None }));
        let cli = Cli::parse_from(["deskstream", "clipboard", "off"]);
        assert!(matches!(
            cli.command,
            Command::Clipboard {
                state: Some(OnOff::Off)
            }
        ));
        let cli = Cli::parse_from(["deskstream", "settings"]);
        assert!(matches!(cli.command, Command::Settings));
        let cli = Cli::parse_from(["deskstream", "microphone", "on"]);
        assert!(matches!(
            cli.command,
            Command::Microphone {
                state: Some(OnOff::On)
            }
        ));
    }

    #[test]
    fn codecs_come_from_extensions() {
        assert_eq!(
            codec_from_extension("clip.H265".as_ref()),
            Some(Codec::Hevc)
        );
        assert_eq!(codec_from_extension("clip.264".as_ref()), Some(Codec::H264));
        assert_eq!(codec_from_extension("clip.mp4".as_ref()), None);
    }

    #[test]
    fn sound_and_clipboard_commands_are_visible() {
        use clap::CommandFactory;

        let command = Cli::command();
        for name in ["sound", "clipboard"] {
            let subcommand = command
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            assert!(!subcommand.is_hide_set(), "{name} should not be hidden");
        }
    }
}
