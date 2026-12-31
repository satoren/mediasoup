//! Settings of the Worker running in the current thread.

use crate::channel::ChannelRequest;
use crate::error::{ms_new_type_error, Result};
use crate::fbs;
use crate::logger::ms_debug_tag;
use crate::utils;
use std::cell::{Cell, RefCell};

const MS_CLASS: &str = "Settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LogLevel {
    None,
    Error,
    Warn,
    Debug,
}

impl LogLevel {
    fn from_str(level: &str) -> Option<Self> {
        match level {
            "debug" => Some(Self::Debug),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::None => "none",
        }
    }
}

macro_rules! log_tags {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        // Most tags belong to modules not ported yet.
        pub(crate) enum LogTag {
            $($variant),+
        }

        /// Tags in the order in which they are printed.
        const LOG_TAGS: &[(LogTag, &str)] = &[$((LogTag::$variant, $name)),+];
    };
}

log_tags! {
    Info => "info",
    Ice => "ice",
    Dtls => "dtls",
    Rtp => "rtp",
    Srtp => "srtp",
    Rtcp => "rtcp",
    Rtx => "rtx",
    Bwe => "bwe",
    Score => "score",
    Simulcast => "simulcast",
    Svc => "svc",
    Codec => "codec",
    Sctp => "sctp",
    Message => "message",
}

impl LogTag {
    const fn bit(self) -> u16 {
        1 << self as u16
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Configuration {
    rtc_min_port: u16,
    rtc_max_port: u16,
    dtls_certificate_file: String,
    dtls_private_key_file: String,
    num_threads: usize,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            rtc_min_port: 10000,
            rtc_max_port: 59999,
            dtls_certificate_file: String::new(),
            dtls_private_key_file: String::new(),
            num_threads: 1,
        }
    }
}

/// Just to detect wrong values.
const MAX_THREADS: usize = 256;
const DEFAULT_LOG_LEVEL: LogLevel = LogLevel::Error;

thread_local! {
    // NOTE: Kept out of `Configuration` since they are read on every log.
    static LOG_LEVEL: Cell<LogLevel> = const { Cell::new(DEFAULT_LOG_LEVEL) };
    static LOG_TAGS_MASK: Cell<u16> = const { Cell::new(0) };
    static CONFIGURATION: RefCell<Configuration> = RefCell::new(Configuration::default());
}

pub(crate) fn log_level() -> LogLevel {
    LOG_LEVEL.get()
}

pub(crate) fn has_debug_tag(tag: LogTag) -> bool {
    log_level() == LogLevel::Debug && LOG_TAGS_MASK.get() & tag.bit() != 0
}

pub(crate) fn has_warn_tag(tag: LogTag) -> bool {
    log_level() >= LogLevel::Warn && LOG_TAGS_MASK.get() & tag.bit() != 0
}

/// Files of the DTLS certificate and its private key, or `None` if a certificate must be generated.
pub(crate) fn dtls_files() -> Option<(String, String)> {
    CONFIGURATION.with_borrow(|config| {
        (!config.dtls_certificate_file.is_empty()).then(|| {
            (
                config.dtls_certificate_file.clone(),
                config.dtls_private_key_file.clone(),
            )
        })
    })
}

pub(crate) fn rtc_port_range() -> (u16, u16) {
    CONFIGURATION.with_borrow(|config| (config.rtc_min_port, config.rtc_max_port))
}

