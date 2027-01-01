//! Counts starts, to know roughly how many people use the launcher. Only after a yes, and only the launcher version and
//! the system it was built for: nothing read from the computer and no identifier.
use crate::{paths::Dirs, APP_VERSION};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The launcher's entry in deldown cloud Analytics (not a secret). While it is empty nothing is sent and nobody is asked.
const SITE: &str = "a_PAi7TWEm3BYVSm";
const URL: &str = "https://cloud.deldown.de/stats/hit";
const ORIGIN: &str = "https://launcher.geffeniuse.de";

pub fn available() -> bool {
    !SITE.is_empty()
}

const UNREADABLE: &str = "Deine frühere Antwort ist nicht lesbar. Wähle erst Nein, dann kannst du neu zustimmen.";
const NOT_SAVED: &str = "Dein Nein konnte nicht sicher gespeichert werden. Bitte wähle noch einmal Nein.";
const CHECK: Duration = Duration::from_millis(50);

/// The answer has a file of its own: settings.json is always written as a whole, so a second window with an older state
/// could turn a no back into a yes.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Default)]
pub struct Consent {
    /// None until somebody answered.
    pub answer: Option<bool>,
    /// New with every saved answer.
    pub revision: String,
}

/// An answer that cannot be read is an error, never "not asked yet": that would let an old yes replace it.
pub async fn consent(dirs: &Dirs) -> std::io::Result<Consent> {
    match tokio::fs::read_to_string(dirs.usage_file()).await {
        Ok(revision) => match revision.split_once(' ') {
            Some((word @ ("yes" | "no"), id)) if id.len() == 36 && uuid::Uuid::try_parse(id).is_ok() => Ok(Consent { answer: Some(word == "yes"), revision }),
            _ => Err(std::io::ErrorKind::InvalidData.into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Consent::default()),
        Err(e) => Err(e),
    }
}

async fn said_yes(dirs: &Dirs) -> bool {
    consent(dirs).await.is_ok_and(|c| c.answer == Some(true))
}

/// A no always counts, and returns once no launcher window is sending any more. A yes only counts if nothing was
/// answered since `seen`, the revision its window knew. Returns what is saved now.
pub async fn set_consent(dirs: &Dirs, yes: bool, seen: &str) -> std::io::Result<Consent> {
    store(dirs, yes, seen).await.map_err(|e| if yes { e } else { std::io::Error::new(e.kind(), NOT_SAVED) })
}

async fn store(dirs: &Dirs, yes: bool, seen: &str) -> std::io::Result<Consent> {
    tokio::fs::create_dir_all(&dirs.root).await?;
    let writing = locked(&dirs.usage_lock("write")).await?;
    if yes {
        let now = consent(dirs).await.map_err(|e| std::io::Error::new(e.kind(), UNREADABLE))?;
        if now.revision != seen {
            return Ok(now);
        }
    }
    let revision = format!("{} {}", if yes { "yes" } else { "no" }, uuid::Uuid::new_v4());
    let (path, text) = (dirs.usage_file(), revision.clone());
    // The lock goes along, so nobody else writes before this is done, even if the caller stops waiting.
    let saved = tokio::task::spawn_blocking(move || {
        let _writing = writing;
        save(&path, &text)
    }).await?;
    if !yes {
        locked(&dirs.usage_lock("send")).await?;
    }
    saved?;
    Ok(Consent { answer: Some(yes), revision })
}

/// Written over the old answer in the same file and forced to the disk, so after a power cut the answer before it cannot
/// come back. Only the very first answer can get lost that way, then the launcher asks again. Stopped halfway it leaves
/// text that is no answer, and then nothing is sent.
fn save(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = open(path, true)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Opens for writing, even if somebody made the file read-only: a no has to be possible.
fn open(path: &std::path::Path, truncate: bool) -> std::io::Result<std::fs::File> {
    let open = || std::fs::OpenOptions::new().create(true).truncate(truncate).write(true).open(path);
    match open() {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && path.exists() => {
            make_writable(path)?;
            open()
        }
        opened => opened,
    }
}

fn make_writable(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let writable = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    #[cfg(not(unix))]
    let writable = {
        let mut p = std::fs::metadata(path)?.permissions();
        p.set_readonly(false);
        p
    };
    std::fs::set_permissions(path, writable)
}

/// A lock across all running launchers, released when dropped.
async fn locked(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let file = open(path, false)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => tokio::time::sleep(CHECK).await,
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Sends at most once per run, and stops as soon as the answer is no longer yes.
pub async fn count_start(dirs: &Dirs, counted: &AtomicBool, send: impl Future<Output = ()>) -> std::io::Result<()> {
    if !said_yes(dirs).await || counted.swap(true, Ordering::Relaxed) {
        return Ok(());
    }
    let _sending = locked(&dirs.usage_lock("send")).await?;
    if !said_yes(dirs).await {
        return Ok(());
    }
    let withdrawn = async {
        while said_yes(dirs).await {
            tokio::time::sleep(CHECK).await;
        }
    };
    tokio::select! {
        biased;
        _ = withdrawn => {}
        _ = send => {}
    }
    Ok(())
}

fn request(client: &reqwest::Client, site: &str) -> reqwest::Result<reqwest::Request> {
    let system = if cfg!(windows) { "Windows" } else if cfg!(target_os = "macos") { "Mac OS X" } else { "Linux" };
    client
        .post(URL)
        .header("origin", ORIGIN)
        .header("user-agent", format!("Geffeniuse/{APP_VERSION} ({system})"))
        .timeout(std::time::Duration::from_secs(10))
        .json(&serde_json::json!({ "s": site, "p": format!("/{APP_VERSION}") }))
        .build()
}

pub async fn send(client: reqwest::Client) {
    if let Ok(request) = request(&client, SITE) {
        let _ = client.execute(request).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Arc};

    struct Launcher {
        dirs: Dirs,
        counted: AtomicBool,
        sent: Arc<AtomicUsize>,
    }

    impl Launcher {
        fn new() -> Self {
            Self::beside(&Dirs { root: std::env::temp_dir().join(format!("geff-usage-{}", uuid::Uuid::new_v4())) })
        }

        fn beside(dirs: &Dirs) -> Self {
            Self { dirs: dirs.clone(), counted: AtomicBool::new(false), sent: Default::default() }
        }

        async fn start(&self) -> usize {
            let sent = self.sent.clone();
            let send = async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                sent.fetch_add(1, Ordering::SeqCst);
            };
            count_start(&self.dirs, &self.counted, send).await.unwrap();
            self.sent.load(Ordering::SeqCst)
        }
    }

    async fn answer(dirs: &Dirs, yes: bool) -> Option<bool> {
        let seen = consent(dirs).await.unwrap().revision;
        set_consent(dirs, yes, &seen).await.unwrap().answer
    }

    async fn answer_no(dirs: &Dirs) -> Option<bool> {
        set_consent(dirs, false, "").await.unwrap().answer
    }

    fn nobody_sends(dirs: &Dirs) -> bool {
        std::fs::File::open(dirs.usage_lock("send")).unwrap().try_lock().is_ok()
    }

    async fn appears(path: std::path::PathBuf) {
        for _ in 0..200 {
            if path.exists() { return; }
            tokio::time::sleep(CHECK).await;
        }
        panic!("{} never appeared", path.display());
    }

    #[tokio::test]
    async fn only_a_yes_counts_and_only_once_per_run() {
        let l = Launcher::new();
        assert_eq!((consent(&l.dirs).await.unwrap().answer, l.start().await), (None, 0));
        assert_eq!((answer(&l.dirs, false).await, l.start().await), (Some(false), 0));
        assert_eq!((answer(&l.dirs, true).await, l.start().await, l.start().await), (Some(true), 1, 1));
        let _ = std::fs::remove_dir_all(&l.dirs.root);
    }

    #[tokio::test]
    async fn a_no_stops_a_count_on_its_way_in_this_and_in_another_window() {
        let here = Launcher::new();
        let other = Launcher::beside(&here.dirs);
        for sender in [&here, &other] {
            answer(&here.dirs, true).await;
            let withdraw = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                answer(&here.dirs, false).await;
                assert!(nobody_sends(&here.dirs));
            };
            assert_eq!(tokio::join!(sender.start(), withdraw).0, 0);
        }
        let _ = std::fs::remove_dir_all(&here.dirs.root);
    }

    /// Run by the tests below as a second launcher.
    #[tokio::test]
    #[ignore = "helper process"]
    async fn second_launcher_process() {
        let Some(root) = std::env::var_os("GEFF_USAGE_TEST_ROOT") else { return };
        let dirs = Dirs { root: root.into() };
        let mark = |name: &str| std::fs::write(dirs.root.join(name), "").unwrap();
        if std::env::var_os("GEFF_USAGE_TEST_SLOW_YES").is_some() {
            let seen = consent(&dirs).await.unwrap().revision;
            mark("started");
            appears(dirs.root.join("go")).await;
            assert_eq!(set_consent(&dirs, true, &seen).await.unwrap().answer, Some(false));
        }
        let send = async {
            mark("started");
            tokio::time::sleep(Duration::from_secs(2)).await;
            mark("sent");
        };
        count_start(&dirs, &AtomicBool::new(false), send).await.unwrap();
    }

    fn second_launcher(dirs: &Dirs) -> tokio::process::Command {
        let mut c = tokio::process::Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "usage::tests::second_launcher_process", "--ignored"]).env("GEFF_USAGE_TEST_ROOT", &dirs.root).stdout(std::process::Stdio::null());
        c
    }

    #[tokio::test]
    async fn a_no_stops_a_count_in_another_process() {
        let dirs = Launcher::new().dirs;
        answer(&dirs, true).await;
        let mut other = second_launcher(&dirs).spawn().unwrap();
        appears(dirs.root.join("started")).await;
        answer(&dirs, false).await;
        assert!(nobody_sends(&dirs));
        assert!(other.wait().await.unwrap().success());
        assert!(!dirs.root.join("sent").exists());
        let _ = std::fs::remove_dir_all(&dirs.root);
    }

    #[tokio::test]
    async fn a_slow_yes_from_another_process_loses_to_a_no() {
        let dirs = Launcher::new().dirs;
        std::fs::create_dir_all(&dirs.root).unwrap();
        let mut other = second_launcher(&dirs).env("GEFF_USAGE_TEST_SLOW_YES", "1").spawn().unwrap();
        appears(dirs.root.join("started")).await;
        let no = set_consent(&dirs, false, "").await.unwrap();
        std::fs::write(dirs.root.join("go"), "").unwrap();
        assert!(other.wait().await.unwrap().success());
        assert_eq!(consent(&dirs).await.unwrap(), no);
        assert!(!dirs.root.join("sent").exists());
        let _ = std::fs::remove_dir_all(&dirs.root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_yes_cannot_replace_a_no_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let l = Launcher::new();
        let no = set_consent(&l.dirs, false, "").await.unwrap();
        let mode = |m| std::fs::set_permissions(l.dirs.usage_file(), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        assert!(set_consent(&l.dirs, true, "").await.is_err());
        assert_eq!(l.start().await, 0);
        mode(0o600);
        assert_eq!((consent(&l.dirs).await.unwrap(), l.start().await), (no, 0));
        mode(0o000);
        assert_eq!(answer_no(&l.dirs).await, consent(&l.dirs).await.unwrap().answer);
        let _ = std::fs::remove_dir_all(&l.dirs.root);
    }

    #[tokio::test]
    async fn half_an_answer_is_not_a_yes_and_not_the_same_as_never_asked() {
        let l = Launcher::new();
        std::fs::create_dir_all(&l.dirs.root).unwrap();
        for half in ["", "yes", "yes ", "yes 5f0c3a", "no "] {
            std::fs::write(l.dirs.usage_file(), half).unwrap();
            assert!(consent(&l.dirs).await.is_err(), "{half}");
            assert!(set_consent(&l.dirs, true, half).await.is_err(), "{half}");
            assert_eq!((std::fs::read_to_string(l.dirs.usage_file()).unwrap().as_str(), l.start().await), (half, 0));
        }
        assert_eq!((answer_no(&l.dirs).await, answer(&l.dirs, true).await), (Some(false), Some(true)));
        let _ = std::fs::remove_dir_all(&l.dirs.root);
    }

    /// On Linux /dev/full refuses every write and /dev/null every sync.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_or_sync_is_an_error() {
        for (path, error) in [("/dev/full", std::io::ErrorKind::StorageFull), ("/dev/null", std::io::ErrorKind::InvalidInput)] {
            assert_eq!(save(std::path::Path::new(path), "no x").unwrap_err().kind(), error, "{path}");
        }
    }

    #[tokio::test]
    async fn a_no_that_cannot_be_saved_says_so() {
        let root = std::env::temp_dir().join(format!("geff-usage-{}", uuid::Uuid::new_v4()));
        std::fs::write(&root, "a file where the folder should be").unwrap();
        let error = set_consent(&Dirs { root: root.clone() }, false, "").await.unwrap_err();
        assert_eq!(error.to_string(), NOT_SAVED);
        let _ = std::fs::remove_file(root);
    }

    #[tokio::test]
    async fn a_no_replaces_a_yes_although_every_file_is_write_protected() {
        let l = Launcher::new();
        answer(&l.dirs, true).await;
        l.start().await;
        for path in [l.dirs.usage_file(), l.dirs.usage_lock("write"), l.dirs.usage_lock("send")] {
            let mut p = std::fs::metadata(&path).unwrap().permissions();
            p.set_readonly(true);
            std::fs::set_permissions(&path, p).unwrap();
        }
        assert_eq!((answer_no(&l.dirs).await, Launcher::beside(&l.dirs).start().await), (Some(false), 0));
        let _ = std::fs::remove_dir_all(&l.dirs.root);
    }

    #[tokio::test]
    async fn one_no_beats_any_number_of_yes_from_before() {
        let l = Launcher::new();
        answer(&l.dirs, false).await;
        let seen = consent(&l.dirs).await.unwrap().revision;
        let tasks: Vec<_> = (0..20).map(|n| { let (dirs, seen) = (l.dirs.clone(), seen.clone()); tokio::spawn(async move { set_consent(&dirs, n != 10, &seen).await }) }).collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        crate::settings::Settings::default().save(&l.dirs).await.unwrap();
        assert_eq!((consent(&l.dirs).await.unwrap().answer, l.start().await), (Some(false), 0));
        let _ = std::fs::remove_dir_all(&l.dirs.root);
    }

    #[test]
    fn a_start_sends_the_version_and_the_system_only() {
        let r = request(&crate::http_client(), "a_test").unwrap();
        assert_eq!(r.url().as_str(), "https://cloud.deldown.de/stats/hit");
        let body: serde_json::Value = serde_json::from_slice(r.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({ "s": "a_test", "p": format!("/{APP_VERSION}") }));
        let mut names: Vec<_> = r.headers().keys().map(|k| k.as_str()).collect();
        names.sort();
        assert_eq!(names, ["content-type", "origin", "user-agent"]);
    }
}
