//! Finds, downloads and installs newer versions. What's offered comes from a
//! list in the public downloads repo. The list is signed with a key kept off
//! GitHub and holds a checksum of each file, so nothing else can be installed
//! even if the downloads repo were taken over.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ring::{digest, signature};
use serde::Deserialize;

const DOWNLOADS: &str = "https://github.com/almasumdev/deskmesh-downloads/releases";
/// Checks the signature on the list of files. The private half is only on the
/// computer that publishes releases.
const PUBLIC_KEY: &str = "e59b686d1377270ac5972902647a27a2d0a26cd5c8c0298421c70deb1d5812f6";

/// How long after starting to check first, so it never slows starting up.
pub const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// More than any list of files could need.
const LARGEST_LIST: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Download {
    /// Which kind of computer it's for, as in `file_kinds`.
    pub kind: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// The signed list of what a release offers.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct List {
    version: String,
    #[serde(default)]
    file: Vec<Download>,
}

/// A newer version this computer can install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub download: Download,
}

/// The page describing a version.
pub fn notes_page(version: &str) -> String {
    format!("{DOWNLOADS}/tag/v{version}")
}

/// What stops a download or an install that's waiting for permission.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    running: Mutex<Option<Child>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            let _ = child.kill();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Waits for a program to end, unless cancelled first.
    fn run(&self, mut child: Child, mut while_waiting: impl FnMut()) -> Result<bool, String> {
        {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            // Cancelled before it started: it doesn't go on.
            if self.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(false);
            }
            *running = Some(child);
        }
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(child) = running.as_mut() else {
                return Err("lost track of the program".to_string());
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    *running = None;
                    return Ok(status.success());
                }
                Ok(None) => {}
                Err(e) => return Err(e.to_string()),
            }
            drop(running);
            while_waiting();
        }
    }
}

/// Where the list of files is. A development build can be pointed at a test
/// server. The list must still be signed with the real key.
fn downloads() -> String {
    #[cfg(debug_assertions)]
    if let Ok(test_server) = std::env::var("DESKMESH_TEST_DOWNLOADS") {
        return test_server;
    }
    DOWNLOADS.to_string()
}

/// Runs curl with no console window, and only over https.
fn curl() -> Command {
    let mut curl = Command::new("curl");
    curl.arg("-fsSL");
    if !cfg!(debug_assertions) {
        curl.args(["--proto", "=https", "--proto-redir", "=https"]);
    }
    curl.args(["-A", concat!("DeskMesh/", env!("CARGO_PKG_VERSION"))]);
    hide_window(&mut curl);
    curl
}

fn hide_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _command.creation_flags(CREATE_NO_WINDOW);
    }
}