pub(crate) fn num_threads() -> usize {
    CONFIGURATION.with_borrow(|config| config.num_threads)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandLineOption {
    LogLevel,
    LogTags,
    RtcMinPort,
    RtcMaxPort,
    DtlsCertificateFile,
    DtlsPrivateKeyFile,
    NumThreads,
}

const COMMAND_LINE_OPTIONS: &[(&str, CommandLineOption)] = &[
    ("logLevel", CommandLineOption::LogLevel),
    ("logTags", CommandLineOption::LogTags),
    ("rtcMinPort", CommandLineOption::RtcMinPort),
    ("rtcMaxPort", CommandLineOption::RtcMaxPort),
    (
        "dtlsCertificateFile",
        CommandLineOption::DtlsCertificateFile,
    ),
    ("dtlsPrivateKeyFile", CommandLineOption::DtlsPrivateKeyFile),
    ("numThreads", CommandLineOption::NumThreads),
];

/// Finds an option by its name or by an unambiguous prefix of it, as `getopt_long_only()` does.
/// Prefixes matter since the Node and Rust libraries give `--logTag` rather than `--logTags`.
fn find_command_line_option(name: &str) -> Option<CommandLineOption> {
    if let Some((_, option)) = COMMAND_LINE_OPTIONS.iter().find(|(n, _)| *n == name) {
        return Some(*option);
    }

    let mut matches = COMMAND_LINE_OPTIONS
        .iter()
        .filter(|(n, _)| !name.is_empty() && n.starts_with(name));

    match (matches.next(), matches.next()) {
        (Some((_, option)), None) => Some(*option),
        _ => None,
    }
}

/// Parses the leading integer of a string ignoring whatever follows it, as `std::stoi()` does.
fn parse_leading_int(value: &str) -> Option<i32> {
    let value = value.trim_start();
    let digits_start = usize::from(value.starts_with(['+', '-']));
    let digits_len = value[digits_start..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();

    value[..digits_start + digits_len].parse().ok()
}

fn parse_port(name: &str, value: &str) -> Result<u16> {
    let Some(port) = parse_leading_int(value) else {
        return Err(ms_new_type_error!(
            "SetConfiguration",
            "invalid {name} '{value}'"
        ));
    };

    match u16::try_from(port) {
        Ok(port) if port != 0 => Ok(port),
        _ => Err(ms_new_type_error!(
            "SetConfiguration",
            "{name} must be between 1 and 65535 [value:{port}]"
        )),
    }
}

fn parse_num_threads(value: &str) -> Result<usize> {
    parse_leading_int(value)
        .and_then(|num_threads| usize::try_from(num_threads).ok())
        .filter(|num_threads| (1..=MAX_THREADS).contains(num_threads))
        .ok_or_else(|| {
            ms_new_type_error!(
                "SetConfiguration",
                "numThreads must be between 1 and {MAX_THREADS} [value:{value}]"
            )
        })
}

/// Sets the configuration given by command line. The first argument is the program name.
pub(crate) fn set_configuration(args: &[String]) -> Result<()> {
    const FUNC: &str = "SetConfiguration";

    // NOTE: A thread may run more than one Worker during its life.
    LOG_LEVEL.set(DEFAULT_LOG_LEVEL);
    LOG_TAGS_MASK.set(0);
    CONFIGURATION.set(Configuration::default());

    let mut config = Configuration::default();
    let mut log_tags = Vec::new();

    for arg in args.iter().skip(1) {
        if arg == "--" {
            break;
        }

        // Ignore arguments that are not options.
        let Some(option) = arg.strip_prefix("--").or_else(|| {
            arg.strip_prefix('-')
                // A single "-" is not an option.
                .filter(|option| !option.is_empty())
        }) else {
            continue;
        };

        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };

        let Some(option) = find_command_line_option(name) else {
            return Err(ms_new_type_error!(
                FUNC,
                "unknown long option given as argument"
            ));
        };
        let Some(value) = value else {
            return Err(ms_new_type_error!(
                FUNC,
                "missing value in command line argument in option '{name}'"
            ));
        };

        match option {
            CommandLineOption::LogLevel => set_log_level(value)?,
            CommandLineOption::LogTags => log_tags.push(value),
            CommandLineOption::RtcMinPort => config.rtc_min_port = parse_port("rtcMinPort", value)?,
            CommandLineOption::RtcMaxPort => config.rtc_max_port = parse_port("rtcMaxPort", value)?,
            CommandLineOption::DtlsCertificateFile => {
                value.clone_into(&mut config.dtls_certificate_file)
            }
            CommandLineOption::DtlsPrivateKeyFile => {
                value.clone_into(&mut config.dtls_private_key_file)
            }
            CommandLineOption::NumThreads => config.num_threads = parse_num_threads(value)?,
        }
    }

    if !log_tags.is_empty() {
        set_log_tags(log_tags);
    }

    if config.rtc_max_port < config.rtc_min_port {
        return Err(ms_new_type_error!(
            FUNC,
            "rtcMaxPort cannot be less than rtcMinPort"
        ));
    }

    check_dtls_files(&config)?;
    CONFIGURATION.set(config);

    Ok(())
}

fn check_dtls_files(config: &Configuration) -> Result<()> {
    const FUNC: &str = "SetDtlsCertificateAndPrivateKeyFiles";

    let certificate_file = &config.dtls_certificate_file;
    let private_key_file = &config.dtls_private_key_file;

    match (certificate_file.is_empty(), private_key_file.is_empty()) {
        (true, true) => return Ok(()),
        (false, true) => return Err(ms_new_type_error!(FUNC, "missing dtlsPrivateKeyFile")),
        (true, false) => return Err(ms_new_type_error!(FUNC, "missing dtlsCertificateFile")),
        (false, false) => {}
    }

    utils::file::check_file(certificate_file)
        .map_err(|error| ms_new_type_error!(FUNC, "dtlsCertificateFile: {error}"))?;
    utils::file::check_file(private_key_file)
        .map_err(|error| ms_new_type_error!(FUNC, "dtlsPrivateKeyFile: {error}"))
}

fn set_log_level(level: &str) -> Result<()> {
    let level = level.to_ascii_lowercase();
    let Some(log_level) = LogLevel::from_str(&level) else {
        return Err(ms_new_type_error!(
            "SetLogLevel",
            "invalid value '{level}' for logLevel"
        ));
    };

    LOG_LEVEL.set(log_level);

    Ok(())
}

/// Replaces the current tags. Unknown ones are ignored.
fn set_log_tags<'a>(tags: impl IntoIterator<Item = &'a str>) {
    let mask = tags
        .into_iter()
        .filter_map(|tag| LOG_TAGS.iter().find(|(_, name)| *name == tag))
        .fold(0, |mask, (tag, _)| mask | tag.bit());

    LOG_TAGS_MASK.set(mask);
}

