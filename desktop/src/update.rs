//! Updates: whether GitHub's newest release is newer than this copy, its setup downloaded and
//! checked, and that setup started.
//!
//! The toolkit does the reading and the showing (`mdshared_app::updater`: the manifest, the
//! versions, the states of the bar). It is not used to install: it swaps programs in place, and
//! this app's setup does more than copy them (it needs Claude closed, stops the installed bridge
//! and registers it again). So the setup itself runs, with its window, because only that can ask
//! for Claude to be closed; a silent run gives up instead.
//!
//! Nothing here starts by itself: the window calls [`App::start_updates`]; the tests and the
//! screenshots do not.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use mdshared_app::update::{verify_sha256, Version};
use mdshared_app::updater::{self, Fetch, Offer, Stage, Updates};

use crate::app::{sentence, App};
use crate::ui::Level;

pub const APP: updater::App = updater::App {
    name: "Claude Workers",
    version: env!("CARGO_PKG_VERSION"),
    manifest_url: "https://github.com/Kaan88/claude-workers/releases/latest/download/claude-workers-update.txt",
    // Debug builds only; the setup it names must still be this repository's release.
    manifest_env: "CLAUDE_WORKERS_UPDATE_MANIFEST",
    engine: None,
    extras: &[],
    uninstall_key: None,
};

/// The bar's height over the page.
pub const BAR_H: f32 = 40.0;

const MAX_SETUP_BYTES: u64 = 128 * 1024 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SETUP_PREFIX: &str = "claude-workers-setup-";
/// Beside the operator's settings, as `desktop-inference.json` is.
const PREFERENCE_FILE: &str = "desktop-updates.json";

/// What the updater's thread is asked to do.
#[derive(Debug)]
pub enum Task {
    Check { manual: bool },
    Prepare(Box<Offer>),
}

/// What it answers.
#[derive(Debug)]
pub enum Msg {
    Checked {
        manual: bool,
        result: Result<Option<Offer>, String>,
    },
    Prepared(Result<Setup, String>),
}

/// The window's transport for [`Task::run`].
pub fn fetch(url: &str, max_bytes: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    mdshared_fetch::fetch_file("claude-workers", url, max_bytes, timeout)
}

impl Task {
    /// Does it; blocking, so on a thread of its own.
    pub fn run(self, fetch: Fetch) -> Msg {
        match self {
            Task::Check { manual } => {
                let result = updater::check(&APP, fetch).and_then(|offer| match offer {
                    Some(offer) => setup_size(&offer).map(|_| Some(offer)),
                    None => Ok(None),
                });
                Msg::Checked { manual, result }
            }
            Task::Prepare(offer) => Msg::Prepared(
                updates_dir()
                    .ok_or_else(|| "LOCALAPPDATA is not set".to_string())
                    .and_then(|dir| prepare(&offer, &dir, fetch)),
            ),
        }
    }
}

fn setup_name(version: &Version) -> String {
    format!("{SETUP_PREFIX}{version}.exe")
}

/// The size of the setup an offer names. An offer of anything but the setup of that very release
/// is refused.
fn setup_size(offer: &Offer) -> Result<u64, String> {
    let (v, name) = (&offer.version, setup_name(&offer.version));
    if offer.app.url != format!("https://github.com/Kaan88/claude-workers/releases/download/v{v}/{name}") {
        return Err("the release names an unexpected setup".into());
    }
    offer
        .app
        .size()
        .filter(|size| *size <= MAX_SETUP_BYTES)
        .ok_or_else(|| "the release does not say how large its setup is".into())
}

fn updates_dir() -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    local.is_absolute().then(|| local.join("ClaudeWorkers").join("updates"))
}

/// A downloaded and checked setup. While this lives, the file cannot be changed or replaced, so
/// what starts is what was checked.
#[derive(Debug)]
pub struct Setup {
    path: PathBuf,
    _held: File,
}

impl Setup {
    /// Opens the setup's window (without its "This will install..." question).
    pub fn start(&self) -> std::io::Result<()> {
        let mut command = Command::new(&self.path);
        command.arg("/SP-");
        if let Some(dir) = self.path.parent() {
            command.current_dir(dir);
        }
        command.spawn().map(drop)
    }
}

