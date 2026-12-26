//! `clipkitty marketing` — screenshot, intro-video, and demo-data orchestration.
//!
//! The old shell/Python helpers are now first-class Rust commands. Apple
//! tooling still lives at the edge (`xcodebuild`, `osascript`, `xcresulttool`,
//! `ffmpeg`), but sequencing, locale selection, DB preparation, and file
//! layout are all owned here.

use std::collections::{hash_map::DefaultHasher, BTreeMap};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use time::{macros::format_description, OffsetDateTime, PrimitiveDateTime};
use uuid::Uuid;

use crate::cli::{MarketingCmd, ScreenshotPlatform};
use crate::cmd::build;
use crate::cmd::sign;
use crate::filesystem::remove_if_exists;
use crate::model::SetupAction;
use crate::output::Reporter;
use crate::process::{command_exists, Runner};
use crate::repo::RepoRoot;

const SCREENSHOT_LOCALE_FILE: &str = "/tmp/clipkitty_screenshot_locale.txt";
const SCREENSHOT_DB_FILE: &str = "/tmp/clipkitty_screenshot_db.txt";
const IOS_SCREENSHOT_LOCALE_FILE: &str = "/tmp/clipkitty_ios_screenshot_locale.txt";
const IOS_SCREENSHOT_DB_FILE: &str = "/tmp/clipkitty_ios_screenshot_db.txt";
const IOS_SCREENSHOT_DEVICE_FILE: &str = "/tmp/clipkitty_ios_screenshot_device.txt";
const MARKETING_LOCALES_ENV: &str = "CLIPKITTY_MARKETING_LOCALES";
const VIDEO_RESULT_BUNDLE: &str = "/tmp/clipkitty_video_result.xcresult";
const VIDEO_ATTACHMENTS_DIR: &str = "/tmp/xcresult-attachments";
const VIDEO_BOUNDS_FILE: &str = "/tmp/clipkitty_window_bounds.txt";
const VIDEO_OFFSET_FILE: &str = "/tmp/clipkitty_video_start_offset.txt";
const VIDEO_TYPING_LATENCY_FILE: &str = "/tmp/clipkitty_video_typing_latency.json";
const VIDEO_END_OFFSET_FILE: &str = "/tmp/clipkitty_video_end_offset.txt";

/// How far a recording may be slowed to reach the target duration before the
/// frame duplication it causes reads as judder. Footage shorter than this
/// allows produces a shorter video rather than a stretched one.
const MINIMUM_VIDEO_SPEED_FACTOR: f64 = 0.85;

/// App Store Connect rejects app previews shorter than this.
const MINIMUM_APP_PREVIEW_DURATION: f64 = 15.0;
const SILVER_BACKGROUND: &str = "/System/Library/Desktop Pictures/Solid Colors/Silver.png";
/// Index/suffix pairs the Mac screenshot test saves. The iOS/iPad set is a
/// superset — see `CapturePlatform::capture_specs`.
const MAC_SCREENSHOT_CAPTURE_SPECS: [(usize, &str); 3] =
    [(1, "history"), (2, "search"), (3, "filter")];

/// The iOS/iPad set adds the share-sheet flow.
const IOS_SCREENSHOT_CAPTURE_SPECS: [(usize, &str); 4] =
    [(1, "history"), (2, "search"), (3, "filter"), (4, "share")];

pub fn run(cmd: &MarketingCmd, dry_run: bool, reporter: &Reporter) -> Result<()> {
    let repo = RepoRoot::discover(reporter)?;
    match cmd {
        MarketingCmd::Screenshots(args) => match args.platform {
            ScreenshotPlatform::MacOs => screenshots_macos(&repo, dry_run, reporter),
            ScreenshotPlatform::Ios => screenshots_ios(&repo, dry_run, reporter),
            ScreenshotPlatform::IosMax => screenshots_ios_max(&repo, dry_run, reporter),
            ScreenshotPlatform::IosDuo => screenshots_ios_duo(&repo, dry_run, reporter),
            ScreenshotPlatform::IPad => screenshots_ipad(&repo, dry_run, reporter),
        },
        MarketingCmd::IntroVideo => intro_video(&repo, dry_run, reporter),
    }
}

/// The fixed set of locales the marketing pipeline supports. Anything else
/// would break downstream screenshot mapping, so we model them explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarketingLocale {
    En,
    Es,
    ZhHans,
    ZhHant,
    Ja,
    Ko,
    Fr,
    De,
    PtBr,
    Ru,
}

impl MarketingLocale {
    const ALL: [Self; 10] = [
        Self::En,
        Self::Es,
        Self::ZhHans,
        Self::ZhHant,
        Self::Ja,
        Self::Ko,
        Self::Fr,
        Self::De,
        Self::PtBr,
        Self::Ru,
    ];

    fn as_code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Es => "es",
            Self::ZhHans => "zh-Hans",
            Self::ZhHant => "zh-Hant",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Fr => "fr",
            Self::De => "de",
            Self::PtBr => "pt-BR",
            Self::Ru => "ru",
        }
    }

    fn parse(code: &str) -> Option<Self> {
        match code {
            "en" => Some(Self::En),
            "es" => Some(Self::Es),
            "zh-Hans" => Some(Self::ZhHans),
            "zh-Hant" => Some(Self::ZhHant),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            "fr" => Some(Self::Fr),
            "de" => Some(Self::De),
            "pt-BR" => Some(Self::PtBr),
            "ru" => Some(Self::Ru),
            _ => None,
        }
    }

    fn selected_from_env() -> Result<Vec<Self>> {
        let Ok(raw) = env::var(MARKETING_LOCALES_ENV) else {
            return Ok(Self::ALL.to_vec());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::ALL.to_vec());
        }

        let mut locales = Vec::new();
        for token in trimmed.split(',') {
            let code = token.trim();
            let Some(locale) = Self::parse(code) else {
                return Err(anyhow!(
                    "{MARKETING_LOCALES_ENV} contains unsupported locale `{code}`"
                ));
            };
            locales.push(locale);
        }
        Ok(locales)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IosDeviceKind {
    IPhone,
    IPhoneDuo,
    IPad,
}

impl IosDeviceKind {
    /// The token the Swift test reads from
    /// `/tmp/clipkitty_ios_screenshot_device.txt` to pick its
    /// save-path prefix. Must match `DeviceKind.filenameStem` in the
    /// Swift side.
    fn swift_token(self) -> &'static str {
        match self {
            Self::IPhone => "iphone",
            Self::IPhoneDuo => "iphone-duo",
            Self::IPad => "ipad",
        }
    }

    /// Tmp-file prefix used by the Swift test when saving PNGs, shared
    /// with `copy_screenshots` here so the two sides can't drift.
    fn tmp_prefix_stem(self) -> &'static str {
        match self {
            Self::IPhone => "ios",
            Self::IPhoneDuo => "ios-duo",
            Self::IPad => "ipad",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum CapturePlatform {
    MacOs,
    Ios(IosDeviceKind),
}

impl CapturePlatform {
    /// Which `<index>_<suffix>` PNGs the platform's screenshot test saves;
    /// must match the `saveScreenshot` calls on the Swift side so a partial
    /// capture is detected as such.
    fn capture_specs(self) -> &'static [(usize, &'static str)] {
        match self {
            Self::MacOs => &MAC_SCREENSHOT_CAPTURE_SPECS,
            Self::Ios(_) => &IOS_SCREENSHOT_CAPTURE_SPECS,
        }
    }
}

