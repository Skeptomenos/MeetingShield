//! Opening a meeting link in the person's chosen browser and profile.
//!
//! The product rule from `docs/TECH.md`: a branded browser must open the link in the selected
//! profile even when that browser is already running. `open -b` does not forward a profile to a
//! running instance, so a profile launch starts the browser's own binary with
//! `--profile-directory=<id>`.
//!
//! The filesystem and process calls sit behind [`Environment`], so every command line is
//! verified in tests without opening anything.

use std::io;
use std::path::{Path, PathBuf};

use super::exec::Runner;

/// The browsers Meeting Shield can target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Browser {
    SystemDefault,
    Safari,
    Chrome,
    Arc,
    Chromium,
}

impl Browser {
    /// Every selectable browser, in settings order.
    pub const ALL: [Self; 5] = [
        Self::SystemDefault,
        Self::Safari,
        Self::Chrome,
        Self::Arc,
        Self::Chromium,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::SystemDefault => "System Default",
            Self::Safari => "Safari",
            Self::Chrome => "Google Chrome",
            Self::Arc => "Arc",
            Self::Chromium => "Chromium",
        }
    }

    pub fn bundle_id(self) -> Option<&'static str> {
        match self {
            Self::SystemDefault => None,
            Self::Safari => Some("com.apple.Safari"),
            Self::Chrome => Some("com.google.Chrome"),
            Self::Arc => Some("company.thebrowser.Browser"),
            Self::Chromium => Some("org.chromium.Chromium"),
        }
    }

    /// Whether the browser stores several profiles that a launch can select.
    pub fn supports_profiles(self) -> bool {
        matches!(self, Self::Chrome | Self::Arc | Self::Chromium)
    }

    /// The `.app` bundle name inside `/Applications`, `~/Applications` or `/System/Applications`.
    pub fn app_bundle_name(self) -> Option<&'static str> {
        match self {
            Self::SystemDefault => None,
            Self::Safari => Some("Safari.app"),
            Self::Chrome => Some("Google Chrome.app"),
            Self::Arc => Some("Arc.app"),
            Self::Chromium => Some("Chromium.app"),
        }
    }

    /// The bundle's main executable name, used for a profile launch.
    pub fn executable_name(self) -> Option<&'static str> {
        match self {
            Self::SystemDefault => None,
            Self::Safari => Some("Safari"),
            Self::Chrome => Some("Google Chrome"),
            Self::Arc => Some("Arc"),
            Self::Chromium => Some("Chromium"),
        }
    }

    /// The directory that holds this browser's profiles.
    pub fn profile_root(self, home: &Path) -> Option<PathBuf> {
        let relative = match self {
            Self::Chrome => "Library/Application Support/Google/Chrome",
            Self::Arc => "Library/Application Support/Arc/User Data",
            Self::Chromium => "Library/Application Support/Chromium",
            Self::SystemDefault | Self::Safari => return None,
        };
        Some(home.join(relative))
    }
}

/// The browser and optional profile a meeting link opens in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub browser: Browser,
    pub profile_id: Option<String>,
}

impl Selection {
    pub fn system_default() -> Self {
        Self {
            browser: Browser::SystemDefault,
            profile_id: None,
        }
    }

    pub fn new(browser: Browser) -> Self {
        Self {
            browser,
            profile_id: None,
        }
    }

    pub fn with_profile(browser: Browser, profile_id: impl Into<String>) -> Self {
        Self {
            browser,
            profile_id: Some(profile_id.into()),
        }
    }
}

/// A resolved launch target: the profile is dropped for browsers that cannot select one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub browser: Browser,
    pub profile_id: Option<String>,
    pub bundle_id: Option<&'static str>,
}

impl Target {
    /// What the settings surface and warning copy call this target.
    pub fn display_name(&self) -> String {
        match (&self.profile_id, self.browser.supports_profiles()) {
            (Some(profile), true) => format!("{} ({profile})", self.browser.display_name()),
            _ => self.browser.display_name().to_owned(),
        }
    }
}

/// Resolves a stored selection into a launch target.
pub fn resolve(selection: &Selection) -> Target {
    let browser = selection.browser;
    Target {
        browser,
        profile_id: if browser.supports_profiles() {
            selection.profile_id.clone()
        } else {
            None
        },
        bundle_id: browser.bundle_id(),
    }
}