fn fetch_text(url: &str) -> Result<String, String> {
    let output = curl()
        .args(["--max-time", "15", "--max-filesize"])
        .arg(LARGEST_LIST.to_string())
        .arg(url)
        .output()
        .map_err(|e| format!("couldn't run curl: {e}"))?;
    if !output.status.success() {
        return Err(format!("curl failed for {url}: {}", output.status));
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

/// Asks for the latest list of files. `None` if there's nothing newer for this
/// computer. An error means it couldn't tell, such as being offline.
pub fn check() -> Result<Option<Update>, String> {
    let downloads = downloads();
    let list = fetch_text(&format!("{downloads}/latest/download/update.txt"))?;
    let signature = fetch_text(&format!("{downloads}/latest/download/update.txt.sig"))?;
    newer_in(
        &list,
        &signature,
        PUBLIC_KEY,
        env!("CARGO_PKG_VERSION"),
        &file_kinds(),
    )
}

/// Finds a newer release in a list, if its signature is good.
fn newer_in(
    list: &str,
    signature: &str,
    public_key: &str,
    current: &str,
    kinds: &[String],
) -> Result<Option<Update>, String> {
    let key = from_hex(public_key).ok_or("the app's key is damaged")?;
    let signature = from_hex(signature.trim()).ok_or("the signature is damaged")?;
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(list.as_bytes(), &signature)
        .map_err(|_| "the list of files isn't signed by the right key")?;
    let list: List = toml::from_str(list).map_err(|e| e.to_string())?;
    let (Some(offered), Some(have)) = (numbers(&list.version), numbers(current)) else {
        return Err(format!("can't read version {}", list.version));
    };
    if offered <= have {
        return Ok(None);
    }
    Ok(kinds
        .iter()
        .find_map(|kind| list.file.iter().find(|file| file.kind == *kind))
        .map(|download| Update {
            version: list.version.clone(),
            download: download.clone(),
        }))
}

fn numbers(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The kinds of file this computer can install, best first.
fn file_kinds() -> Vec<String> {
    if cfg!(target_os = "macos") {
        vec!["macos".to_string()]
    } else if cfg!(windows) {
        vec!["windows".to_string()]
    } else {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        let mut kinds = Vec::new();
        if found_on_path("dpkg") {
            kinds.push(format!("deb-{arch}"));
        }
        if found_on_path("rpm") {
            kinds.push(format!("rpm-{}", std::env::consts::ARCH));
        }
        kinds
    }
}

fn found_on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|folder| folder.join(program).is_file())
    })
}

fn folder() -> PathBuf {
    deskmesh_net::config_dir().join("updates")
}

/// Removes what an update left behind, once the new version is running.
pub fn clean_up() {
    let _ = std::fs::remove_dir_all(folder());
    #[cfg(target_os = "macos")]
    if let Some(app) = mac::this_app()
        && let Some(beside) = app.parent()
    {
        let _ = std::fs::remove_dir_all(beside.join(mac::OLD));
        let _ = std::fs::remove_dir_all(beside.join(mac::STAGE));
    }
}

/// Downloads a file and checks it's the one the signed list named. Reports the
/// bytes received so far as it goes.
pub fn download(
    download: &Download,
    cancel: &Cancel,
    mut progress: impl FnMut(u64),
) -> Result<PathBuf, String> {
    let name = download
        .url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && !name.contains(['\\', ':']) && !name.starts_with('.'))
        .ok_or("the download has no usable file name")?;
    let folder = folder();
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(name);
    let child = curl()
        .args(["--max-time", "1800", "--max-filesize"])
        .arg(download.size.to_string())
        .arg("-o")
        .arg(&path)
        .arg(&download.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("couldn't run curl: {e}"))?;
    let finished = cancel.run(child, || {
        if let Ok(meta) = std::fs::metadata(&path) {
            progress(meta.len());
        }
    })?;
    if !finished {
        return Err("the download stopped".to_string());
    }
    check_file(&path, download)?;
    Ok(path)
}

fn check_file(path: &Path, expected: &Download) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() as u64 != expected.size {
        return Err("the download is the wrong size".to_string());
    }
    let sum = to_hex(digest::digest(&digest::SHA256, &bytes).as_ref());
    if !sum.eq_ignore_ascii_case(&expected.sha256) {
        return Err("the download's checksum doesn't match".to_string());
    }
    Ok(())
}

/// Whether installing stops to ask someone for permission.
pub const ASKS_PERMISSION: bool = cfg!(not(target_os = "macos"));

/// What's left to do once the new version is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterInstall {
    /// Quit, and start the new version.
    Relaunch,
    /// The installer starts the new version itself.
    #[cfg_attr(not(windows), allow(dead_code))]
    Quit,
}