/// Opened so that nobody else can write, rename or delete the file.
fn hold(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

fn prepare(offer: &Offer, dir: &Path, fetch: Fetch) -> Result<Setup, String> {
    let size = setup_size(offer)?;
    let bytes = fetch(&offer.app.url, size as usize, SETUP_TIMEOUT)?;
    let good = |bytes: &[u8]| bytes.len() as u64 == size && verify_sha256(bytes, &offer.app.sha256);
    if !good(&bytes) {
        return Err("the download is not the file the release describes".into());
    }
    let path = dir.join(setup_name(&offer.version));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| File::create(&path))
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()));
    written.map_err(|e| format!("the setup could not be saved: {e}"))?;
    drop(bytes);
    // Read again through the handle that now keeps others from changing it.
    let read = |file: &mut File| {
        let mut bytes = Vec::new();
        file.take(size + 1).read_to_end(&mut bytes)?;
        file.seek(SeekFrom::Start(0))?;
        Ok::<_, std::io::Error>(bytes)
    };
    let mut held = hold(&path).map_err(|e| format!("the setup could not be opened: {e}"))?;
    match read(&mut held) {
        Ok(bytes) if good(&bytes) => Ok(Setup { path, _held: held }),
        Ok(_) => Err("the saved setup was changed".into()),
        Err(e) => Err(format!("the setup could not be read: {e}")),
    }
}