/// One profile in a Chromium-family browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub display_name: String,
    pub browser: Browser,
    pub path: PathBuf,
}

/// Lists the profiles Chromium-family browsers keep on disk, sorted by directory name.
pub fn profiles(environment: &dyn Environment, browser: Browser) -> Vec<Profile> {
    let Some(root) = browser.profile_root(&environment.home()) else {
        return Vec::new();
    };
    let Ok(names) = environment.list(&root) else {
        return Vec::new();
    };

    let mut profiles: Vec<Profile> = names
        .into_iter()
        .filter(|name| {
            name == "Default" || name.starts_with("Profile ") || name.starts_with("Person ")
        })
        .map(|id| {
            let path = root.join(&id);
            let display_name = environment
                .read(&path.join("Preferences"))
                .ok()
                .map(|preferences| profile_display_name(&preferences, &id))
                .unwrap_or_else(|| id.clone());
            Profile {
                id,
                display_name,
                browser,
                path,
            }
        })
        .collect();
    profiles.sort_by(|left, right| left.id.cmp(&right.id));
    profiles
}

/// Reads the person's own profile name from Chromium's `Preferences` JSON.
///
/// The directory name ("Profile 2") means nothing to a person; the `profile.name` value is what
/// Chrome's profile menu shows. Anything unreadable, nested under another shape, or empty falls
/// back to the directory name.
pub fn profile_display_name(preferences: &str, fallback: &str) -> String {
    // `rune` re-exports its JSON parser under the crate's own name.
    let Ok(value) = rune::rune_json::parse_owned(preferences) else {
        return fallback.to_owned();
    };
    let Some(rune::rune_json::Value::String(name)) = value.pointer("/profile/name") else {
        return fallback.to_owned();
    };
    let name = name.trim();
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name.to_owned()
    }
}

/// Whether `profile_id` still exists for `browser`.
pub fn has_profile(environment: &dyn Environment, profile_id: &str, browser: Browser) -> bool {
    profiles(environment, browser)
        .iter()
        .any(|profile| profile.id == profile_id)
}

/// The exact launch to perform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchCommand {
    /// Ask the system to open the URL in the default browser.
    SystemDefault { url: String },
    /// `open -b <bundle> <url>`.
    OpenTool { bundle_id: String, url: String },
    /// Start the browser binary with its profile flag.
    DirectExec {
        executable: PathBuf,
        args: Vec<String>,
    },
}

/// Builds the launch command without running it.
pub fn command(
    environment: &dyn Environment,
    url: &str,
    target: &Target,
) -> Result<LaunchCommand, LaunchError> {
    ensure_openable(url)?;

    let Some(bundle_id) = target.bundle_id else {
        return Ok(LaunchCommand::SystemDefault {
            url: url.to_owned(),
        });
    };

    if let Some(profile_id) = target.profile_id.as_deref()
        && target.browser.supports_profiles()
    {
        let Some(executable) = environment.executable(target.browser) else {
            return Err(LaunchError::BrowserNotInstalled(
                target.browser.display_name(),
            ));
        };
        return Ok(LaunchCommand::DirectExec {
            executable,
            args: vec![format!("--profile-directory={profile_id}"), url.to_owned()],
        });
    }

    Ok(LaunchCommand::OpenTool {
        bundle_id: bundle_id.to_owned(),
        url: url.to_owned(),
    })
}

/// Runs a launch command.
pub fn execute(environment: &dyn Environment, command: &LaunchCommand) -> Result<(), LaunchError> {
    match command {
        LaunchCommand::SystemDefault { url } => environment.open_url(url),
        LaunchCommand::OpenTool { bundle_id, url } => environment.open_url_with(bundle_id, url),
        LaunchCommand::DirectExec { executable, args } => environment.spawn(executable, args),
    }
}

/// What happened when a meeting link opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingLaunch {
    pub opened_url: String,
    pub target: Target,
    pub used_fallback_profile: bool,
    /// Person-facing copy when a fallback was used.
    pub warning: Option<String>,
}