/// The concrete destination selected for this invocation. iOS preparation
/// resolves a device name to one simulator and every later build/test step
/// uses that exact UDID, so duplicate local simulator names cannot make the
/// install and capture steps drift onto different devices.
enum CaptureRuntime {
    MacOs,
    Ios { udid: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenshotCopy {
    Complete { count: usize },
    Incomplete { copied: usize, expected: usize },
}

impl ScreenshotCopy {
    fn from_copied(copied: usize, expected: usize) -> Self {
        if copied == expected {
            Self::Complete { count: copied }
        } else {
            Self::Incomplete { copied, expected }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ScreenshotPlan {
    platform: CapturePlatform,
    locale_file: &'static str,
    db_file: &'static str,
    marketing_root: &'static str,
    scheme: &'static str,
    destination: &'static str,
    derived_data: &'static str,
    only_testing: &'static str,
    prepare_macos_environment: bool,
}

impl ScreenshotPlan {
    fn macos() -> Self {
        Self {
            platform: CapturePlatform::MacOs,
            locale_file: SCREENSHOT_LOCALE_FILE,
            db_file: SCREENSHOT_DB_FILE,
            marketing_root: "marketing",
            scheme: "ClipKittyUITests",
            destination: "platform=macOS",
            derived_data: "DerivedData-marketing",
            only_testing: "ClipKittyUITests/ClipKittyUITests/testTakeMarketingScreenshots",
            prepare_macos_environment: true,
        }
    }

    fn ios() -> Self {
        Self {
            platform: CapturePlatform::Ios(IosDeviceKind::IPhone),
            locale_file: IOS_SCREENSHOT_LOCALE_FILE,
            db_file: IOS_SCREENSHOT_DB_FILE,
            marketing_root: "marketing-ios",
            scheme: "ClipKittyiOSUITests",
            destination: "platform=iOS Simulator,name=iPhone 17",
            derived_data: "DerivedData",
            only_testing:
                "ClipKittyiOSUITests/ClipKittyiOSScreenshotTests/testTakeMarketingScreenshots",
            prepare_macos_environment: false,
        }
    }

    /// The 6.9" iPhone. App Store Connect treats 6.9" and 6.3" as separate
    /// display classes with their own screenshot sets, so the tallest iPhone
    /// is captured on its own device rather than reusing the 6.3" images.
    fn ios_max() -> Self {
        Self {
            platform: CapturePlatform::Ios(IosDeviceKind::IPhone),
            locale_file: IOS_SCREENSHOT_LOCALE_FILE,
            db_file: IOS_SCREENSHOT_DB_FILE,
            marketing_root: "marketing-ios-max",
            scheme: "ClipKittyiOSUITests",
            destination: "platform=iOS Simulator,name=iPhone 17 Pro Max",
            derived_data: "DerivedData",
            only_testing:
                "ClipKittyiOSUITests/ClipKittyiOSScreenshotTests/testTakeMarketingScreenshots",
            prepare_macos_environment: false,
        }
    }

    /// The Duo's outer display (1398x2034), active on a freshly booted
    /// simulator. It has its own App Store Connect display class.
    fn ios_duo() -> Self {
        Self {
            platform: CapturePlatform::Ios(IosDeviceKind::IPhoneDuo),
            marketing_root: "marketing-ios-duo",
            destination: "platform=iOS Simulator,name=iPhone Duo",
            ..Self::ios()
        }
    }

    fn ipad() -> Self {
        Self {
            platform: CapturePlatform::Ios(IosDeviceKind::IPad),
            locale_file: IOS_SCREENSHOT_LOCALE_FILE,
            db_file: IOS_SCREENSHOT_DB_FILE,
            marketing_root: "marketing-ipad",
            scheme: "ClipKittyiOSUITests",
            destination: "platform=iOS Simulator,name=iPad Pro 13-inch (M5)",
            derived_data: "DerivedData",
            only_testing:
                "ClipKittyiOSUITests/ClipKittyiOSScreenshotTests/testTakeMarketingScreenshots",
            prepare_macos_environment: false,
        }
    }

    fn ios_device_kind(self) -> Option<IosDeviceKind> {
        match self.platform {
            CapturePlatform::MacOs => None,
            CapturePlatform::Ios(kind) => Some(kind),
        }
    }
}

fn screenshots_macos(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    run_screenshot_plan(repo, ScreenshotPlan::macos(), dry_run, reporter)
}

fn screenshots_ios(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    run_screenshot_plan(repo, ScreenshotPlan::ios(), dry_run, reporter)
}

fn screenshots_ios_max(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    run_screenshot_plan(repo, ScreenshotPlan::ios_max(), dry_run, reporter)
}

fn screenshots_ios_duo(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    run_screenshot_plan(repo, ScreenshotPlan::ios_duo(), dry_run, reporter)
}

fn screenshots_ipad(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    run_screenshot_plan(repo, ScreenshotPlan::ipad(), dry_run, reporter)
}

fn run_screenshot_plan(
    repo: &RepoRoot,
    plan: ScreenshotPlan,
    dry_run: bool,
    reporter: &Reporter,
) -> Result<()> {
    if dry_run {
        reporter.info(&format!(
            "[dry-run] would capture {:?} marketing screenshots into {}",
            plan.platform, plan.marketing_root
        ));
        reporter.info("[dry-run] would refresh localized demo databases first");
        return Ok(());
    }

    build::generate(repo, false, reporter)?;
    patch_demo_items(repo, false, reporter)?;

    let runtime = match plan.platform {
        CapturePlatform::MacOs => CaptureRuntime::MacOs,
        CapturePlatform::Ios(_) => CaptureRuntime::Ios {
            udid: prepare_ios_simulator(repo, plan, reporter)?,
        },
    };

    let mut temp_paths = vec![
        Utf8PathBuf::from(plan.locale_file),
        Utf8PathBuf::from(plan.db_file),
    ];
    if plan.ios_device_kind().is_some() {
        temp_paths.push(Utf8PathBuf::from(IOS_SCREENSHOT_DEVICE_FILE));
    }
    let temp_files = TempSelectionFiles::new(&temp_paths);

    for locale in MarketingLocale::selected_from_env()? {
        let locale_code = locale.as_code();
        reporter.info(&format!(
            "Capturing {:?} screenshots for {locale_code}...",
            plan.platform
        ));

        fs::create_dir_all(
            repo.join(format!("{}/{}", plan.marketing_root, locale_code))
                .as_std_path(),
        )
        .with_context(|| format!("creating {}/{}", plan.marketing_root, locale_code))?;

        fs::write(plan.locale_file, format!("{locale_code}\n"))
            .with_context(|| format!("writing {}", plan.locale_file))?;
        fs::write(plan.db_file, format!("{}\n", screenshot_db_name(locale)))
            .with_context(|| format!("writing {}", plan.db_file))?;
        if let Some(device_kind) = plan.ios_device_kind() {
            fs::write(
                IOS_SCREENSHOT_DEVICE_FILE,
                format!("{}\n", device_kind.swift_token()),
            )
            .with_context(|| format!("writing {IOS_SCREENSHOT_DEVICE_FILE}"))?;
        }

        let _environment = if plan.prepare_macos_environment {
            Some(ScreenshotEnvironment::prepare(reporter)?)
        } else {
            None
        };

        let log_path = match plan.platform {
            CapturePlatform::MacOs => Utf8PathBuf::from(format!(
                "/tmp/clipkitty_marketing_xcodebuild_{locale_code}.log"
            )),
            CapturePlatform::Ios(kind) => Utf8PathBuf::from(format!(
                "/tmp/clipkitty_{}_screenshot_test.log",
                kind.tmp_prefix_stem()
            )),
        };
        clear_screenshot_sources(plan.platform, locale)?;
        let mut status = run_screenshot_xcodebuild(repo, plan, &runtime, &log_path, reporter)?;
        let mut copy_result = copy_screenshots(repo, plan, locale, reporter)?;
        // Recover once only if automation never attached. A partial capture
        // or a failed app assertion must fail the job on the first attempt.
        if let CaptureRuntime::Ios { udid } = &runtime {
            if !status.success()
                && matches!(copy_result, ScreenshotCopy::Incomplete { copied: 0, .. })
                && is_ios_simulator_startup_failure(&log_path)
            {
                reporter.info(&format!(
                    "Simulator automation failed to start for {locale_code}. Restarting {udid} once."
                ));
                reset_ios_simulator(udid, reporter);
                boot_ios_simulator(udid, reporter)?;
                clear_screenshot_sources(plan.platform, locale)?;
                status = run_screenshot_xcodebuild(repo, plan, &runtime, &log_path, reporter)?;
                copy_result = copy_screenshots(repo, plan, locale, reporter)?;
            }
        }

        match copy_result {
            ScreenshotCopy::Complete { .. } if status.success() => {}
            ScreenshotCopy::Complete { .. } => {
                let log_tail = fs::read_to_string(log_path.as_std_path())
                    .unwrap_or_else(|err| format!("(failed to read {log_path}: {err})"));
                reporter.info(&format!(
                    "--- xcodebuild log for {locale_code} (exit {status}) ---\n{log_tail}\n--- end log ---"
                ));
                return Err(anyhow!(
                    "{:?} screenshot capture test exited with {status} for {locale_code}; inspect {log_path}",
                    plan.platform
                ));
            }
            ScreenshotCopy::Incomplete { copied, expected } => {
                let log_tail = fs::read_to_string(log_path.as_std_path())
                    .unwrap_or_else(|err| format!("(failed to read {log_path}: {err})"));
                reporter.info(&format!(
                    "--- xcodebuild log for {locale_code} (exit {status}) ---\n{log_tail}\n--- end log ---"
                ));
                return Err(anyhow!(
                    "{:?} screenshot capture produced {copied}/{expected} screenshots for {locale_code}; inspect {log_path}",
                    plan.platform
                ));
            }
        }
    }

    drop(temp_files);
    reporter.success(&format!(
        "Localized {:?} screenshots complete.",
        plan.platform
    ));
    Ok(())
}

fn screenshot_db_name(locale: MarketingLocale) -> String {
    if locale == MarketingLocale::En {
        "SyntheticData.sqlite".to_string()
    } else {
        format!("SyntheticData_{}.sqlite", locale.as_code())
    }
}

/// Recover only when the simulator or XCTest failed before capture started.
fn is_ios_simulator_startup_failure(log_path: &Utf8Path) -> bool {
    let Ok(log) = fs::read_to_string(log_path.as_std_path()) else {
        return false;
    };

    is_ios_simulator_startup_failure_log(&log)
}

fn is_ios_simulator_startup_failure_log(log: &str) -> bool {
    if log
        .lines()
        .any(|line| line.contains("Test Case ") && line.contains(" started."))
    {
        // A missing PID alone could be a real app launch failure. Require
        // independent evidence from the app's per-launch feed file and a
        // single XCTest launch error, before any UI assertion ran.
        let mut errors = log.lines().filter(|line| line.contains("error:"));
        return log.contains("ClipKitty: feed settled before XCTest attached")
            && errors.next().is_some_and(|line| {
                line.contains("Application 'com.eviljuliette.clipkitty' does not have a process ID")
            })
            && errors.next().is_none();
    }
    log.contains("Unable to determine SimDeviceSet")
        || log.contains("Failed to initialize simulator device set")
        || log.contains("xcodebuild: error: Unable to find a device matching the provided destination specifier")
        || (log.contains("CoreSimulator") && log.contains("RequestDenied"))
        || log.contains("Early unexpected exit, operation never finished bootstrapping")
}

fn existing_screenshot_simulator(device_name: &str, reporter: &Reporter) -> Result<Option<String>> {
    // Hosted images list the same device on several runtimes. Taking the
    // first match picked iOS 27.0 even with Xcode 27.2. Start clean on the
    // newest compatible runtime in Actions, but reuse local devices.
    if env::var_os("GITHUB_ACTIONS").is_some() {
        return Ok(None);
    }
    let list = Runner::new(reporter, "xcrun")
        .args(["simctl", "list", "devices", "available", "-j"])
        .capture_stderr()
        .output()?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&list.stdout).context("parsing `simctl list devices -j` output")?;
    Ok(parsed["devices"]
        .as_object()
        .into_iter()
        .flat_map(|runtimes| runtimes.values())
        .flat_map(|devices| devices.as_array().into_iter().flatten())
        .find(|device| device["name"].as_str() == Some(device_name))
        .and_then(|device| device["udid"].as_str().map(ToOwned::to_owned)))
}

/// Build once and reuse this device and its test products for every locale.
fn prepare_ios_simulator(
    repo: &RepoRoot,
    plan: ScreenshotPlan,
    reporter: &Reporter,
) -> Result<String> {
    let device_name = plan
        .destination
        .split("name=")
        .nth(1)
        .context("iOS destination has no device name")?;
    let udid = match existing_screenshot_simulator(device_name, reporter)? {
        Some(udid) => udid,
        None => {
            // Omit the runtime so simctl picks the newest compatible one.
            Runner::new(reporter, "xcrun")
                .args(["simctl", "create", device_name, device_name])
                .capture_stderr()
                .output()
                .with_context(|| format!("creating the `{device_name}` screenshot simulator"))?
                .stdout_string()?
                .trim()
                .to_owned()
        }
    };

    reporter.info(&format!(
        "Preparing the iOS simulator `{device_name}` ({udid})..."
    ));

    // Each locale runs test-without-building against this scheme, simulator,
    // and derived data. The test reads the locale and database at launch.
    let workspace = repo.join("ClipKitty.xcworkspace");
    let destination = format!("platform=iOS Simulator,id={udid}");
    Runner::new(reporter, "xcodebuild")
        .args(["build-for-testing", "-workspace"])
        .arg(workspace.as_std_path())
        .arg("-scheme")
        .arg(plan.scheme)
        .arg("-destination")
        .arg(destination)
        .args(["-destination-timeout", "120"])
        .arg("-derivedDataPath")
        .arg(repo.join(plan.derived_data).as_std_path())
        .arg("CODE_SIGN_IDENTITY=-")
        .cwd(repo.as_path())
        .sanitize_for_xcode()
        .env("CLIPKITTY_SKIP_RUST_PREBUILD", "1")
        .run()
        .context("building the iOS screenshot app")?;

    // `simctl install` requires a booted device.
    boot_ios_simulator(&udid, reporter)?;
    let app = repo
        .join(plan.derived_data)
        .join("Build/Products/Debug-iphonesimulator/ClipKittyiOS.app");
    if !app.as_std_path().is_dir() {
        return Err(anyhow!(
            "iOS screenshot build did not produce the host app at {app}"
        ));
    }
    Runner::new(reporter, "xcrun")
        .args(["simctl", "install", &udid])
        .arg(app.as_std_path())
        .run()
        .context("installing the iOS app on the simulator")?;

    reporter.info(&format!(
        "Built, booted, and installed ClipKitty on `{device_name}` ({udid})."
    ));
    Ok(udid)
}

fn boot_ios_simulator(udid: &str, reporter: &Reporter) -> Result<()> {
    // `simctl boot` reports an error when the device is already booted, while
    // `bootstatus -b` is idempotent and gives us the readiness guarantee.
    let _ = Runner::new(reporter, "xcrun")
        .args(["simctl", "boot", udid])
        .capture_stderr()
        .status();
    let status = Runner::new(reporter, "xcrun")
        .args(["simctl", "bootstatus", udid, "-b"])
        .capture_stderr()
        .output_status()
        .context("waiting for the iOS simulator to finish booting")?;
    if !status.status.success() {
        return Err(anyhow!(
            "`{}` exited with status {}: {}",
            status.display,
            status.status,
            String::from_utf8_lossy(&status.stderr)
        ));
    }
    Ok(())
}

/// Restart only the simulator used by the capture. It may already be down.
fn reset_ios_simulator(udid: &str, reporter: &Reporter) {
    let result = Runner::new(reporter, "xcrun")
        .args(["simctl", "shutdown", udid])
        .capture_stderr()
        .status();
    match result {
        Ok(status) if status.success() => {}
        Ok(status) => {
            reporter.info(&format!(
                "`simctl shutdown {udid}` exited with {status}; continuing."
            ));
        }
        Err(err) => {
            reporter.info(&format!(
                "`simctl shutdown {udid}` failed to run: {err}; continuing."
            ));
        }
    }
}

/// Watches the simulator's ClipKitty app while a screenshot xcodebuild run is
/// in flight and captures a `sample` stack profile if the app pins a core.
///
/// This exists for the iPad packed-rows hang class of failure: the app's main
/// thread stops servicing accessibility snapshots, every XCUITest query dies
/// with "Timed out while evaluating UI query", and by the time xcodebuild
/// exits the app has been torn down — so the only moment the spinning stack
/// can be captured is while the test is still running. The sample lands in
/// `/tmp/clipkitty_<device>_hang_sample_<n>_screenshot_test.log`, which rides
/// the `/tmp/clipkitty_*_screenshot_test.log` glob CI already uploads.
struct SimHangSampler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SimHangSampler {
    /// Immediate-capture threshold: two consecutive readings ≥90% ten
    /// seconds apart mean the app is hot-spinning and worth sampling now.
    const CPU_THRESHOLD: f32 = 90.0;
    /// Unconditional captures this long after a pid is first seen. The iPad
    /// hang wedges the app ~35s into the test and the test gives up around
    /// 130s, so both land inside the hung window — even if the hang is a
    /// blocked main thread at 0% CPU that the spin trigger can never see.
    const TIMED_CAPTURE_SECS: [u32; 2] = [60, 100];
    const MAX_CAPTURES: u32 = 4;

    fn spawn(device_stem: &'static str) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = thread::spawn(move || {
            let status_path =
                format!("/tmp/clipkitty_{device_stem}_hang_sampler_status_screenshot_test.log");
            let mut consecutive_high = 0u32;
            let mut captures = 0u32;
            let mut ticks = 0u32;
            let mut tracked_pid: Option<String> = None;
            let mut pid_first_seen_tick = 0u32;
            let mut timed_captures_done = 0usize;
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                ticks += 1;
                if !ticks.is_multiple_of(10) {
                    continue;
                }
                let Some(pid) = Self::app_pid() else {
                    if tracked_pid.take().is_some() {
                        Self::log_status(&status_path, &format!("t={ticks}s app exited"));
                    }
                    consecutive_high = 0;
                    continue;
                };
                if tracked_pid.as_deref() != Some(pid.as_str()) {
                    tracked_pid = Some(pid.clone());
                    pid_first_seen_tick = ticks;
                    timed_captures_done = 0;
                    consecutive_high = 0;
                }
                let cpu = Self::cpu_percent(&pid);
                let state = Self::proc_state(&pid);
                Self::log_status(
                    &status_path,
                    &format!(
                        "t={ticks}s pid={pid} cpu={} state={}",
                        cpu.map_or_else(|| "?".into(), |c| format!("{c:.1}")),
                        state.as_deref().unwrap_or("?")
                    ),
                );

                if cpu.is_some_and(|cpu| cpu >= Self::CPU_THRESHOLD) {
                    consecutive_high += 1;
                } else {
                    consecutive_high = 0;
                }
                let spin_detected = consecutive_high >= 2;
                let alive_secs = ticks - pid_first_seen_tick;
                let timed_due = Self::TIMED_CAPTURE_SECS
                    .get(timed_captures_done)
                    .is_some_and(|&at| alive_secs >= at);
                if (spin_detected || timed_due) && captures < Self::MAX_CAPTURES {
                    captures += 1;
                    if timed_due {
                        timed_captures_done += 1;
                    }
                    consecutive_high = 0;
                    let reason = if spin_detected { "spin" } else { "timed" };
                    let out = format!(
                        "/tmp/clipkitty_{device_stem}_hang_sample_{captures}_screenshot_test.log"
                    );
                    Self::log_status(
                        &status_path,
                        &format!("t={ticks}s capturing sample #{captures} ({reason}) -> {out}"),
                    );
                    let result = std::process::Command::new("/usr/bin/sample")
                        .args([&pid, "5", "-f", &out])
                        .output();
                    if let Err(err) = result {
                        Self::log_status(&status_path, &format!("sample failed: {err}"));
                    }
                    // On the last capture, also sample the XCUITest runner:
                    // if the app's threads are all idle, the runner's stack
                    // shows which AX request "Timed out while evaluating UI
                    // query" is actually stuck on.
                    if captures == Self::MAX_CAPTURES
                        || timed_captures_done == Self::TIMED_CAPTURE_SECS.len()
                    {
                        if let Some(runner_pid) = Self::runner_pid() {
                            let out = format!(
                                "/tmp/clipkitty_{device_stem}_hang_sample_runner_screenshot_test.log"
                            );
                            let _ = std::process::Command::new("/usr/bin/sample")
                                .args([&runner_pid, "5", "-f", &out])
                                .output();
                        }
                    }
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn log_status(path: &str, line: &str) {
        use std::io::Write;
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{line}");
        }
    }

    /// Pid of the simulator-hosted iOS app, if running. Simulator app
    /// processes are ordinary host processes, so `pgrep`/`sample` see them.
    fn app_pid() -> Option<String> {
        let output = std::process::Command::new("/usr/bin/pgrep")
            .args(["-f", "ClipKittyiOS.app/ClipKittyiOS"])
            .output()
            .ok()?;
        let pids = String::from_utf8_lossy(&output.stdout);
        pids.lines().next().map(|line| line.trim().to_string())
    }

    fn runner_pid() -> Option<String> {
        let output = std::process::Command::new("/usr/bin/pgrep")
            .args(["-f", "ClipKittyiOSUITests-Runner"])
            .output()
            .ok()?;
        let pids = String::from_utf8_lossy(&output.stdout);
        pids.lines().next().map(|line| line.trim().to_string())
    }

    fn cpu_percent(pid: &str) -> Option<f32> {
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "%cpu=", "-p", pid])
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }

    /// Single-letter process state (R runnable, S sleeping, U uninterruptible
    /// wait, …) — enough to tell a hot spin from a blocked main thread even
    /// when `sample` itself fails.
    fn proc_state(pid: &str) -> Option<String> {
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "state=", "-p", pid])
            .output()
            .ok()?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!state.is_empty()).then_some(state)
    }
}

