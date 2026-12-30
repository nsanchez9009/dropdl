//! Installs and updates yt-dlp, Deno and ffmpeg.
//!
//! The app owns these copies, so it can keep them current by itself: daily, and
//! right after a failed download.
//!
//! Each yt-dlp version gets its own folder and is only used once it has passed
//! a checksum and actually started. Unpacking updates over an old version mixes
//! incompatible files and breaks every download.
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::Duration,
};

pub struct Tools {
    pub ytdlp: PathBuf,
    pub deno: PathBuf,
    pub ffmpeg_dir: PathBuf,
}

impl Tools {
    /// The same tools with the yt-dlp version before this one, if it's kept.
    pub fn previous(&self) -> Option<Tools> {
        let ytdlp = versions().into_iter().map(|d| d.join(EXE)).rfind(|p| *p < self.ytdlp)?;
        Some(Tools { ytdlp, deno: self.deno.clone(), ffmpeg_dir: self.ffmpeg_dir.clone() })
    }
}

type Status<'a> = &'a dyn Fn(&str);

// Nightly is the channel yt-dlp recommends: site fixes land there first.
const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp-nightly-builds/releases";
const DENO: &str = "https://github.com/denoland/deno/releases";
const FFMPEG: &str = "https://ffmpeg.martin-riedl.de/redirect/latest/macos";
const DAY: Duration = Duration::from_secs(86_400);
const HELPERS: [&str; 3] = ["deno", "ffmpeg", "ffprobe"];
const EXE: &str = "yt-dlp_macos";

static LOCK: Mutex<()> = Mutex::new(());

/// DROPDL_HOME moves the data folder, which makes it easy to test a first run.
pub fn home() -> PathBuf {
    match env::var_os("DROPDL_HOME") {
        Some(dir) => dir.into(),
        None => user_home().join("Library/Application Support/dropdl"),
    }
}

pub fn user_home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

fn bin() -> PathBuf {
    home().join("bin")
}

/// Returns working tools, installing whatever is missing.
pub fn ensure(status: Status) -> Result<Tools, String> {
    if let Some(tools) = installed() {
        return Ok(tools);
    }
    status("Setting up (first run only)…");
    let _guard = LOCK.lock().unwrap();
    fs::create_dir_all(bin()).map_err(|e| format!("Can't create {}: {e}", bin().display()))?;
    if newest().is_none() {
        status("Getting yt-dlp (first run only)…");
        install_ytdlp(&latest_tag(YTDLP)?)?;
    }
    for name in HELPERS {
        if !bin().join(name).exists() {
            status(&format!("Getting {name} (first run only)…"));
            install_helper(name)?;
        }
    }
    installed().ok_or_else(|| "The download tools were installed but can't be found".into())
}

fn installed() -> Option<Tools> {
    let tools = Tools { ytdlp: newest()?.join(EXE), deno: bin().join("deno"), ffmpeg_dir: bin() };
    HELPERS.iter().all(|h| bin().join(h).exists()).then_some(tools)
}

/// Daily update of all tools. A tool that can't be updated keeps working.
pub fn update_if_due() {
    if newest().is_some() && !checked_within(DAY) {
        let _guard = LOCK.lock().unwrap();
        update();
    }
}

/// After a failed download: replace broken tools and fetch newer ones.
/// True means something changed, so a retry is worth it.
pub fn heal(used: &Tools, status: Status) -> bool {
    let _guard = LOCK.lock().unwrap();
    // Another download may have fixed it while this one waited.
    if newest().is_none_or(|d| d.join(EXE) != used.ytdlp) {
        return true;
    }
    let mut changed = false;
    if !runs(&used.ytdlp) {
        status("Repairing yt-dlp…");
        let broken = bin().join(format!("broken-{}", std::process::id()));
        let _ = fs::rename(used.ytdlp.parent().unwrap(), &broken);
        changed |= latest_tag(YTDLP).and_then(|v| install_ytdlp(&v)).is_ok();
        let _ = fs::remove_dir_all(&broken);
    }
    for name in HELPERS {
        if !runs(&bin().join(name)) {
            status(&format!("Repairing {name}…"));
            changed |= install_helper(name).is_ok();
        }
    }
    if !changed && !checked_within(Duration::from_secs(600)) {
        changed = update();
    }
    changed
}

/// Checks every tool for a newer version. True if any was replaced.
fn update() -> bool {
    let mut changed = false;
    if let Ok(version) = latest_tag(YTDLP) {
        // Written even if the install fails, so a bad release is retried tomorrow.
        let _ = fs::write(bin().join("checked"), &version);
        if !bin().join(format!("yt-dlp-{version}")).exists() {
            changed |= install_ytdlp(&version).is_ok();
        }
    }
    for name in HELPERS {
        let current = fs::read_to_string(source_note(name)).unwrap_or_default();
        if helper_url(name).is_ok_and(|url| url != current) {
            changed |= install_helper(name).is_ok();
        }
    }
    changed
}

fn checked_within(limit: Duration) -> bool {
    let modified = fs::metadata(bin().join("checked")).and_then(|m| m.modified()).ok();
    modified.and_then(|m| m.elapsed().ok()).is_some_and(|age| age < limit)
}