/// Removes the setups earlier updates left. One that still runs stays.
fn clean_up(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(SETUP_PREFIX) && name.ends_with(".exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether the app looks for a new version when it starts: yes until it is switched off.
pub fn at_start(dir: &Path) -> bool {
    std::fs::read(dir.join(PREFERENCE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value["check_at_start"].as_bool())
        .unwrap_or(true)
}

fn save_at_start(dir: &Path, on: bool) -> Result<(), String> {
    let text = serde_json::json!({ "check_at_start": on }).to_string();
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(PREFERENCE_FILE), text))
        .map_err(|e| format!("Could not save the update setting: {e}"))
}

/// The update as the app has it.
#[derive(Default)]
pub struct State {
    pub updates: Updates,
    checking: bool,
    tasks: Vec<Task>,
}

impl App {
    /// The window opened: an installed copy removes old setups and, unless that is switched off,
    /// looks for a new version. A failed look says nothing.
    pub fn start_updates(&mut self) {
        if updater::installed_files(&APP).is_none() {
            return;
        }
        if let Some(dir) = updates_dir() {
            clean_up(&dir);
        }
        self.check_at_start();
    }

    fn check_at_start(&mut self) {
        if at_start(&self.conf.dir()) {
            self.queue_check(false);
        }
    }

    pub fn check_for_updates(&mut self) {
        self.queue_check(true);
    }

    fn queue_check(&mut self, manual: bool) {
        if !self.update.checking {
            self.update.checking = true;
            self.update.tasks.push(Task::Check { manual });
        }
    }

    pub fn set_updates_at_start(&mut self, on: bool) {
        if let Err(e) = save_at_start(&self.conf.dir(), on) {
            self.toast(e, Level::Bad);
        }
    }

    pub fn take_update_tasks(&mut self) -> Vec<Task> {
        std::mem::take(&mut self.update.tasks)
    }

    /// The bar's Update button.
    pub fn begin_update(&mut self) {
        if updater::installed_files(&APP).is_none() {
            self.toast(updater::NOT_INSTALLED, Level::Bad);
            return;
        }
        self.queue_setup();
    }

    fn queue_setup(&mut self) {
        if let Some(offer) = self.update.updates.begin() {
            self.update.tasks.push(Task::Prepare(Box::new(offer)));
        }
    }

    /// An answer of the updater's thread; the setup to start, once there is one.
    pub fn update_done(&mut self, msg: Msg) -> Option<Setup> {
        match msg {
            Msg::Checked { manual, result } => {
                self.update.checking = false;
                let level = if result.is_ok() { Level::Good } else { Level::Bad };
                if let Some(text) = self.update.updates.checked(&APP, manual, result) {
                    self.toast(text, level);
                }
                None
            }
            Msg::Prepared(Ok(setup)) => Some(setup),
            Msg::Prepared(Err(e)) => {
                self.update_failed(e);
                None
            }
        }
    }

    fn update_failed(&mut self, why: String) {
        let reason = sentence(&why);
        if let Some(text) = self.update.updates.finished(&APP, Err(why)) {
            self.toast(format!("{text} {reason}"), Level::Bad);
        }
    }

    /// The setup was started, or could not be. Either way the version is offered again: the
    /// setup can still be cancelled, and it closes this app when it goes on.
    pub fn setup_started(&mut self, started: std::io::Result<()>) {
        if let Err(e) = started {
            self.update_failed(format!("the setup did not start: {e}"));
            return;
        }
        if let Stage::Installing(offer) = self.update.updates.stage().clone() {
            self.update.updates = Updates::default();
            self.update.updates.checked(&APP, false, Ok(Some(offer)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Act;
    use mdshared_app::update::sha256_hex;
    use std::time::Instant;

    const BODY: &[u8] = b"a setup";

    /// As `packaging/inno/write-update-manifest.ps1` writes it.
    fn manifest(version: &str, repo: &str, size: usize) -> Vec<u8> {
        format!(
            "manifest: 1\nversion: {version}\nnotes: Faster.\n\
             windows-x86_64.asset: claude-workers-setup-{version}.exe\n\
             windows-x86_64.url: https://github.com/{repo}/releases/download/v{version}/claude-workers-setup-{version}.exe\n\
             windows-x86_64.sha256: {}\nwindows-x86_64.size: {size}\n",
            sha256_hex(BODY)
        )
        .into_bytes()
    }

    fn check(manifest: Vec<u8>) -> Result<Option<Offer>, String> {
        let answer = Task::Check { manual: true }.run(&move |_, _, _| Ok(manifest.clone()));
        match answer {
            Msg::Checked { result, .. } => result,
            other => panic!("{other:?}"),
        }
    }

    fn offer() -> Offer {
        check(manifest("99.0.0", "Kaan88/claude-workers", BODY.len()))
            .unwrap()
            .unwrap()
    }

    fn app() -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            dir.path().join("operator.conf"),
            mdshared_ui::theme::LIGHT,
            Instant::now(),
        );
        (app, dir)
    }

    /// In release CI read the actual assets before upload. In ordinary Windows tests
    /// run the same writer against a small stand-in, without downloading or launching anything.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn packaged_update_matches_the_setup() {
        let fixture = tempfile::tempdir().unwrap();
        let name = setup_name(&APP.current_version());
        let file = "claude-workers-update.txt";
        let dir = match std::env::var_os("CLAUDE_WORKERS_RELEASE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => {
                let dir = fixture.path();
                std::fs::write(dir.join(&name), BODY).unwrap();
                let writer = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../packaging/inno/write-update-manifest.ps1");
                let status = Command::new("pwsh")
                    .args(["-NoProfile", "-NonInteractive", "-File"])
                    .arg(writer)
                    .args(["-Version", APP.version, "-Setup"])
                    .arg(dir.join(&name))
                    .args(["-Notes", "Faster.", "-Out"])
                    .arg(dir.join(file))
                    .status()
                    .unwrap();
                assert!(status.success());
                dir.to_owned()
            }
        };
        let manifest = std::fs::read(dir.join(file)).unwrap();
        // Ask as an older app: the current build would ignore its own version.
        let older = Version::parse("0.0.1").unwrap();
        let offer = updater::offer(&APP, &manifest, &older)
            .unwrap()
            .expect("no Windows update offered");
        assert_eq!(offer.version, APP.current_version());
        use mdshared_app::update::{Platform, UpdateManifest};
        let parsed = UpdateManifest::parse(&manifest).unwrap();
        assert_eq!(parsed.asset(Platform::WindowsX64).unwrap().name, name);
        let setup = std::fs::read(dir.join(name)).unwrap();
        assert_eq!(setup_size(&offer).unwrap(), setup.len() as u64);
        assert!(verify_sha256(&setup, &offer.app.sha256));
    }

    #[test]
    fn only_the_setup_of_a_newer_release_is_offered() {
        assert_eq!(offer().version.to_string(), "99.0.0");
        assert_eq!(
            check(manifest(APP.version, "Kaan88/claude-workers", BODY.len())),
            Ok(None)
        );
        assert!(check(manifest("99.0.0", "someone/claude-workers", BODY.len())).is_err());
        assert!(check(manifest(
            "99.0.0",
            "Kaan88/claude-workers",
            MAX_SETUP_BYTES as usize + 1
        ))
        .is_err());
        let sizeless = String::from_utf8(manifest("99.0.0", "Kaan88/claude-workers", 1)).unwrap();
        assert!(check(sizeless.replace("windows-x86_64.size: 1\n", "").into_bytes()).is_err());
    }

    #[test]
    fn a_wrong_download_is_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        for wrong in [&b"a setuq"[..], b"a setup and more", b""] {
            assert!(prepare(&offer(), dir.path(), &|_, _, _| Ok(wrong.to_vec())).is_err());
        }
        assert!(prepare(&offer(), dir.path(), &|_, _, _| Err("no network".into())).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_checked_setup_cannot_be_changed_until_it_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let setup = prepare(&offer(), dir.path(), &|_, _, _| Ok(BODY.to_vec())).unwrap();
        let path = dir.path().join("claude-workers-setup-99.0.0.exe");
        assert_eq!(std::fs::read(&path).unwrap(), BODY);
        #[cfg(windows)]
        {
            assert!(std::fs::write(&path, b"other").is_err());
            assert!(std::fs::rename(&path, dir.path().join("moved.exe")).is_err());
            clean_up(dir.path());
            assert_eq!(std::fs::read(&path).unwrap(), BODY);
        }
        drop(setup);
        std::fs::write(dir.path().join("notes.txt"), "kept").unwrap();
        clean_up(dir.path());
        assert!(!path.exists() && dir.path().join("notes.txt").exists());
    }

    /// The lock of [`Setup`] must not keep Windows from starting the file.
    #[cfg(windows)]
    #[test]
    fn a_held_program_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("where.exe");
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        std::fs::copy(windows.join(r"System32\where.exe"), &path).unwrap();
        let setup = Setup {
            _held: hold(&path).unwrap(),
            path,
        };
        setup.start().unwrap();
    }

    #[test]
    fn the_bar_offers_downloads_once_and_offers_again_after_a_failure() {
        let (mut app, _dir) = app();
        app.update_done(Msg::Checked {
            manual: false,
            result: Ok(Some(offer())),
        });
        assert!(matches!(app.update.updates.bar(), Some(Stage::Available(_))));
        app.queue_setup();
        app.queue_setup();
        assert_eq!(app.take_update_tasks().len(), 1);
        assert!(app.update_done(Msg::Prepared(Err("no network".into()))).is_none());
        assert!(app.toasts.last().unwrap().text.ends_with("No network."));
        assert!(matches!(app.update.updates.bar(), Some(Stage::Available(_))));
        // Started: the setup can still be cancelled, so nothing says it is installed.
        app.queue_setup();
        app.setup_started(Ok(()));
        assert!(matches!(app.update.updates.bar(), Some(Stage::Available(_))));
        app.activate(Act::UpdateDismiss);
        assert!(app.update.updates.bar().is_none());
    }

    #[test]
    fn only_a_look_that_was_asked_for_speaks_when_there_is_nothing() {
        let (mut app, _dir) = app();
        for result in [Ok(None), Err("offline".to_string())] {
            app.update_done(Msg::Checked { manual: false, result });
        }
        assert!(app.toasts.is_empty());
        app.update_done(Msg::Checked {
            manual: true,
            result: Ok(None),
        });
        assert!(app.toasts[0].text.contains("newest version"));
    }

    #[test]
    fn the_look_at_start_can_be_switched_off() {
        let (mut app, dir) = app();
        app.check_at_start();
        assert!(matches!(app.take_update_tasks()[..], [Task::Check { manual: false }]));
        app.update.checking = false;
        app.set_updates_at_start(false);
        assert!(!at_start(dir.path()));
        app.check_at_start();
        assert!(app.take_update_tasks().is_empty());
        app.check_for_updates();
        assert!(matches!(app.take_update_tasks()[..], [Task::Check { manual: true }]));
        app.set_updates_at_start(true);
        assert!(at_start(dir.path()));
    }

    #[test]
    fn the_bar_is_drawn_over_the_page_with_its_buttons() {
        let (mut app, _dir) = app();
        let paint = |app: &mut App| {
            let mut gfx = mdshared_ui::gfx::Gfx::new();
            let mut bmp = mdshared_text::Bitmap::new(1180, 780);
            let mut p = mdshared_ui::gfx::Painter::new(&mut bmp, &mut gfx, 1.0);
            app.paint(&mut p, 1180.0, 780.0, true, false);
        };
        let has = |app: &App, act: Act| app.hits.iter().any(|(_, a)| *a == act);
        paint(&mut app);
        let top = app.view.y;
        assert!(!has(&app, Act::UpdateGo));
        app.update_done(Msg::Checked {
            manual: false,
            result: Ok(Some(offer())),
        });
        paint(&mut app);
        assert_eq!(app.view.y, top + BAR_H);
        assert!(has(&app, Act::UpdateGo) && has(&app, Act::UpdateDismiss));
        app.queue_setup();
        paint(&mut app);
        assert!(
            !has(&app, Act::UpdateGo) && !has(&app, Act::UpdateDismiss),
            "downloading"
        );
    }
}