impl Drop for SimHangSampler {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_screenshot_xcodebuild(
    repo: &RepoRoot,
    plan: ScreenshotPlan,
    runtime: &CaptureRuntime,
    log_path: &Utf8Path,
    reporter: &Reporter,
) -> Result<std::process::ExitStatus> {
    let workspace = repo.join("ClipKitty.xcworkspace");
    let (action, destination) = match runtime {
        CaptureRuntime::MacOs => ("test", plan.destination.to_owned()),
        CaptureRuntime::Ios { udid } => (
            "test-without-building",
            format!("platform=iOS Simulator,id={udid}"),
        ),
    };
    let mut runner = Runner::new(reporter, "xcodebuild")
        .args([action, "-workspace"])
        .arg(workspace.as_std_path())
        .arg("-scheme")
        .arg(plan.scheme)
        .arg("-destination")
        .arg(destination)
        .args([
            "-destination-timeout",
            "120",
            "-test-timeouts-enabled",
            "YES",
            "-maximum-test-execution-time-allowance",
            "420",
        ])
        .arg("-derivedDataPath")
        .arg(repo.join(plan.derived_data).as_std_path())
        .arg("-only-testing")
        .arg(plan.only_testing)
        .cwd(repo.as_path())
        .sanitize_for_xcode()
        // build::generate already staged libpurr.a; skip the Xcode
        // pre-build action so it doesn't try to rebuild Rust inside the
        // sanitised (nix-free) xcodebuild environment.
        .env("CLIPKITTY_SKIP_RUST_PREBUILD", "1")
        .capture_stderr();
    match plan.platform {
        // Ad-hoc signing needs no certificate but keeps entitlements —
        // CODE_SIGNING_ALLOWED=NO strips them, which silently removes the
        // App Group container the screenshots depend on (the demo database
        // lives there, and the share-sheet capture reads from it).
        CapturePlatform::Ios(_) => {
            runner = runner
                .args(["-parallel-testing-enabled", "NO"])
                .arg("CODE_SIGN_IDENTITY=-");
        }
        CapturePlatform::MacOs => {
            if env::var("SKIP_SIGNING").ok().as_deref() == Some("1") {
                runner = runner.arg("CODE_SIGNING_ALLOWED=NO");
            }
        }
    }

    let _hang_sampler = plan
        .ios_device_kind()
        .map(|kind| SimHangSampler::spawn(kind.tmp_prefix_stem()));
    let output = runner.output_status()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(log_path.as_std_path(), combined.as_bytes())
        .with_context(|| format!("writing {log_path}"))?;
    for line in combined.lines() {
        if line.contains("Test Case") || line.contains("passed") || line.contains("failed") {
            reporter.info(line);
        }
    }
    Ok(output.status)
}

fn screenshot_source_prefix(platform: CapturePlatform, locale: MarketingLocale) -> String {
    let locale_code = locale.as_code();
    match (platform, locale) {
        (CapturePlatform::MacOs, MarketingLocale::En) => "/tmp/clipkitty_marketing".to_string(),
        (CapturePlatform::MacOs, _) => format!("/tmp/clipkitty_{locale_code}_marketing"),
        (CapturePlatform::Ios(kind), MarketingLocale::En) => {
            format!("/tmp/clipkitty_{}_marketing", kind.tmp_prefix_stem())
        }
        (CapturePlatform::Ios(kind), _) => format!(
            "/tmp/clipkitty_{}_{locale_code}_marketing",
            kind.tmp_prefix_stem()
        ),
    }
}

fn screenshot_source_path(prefix: &str, index: usize, suffix: &str) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{prefix}_{index}_{suffix}.png"))
}