#[cfg(test)]
pub(crate) fn enable_all_logs() {
    LOG_LEVEL.set(LogLevel::Debug);
    set_log_tags(LOG_TAGS.iter().map(|(_, name)| *name));
}

pub(crate) fn print_configuration() {
    const FUNC: &str = "PrintConfiguration";

    let mask = LOG_TAGS_MASK.get();
    let log_tags = LOG_TAGS
        .iter()
        .filter(|(tag, _)| mask & tag.bit() != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",");

    CONFIGURATION.with_borrow(|config| {
        ms_debug_tag!(Info, FUNC, "<configuration>");
        ms_debug_tag!(Info, FUNC, "  logLevel: {}", log_level().as_str());
        ms_debug_tag!(Info, FUNC, "  logTags: {log_tags}");
        ms_debug_tag!(Info, FUNC, "  rtcMinPort: {}", config.rtc_min_port);
        ms_debug_tag!(Info, FUNC, "  rtcMaxPort: {}", config.rtc_max_port);
        ms_debug_tag!(Info, FUNC, "  numThreads: {}", config.num_threads);

        if !config.dtls_certificate_file.is_empty() {
            ms_debug_tag!(
                Info,
                FUNC,
                "  dtlsCertificateFile: {}",
                config.dtls_certificate_file
            );
            ms_debug_tag!(
                Info,
                FUNC,
                "  dtlsPrivateKeyFile: {}",
                config.dtls_private_key_file
            );
        }

        ms_debug_tag!(Info, FUNC, "</configuration>");
    });
}

