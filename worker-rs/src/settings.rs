//! Settings of the Worker running in the current thread.

use crate::channel::ChannelRequest;
use crate::error::{ms_new_type_error, Result};
use crate::logger::ms_debug_tag;
use crate::protocol::WorkerUpdateSettingsRequest;
use crate::types::{WorkerDtlsFiles, WorkerLogLevel, WorkerLogTag};
use crate::utils;
use std::cell::{Cell, RefCell};

const MS_CLASS: &str = "Settings";

pub(crate) use crate::types::{WorkerLogLevel as LogLevel, WorkerLogTag as LogTag};

/// Settings of a Worker, given by its owner when running it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Minimum severity of the logs.
    pub log_level: WorkerLogLevel,
    /// Tags of the debug and warn logs.
    pub log_tags: Vec<WorkerLogTag>,
    /// Lowest port used if a listen info gives none.
    pub rtc_min_port: u16,
    /// Highest port used if a listen info gives none.
    pub rtc_max_port: u16,
    /// Certificate for DTLS. If `None` it is generated.
    pub dtls_files: Option<WorkerDtlsFiles>,
    /// Number of threads among which the Transports of each Router are distributed.
    pub num_threads: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            log_level: DEFAULT_LOG_LEVEL,
            log_tags: Vec::new(),
            rtc_min_port: 10000,
            rtc_max_port: 59999,
            dtls_files: None,
            num_threads: 1,
        }
    }
}

/// Just to detect wrong values.
const MAX_THREADS: usize = 256;

const DEFAULT_LOG_LEVEL: LogLevel = LogLevel::Error;

thread_local! {
    // NOTE: Kept out of `Settings` since they are read on every log.
    static LOG_LEVEL: Cell<LogLevel> = const { Cell::new(DEFAULT_LOG_LEVEL) };
    static LOG_TAGS_MASK: Cell<u16> = const { Cell::new(0) };
    static SETTINGS: RefCell<Settings> = RefCell::new(Settings::default());
}

const fn bit(tag: LogTag) -> u16 {
    1 << tag as u16
}

pub(crate) fn log_level() -> LogLevel {
    LOG_LEVEL.get()
}

pub(crate) fn has_debug_tag(tag: LogTag) -> bool {
    log_level() == LogLevel::Debug && LOG_TAGS_MASK.get() & bit(tag) != 0
}

pub(crate) fn has_error_level() -> bool {
    log_level() <= LogLevel::Error
}

pub(crate) fn has_warn_tag(tag: LogTag) -> bool {
    log_level() <= LogLevel::Warn && LOG_TAGS_MASK.get() & bit(tag) != 0
}

/// Files of the DTLS certificate and its private key, or `None` if a certificate must be generated.
pub(crate) fn dtls_files() -> Option<WorkerDtlsFiles> {
    SETTINGS.with_borrow(|settings| settings.dtls_files.clone())
}

/// The ones with which the Worker was run.
pub(crate) fn initial() -> Settings {
    SETTINGS.with_borrow(Settings::clone)
}

pub(crate) fn rtc_port_range() -> (u16, u16) {
    SETTINGS.with_borrow(|settings| (settings.rtc_min_port, settings.rtc_max_port))
}

/// Applies the settings to the current thread.
pub(crate) fn apply(settings: Settings) -> Result<()> {
    // NOTE: A thread may run more than one Worker during its life.
    LOG_LEVEL.set(settings.log_level);
    set_log_tags(&settings.log_tags);
    SETTINGS.set(Settings::default());

    for (name, port) in [
        ("rtcMinPort", settings.rtc_min_port),
        ("rtcMaxPort", settings.rtc_max_port),
    ] {
        if port == 0 {
            return Err(ms_new_type_error!(
                "Apply",
                "{name} must be between 1 and 65535 [value:{port}]"
            ));
        }
    }

    if settings.rtc_max_port < settings.rtc_min_port {
        return Err(ms_new_type_error!(
            "Apply",
            "rtcMaxPort cannot be less than rtcMinPort"
        ));
    }

    if let Some(files) = &settings.dtls_files {
        for (name, path) in [
            ("dtlsCertificateFile", &files.certificate),
            ("dtlsPrivateKeyFile", &files.private_key),
        ] {
            utils::file::check_file(path)
                .map_err(|error| ms_new_type_error!("Apply", "{name}: {error}"))?;
        }
    }

    if !(1..=MAX_THREADS).contains(&settings.num_threads) {
        return Err(ms_new_type_error!(
            "Apply",
            "numThreads must be between 1 and {MAX_THREADS} [value:{}]",
            settings.num_threads
        ));
    }

    SETTINGS.set(settings);

    Ok(())
}

/// Replaces the current tags.
fn set_log_tags(tags: &[LogTag]) {
    LOG_TAGS_MASK.set(tags.iter().fold(0, |mask, tag| mask | bit(*tag)));
}

#[cfg(test)]
pub(crate) fn enable_all_logs() {
    LOG_LEVEL.set(LogLevel::Debug);
    set_log_tags(&LogTag::ALL);
}