fn clear_screenshot_sources(platform: CapturePlatform, locale: MarketingLocale) -> Result<()> {
    let prefix = screenshot_source_prefix(platform, locale);
    for &(index, suffix) in platform.capture_specs() {
        remove_if_exists(&screenshot_source_path(&prefix, index, suffix))?;
    }
    Ok(())
}

fn copy_screenshots(
    repo: &RepoRoot,
    plan: ScreenshotPlan,
    locale: MarketingLocale,
    reporter: &Reporter,
) -> Result<ScreenshotCopy> {
    let locale_code = locale.as_code();
    let prefix = screenshot_source_prefix(plan.platform, locale);
    let target_dir = repo.join(format!("{}/{}", plan.marketing_root, locale_code));
    let mut copied = 0usize;

    let specs = plan.platform.capture_specs();
    for &(index, _) in specs {
        remove_if_exists(&target_dir.join(format!("screenshot_{index}.png")))?;
    }

    for &(index, suffix) in specs {
        let source = screenshot_source_path(&prefix, index, suffix);
        let target = target_dir.join(format!("screenshot_{index}.png"));
        if source.as_std_path().is_file() {
            fs::copy(source.as_std_path(), target.as_std_path())
                .with_context(|| format!("copying {source} to {target}"))?;
            copied += 1;
        }
    }

    if copied > 0 {
        reporter.info(&format!("  saved screenshots to {target_dir}"));
    }
    Ok(ScreenshotCopy::from_copied(copied, specs.len()))
}

fn intro_video(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    let locales = MarketingLocale::selected_from_env()?;
    if dry_run {
        let locale_codes = locales
            .iter()
            .map(|locale| locale.as_code())
            .collect::<Vec<_>>()
            .join(", ");
        reporter.info(&format!(
            "[dry-run] would record localized intro videos for {locale_codes} into marketing/<locale>/"
        ));
        reporter.info("[dry-run] would refresh localized demo databases first");
        return Ok(());
    }

    build::generate(repo, false, reporter)?;
    patch_demo_items(repo, false, reporter)?;
    let locale_file = Utf8PathBuf::from(SCREENSHOT_LOCALE_FILE);
    let _cleanup = TempSelectionFiles::new(std::slice::from_ref(&locale_file));

    for locale in locales {
        let locale_code = locale.as_code();
        reporter.info(&format!("Recording intro video for {locale_code}..."));
        fs::write(locale_file.as_std_path(), format!("{locale_code}\n"))
            .with_context(|| format!("writing {locale_file}"))?;

        let video_db = repo.join("distribution/SyntheticData_video.sqlite");
        let source_db = repo.join(format!("distribution/{}", screenshot_db_name(locale)));
        fs::copy(source_db.as_std_path(), video_db.as_std_path())
            .with_context(|| format!("copying {source_db} to {video_db}"))?;

        run_rust_data_gen(
            repo,
            &[
                "--video-only",
                "--locale",
                locale_code,
                "--db-path",
                "distribution/SyntheticData_video.sqlite",
            ],
            reporter,
        )?;
        // The intro video only ever searches for the "fast" cat image, so
        // drop every other image to keep the recorded DB minimal.
        strip_images_from_database(&video_db)?;
        inject_images_impl(repo, &video_db, locale, ImageFilter::FastOnly, reporter)?;

        let _environment = ScreenshotEnvironment::prepare(reporter)?;
        record_preview_video(
            repo,
            "testRecordIntroVideo",
            "SyntheticData_video.sqlite",
            &repo.join(format!("marketing/{locale_code}/intro_video.mov")),
            65,
            29.0,
            reporter,
        )?;
        reporter.info(&format!("  saved marketing/{locale_code}/intro_video.mov"));
    }

    reporter.success("All localized intro videos complete.");
    Ok(())
}