/// Puts a downloaded file in place. On failure, the old version is untouched.
pub fn install(file: &Path, cancel: &Cancel) -> Result<AfterInstall, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = cancel;
        mac::install(file)?;
        Ok(AfterInstall::Relaunch)
    }
    #[cfg(windows)]
    {
        // Setup asks Windows for permission itself, then ends this app, so usually
        // this never gets to see it finish. The standard handles are set here because
        // the ones this app inherited can be invalid when the installer started it,
        // and spawning with them fails with "The request is not supported" (os error 50).
        let child = Command::new(file)
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/SELFUPDATE=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("couldn't start the installer: {e}"))?;
        if cancel.run(child, || {})? {
            Ok(AfterInstall::Quit)
        } else {
            Err("the installer didn't finish".to_string())
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let is_deb = file.extension().is_some_and(|e| e == "deb");
        let mut command = Command::new("pkexec");
        if is_deb {
            command.args(["dpkg", "-i"]);
        } else {
            command.args(["rpm", "-U", "--force"]);
        }
        let child = command
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("couldn't ask for permission: {e}"))?;
        if cancel.run(child, || {})? {
            Ok(AfterInstall::Relaunch)
        } else {
            Err("the package didn't install".to_string())
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Beside the app while updating, as moving is only safe on the same disk.
    pub const STAGE: &str = ".DeskMesh-update";
    pub const OLD: &str = ".DeskMesh-old.app";

    /// The app this program is running from.
    pub fn this_app() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let app = exe.parent()?.parent()?.parent()?;
        (app.extension()? == "app").then(|| app.to_path_buf())
    }

    pub fn install(zip: &Path) -> Result<(), String> {
        let app = this_app().ok_or("this copy isn't running from an app")?;
        swap_in(zip, &app)
    }

    /// Replaces `app` with the one in `zip`, or leaves it as it was.
    pub fn swap_in(zip: &Path, app: &Path) -> Result<(), String> {
        let beside = app.parent().ok_or("the app has no folder")?;
        let stage = beside.join(STAGE);
        let old = beside.join(OLD);
        let _ = std::fs::remove_dir_all(&stage);
        let _ = std::fs::remove_dir_all(&old);
        let unpacked = Command::new("ditto")
            .args(["-x", "-k"])
            .arg(zip)
            .arg(&stage)
            .status()
            .map_err(|e| e.to_string())?;
        let new = stage.join("DeskMesh.app");
        if !unpacked.success() || !new.join("Contents/MacOS/deskmesh").is_file() {
            let _ = std::fs::remove_dir_all(&stage);
            return Err("the update didn't unpack".to_string());
        }
        std::fs::rename(app, &old).map_err(|e| format!("couldn't move the old app: {e}"))?;
        if let Err(e) = std::fs::rename(&new, app) {
            let _ = std::fs::rename(&old, app);
            return Err(format!("couldn't move the new app in: {e}"));
        }
        let _ = std::fs::remove_dir_all(&stage);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    const LIST: &str = r#"version = "0.2.0"

[[file]]
kind = "macos"
url = "https://example.com/DeskMesh-0.2.0-macos.zip"
sha256 = "abc"
size = 10

[[file]]
kind = "deb-amd64"
url = "https://example.com/deskmesh-0.2.0-linux-amd64.deb"
sha256 = "def"
size = 20
"#;

    fn signer() -> (Ed25519KeyPair, String) {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
        let public = to_hex(pair.public_key().as_ref());
        (pair, public)
    }

    fn signed(pair: &Ed25519KeyPair, text: &str) -> String {
        to_hex(pair.sign(text.as_bytes()).as_ref())
    }

    fn kinds(kind: &str) -> Vec<String> {
        vec![kind.to_string()]
    }

    #[test]
    fn a_signed_newer_release_is_found() {
        let (pair, public) = signer();
        let update = newer_in(
            LIST,
            &signed(&pair, LIST),
            &public,
            "0.1.9",
            &kinds("macos"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(update.version, "0.2.0");
        assert_eq!(update.download.size, 10);
    }

    #[test]
    fn the_list_with_any_change_is_refused() {
        let (pair, public) = signer();
        let signature = signed(&pair, LIST);
        let changed = LIST.replace("example.com", "example.org");
        assert!(newer_in(&changed, &signature, &public, "0.1.9", &kinds("macos")).is_err());
    }

    #[test]
    fn a_list_signed_with_another_key_is_refused() {
        let (other, _) = signer();
        let (_, public) = signer();
        let signature = signed(&other, LIST);
        assert!(newer_in(LIST, &signature, &public, "0.1.9", &kinds("macos")).is_err());
    }

    #[test]
    fn versions_compare_as_numbers_not_text() {
        let (pair, public) = signer();
        let list = LIST.replace("0.2.0\"\n", "0.1.10\"\n");
        let signature = signed(&pair, &list);
        let found = newer_in(&list, &signature, &public, "0.1.9", &kinds("macos")).unwrap();
        assert!(found.is_some());
    }

    #[test]
    fn the_same_or_an_older_release_is_not_news() {
        let (pair, public) = signer();
        let signature = signed(&pair, LIST);
        for current in ["0.2.0", "1.0.0"] {
            let found = newer_in(LIST, &signature, &public, current, &kinds("macos")).unwrap();
            assert_eq!(found, None);
        }
    }

    #[test]
    fn a_release_with_nothing_for_this_computer_is_not_offered() {
        let (pair, public) = signer();
        let signature = signed(&pair, LIST);
        let found = newer_in(LIST, &signature, &public, "0.1.0", &kinds("windows")).unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn the_key_in_the_app_is_a_real_key() {
        assert_eq!(from_hex(PUBLIC_KEY).map(|key| key.len()), Some(32));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("deskmesh-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_download_must_match_the_list() {
        let dir = scratch("check");
        let path = dir.join("file");
        std::fs::write(&path, b"the real file").unwrap();
        let sum = to_hex(digest::digest(&digest::SHA256, b"the real file").as_ref());
        let good = Download {
            kind: "macos".to_string(),
            url: String::new(),
            sha256: sum.clone(),
            size: 13,
        };
        assert!(check_file(&path, &good).is_ok());
        let wrong_size = Download {
            size: 14,
            ..good.clone()
        };
        assert!(check_file(&path, &wrong_size).is_err());
        let wrong_sum = Download {
            sha256: "00".repeat(32),
            ..good
        };
        assert!(check_file(&path, &wrong_sum).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    mod mac_swap {
        use super::super::mac;
        use super::*;

        fn fake_app(folder: &Path, marker: &str) -> PathBuf {
            let app = folder.join("DeskMesh.app");
            let contents = app.join("Contents/MacOS");
            std::fs::create_dir_all(&contents).unwrap();
            std::fs::write(contents.join("deskmesh"), marker).unwrap();
            app
        }

        #[test]
        fn the_new_app_replaces_the_old() {
            let dir = scratch("swap");
            let built = dir.join("built");
            std::fs::create_dir_all(&built).unwrap();
            let new = fake_app(&built, "new");
            let zip = dir.join("update.zip");
            let zipped = Command::new("ditto")
                .args(["-c", "-k", "--keepParent"])
                .arg(&new)
                .arg(&zip)
                .status()
                .unwrap();
            assert!(zipped.success());
            let installed = dir.join("Applications");
            std::fs::create_dir_all(&installed).unwrap();
            let app = fake_app(&installed, "old");

            mac::swap_in(&zip, &app).unwrap();

            let program = std::fs::read_to_string(app.join("Contents/MacOS/deskmesh")).unwrap();
            assert_eq!(program, "new");
            let old = installed.join(mac::OLD).join("Contents/MacOS/deskmesh");
            assert_eq!(std::fs::read_to_string(old).unwrap(), "old");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn a_bad_file_leaves_the_old_app_in_place() {
            let dir = scratch("bad");
            let zip = dir.join("update.zip");
            std::fs::write(&zip, b"not a zip").unwrap();
            let app = fake_app(&dir, "old");

            assert!(mac::swap_in(&zip, &app).is_err());

            let program = std::fs::read_to_string(app.join("Contents/MacOS/deskmesh")).unwrap();
            assert_eq!(program, "old");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