impl MeetingLaunch {
    /// The browser name the fallback strip shows after "Opened in".
    pub fn opened_in(&self) -> String {
        self.target.display_name()
    }
}

/// What the fallback strip shows after one join attempt.
///
/// Every attempt produces one of these, so a failed non-urgent join is visible to the person
/// instead of disappearing into a dropped `Result`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinPresentation {
    /// The browser shown after "Opened in"; empty when nothing opened.
    pub opened_in: String,
    /// A fallback the person should know about, while the meeting did open.
    pub warning: Option<String>,
    /// Why the meeting did not open.
    pub error: Option<String>,
}

impl JoinPresentation {
    /// A successful join.
    pub fn opened(result: &MeetingLaunch) -> Self {
        Self {
            opened_in: result.opened_in(),
            warning: result.warning.clone(),
            error: None,
        }
    }

    /// A join that did not open the meeting.
    pub fn failed(error: &LaunchError) -> Self {
        Self {
            opened_in: String::new(),
            warning: None,
            error: Some(error.to_string()),
        }
    }

    /// Maps a launch result without losing a failure.
    pub fn from_result(result: Result<MeetingLaunch, LaunchError>) -> Self {
        match result {
            Ok(launch) => Self::opened(&launch),
            Err(error) => Self::failed(&error),
        }
    }

    pub fn is_failure(&self) -> bool {
        self.error.is_some()
    }

    /// The line the strip shows under its title, if any.
    pub fn detail(&self) -> Option<&str> {
        self.error.as_deref().or(self.warning.as_deref())
    }
}

/// Opens a meeting link and always returns something the fallback strip can show.
///
/// Urgent joins fall back the way [`launch`] describes; a calm join that fails returns the
/// reason in [`JoinPresentation::error`] so the surface shows "Meeting did not open".
pub fn present(
    environment: &dyn Environment,
    url: &str,
    selection: &Selection,
    urgent: bool,
) -> JoinPresentation {
    JoinPresentation::from_result(launch(environment, url, selection, urgent))
}

/// Opens a meeting link, with the safe fallbacks required for urgent joins.
///
/// - A profile that no longer exists: urgent joins open the browser's default profile and say
///   so; other joins fail with [`LaunchError::ProfileNotFound`].
/// - A branded browser that will not start: urgent joins open the system default browser and
///   say so; other joins fail with the original error.
pub fn launch(
    environment: &dyn Environment,
    url: &str,
    selection: &Selection,
    urgent: bool,
) -> Result<MeetingLaunch, LaunchError> {
    ensure_openable(url)?;

    let mut target = resolve(selection);
    let mut used_fallback_profile = false;
    let mut warning = None;

    if let Some(profile_id) = target.profile_id.clone()
        && !has_profile(environment, &profile_id, target.browser)
    {
        if urgent {
            target.profile_id = None;
            used_fallback_profile = true;
            warning = Some(format!(
                "Couldn't open {profile_id}; opened {} default.",
                target.browser.display_name()
            ));
        } else {
            return Err(LaunchError::ProfileNotFound(profile_id));
        }
    }

    let launch_command = command(environment, url, &target)?;
    match execute(environment, &launch_command) {
        Ok(()) => Ok(MeetingLaunch {
            opened_url: url.to_owned(),
            target,
            used_fallback_profile,
            warning,
        }),
        Err(error) => {
            if !urgent || target.browser == Browser::SystemDefault {
                return Err(error);
            }
            environment.open_url(url)?;
            Ok(MeetingLaunch {
                opened_url: url.to_owned(),
                target: resolve(&Selection::system_default()),
                used_fallback_profile: true,
                warning: Some(format!(
                    "Couldn't open {}; opened your default browser instead.",
                    target.browser.display_name()
                )),
            })
        }
    }
}

fn ensure_openable(url: &str) -> Result<(), LaunchError> {
    if is_openable_url(url) {
        Ok(())
    } else {
        Err(LaunchError::InvalidUrl(url.to_owned()))
    }
}

/// Whether a meeting link is an `http`/`https` URL this app may hand to a browser.
///
/// Only web links open: a `file:`, `javascript:` or custom-app scheme is refused before
/// anything starts.
pub fn is_openable_url(url: &str) -> bool {
    if url.is_empty()
        || url
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.is_empty()
}