fn patch_demo_items(repo: &RepoRoot, dry_run: bool, reporter: &Reporter) -> Result<()> {
    if dry_run {
        reporter.info("[dry-run] would refresh demo text items and inject localized images");
        return Ok(());
    }

    reporter.info("Patching synthetic data with demo items...");
    run_rust_data_gen(
        repo,
        &[
            "--demo-only",
            "--db-path",
            "distribution/SyntheticData.sqlite",
        ],
        reporter,
    )?;

    let base_db = repo.join("distribution/SyntheticData.sqlite");
    strip_images_from_database(&base_db)?;

    for locale in MarketingLocale::ALL {
        let locale_code = locale.as_code();
        let db_path = if locale == MarketingLocale::En {
            base_db.clone()
        } else {
            let path = repo.join(format!("distribution/SyntheticData_{locale_code}.sqlite"));
            copy_base_database_without_images(&base_db, &path)?;
            run_rust_data_gen(
                repo,
                &[
                    "--demo-only",
                    "--locale",
                    locale_code,
                    "--db-path",
                    path.strip_prefix(repo.as_path())
                        .unwrap_or(path.as_path())
                        .as_str(),
                ],
                reporter,
            )?;
            path
        };
        inject_images_impl(repo, &db_path, locale, ImageFilter::All, reporter)?;
    }

    reporter.success("Demo databases refreshed.");
    Ok(())
}

fn copy_base_database_without_images(base_db: &Utf8Path, target_db: &Utf8Path) -> Result<()> {
    fs::copy(base_db.as_std_path(), target_db.as_std_path())
        .with_context(|| format!("copying {base_db} to {target_db}"))?;
    strip_images_from_database(target_db)?;
    Ok(())
}

fn run_rust_data_gen(repo: &RepoRoot, args: &[&str], reporter: &Reporter) -> Result<()> {
    let locked = env::var("LOCKED").ok().as_deref() == Some("1");
    let mut runner = Runner::new(reporter, "cargo").arg("run");
    if locked {
        runner = runner.arg("--locked");
    }
    runner = runner.args(["-p", "rust-data-gen", "--release", "--"]);
    runner = runner.args(args.iter().copied());
    runner.cwd(repo.as_path()).run()
}

fn strip_images_from_database(db_path: &Utf8Path) -> Result<()> {
    let conn =
        Connection::open(db_path.as_std_path()).with_context(|| format!("opening {db_path}"))?;
    conn.execute_batch(
        "
        DELETE FROM image_items;
        DELETE FROM items WHERE contentType = 'image';
        VACUUM;
        ",
    )
    .with_context(|| format!("stripping image rows from {db_path}"))?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum ImageFilter {
    All,
    /// Only inject the "fast" cat image. Used for the intro video DB so the
    /// recording doesn't carry around dozens of unused image rows.
    FastOnly,
}

impl ImageFilter {
    fn keep(self, item: &ManifestItem) -> bool {
        match self {
            Self::All => true,
            Self::FastOnly => item.file == "fast.heic",
        }
    }
}

fn inject_images_impl(
    repo: &RepoRoot,
    db_path: &Utf8Path,
    locale: MarketingLocale,
    filter: ImageFilter,
    reporter: &Reporter,
) -> Result<()> {
    let images_dir = repo.join("distribution/images");
    let keywords_csv = repo.join("distribution/image_keywords.csv");
    let manifest_path = images_dir.join("manifest.json");
    if !db_path.as_std_path().is_file() {
        return Err(anyhow!("db not found: {db_path}"));
    }
    if !manifest_path.as_std_path().is_file() {
        return Err(anyhow!("manifest not found: {manifest_path}"));
    }

    let manifest: Vec<ManifestItem> = serde_json::from_slice(
        &fs::read(manifest_path.as_std_path())
            .with_context(|| format!("reading {manifest_path}"))?,
    )
    .with_context(|| format!("parsing {manifest_path}"))?;
    let keywords = load_locale_keywords(&keywords_csv, locale)?;

    let mut conn =
        Connection::open(db_path.as_std_path()).with_context(|| format!("opening {db_path}"))?;
    ensure_locale_column(&conn)?;

    let base_timestamp = conn
        .query_row(
            "SELECT MAX(timestamp) FROM items WHERE contentType != 'image'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )?
        .as_deref()
        .and_then(parse_db_timestamp)
        .unwrap_or_else(|| {
            let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
            PrimitiveDateTime::new(now.date(), now.time())
        });

    let tx = conn.transaction()?;
    let mut inserted = 0usize;
    let mut skipped_for_locale = 0usize;
    for item in manifest {
        if !filter.keep(&item) {
            continue;
        }
        let Some(asset) = item.asset_for(locale) else {
            // Manifest item has no localized variant for this locale; skip
            // rather than fall back to the English asset.
            skipped_for_locale += 1;
            continue;
        };
        let image_path = images_dir.join(&asset.file);
        let thumb_path = images_dir.join(&asset.thumbnail);
        if !image_path.as_std_path().is_file() {
            reporter.info(&format!("Warning: image file missing: {image_path}"));
            continue;
        }

        let description = keywords
            .get(&item.description_en)
            .cloned()
            .unwrap_or_else(|| item.description_en.clone());
        let already_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM image_items WHERE description = ?1 AND locale = ?2 LIMIT 1",
                params![description, locale.as_code()],
                |row| row.get(0),
            )
            .optional()?;
        if already_exists.is_some() {
            continue;
        }

        let image_data = injectable_image_bytes(&image_path)?;
        let thumbnail = fs::read(thumb_path.as_std_path()).ok();
        let timestamp =
            base_timestamp + time::Duration::seconds(item.offset_seconds.unwrap_or(-3600));
        let timestamp = timestamp.format(format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second]"
        ))?;
        let content_hash = stable_hash(&(description.as_str(), image_data.len(), locale.as_code()));
        let item_uuid = Uuid::new_v4().to_string();

        tx.execute(
            "INSERT INTO items (item_id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail)
             VALUES (?1, 'image', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                item_uuid,
                content_hash,
                description,
                timestamp,
                item.source_app,
                item.bundle_id,
                thumbnail,
            ],
        )?;
        let item_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO image_items (itemId, data, description, locale) VALUES (?1, ?2, ?3, ?4)",
            params![item_id, image_data, description, locale.as_code()],
        )?;
        inserted += 1;
    }
    tx.commit()?;

    if skipped_for_locale > 0 {
        reporter.info(&format!(
            "Skipped {skipped_for_locale} manifest images without a `{}` variant",
            locale.as_code()
        ));
    }
    reporter.info(&format!(
        "Injected {inserted} images for locale `{}` into {db_path}",
        locale.as_code()
    ));
    Ok(())
}

/// Bytes to inject into the demo DB for a manifest image, transcoding HEIC
/// sources to JPEG via `sips` (present on every macOS host).
///
/// HEIC stills are HEVC-coded, and the iOS simulator on virtualized CI
/// runners has no working HEVC codec: decoding an injected HEIC wedges
/// VideoToolbox's `VCPHEVC.videocodec` in a semaphore wait that never
/// signals (captured by the screenshot hang sampler on run 28768712784).
/// Each visible image card then permanently occupies a Swift-concurrency
/// pool thread, the pool starves, and the iPad screenshot test dies with
/// "Timed out while evaluating UI query". JPEG decodes through ImageIO on
/// every host and looks identical in the captures, so inject that instead.
fn injectable_image_bytes(image_path: &Utf8Path) -> Result<Vec<u8>> {
    let is_heic = image_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("heic"));
    if !is_heic {
        return fs::read(image_path.as_std_path()).with_context(|| format!("reading {image_path}"));
    }

    let temp_dir = tempfile::tempdir().context("creating transcode temp dir")?;
    let jpeg_path = temp_dir.path().join("transcoded.jpg");
    let output = std::process::Command::new("/usr/bin/sips")
        .arg("-s")
        .arg("format")
        .arg("jpeg")
        .args(["-s", "formatOptions", "92"])
        .arg(image_path.as_std_path())
        .arg("--out")
        .arg(&jpeg_path)
        .output()
        .with_context(|| format!("running sips on {image_path}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "sips failed transcoding {image_path}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    fs::read(&jpeg_path).with_context(|| format!("reading transcoded {}", jpeg_path.display()))
}

#[derive(Debug, Deserialize)]
struct ManifestItem {
    file: String,
    thumbnail: String,
    description_en: String,
    source_app: String,
    bundle_id: String,
    offset_seconds: Option<i64>,
    #[serde(default)]
    locale_files: BTreeMap<String, LocaleAsset>,
}

#[derive(Debug, Deserialize, Clone)]
struct LocaleAsset {
    file: String,
    thumbnail: String,
}

impl ManifestItem {
    /// Resolve the file/thumbnail pair to inject for `locale`.
    ///
    /// English uses the default `file`/`thumbnail`. Other locales must
    /// have an explicit `locale_files` entry; otherwise we return `None`
    /// so the caller skips the item entirely. Falling back to the English
    /// asset would leak untranslated screenshots into non-English App
    /// Store listings, which is what the user sees as "duplicated"
    /// images across locales.
    fn asset_for(&self, locale: MarketingLocale) -> Option<LocaleAsset> {
        if locale == MarketingLocale::En {
            return Some(LocaleAsset {
                file: self.file.clone(),
                thumbnail: self.thumbnail.clone(),
            });
        }
        self.locale_files.get(locale.as_code()).cloned()
    }
}

fn load_locale_keywords(
    csv_path: &Utf8Path,
    locale: MarketingLocale,
) -> Result<BTreeMap<String, String>> {
    let mut reader = csv::Reader::from_path(csv_path.as_std_path())
        .with_context(|| format!("opening {csv_path}"))?;
    let column = locale_csv_column(locale);
    let mut out = BTreeMap::new();
    for row in reader.records() {
        let row = row?;
        if let (Some(en), Some(localized)) = (row.get(1), row.get(column)) {
            out.insert(en.to_string(), localized.to_string());
        }
    }
    Ok(out)
}

fn locale_csv_column(locale: MarketingLocale) -> usize {
    match locale {
        MarketingLocale::En => 1,
        MarketingLocale::Es => 2,
        MarketingLocale::Fr => 3,
        MarketingLocale::De => 4,
        MarketingLocale::Ja => 5,
        MarketingLocale::Ko => 6,
        MarketingLocale::ZhHans => 7,
        MarketingLocale::ZhHant => 8,
        MarketingLocale::PtBr => 9,
        MarketingLocale::Ru => 10,
    }
}

fn ensure_locale_column(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(image_items)")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|column| column == "locale") {
        conn.execute(
            "ALTER TABLE image_items ADD COLUMN locale TEXT DEFAULT 'en'",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_image_locale ON image_items(locale)",
            [],
        )?;
    }
    Ok(())
}