/// Version folders, oldest first. Names are dates, so they sort correctly.
fn versions() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(bin())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("yt-dlp-")) && p.join(EXE).exists())
        .collect();
    dirs.sort();
    dirs
}

fn newest() -> Option<PathBuf> {
    versions().pop()
}

/// GitHub redirects /latest to the newest tag, which avoids API rate limits.
fn latest_tag(releases: &str) -> Result<String, String> {
    let url = resolve(&format!("{releases}/latest"))?;
    let tag = url.rsplit('/').next().unwrap_or("").to_string();
    if tag.chars().any(|c| c.is_ascii_digit()) && tag.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'v') {
        Ok(tag)
    } else {
        Err(format!("Unexpected release address: {url}"))
    }
}

/// The address a link ends up at after redirects.
fn resolve(url: &str) -> Result<String, String> {
    curl(&["-r", "0-0", "-o", "/dev/null", "-w", "%{url_effective}", url])
}

fn install_ytdlp(version: &str) -> Result<(), String> {
    let base = format!("{YTDLP}/download/{version}");
    let sums = curl(&[&format!("{base}/SHA2-256SUMS")])?;
    let sum = sums.lines().find_map(|l| l.strip_suffix("  yt-dlp_macos.zip")).ok_or("yt-dlp's checksum list is incomplete")?;
    let dir = fetch_zip(&format!("{base}/yt-dlp_macos.zip"), sum)?;
    // First start of a new version takes a few seconds while macOS checks it.
    if !runs(&dir.0.join(EXE)) {
        return Err(format!("yt-dlp {version} doesn't start on this Mac"));
    }
    let target = bin().join(format!("yt-dlp-{version}"));
    // Another copy of the app may have installed the same version meanwhile.
    if let Err(e) = fs::rename(&dir.0, &target) {
        if !target.join(EXE).exists() {
            return Err(format!("Can't install yt-dlp: {e}"));
        }
    }
    let _ = fs::write(bin().join("checked"), version);
    // Keep one older version, since a running download may still use it.
    let mut old = versions();
    old.truncate(old.len().saturating_sub(2));
    for dir in old {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(())
}

/// Address of the newest build. It contains the version, so it changes with it.
fn helper_url(name: &str) -> Result<String, String> {
    let arm = cfg!(target_arch = "aarch64");
    if name == "deno" {
        let arch = if arm { "aarch64" } else { "x86_64" };
        return Ok(format!("{DENO}/download/{}/deno-{arch}-apple-darwin.zip", latest_tag(DENO)?));
    }
    resolve(&format!("{FFMPEG}/{}/release/{name}.zip", if arm { "arm64" } else { "amd64" }))
}

fn source_note(name: &str) -> PathBuf {
    bin().join(format!("{name}.source"))
}

/// Installs a single-file tool. The swap is atomic, and downloads that are
/// already running keep the old file.
fn install_helper(name: &str) -> Result<(), String> {
    let url = helper_url(name)?;
    let sum = curl(&[&format!("{url}.{}", if name == "deno" { "sha256sum" } else { "sha256" })])?;
    let dir = fetch_zip(&url, &sum)?;
    let file = dir.0.join(name);
    if !runs(&file) {
        return Err(format!("The new {name} doesn't start on this Mac"));
    }
    fs::rename(&file, bin().join(name)).map_err(|e| format!("Can't install {name}: {e}"))?;
    let _ = fs::write(source_note(name), url);
    Ok(())
}

/// Removes the scratch folder when dropped, unless it was moved into place.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fetch_zip(url: &str, sum: &str) -> Result<Scratch, String> {
    let name = url.rsplit('/').next().unwrap_or("tool.zip");
    let dir = Scratch(bin().join(format!("new-{}-{name}", std::process::id())));
    let zip = dir.0.with_extension("part");
    let _ = fs::remove_dir_all(&dir.0);
    let result = (|| {
        curl(&["-o", &zip.to_string_lossy(), url])?;
        let actual = output(Command::new("/usr/bin/shasum").args(["-a", "256"]).arg(&zip))?;
        let first = |s: &str| s.split_whitespace().next().unwrap_or("").to_lowercase();
        if first(&actual).len() != 64 || first(&actual) != first(sum) {
            return Err(format!("{name} failed its checksum, so it was not installed"));
        }
        output(Command::new("/usr/bin/ditto").arg("-xk").arg(&zip).arg(&dir.0))
    })();
    let _ = fs::remove_file(&zip);
    result.map(|_| dir)
}

fn runs(exe: &Path) -> bool {
    let flag = if exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("ff")) { "-version" } else { "--version" };
    Command::new(exe).arg(flag).output().is_ok_and(|o| o.status.success())
}

fn curl(args: &[&str]) -> Result<String, String> {
    output(Command::new("/usr/bin/curl").args(["-q", "-fsSL", "--retry", "3", "--connect-timeout", "15", "--speed-limit", "1000", "--speed-time", "30"]).args(args))
        .map_err(|e| format!("Couldn't fetch the download tools: {e}"))
}

fn output(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}