/// Why a meeting link did not open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchError {
    InvalidUrl(String),
    ProfileNotFound(String),
    BrowserNotInstalled(&'static str),
    LaunchFailed(String),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(url) => write!(f, "not a web link: {url}"),
            Self::ProfileNotFound(profile) => write!(f, "Browser profile not found: {profile}"),
            Self::BrowserNotInstalled(browser) => write!(f, "{browser} is not installed."),
            Self::LaunchFailed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for LaunchError {}

/// The filesystem and process surface a launch needs. Tests replace it.
pub trait Environment {
    fn home(&self) -> PathBuf;
    fn list(&self, directory: &Path) -> io::Result<Vec<String>>;
    fn read(&self, path: &Path) -> io::Result<String>;
    /// The browser's main executable, when the app is installed.
    fn executable(&self, browser: Browser) -> Option<PathBuf>;
    fn open_url(&self, url: &str) -> Result<(), LaunchError>;
    fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), LaunchError>;
    fn spawn(&self, executable: &Path, args: &[String]) -> Result<(), LaunchError>;
}

/// The real host: installed apps under the standard application folders and `open(1)`.
#[derive(Clone, Copy, Debug)]
pub struct Mac<R: Runner> {
    runner: R,
}

impl<R: Runner> Mac<R> {
    /// Names the live host: installed apps, the real `home`, and `open(1)`.
    pub fn live(runner: R) -> Self {
        Self { runner }
    }
}

impl<R: Runner> Environment for Mac<R> {
    fn home(&self) -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
    }

    fn list(&self, directory: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn executable(&self, browser: Browser) -> Option<PathBuf> {
        let bundle = browser.app_bundle_name()?;
        let executable = browser.executable_name()?;
        let mut folders = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications"),
        ];
        let home = self.home();
        if !home.as_os_str().is_empty() {
            folders.insert(0, home.join("Applications"));
        }
        folders
            .into_iter()
            .map(|folder| folder.join(bundle).join("Contents/MacOS").join(executable))
            .find(|candidate| candidate.is_file())
    }

    fn open_url(&self, url: &str) -> Result<(), LaunchError> {
        self.run_open(&[url.to_owned()])
    }

    fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), LaunchError> {
        self.run_open(&["-b".to_owned(), bundle_id.to_owned(), url.to_owned()])
    }

    fn spawn(&self, executable: &Path, args: &[String]) -> Result<(), LaunchError> {
        self.runner
            .spawn_detached(&executable.to_string_lossy(), args)
            .map_err(|error| LaunchError::LaunchFailed(error.to_string()))
    }
}