fn parse_db_timestamp(raw: &str) -> Option<PrimitiveDateTime> {
    PrimitiveDateTime::parse(
        raw,
        format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second][optional [.[subsecond]]]"
        ),
    )
    .ok()
}

fn stable_hash(value: &impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish().to_string()
}

fn record_preview_video(
    repo: &RepoRoot,
    test_name: &str,
    db_name: &str,
    output_path: &Utf8Path,
    max_duration: u64,
    target_duration: f64,
    reporter: &Reporter,
) -> Result<()> {
    if env::var("SKIP_SIGNING").ok().as_deref() != Some("1") {
        sign::setup(
            repo,
            &sign::SetupRequest {
                flow: sign::SetupFlow::Dev,
                action: SetupAction::Init,
            },
            false,
            reporter,
        )?;
    }

    let result_bundle = Utf8PathBuf::from(VIDEO_RESULT_BUNDLE);
    let attachments_dir = Utf8PathBuf::from(VIDEO_ATTACHMENTS_DIR);
    let db_file = Utf8PathBuf::from(SCREENSHOT_DB_FILE);
    let output_dir = output_path
        .parent()
        .ok_or_else(|| anyhow!("output path has no parent: {output_path}"))?;
    let diagnostics_dir = output_dir.join("diagnostics");
    let xcodebuild_log = diagnostics_dir.join("xcodebuild.log");

    close_clipkitty(reporter);
    remove_if_exists(&result_bundle)?;
    remove_if_exists(&attachments_dir)?;
    remove_if_exists(&diagnostics_dir)?;
    remove_if_exists(&Utf8PathBuf::from(VIDEO_TYPING_LATENCY_FILE))?;
    fs::create_dir_all(output_dir.as_std_path())?;
    fs::write(db_file.as_std_path(), format!("{db_name}\n"))
        .with_context(|| format!("writing {db_file}"))?;

    remove_if_exists(&repo.join("DerivedData/Build/Products/Debug/ClipKittyUITests-Runner.app"))?;
    let _ = Runner::new(reporter, "find")
        .arg(repo.join("DerivedData").as_std_path())
        .args(["-name", "*.cstemp", "-delete"])
        .status();

    let mut runner = Runner::new(reporter, "xcodebuild")
        .args(["test", "-workspace"])
        .arg(repo.join("ClipKitty.xcworkspace").as_std_path())
        .args([
            "-scheme",
            "ClipKittyUITests",
            "-testPlan",
            "ClipKittyVideoRecording",
            "-destination",
            "platform=macOS",
            "-derivedDataPath",
        ])
        .arg(repo.join("DerivedData").as_std_path())
        .arg("-resultBundlePath")
        .arg(result_bundle.as_std_path())
        .arg("-only-testing")
        .arg(format!("ClipKittyUITests/ClipKittyUITests/{test_name}"))
        .cwd(repo.as_path())
        .sanitize_for_xcode()
        // build::generate already staged libpurr.a; skip the Xcode
        // pre-build action so it doesn't try to rebuild Rust inside the
        // sanitised (nix-free) xcodebuild environment.
        .env("CLIPKITTY_SKIP_RUST_PREBUILD", "1")
        .capture_stderr();
    if env::var("SKIP_SIGNING").is_ok() {
        runner = runner.arg("CODE_SIGNING_ALLOWED=NO");
    }
    let output = runner.output_status()?;
    let combined = format!(
        "--- xcodebuild stdout ---\n{}\n--- xcodebuild stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for line in combined.lines() {
        if line.contains("Test Case")
            || line.contains("passed")
            || line.contains("failed")
            || line.contains("error:")
            || line.contains("Assertion Failure")
        {
            reporter.info(line);
        }
    }
    fs::remove_file(db_file.as_std_path()).ok();

    if !output.status.success() {
        fs::create_dir_all(diagnostics_dir.as_std_path())
            .with_context(|| format!("creating {diagnostics_dir}"))?;
        fs::write(xcodebuild_log.as_std_path(), combined)
            .with_context(|| format!("writing {xcodebuild_log}"))?;
        close_clipkitty(reporter);
        return Err(anyhow!(
            "UI test {test_name} exited with {}; see {xcodebuild_log} and {result_bundle}",
            output.status
        ));
    }

    if !result_bundle.as_std_path().is_dir() {
        return Err(anyhow!("xcresult bundle not found at {result_bundle}"));
    }

    fs::create_dir_all(attachments_dir.as_std_path())
        .with_context(|| format!("creating {attachments_dir}"))?;
    Runner::new(reporter, "xcrun")
        .args(["xcresulttool", "export", "attachments", "--path"])
        .arg(result_bundle.as_std_path())
        .arg("--output-path")
        .arg(attachments_dir.as_std_path())
        .run()?;

    let raw_video = find_video_attachment(&attachments_dir)?
        .ok_or_else(|| anyhow!("no screen recording video found in {attachments_dir}"))?;
    if command_exists("ffmpeg") && command_exists("ffprobe") {
        postprocess_video(
            &raw_video,
            output_path,
            max_duration,
            target_duration,
            reporter,
        )?;
    } else {
        fs::copy(raw_video.as_std_path(), output_path.as_std_path())
            .with_context(|| format!("copying {raw_video} to {output_path}"))?;
    }

    move_typing_latency_report(output_path, reporter)?;

    remove_if_exists(&attachments_dir)?;
    remove_if_exists(&result_bundle)?;
    close_clipkitty(reporter);
    Ok(())
}

/// Move the UI test's completion report next to the video
/// (`<video stem>_typing.json`) so it travels with the `.mov` as a CI artifact.
/// Missing reports are fatal: the test writes this only after every scene, so
/// accepting a video without one could publish another truncated recording.
fn move_typing_latency_report(video_path: &Utf8Path, reporter: &Reporter) -> Result<()> {
    let src = Utf8PathBuf::from(VIDEO_TYPING_LATENCY_FILE);
    if !src.as_std_path().exists() {
        return Err(anyhow!("intro-video completion report not found at {src}"));
    }
    let stem = video_path.file_stem().unwrap_or("intro_video");
    let dest = match video_path.parent() {
        Some(parent) => parent.join(format!("{stem}_typing.json")),
        None => Utf8PathBuf::from(format!("{stem}_typing.json")),
    };
    fs::rename(src.as_std_path(), dest.as_std_path())
        .with_context(|| format!("moving intro-video completion report to {dest}"))?;
    reporter.info(&format!("  saved {dest}"));
    Ok(())
}