pub(crate) fn handle_update_request(
    request: &ChannelRequest<'_>,
    body: fbs::WorkerUpdateSettingsRequestRef<'_>,
) -> Result<()> {
    if let Some(level) = body.log_level()? {
        set_log_level(level)?;
    }

    if let Some(tags) = body.log_tags()? {
        set_log_tags(tags.iter().collect::<planus::Result<Vec<_>>>()?);
    }

    print_configuration();
    request.accept();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    fn configure(args: &[&str]) -> Result<Configuration> {
        let args = ["mediasoup-worker"]
            .iter()
            .chain(args)
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        set_configuration(&args)?;

        Ok(CONFIGURATION.with_borrow(Clone::clone))
    }

    #[test]
    fn no_arguments_gives_defaults() {
        assert_eq!(configure(&[]).unwrap(), Configuration::default());
        assert_eq!(log_level(), LogLevel::Error);
    }

    #[test]
    fn options_are_parsed() {
        let config = configure(&[
            "--logLevel=DEBUG",
            // Abbreviated on purpose, this is what the Node library gives.
            "--logTag=info",
            "--logTag=ice",
            "--logTag=unknown",
            "ignored",
            "-rtcMinPort=2000",
            "--rtcMaxPort=3000",
        ])
        .unwrap();

        assert_eq!((config.rtc_min_port, config.rtc_max_port), (2000, 3000));
        assert_eq!(log_level(), LogLevel::Debug);
        assert!(has_debug_tag(LogTag::Info));
        assert!(has_debug_tag(LogTag::Ice));
        assert!(!has_debug_tag(LogTag::Dtls));

        // Nothing leaks into the next Worker of the same thread.
        assert_eq!(configure(&[]).unwrap(), Configuration::default());
        assert!(!has_debug_tag(LogTag::Info));
    }

    #[test]
    fn wrong_options_are_type_errors() {
        for args in [
            &["--logLevel=chicken"][..],
            &["--logLevel"],
            &["--foo=1"],
            // Ambiguous prefix.
            &["--rtcM=1000"],
            &["--log=info"],
            &["--rtcMinPort=0"],
            &["--rtcMinPort=-1"],
            &["--rtcMinPort=abc"],
            &["--rtcMinPort="],
            &["--rtcMinPort=1000", "--rtcMaxPort=999"],
            &["--rtcMaxPort=65536"],
            &["--numThreads=0"],
            &["--numThreads=-1"],
            &["--numThreads=257"],
            &["--numThreads=many"],
            &["--dtlsCertificateFile=/notfound/cert.pem"],
            &["--dtlsPrivateKeyFile=/notfound/priv.pem"],
        ] {
            let error = configure(args).expect_err(&format!("{args:?} did not fail"));

            assert_eq!(error.kind(), ErrorKind::Type, "{args:?}");
        }
    }

    #[test]
    fn leading_int_is_parsed_as_stoi() {
        assert_eq!(parse_leading_int(" 12abc"), Some(12));
        assert_eq!(parse_leading_int("+7"), Some(7));
        assert_eq!(parse_leading_int("-7"), Some(-7));
        assert_eq!(parse_leading_int("99999999999"), None);
        assert_eq!(parse_leading_int("-"), None);
    }

    #[test]
    fn dtls_files() {
        let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-cert.pem");
        let private_key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-key.pem");
        let directory = env!("CARGO_MANIFEST_DIR");
        let configure = |certificate: &str, private_key: &str| {
            configure(&[
                &format!("--dtlsCertificateFile={certificate}"),
                &format!("--dtlsPrivateKeyFile={private_key}"),
                // The rest are not options.
                "--",
                "--foo",
            ])
            .map_err(|error| error.to_string())
        };

        configure(certificate, private_key).unwrap();
        assert_eq!(
            super::dtls_files(),
            Some((certificate.to_owned(), private_key.to_owned()))
        );

        for (certificate, private_key, expected) in [
            (
                directory,
                private_key,
                format!("dtlsCertificateFile: '{directory}' is not a regular file"),
            ),
            (
                certificate,
                directory,
                format!("dtlsPrivateKeyFile: '{directory}' is not a regular file"),
            ),
            (certificate, "", "missing dtlsPrivateKeyFile".to_owned()),
            ("", private_key, "missing dtlsCertificateFile".to_owned()),
            (
                "/notfound",
                private_key,
                "dtlsCertificateFile: cannot read file '/notfound'".to_owned(),
            ),
        ] {
            let error = configure(certificate, private_key).unwrap_err();

            assert!(error.contains(&expected), "{error}");
        }
    }

    #[test]
    fn log_levels() {
        for (name, has_warn, has_debug) in [
            ("debug", true, true),
            ("warn", true, false),
            ("error", false, false),
            ("none", false, false),
        ] {
            configure(&[&format!("--logLevel={name}"), "--logTag=ice"]).unwrap();
            assert_eq!(log_level().as_str(), name);
            assert_eq!(has_warn_tag(LogTag::Ice), has_warn);
            assert_eq!(has_debug_tag(LogTag::Ice), has_debug);
            assert!(!has_warn_tag(LogTag::Dtls));
        }
    }
}