impl<R: Runner> Mac<R> {
    fn run_open(&self, args: &[String]) -> Result<(), LaunchError> {
        let output = self
            .runner
            .run("/usr/bin/open", args)
            .map_err(|error| LaunchError::LaunchFailed(error.to_string()))?;
        if output.success {
            Ok(())
        } else {
            let detail = if output.stderr.trim().is_empty() {
                format!("open exited with {:?}", output.code)
            } else {
                output.stderr.trim().to_owned()
            };
            Err(LaunchError::LaunchFailed(detail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io;

    #[derive(Default)]
    struct FakeEnvironment {
        home: PathBuf,
        directories: HashMap<PathBuf, Vec<String>>,
        files: HashMap<PathBuf, String>,
        executables: HashMap<Browser, PathBuf>,
        calls: RefCell<Vec<String>>,
        fail_open: bool,
        fail_spawn: bool,
    }

    impl FakeEnvironment {
        fn with_profiles() -> Self {
            let home = PathBuf::from("/Users/test");
            let chrome_root = home.join("Library/Application Support/Google/Chrome");
            let mut directories = HashMap::new();
            directories.insert(
                chrome_root.clone(),
                vec![
                    "Default".to_owned(),
                    "Profile 2".to_owned(),
                    "Person 1".to_owned(),
                    "Guest Profile".to_owned(),
                    "System Profile".to_owned(),
                    "Crashpad".to_owned(),
                ],
            );
            let mut files = HashMap::new();
            files.insert(
                chrome_root.join("Default/Preferences"),
                r#"{"profile":{"name":"Work"}}"#.to_owned(),
            );
            files.insert(
                chrome_root.join("Profile 2/Preferences"),
                r#"{"profile":{"name":"Personal"}}"#.to_owned(),
            );
            Self {
                home,
                directories,
                files,
                ..Self::default()
            }
        }
    }

    impl Environment for FakeEnvironment {
        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn list(&self, directory: &Path) -> io::Result<Vec<String>> {
            self.directories
                .get(directory)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no directory"))
        }

        fn read(&self, path: &Path) -> io::Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no file"))
        }

        fn executable(&self, browser: Browser) -> Option<PathBuf> {
            self.executables.get(&browser).cloned()
        }

        fn open_url(&self, url: &str) -> Result<(), LaunchError> {
            self.calls.borrow_mut().push(format!("open {url}"));
            if self.fail_open {
                return Err(LaunchError::LaunchFailed("no browser".into()));
            }
            Ok(())
        }

        fn open_url_with(&self, bundle_id: &str, url: &str) -> Result<(), LaunchError> {
            self.calls
                .borrow_mut()
                .push(format!("open -b {bundle_id} {url}"));
            if self.fail_open {
                return Err(LaunchError::LaunchFailed("no browser".into()));
            }
            Ok(())
        }

        fn spawn(&self, executable: &Path, args: &[String]) -> Result<(), LaunchError> {
            self.calls
                .borrow_mut()
                .push(format!("{} {}", executable.display(), args.join(" ")));
            if self.fail_spawn {
                return Err(LaunchError::LaunchFailed("exec failed".into()));
            }
            Ok(())
        }
    }

    const MEET: &str = "https://meet.google.com/abc-defg-hij";

    #[test]
    fn lists_only_real_chromium_profiles_sorted_by_directory() {
        let environment = FakeEnvironment::with_profiles();

        let profiles = profiles(&environment, Browser::Chrome);

        let ids: Vec<&str> = profiles.iter().map(|profile| profile.id.as_str()).collect();
        assert_eq!(ids, ["Default", "Person 1", "Profile 2"]);
    }

    #[test]
    fn shows_the_profile_name_the_person_chose() {
        let environment = FakeEnvironment::with_profiles();

        let profiles = profiles(&environment, Browser::Chrome);

        assert_eq!(profiles[0].display_name, "Work");
        assert_eq!(profiles[1].display_name, "Person 1");
        assert_eq!(profiles[2].display_name, "Personal");
    }

    #[test]
    fn a_missing_profile_directory_lists_nothing() {
        let environment = FakeEnvironment::default();

        assert!(profiles(&environment, Browser::Chrome).is_empty());
        assert!(profiles(&environment, Browser::Arc).is_empty());
        assert!(profiles(&environment, Browser::Safari).is_empty());
        assert!(profiles(&environment, Browser::SystemDefault).is_empty());
    }

    #[test]
    fn reads_a_nested_profile_name() {
        let preferences = r#"{"account_info":[{"email":"a@b.c"}],"profile":{"name":" Consulting ","exit_type":"Normal"}}"#;

        assert_eq!(profile_display_name(preferences, "Profile 3"), "Consulting");
    }

    #[test]
    fn escapes_and_empty_names_fall_back_to_the_directory() {
        assert_eq!(
            profile_display_name(r#"{"profile":{"name":"R&D \"Lab\""}}"#, "Default"),
            "R&D \"Lab\""
        );
        assert_eq!(
            profile_display_name(r#"{"profile":{"name":"   "}}"#, "Profile 2"),
            "Profile 2"
        );
        assert_eq!(
            profile_display_name(r#"{"profile":{"name":null}}"#, "Default"),
            "Default"
        );
        assert_eq!(
            profile_display_name(r#"{"profile":{"other":1}}"#, "Default"),
            "Default"
        );
        assert_eq!(profile_display_name("not json", "Default"), "Default");
    }

    #[test]
    fn resolving_drops_a_profile_for_browsers_without_profiles() {
        let target = resolve(&Selection::with_profile(Browser::Safari, "Default"));

        assert_eq!(target.profile_id, None);
        assert_eq!(target.bundle_id, Some("com.apple.Safari"));
    }

    #[test]
    fn resolving_keeps_a_profile_for_chromium_browsers() {
        let target = resolve(&Selection::with_profile(Browser::Chrome, "Profile 2"));

        assert_eq!(target.profile_id.as_deref(), Some("Profile 2"));
        assert_eq!(target.display_name(), "Google Chrome (Profile 2)");
    }

    #[test]
    fn a_system_default_launch_asks_the_system() {
        let environment = FakeEnvironment::default();
        let target = resolve(&Selection::system_default());

        let command = command(&environment, MEET, &target).unwrap();

        assert_eq!(
            command,
            LaunchCommand::SystemDefault {
                url: MEET.to_owned()
            }
        );
        execute(&environment, &command).unwrap();
        assert_eq!(
            environment.calls.borrow().as_slice(),
            [format!("open {MEET}")]
        );
    }

    #[test]
    fn a_branded_browser_without_a_profile_opens_through_its_bundle() {
        let environment = FakeEnvironment::default();
        let target = resolve(&Selection::new(Browser::Chrome));

        let command = command(&environment, MEET, &target).unwrap();

        assert_eq!(
            command,
            LaunchCommand::OpenTool {
                bundle_id: "com.google.Chrome".to_owned(),
                url: MEET.to_owned(),
            }
        );
        execute(&environment, &command).unwrap();
        assert_eq!(
            environment.calls.borrow().as_slice(),
            [format!("open -b com.google.Chrome {MEET}")]
        );
    }

    #[test]
    fn a_profile_launch_starts_the_browser_binary() {
        let mut environment = FakeEnvironment::default();
        environment.executables.insert(
            Browser::Chrome,
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        );
        let target = resolve(&Selection::with_profile(Browser::Chrome, "Profile 2"));

        let command = command(&environment, MEET, &target).unwrap();

        assert_eq!(
            command,
            LaunchCommand::DirectExec {
                executable: PathBuf::from(
                    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
                ),
                args: vec!["--profile-directory=Profile 2".to_owned(), MEET.to_owned(),],
            }
        );
        execute(&environment, &command).unwrap();
        assert_eq!(
            environment.calls.borrow().as_slice(),
            [format!(
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --profile-directory=Profile 2 {MEET}"
            )]
        );
    }

    #[test]
    fn a_missing_browser_bundle_is_reported_for_a_profile_launch() {
        let environment = FakeEnvironment::default();
        let target = resolve(&Selection::with_profile(Browser::Arc, "Default"));

        assert_eq!(
            command(&environment, MEET, &target),
            Err(LaunchError::BrowserNotInstalled("Arc"))
        );
    }

    #[test]
    fn a_stored_profile_opens_its_meeting() {
        let mut environment = FakeEnvironment::with_profiles();
        environment.executables.insert(
            Browser::Chrome,
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        );

        let launch = launch(
            &environment,
            MEET,
            &Selection::with_profile(Browser::Chrome, "Profile 2"),
            false,
        )
        .unwrap();

        assert_eq!(launch.opened_url, MEET);
        assert_eq!(launch.target.display_name(), "Google Chrome (Profile 2)");
        assert_eq!(launch.warning, None);
        assert!(!launch.used_fallback_profile);
    }

    #[test]
    fn an_urgent_join_falls_back_when_the_profile_disappeared() {
        let environment = FakeEnvironment::with_profiles();

        let launch = launch(
            &environment,
            MEET,
            &Selection::with_profile(Browser::Chrome, "Profile 9"),
            true,
        )
        .unwrap();

        assert_eq!(launch.target.browser, Browser::Chrome);
        assert_eq!(launch.target.profile_id, None);
        assert!(launch.used_fallback_profile);
        assert_eq!(
            launch.warning.as_deref(),
            Some("Couldn't open Profile 9; opened Google Chrome default.")
        );
        assert_eq!(
            environment.calls.borrow().as_slice(),
            [format!("open -b com.google.Chrome {MEET}")]
        );
    }

    #[test]
    fn a_calm_join_reports_the_missing_profile() {
        let environment = FakeEnvironment::with_profiles();

        assert_eq!(
            launch(
                &environment,
                MEET,
                &Selection::with_profile(Browser::Chrome, "Profile 9"),
                false
            ),
            Err(LaunchError::ProfileNotFound("Profile 9".to_owned()))
        );
        assert!(environment.calls.borrow().is_empty());
    }

    #[test]
    fn an_urgent_join_falls_back_to_the_system_browser() {
        let mut environment = FakeEnvironment::with_profiles();
        environment.executables.insert(
            Browser::Chrome,
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        );
        environment.fail_spawn = true;

        let launch = launch(
            &environment,
            MEET,
            &Selection::with_profile(Browser::Chrome, "Default"),
            true,
        )
        .unwrap();

        assert_eq!(launch.target.browser, Browser::SystemDefault);
        assert!(launch.used_fallback_profile);
        assert_eq!(
            launch.warning.as_deref(),
            Some("Couldn't open Google Chrome; opened your default browser instead.")
        );
        assert_eq!(
            environment.calls.borrow().as_slice(),
            [
                format!(
                    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --profile-directory=Default {MEET}"
                ),
                format!("open {MEET}"),
            ]
        );
    }

    #[test]
    fn a_calm_join_reports_the_launch_failure() {
        let environment = FakeEnvironment {
            fail_open: true,
            ..FakeEnvironment::default()
        };

        assert_eq!(
            launch(&environment, MEET, &Selection::new(Browser::Chrome), false),
            Err(LaunchError::LaunchFailed("no browser".into()))
        );
    }

    #[test]
    fn refuses_anything_that_is_not_a_web_link() {
        let environment = FakeEnvironment::default();
        let selection = Selection::system_default();

        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "https://meet.google.com/a b",
            "meet.google.com/abc",
            "",
        ] {
            assert_eq!(
                launch(&environment, url, &selection, true),
                Err(LaunchError::InvalidUrl(url.to_owned())),
                "{url}"
            );
        }
        assert!(environment.calls.borrow().is_empty());
    }

    #[test]
    fn accepts_http_and_https_links() {
        assert!(is_openable_url("https://meet.google.com/abc-defg-hij"));
        assert!(is_openable_url("http://localhost:8080/room?x=1#top"));
        assert!(is_openable_url("HTTPS://example.com"));
    }

    #[test]
    fn a_successful_join_presents_the_browser_and_its_warning() {
        let environment = FakeEnvironment::with_profiles();

        let presentation = present(
            &environment,
            MEET,
            &Selection::with_profile(Browser::Chrome, "Profile 9"),
            true,
        );

        assert_eq!(presentation.opened_in, "Google Chrome");
        assert!(!presentation.is_failure());
        assert_eq!(
            presentation.warning.as_deref(),
            Some("Couldn't open Profile 9; opened Google Chrome default.")
        );
        assert_eq!(
            presentation.detail(),
            Some("Couldn't open Profile 9; opened Google Chrome default.")
        );
    }

    #[test]
    fn a_failed_nonurgent_join_stays_visible() {
        let environment = FakeEnvironment::with_profiles();

        let presentation = present(
            &environment,
            MEET,
            &Selection::with_profile(Browser::Chrome, "Profile 9"),
            false,
        );

        assert!(presentation.is_failure());
        assert_eq!(presentation.opened_in, "");
        assert_eq!(
            presentation.error.as_deref(),
            Some("Browser profile not found: Profile 9")
        );
        assert_eq!(
            presentation.detail(),
            Some("Browser profile not found: Profile 9")
        );
    }

    #[test]
    fn a_refused_link_is_visible_too() {
        let environment = FakeEnvironment::default();

        let presentation = present(
            &environment,
            "file:///etc/passwd",
            &Selection::system_default(),
            true,
        );

        assert!(presentation.is_failure());
        assert_eq!(
            presentation.error.as_deref(),
            Some("not a web link: file:///etc/passwd")
        );
    }

    #[test]
    fn explains_launch_failures_to_the_person() {
        assert_eq!(
            LaunchError::ProfileNotFound("Profile 2".into()).to_string(),
            "Browser profile not found: Profile 2"
        );
        assert_eq!(
            LaunchError::BrowserNotInstalled("Arc").to_string(),
            "Arc is not installed."
        );
        assert_eq!(
            LaunchError::InvalidUrl("file:///x".into()).to_string(),
            "not a web link: file:///x"
        );
    }
}