fn postprocess_video(
    raw_video: &Utf8Path,
    output_path: &Utf8Path,
    max_duration: u64,
    target_duration: f64,
    reporter: &Reporter,
) -> Result<()> {
    let duration_output = Runner::new(reporter, "ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(raw_video.as_std_path())
        .output()?;
    let raw_duration = duration_output
        .stdout_string()?
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0);
    let start_offset = fs::read_to_string(VIDEO_OFFSET_FILE)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    fs::remove_file(VIDEO_OFFSET_FILE).ok();

    // The recording keeps rolling until the test returns, and XCUITest tears
    // the app down while it does, so the raw footage ends on empty desktop.
    // The test marks its last useful frame the same way it marks the end of
    // setup; honour it when present and fall back to the full recording when
    // it is missing.
    let end_offset = fs::read_to_string(VIDEO_END_OFFSET_FILE)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|end| *end > start_offset && *end <= raw_duration)
        .unwrap_or(raw_duration);
    fs::remove_file(VIDEO_END_OFFSET_FILE).ok();

    // Usable footage is the recorded demo between those two marks. We rescale
    // it (speed up or slow down) toward `target_duration` rather than
    // trimming.
    let usable_duration = (end_offset - start_offset).max(0.0);
    if usable_duration <= 0.0 {
        return Err(anyhow!(
            "raw video usable duration is non-positive (raw={raw_duration:.3}s, offset={start_offset:.3}s)"
        ));
    }
    if usable_duration > max_duration as f64 {
        return Err(anyhow!(
            "raw video usable duration {usable_duration:.3}s exceeds {max_duration}s ceiling; tighten the recording script"
        ));
    }
    // Slowing footage down duplicates frames: the output is forced to 30fps,
    // so `setpts` stretching beyond about a third turns the recording's own
    // uneven pacing (typing stalls of several hundred ms) into visible
    // judder. Locales whose script is quick to type produce the shortest
    // footage and so were stretched hardest — zh-Hans reached x0.484, more
    // than doubling every frame's duration.
    //
    // Cap how far a video may be slowed and let it simply run shorter than
    // the target instead. Speeding up has no equivalent problem, since
    // dropping frames does not introduce judder, so only the floor is
    // clamped.
    let exact_speed_factor = usable_duration / target_duration;
    let speed_factor = exact_speed_factor.max(MINIMUM_VIDEO_SPEED_FACTOR);
    let output_duration = usable_duration / speed_factor;

    // App Store previews must run at least 15s. Stretching further to reach
    // it is what this clamp exists to avoid, so footage this short is a
    // recording-script problem: say so here rather than letting App Store
    // Connect reject the upload later.
    if output_duration < MINIMUM_APP_PREVIEW_DURATION {
        return Err(anyhow!(
            "rescaled video would run {output_duration:.2}s, under App Store Connect's \
             {MINIMUM_APP_PREVIEW_DURATION:.0}s preview minimum; the recording produced only \
             {usable_duration:.2}s of usable footage, so lengthen the script for this locale"
        ));
    }
    if speed_factor > exact_speed_factor {
        reporter.info(&format!(
            "  rescaling {usable_duration:.2}s of footage to {output_duration:.2}s (speed x{speed_factor:.3}; \
             clamped from x{exact_speed_factor:.3} to avoid frame-duplication judder)"
        ));
    } else {
        reporter.info(&format!(
            "  rescaling {usable_duration:.2}s of footage to {output_duration:.2}s (speed x{speed_factor:.3})"
        ));
    }

    let crop_filter = fs::read_to_string(VIDEO_BOUNDS_FILE)
        .ok()
        .and_then(|raw| {
            let parts = raw.trim().split(',').map(str::trim).collect::<Vec<_>>();
            if parts.len() == 4 {
                Some(format!(
                    "crop={}:{}:{}:{},",
                    parts[2], parts[3], parts[0], parts[1]
                ))
            } else {
                None
            }
        })
        .unwrap_or_default();
    fs::remove_file(VIDEO_BOUNDS_FILE).ok();

    // App Store Connect rejects previews without an audio track, so mux in
    // silence sized to match the rescaled output exactly.
    Runner::new(reporter, "ffmpeg")
        .args([
            "-y",
            "-ss",
        ])
        .arg(format!("{start_offset:.3}"))
        .arg("-i")
        .arg(raw_video.as_std_path())
        .args([
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=stereo:sample_rate=44100",
        ])
        .arg("-t")
        .arg(format!("{output_duration:.3}"))
        .arg("-vf")
        .arg(format!(
            "{crop_filter}scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=0xC0C0C0,setpts=PTS/{speed_factor:.6}"
        ))
        .args([
            "-r",
            "30",
            "-c:v",
            "libx264",
            "-preset",
            "slow",
            "-crf",
            "18",
            "-profile:v",
            "high",
            "-level",
            "4.0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-shortest",
            "-movflags",
            "+faststart",
        ])
        .arg(output_path.as_std_path())
    .run()
}

fn close_clipkitty(reporter: &Reporter) {
    let _ = Runner::new(reporter, "osascript")
        .args(["-e", "quit app \"ClipKitty\""])
        .status();
    thread::sleep(Duration::from_secs(2));
}

fn find_video_attachment(dir: &Utf8Path) -> Result<Option<Utf8PathBuf>> {
    let mut videos = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(path.as_std_path()).with_context(|| format!("reading {path}"))? {
            let entry = entry?;
            let child = Utf8PathBuf::from_path_buf(entry.path())
                .map_err(|p| anyhow!("non-UTF-8 path: {p:?}"))?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                stack.push(child);
            } else if matches!(child.extension(), Some("mov") | Some("mp4")) {
                videos.push(child);
            }
        }
    }
    videos.sort();
    Ok(videos.into_iter().next())
}

struct TempSelectionFiles {
    paths: Vec<Utf8PathBuf>,
}

impl TempSelectionFiles {
    fn new(paths: &[Utf8PathBuf]) -> Self {
        Self {
            paths: paths.to_vec(),
        }
    }
}

impl Drop for TempSelectionFiles {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path.as_std_path());
        }
    }
}

struct ScreenshotEnvironment<'a> {
    reporter: &'a Reporter,
    previous_desktop: Option<String>,
    visible_apps: Vec<String>,
}

impl<'a> ScreenshotEnvironment<'a> {
    fn prepare(reporter: &'a Reporter) -> Result<Self> {
        let previous_desktop = osascript_capture(
            reporter,
            "tell application \"Finder\" to get POSIX path of (desktop picture as alias)",
        )
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
        let visible_apps = osascript_capture(
            reporter,
            "tell application \"System Events\" to get name of every process whose visible is true",
        )
        .ok()
        .map(|text| {
            text.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

        let _ = Runner::new(reporter, "osascript")
            .arg("-e")
            .arg(format!(
                "tell application \"Finder\" to set desktop picture to POSIX file \"{SILVER_BACKGROUND}\""
            ))
        .status();
        let _ = Runner::new(reporter, "osascript")
            .args([
            "-e",
            "tell application \"System Events\" to set visible of every process whose name is not \"ClipKitty\" to false",
            ])
        .status();
        // The app forces paste mode on under --use-simulated-db, so marketing
        // screenshots and intro videos always show "Paste" on the action
        // button regardless of accessibility permission state.
        if env::var_os("CI").is_some() {
            let _ = Runner::new(reporter, "defaults")
                .args(["write", "com.apple.dock", "persistent-apps", "-array"])
                .status();
            let _ = Runner::new(reporter, "killall").arg("Dock").status();
        }
        thread::sleep(Duration::from_secs(1));

        Ok(Self {
            reporter,
            previous_desktop,
            visible_apps,
        })
    }
}

impl Drop for ScreenshotEnvironment<'_> {
    fn drop(&mut self) {
        for app in &self.visible_apps {
            let _ = Runner::new(self.reporter, "osascript")
                .arg("-e")
                .arg(format!(
                    "tell application \"System Events\" to set visible of process \"{}\" to true",
                    app.replace('"', "\\\"")
                ))
                .status();
        }
        if let Some(previous_desktop) = &self.previous_desktop {
            if Utf8Path::new(previous_desktop).as_std_path().is_file() {
                let _ = Runner::new(self.reporter, "osascript")
                    .arg("-e")
                    .arg(format!(
                        "tell application \"Finder\" to set desktop picture to POSIX file \"{}\"",
                        previous_desktop.replace('"', "\\\"")
                    ))
                    .status();
            }
        }
    }
}

fn osascript_capture(reporter: &Reporter, script: &str) -> Result<String> {
    Runner::new(reporter, "osascript")
        .arg("-e")
        .arg(script)
        .output()?
        .stdout_string()
}

#[cfg(test)]
mod tests {
    use super::{
        copy_base_database_without_images, is_ios_simulator_startup_failure_log,
        screenshot_source_prefix, CapturePlatform, IosDeviceKind, LocaleAsset, ManifestItem,
        MarketingLocale, ScreenshotCopy, MARKETING_LOCALES_ENV,
    };
    use camino::Utf8PathBuf;
    use rusqlite::{params, Connection};
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn selected_marketing_locales_default_to_full_set() {
        let _guard = env_lock().lock().expect("env lock");
        std::env::remove_var(MARKETING_LOCALES_ENV);

        assert_eq!(
            MarketingLocale::selected_from_env().expect("selected locales"),
            MarketingLocale::ALL.to_vec()
        );
    }

    #[test]
    fn selected_marketing_locales_parse_comma_list() {
        let _guard = env_lock().lock().expect("env lock");
        std::env::set_var(MARKETING_LOCALES_ENV, "en, fr,pt-BR");

        assert_eq!(
            MarketingLocale::selected_from_env().expect("selected locales"),
            vec![
                MarketingLocale::En,
                MarketingLocale::Fr,
                MarketingLocale::PtBr
            ]
        );
        std::env::remove_var(MARKETING_LOCALES_ENV);
    }