pub(crate) fn print() {
    const FUNC: &str = "Print";

    let mask = LOG_TAGS_MASK.get();
    let log_tags = LogTag::ALL
        .into_iter()
        .filter(|tag| mask & bit(*tag) != 0)
        .map(LogTag::as_str)
        .collect::<Vec<_>>()
        .join(",");

    SETTINGS.with_borrow(|settings| {
        ms_debug_tag!(Info, FUNC, "<configuration>");
        ms_debug_tag!(Info, FUNC, "  logLevel: {}", log_level().as_str());
        ms_debug_tag!(Info, FUNC, "  logTags: {log_tags}");
        ms_debug_tag!(Info, FUNC, "  rtcMinPort: {}", settings.rtc_min_port);
        ms_debug_tag!(Info, FUNC, "  rtcMaxPort: {}", settings.rtc_max_port);
        ms_debug_tag!(Info, FUNC, "  numThreads: {}", settings.num_threads);

        if let Some(files) = &settings.dtls_files {
            ms_debug_tag!(
                Info,
                FUNC,
                "  dtlsCertificateFile: {}",
                files.certificate.display()
            );
            ms_debug_tag!(
                Info,
                FUNC,
                "  dtlsPrivateKeyFile: {}",
                files.private_key.display()
            );
        }

        ms_debug_tag!(Info, FUNC, "</configuration>");
    });
}

pub(crate) fn handle_update_request(
    request: &ChannelRequest<'_>,
    body: WorkerUpdateSettingsRequest,
) -> Result<()> {
    if let Some(level) = &body.log_level {
        LOG_LEVEL.set(
            level
                .parse()
                .map_err(|error| ms_new_type_error!("HandleUpdateRequest", "{error}"))?,
        );
    }

    if let Some(tags) = &body.log_tags {
        // NOTE: Unknown ones are ignored.
        set_log_tags(
            &tags
                .iter()
                .filter_map(|tag| tag.parse().ok())
                .collect::<Vec<_>>(),
        );
    }

    print();
    request.accept();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    fn dtls_files(certificate: &str, private_key: &str) -> Settings {
        Settings {
            dtls_files: Some(WorkerDtlsFiles {
                certificate: certificate.into(),
                private_key: private_key.into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn nothing_leaks_into_the_next_worker_of_the_thread() {
        apply(Settings {
            log_level: LogLevel::Debug,
            log_tags: vec![LogTag::Info, LogTag::Ice],
            rtc_min_port: 2000,
            rtc_max_port: 3000,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(rtc_port_range(), (2000, 3000));
        assert!(has_debug_tag(LogTag::Info));
        assert!(has_debug_tag(LogTag::Ice));
        assert!(!has_debug_tag(LogTag::Dtls));

        apply(Settings::default()).unwrap();

        assert_eq!(rtc_port_range(), (10000, 59999));
        assert_eq!(log_level(), LogLevel::Error);
        assert!(!has_debug_tag(LogTag::Info));
    }

    #[test]
    fn wrong_settings_are_type_errors() {
        let ports = |rtc_min_port, rtc_max_port| Settings {
            rtc_min_port,
            rtc_max_port,
            ..Default::default()
        };
        let num_threads = |num_threads| Settings {
            num_threads,
            ..Default::default()
        };
        let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-cert.pem");
        let private_key = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/dtls-key.pem");
        let directory = env!("CARGO_MANIFEST_DIR");

        for (settings, expected) in [
            (ports(0, 1000), "rtcMinPort must be between"),
            (ports(1000, 0), "rtcMaxPort must be between"),
            (ports(1000, 999), "rtcMaxPort cannot be less than"),
            (num_threads(0), "numThreads must be between"),
            (num_threads(MAX_THREADS + 1), "numThreads must be between"),
            (dtls_files(directory, private_key), "dtlsCertificateFile: '"),
            (dtls_files(certificate, directory), "dtlsPrivateKeyFile: '"),
            (
                dtls_files("/notfound", private_key),
                "dtlsCertificateFile: cannot read file '/notfound'",
            ),
        ] {
            let error = apply(settings).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Type);
            assert!(error.to_string().starts_with(expected), "{error}");
        }

        apply(dtls_files(certificate, private_key)).unwrap();
        assert_eq!(
            super::dtls_files(),
            dtls_files(certificate, private_key).dtls_files
        );
    }

    #[test]
    fn log_levels() {
        for (name, has_error, has_warn, has_debug) in [
            ("debug", true, true, true),
            ("warn", true, true, false),
            ("error", true, false, false),
            ("none", false, false, false),
        ] {
            apply(Settings {
                log_level: name.parse().unwrap(),
                log_tags: vec![LogTag::Ice],
                ..Default::default()
            })
            .unwrap();
            assert_eq!(log_level().as_str(), name);
            assert_eq!(has_error_level(), has_error);
            assert_eq!(has_warn_tag(LogTag::Ice), has_warn);
            assert_eq!(has_debug_tag(LogTag::Ice), has_debug);
            assert!(!has_warn_tag(LogTag::Dtls));
        }
    }

    #[test]
    fn names_of_levels_and_tags() {
        assert_eq!("DEBUG".parse(), Ok(LogLevel::Debug));
        assert!("chicken".parse::<LogLevel>().is_err());
        assert!("chicken".parse::<LogTag>().is_err());

        for tag in LogTag::ALL {
            assert_eq!(tag.as_str().parse(), Ok(tag));
        }
    }
}