    #[test]
    fn selected_marketing_locales_reject_unknown_locale() {
        let _guard = env_lock().lock().expect("env lock");
        std::env::set_var(MARKETING_LOCALES_ENV, "en,it");

        let error = MarketingLocale::selected_from_env().expect_err("unknown locale");
        assert!(error
            .to_string()
            .contains("CLIPKITTY_MARKETING_LOCALES contains unsupported locale `it`"));
        std::env::remove_var(MARKETING_LOCALES_ENV);
    }

    #[test]
    fn screenshot_copy_requires_complete_capture_set() {
        assert_eq!(CapturePlatform::MacOs.capture_specs().len(), 3);
        let expected = CapturePlatform::Ios(IosDeviceKind::IPhone)
            .capture_specs()
            .len();

        assert_eq!(expected, 4);
        assert_eq!(
            ScreenshotCopy::from_copied(0, expected),
            ScreenshotCopy::Incomplete {
                copied: 0,
                expected
            }
        );
        assert_eq!(
            ScreenshotCopy::from_copied(expected - 1, expected),
            ScreenshotCopy::Incomplete {
                copied: expected - 1,
                expected
            }
        );
        assert_eq!(
            ScreenshotCopy::from_copied(expected, expected),
            ScreenshotCopy::Complete { count: expected }
        );
    }

    #[test]
    fn simulator_recovery_excludes_app_test_failures() {
        assert!(is_ios_simulator_startup_failure_log(
            "xcodebuild: error: Unable to find a device matching the provided destination specifier:"
        ));
        assert!(is_ios_simulator_startup_failure_log(
            "Error Domain=com.apple.CoreSimulator.SimError Code=400 \\\"Unable to determine SimDeviceSet\\\""
        ));
        assert!(is_ios_simulator_startup_failure_log(
            "CoreSimulator returned RequestDenied while booting the device"
        ));
        assert!(!is_ios_simulator_startup_failure_log(
            "Test Case '-[ClipKittyiOSUITests testTakeMarketingScreenshots]' failed"
        ));
        assert!(is_ios_simulator_startup_failure_log(
            "ClipKittyiOSUITests-Runner encountered an error (Early unexpected exit, operation never finished bootstrapping - no restart will be attempted.)"
        ));
        assert!(!is_ios_simulator_startup_failure_log(
            "Test Case '-[ClipKittyiOSUITests testTakeMarketingScreenshots]' started.\nEarly unexpected exit, operation never finished bootstrapping"
        ));
    }

    #[test]
    fn lost_launch_handshake_requires_a_settled_app_and_only_the_pid_error() {
        let started = "Test Case 'testTakeMarketingScreenshots' started.";
        let pid_error = "Tests.swift:74: error: Application 'com.eviljuliette.clipkitty' does not have a process ID";
        let settled = "ClipKitty: feed settled before XCTest attached";
        let assertion = "Tests.swift:236: error: XCTAssertTrue failed";
        let lost_handshake = format!("{started}\n{pid_error}\n{settled}");
        assert!(is_ios_simulator_startup_failure_log(&lost_handshake));
        for failure in [
            format!("{started}\n{pid_error}"),
            format!("{started}\n{assertion}\n{settled}"),
            format!("{lost_handshake}\n{assertion}"),
            format!("{started}\n{assertion}\n{pid_error}\n{settled}"),
        ] {
            assert!(!is_ios_simulator_startup_failure_log(&failure), "{failure}");
        }
    }

    #[test]
    fn ios_screenshot_source_prefix_matches_swift_output_names() {
        assert_eq!(
            screenshot_source_prefix(
                CapturePlatform::Ios(IosDeviceKind::IPhone),
                MarketingLocale::En
            ),
            "/tmp/clipkitty_ios_marketing"
        );
        assert_eq!(
            screenshot_source_prefix(
                CapturePlatform::Ios(IosDeviceKind::IPhone),
                MarketingLocale::Es
            ),
            "/tmp/clipkitty_ios_es_marketing"
        );
        assert_eq!(
            screenshot_source_prefix(
                CapturePlatform::Ios(IosDeviceKind::IPad),
                MarketingLocale::En
            ),
            "/tmp/clipkitty_ipad_marketing"
        );
        assert_eq!(
            screenshot_source_prefix(
                CapturePlatform::Ios(IosDeviceKind::IPad),
                MarketingLocale::Es
            ),
            "/tmp/clipkitty_ipad_es_marketing"
        );
    }

    #[test]
    fn copied_localized_database_drops_inherited_images() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let base_db =
            Utf8PathBuf::from_path_buf(tempdir.path().join("base.sqlite")).expect("utf8 temp path");
        let localized_db = Utf8PathBuf::from_path_buf(tempdir.path().join("localized.sqlite"))
            .expect("utf8 temp path");

        let conn = Connection::open(base_db.as_std_path()).expect("open base db");
        conn.execute_batch(
            "
            CREATE TABLE items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_id TEXT NOT NULL,
                contentType TEXT NOT NULL,
                contentHash TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                sourceApp TEXT,
                sourceAppBundleId TEXT,
                thumbnail BLOB,
                colorRgba INTEGER
            );
            CREATE TABLE text_items (
                itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                value TEXT NOT NULL
            );
            CREATE TABLE image_items (
                itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                data BLOB NOT NULL,
                description TEXT NOT NULL DEFAULT 'Image',
                is_animated INTEGER NOT NULL DEFAULT 0,
                locale TEXT DEFAULT 'en'
            );
            ",
        )
        .expect("create schema");

        conn.execute(
            "INSERT INTO items (item_id, contentType, contentHash, content, timestamp) VALUES ('text-1', 'text', 'text-hash', 'Hello', '2026-01-01 00:00:00')",
            [],
        )
        .expect("insert text item");
        let text_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO text_items (itemId, value) VALUES (?1, 'Hello')",
            params![text_id],
        )
        .expect("insert text child");

        conn.execute(
            "INSERT INTO items (item_id, contentType, contentHash, content, timestamp) VALUES ('image-1', 'image', 'image-hash', 'Fast cat', '2026-01-01 00:00:01')",
            [],
        )
        .expect("insert image item");
        let image_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO image_items (itemId, data, description, locale) VALUES (?1, x'010203', 'Fast cat', 'en')",
            params![image_id],
        )
        .expect("insert image child");
        drop(conn);

        copy_base_database_without_images(&base_db, &localized_db).expect("copy stripped db");

        let conn = Connection::open(localized_db.as_std_path()).expect("open localized db");
        let image_items: i64 = conn
            .query_row("SELECT COUNT(*) FROM image_items", [], |row| row.get(0))
            .expect("count image children");
        let image_parent_items: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items WHERE contentType = 'image'",
                [],
                |row| row.get(0),
            )
            .expect("count image parents");
        let text_items: i64 = conn
            .query_row("SELECT COUNT(*) FROM text_items", [], |row| row.get(0))
            .expect("count text children");

        assert_eq!(image_items, 0);
        assert_eq!(image_parent_items, 0);
        assert_eq!(text_items, 1);
    }

    fn unlocalized_manifest_item() -> ManifestItem {
        ManifestItem {
            file: "landscape.heic".to_string(),
            thumbnail: "landscape_thumb.webp".to_string(),
            description_en: "landscape".to_string(),
            source_app: "Photos".to_string(),
            bundle_id: "com.apple.Photos".to_string(),
            offset_seconds: None,
            locale_files: BTreeMap::new(),
        }
    }

    fn localized_manifest_item() -> ManifestItem {
        let mut locale_files = BTreeMap::new();
        locale_files.insert(
            "es".to_string(),
            LocaleAsset {
                file: "fast_es.heic".to_string(),
                thumbnail: "fast_es_thumb.webp".to_string(),
            },
        );
        ManifestItem {
            file: "fast.heic".to_string(),
            thumbnail: "fast_thumb.webp".to_string(),
            description_en: "Fast cat".to_string(),
            source_app: "Photos".to_string(),
            bundle_id: "com.apple.Photos".to_string(),
            offset_seconds: None,
            locale_files,
        }
    }

    #[test]
    fn english_asset_uses_default_files_even_without_locale_entry() {
        let item = unlocalized_manifest_item();
        let asset = item
            .asset_for(MarketingLocale::En)
            .expect("english always resolves");
        assert_eq!(asset.file, "landscape.heic");
        assert_eq!(asset.thumbnail, "landscape_thumb.webp");
    }

    #[test]
    fn non_english_asset_returns_none_when_no_locale_variant_exists() {
        let item = unlocalized_manifest_item();
        assert!(item.asset_for(MarketingLocale::Es).is_none());
        assert!(item.asset_for(MarketingLocale::Ja).is_none());
    }

    #[test]
    fn non_english_asset_uses_locale_variant_when_present() {
        let item = localized_manifest_item();
        let asset = item
            .asset_for(MarketingLocale::Es)
            .expect("spanish variant present");
        assert_eq!(asset.file, "fast_es.heic");
        assert_eq!(asset.thumbnail, "fast_es_thumb.webp");

        // Locale without an entry still falls through to None.
        assert!(item.asset_for(MarketingLocale::Ja).is_none());
    }
}
